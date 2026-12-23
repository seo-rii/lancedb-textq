//! Only the operator configures the remote endpoint and credentials.
use std::{
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use anyhow::{anyhow, ensure};
use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue, RETRY_AFTER},
};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::{
    error::{Error, Result},
    outbound,
    store::jitter,
    vector::normalize,
};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_millis(250), Duration::from_secs(1)];
const MAX_RETRY_AFTER: Duration = Duration::from_secs(5);
/// Searches that may wait for the provider at the same time. Slow answers must leave room
/// for searches that need no vector.
const MAX_SEARCHES: usize = 8;
/// A healthy provider answers within this time.
const MAX_QUEUE_TIME: Duration = Duration::from_millis(250);
/// After this many temporary failures in a row, searches do without the provider for a while.
const MAX_FAILURES: u32 = 3;
const PAUSE: Duration = Duration::from_secs(5);

pub(crate) struct Provider {
    client: Client,
    url: Url,
    searches: Semaphore,
    outage: Mutex<Outage>,
}

#[derive(Default)]
struct Outage {
    failures: u32,
    until: Option<Instant>,
    /// The provider takes so long that waiting for a free place is pointless.
    slow: bool,
}

/// Why documents got no vectors.
pub(crate) enum Refusal {
    /// The provider does not accept the input at this position.
    Input(usize),
    Other(Error),
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    input: &'a [String],
    #[serde(skip_serializing_if = "Option::is_none")]
    dimensions: Option<usize>,
}

/// The model settings of one index.
#[derive(Clone, Copy)]
pub(crate) struct Model<'a> {
    pub name: &'a str,
    pub dimensions: usize,
    /// Ask the provider for this many dimensions. Many reject the parameter.
    pub send_dimensions: bool,
}

/// A cause that is safe to log. HTTP and decoding errors can contain provider
/// URLs, credentials or input text, so those never leave this module.
#[derive(Debug)]
struct Failure {
    reason: String,
    kind: Kind,
}

#[derive(Debug, PartialEq)]
enum Kind {
    /// Worth another attempt, but not before this time has passed.
    Temporary(Duration),
    /// One of the inputs is to blame, unless the provider rejects every input.
    Input(Option<usize>),
    /// Only the operator can fix this.
    Setup,
}

impl Failure {
    fn permanent(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            kind: Kind::Setup,
        }
    }

    fn transient(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            kind: Kind::Temporary(Duration::ZERO),
        }
    }

    fn transport(error: &reqwest::Error) -> Self {
        Self::transient(if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "connection failed"
        } else {
            "transfer failed"
        })
    }
}

#[derive(Deserialize)]
struct Response {
    data: Vec<Item>,
}

#[derive(Deserialize)]
struct Item {
    index: usize,
    embedding: Vec<f32>,
}

impl Provider {
    pub fn new(url: &str, key: Option<&str>, timeout_ms: u64) -> anyhow::Result<Self> {
        let url = outbound::endpoint("embedding endpoint", url)?;
        ensure!(
            (1..=120_000).contains(&timeout_ms),
            "embedding timeout must be 1..120000 ms"
        );
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(key) = key {
            ensure!(
                !key.is_empty() && key.bytes().all(|b| b.is_ascii_graphic()),
                "invalid embedding bearer key"
            );
            let mut auth = HeaderValue::from_str(&format!("Bearer {key}"))
                .map_err(|_| anyhow!("invalid embedding bearer key"))?;
            auth.set_sensitive(true);
            headers.insert(AUTHORIZATION, auth);
        }

        let client = outbound::client(headers, Duration::from_millis(timeout_ms))
            .map_err(|_| anyhow!("could not initialize embedding client"))?;
        Ok(Self {
            client,
            url,
            searches: Semaphore::new(MAX_SEARCHES),
            outage: Mutex::default(),
        })
    }

    /// Encode a query. Searches fall back to text matches, so give up early.
    pub async fn embed(&self, model: Model<'_>, input: String) -> Result<Vec<f32>> {
        let patience = {
            let outage = self.outage();
            if outage.until.is_some_and(|end| Instant::now() < end) {
                return Err(Error::embedding_unavailable());
            }
            if outage.slow {
                Duration::ZERO
            } else {
                MAX_QUEUE_TIME
            }
        };
        let slot = tokio::time::timeout(patience, self.searches.acquire()).await;
        let Ok(Ok(_slot)) = slot else {
            if !std::mem::replace(&mut self.outage().slow, true) {
                tracing::warn!("too many searches wait for the embedding provider");
            }
            return Err(Error::embedding_unavailable());
        };
        let started = Instant::now();
        let result = self.request(model, &[input]).await;
        let mut outage = self.outage();
        match result {
            Ok(mut vectors) => {
                *outage = Outage {
                    slow: started.elapsed() > MAX_QUEUE_TIME,
                    ..Outage::default()
                };
                vectors.pop().ok_or_else(Error::embedding_unavailable)
            }
            Err(failure) => {
                tracing::warn!(reason = failure.reason, "embedding request failed");
                if matches!(failure.kind, Kind::Temporary(_)) {
                    outage.failures += 1;
                    if outage.failures >= MAX_FAILURES {
                        outage.until = Some(Instant::now() + PAUSE);
                    }
                }
                Err(Error::embedding_unavailable())
            }
        }
    }

    // A panic cannot leave these counters in a harmful state.
    fn outage(&self) -> std::sync::MutexGuard<'_, Outage> {
        self.outage.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Repeat a request after a temporary failure. Writes use this, because one
    /// failed request rejects the entire batch.
    pub async fn embed_with_retries(
        &self,
        model: Model<'_>,
        inputs: &[String],
    ) -> std::result::Result<Vec<Vec<f32>>, Refusal> {
        let mut delays = RETRY_DELAYS.into_iter();
        loop {
            let failure = match self.request(model, inputs).await {
                Ok(vectors) => return Ok(vectors),
                Err(failure) => failure,
            };
            let reason = failure.reason;
            let requested = match failure.kind {
                Kind::Temporary(requested) => requested,
                Kind::Input(position) => {
                    tracing::warn!(reason, "embedding provider rejected documents");
                    let position = match position {
                        None => self.rejected(model, inputs).await?,
                        known => known,
                    };
                    if let Some(position) = position {
                        return Err(Refusal::Input(position));
                    }
                    return Err(Refusal::Other(unusable(&reason)));
                }
                Kind::Setup => return Err(Refusal::Other(unusable(&reason))),
            };
            let next = delays.next();
            tracing::warn!(
                reason,
                retrying = next.is_some(),
                "embedding request failed"
            );
            let Some(delay) = next else {
                return Err(Refusal::Other(Error::embedding_unavailable()));
            };
            tokio::time::sleep(requested.max(jitter(delay))).await;
        }
    }

    /// Find one input that the provider rejects. None means that it rejects all of them.
    async fn rejected(
        &self,
        model: Model<'_>,
        inputs: &[String],
    ) -> std::result::Result<Option<usize>, Refusal> {
        let accepts = async |inputs: &[String]| match self.request(model, inputs).await {
            Ok(_) => Ok(true),
            Err(failure) if matches!(failure.kind, Kind::Input(_)) => Ok(false),
            Err(_) => Err(Refusal::Other(Error::embedding_unavailable())),
        };
        // With a wrong model or parameter, even the most ordinary input fails.
        if !accepts(&["text".to_owned()]).await? {
            return Ok(None);
        }
        let mut suspects = 0..inputs.len();
        while suspects.len() > 1 {
            let middle = suspects.start + suspects.len() / 2;
            if accepts(&inputs[suspects.start..middle]).await? {
                suspects.start = middle;
            } else {
                suspects.end = middle;
            }
        }
        // The provider can also accept every input but not as many at once.
        let alone = accepts(&inputs[suspects.clone()]).await?;
        Ok((!alone).then_some(suspects.start))
    }

    async fn request(
        &self,
        model: Model<'_>,
        inputs: &[String],
    ) -> std::result::Result<Vec<Vec<f32>>, Failure> {
        let body = serde_json::to_vec(&Request {
            model: model.name,
            input: inputs,
            dimensions: model.send_dimensions.then_some(model.dimensions),
        })
        .map_err(|_| Failure::permanent("could not encode the request"))?;
        let mut response = self
            .client
            .post(self.url.clone())
            .body(body)
            .send()
            .await
            .map_err(|e| Failure::transport(&e))?;
        let status = response.status();
        if !status.is_success() {
            let reason = format!("HTTP {}", status.as_u16());
            match status.as_u16() {
                408 | 429 | 500 | 502 | 503 | 504 => (),
                400 | 413 | 422 => {
                    let kind = Kind::Input(None);
                    return Err(Failure { reason, kind });
                }
                _ => return Err(Failure::permanent(reason)),
            }
            let requested = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok()?.parse().ok())
                .map_or(Duration::ZERO, Duration::from_secs);
            return Err(Failure {
                reason,
                kind: Kind::Temporary(requested.min(MAX_RETRY_AFTER)),
            });
        }
        let too_large = || Failure::permanent("response exceeds 4 MiB");
        if response
            .content_length()
            .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
        {
            return Err(too_large());
        }

        // A provider can omit Content-Length or stream a chunked response.
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|e| Failure::transport(&e))? {
            if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
                return Err(too_large());
            }
            bytes.extend_from_slice(&chunk);
        }
        decode(&bytes, inputs.len(), model.dimensions)
    }
}

fn unusable(reason: &str) -> Error {
    tracing::error!(reason, "embedding provider unusable");
    Error::misconfigured("the embedding provider does not work with the server's settings")
}

fn decode(
    body: &[u8],
    count: usize,
    dimensions: usize,
) -> std::result::Result<Vec<Vec<f32>>, Failure> {
    let Response { mut data } = serde_json::from_slice(body)
        .map_err(|_| Failure::permanent("response is not a list of embeddings"))?;
    if data.len() != count {
        return Err(Failure::permanent(format!(
            "expected {count} embeddings, received {}",
            data.len()
        )));
    }
    // Require a permutation of the input positions before associating vectors
    // with documents. Never trust response order or accept duplicate indices.
    data.sort_unstable_by_key(|item| item.index);
    data.into_iter()
        .enumerate()
        .map(|(index, item)| {
            if index != item.index {
                return Err(Failure::permanent("response indices do not match inputs"));
            }
            if item.embedding.len() != dimensions {
                return Err(Failure::permanent(format!(
                    "index expects {dimensions} dimensions, model returned {}",
                    item.embedding.len()
                )));
            }
            normalize(item.embedding, dimensions).map_err(|_| Failure {
                reason: "embedding is zero or not finite".to_owned(),
                kind: Kind::Input(Some(index)),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allows_https_and_loopback_http() {
        for url in [
            "https://example.org/v1/embeddings",
            "http://localhost:8080/embeddings",
            "http://127.0.0.2/v1/embeddings",
            "http://[::1]:8888/v1/embeddings",
        ] {
            assert!(Provider::new(url, Some("test-key"), 1000).is_ok(), "{url}");
        }
    }

    #[tokio::test]
    async fn a_slow_provider_holds_up_few_searches() {
        use axum::{Router, routing::post};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let router = Router::new().route("/", post(std::future::pending::<()>));
        let server = tokio::spawn(axum::serve(listener, router).into_future());
        let provider = Provider::new(&url, None, 2000).unwrap();
        let model = Model {
            name: "test",
            dimensions: 2,
            send_dimensions: false,
        };
        let started = Instant::now();
        let searches = (0..MAX_SEARCHES + 8).map(async |i| {
            assert!(provider.embed(model, format!("query {i}")).await.is_err());
            started.elapsed() < Duration::from_millis(1500)
        });
        let early = futures::future::join_all(searches).await;
        assert_eq!(early.iter().filter(|early| **early).count(), 8);
        // The others timed out, so the next search does not even try.
        let started = Instant::now();
        assert!(provider.embed(model, "query".into()).await.is_err());
        assert!(started.elapsed() < Duration::from_millis(100));
        server.abort();
    }

    #[test]
    fn rejects_unsafe_settings_without_echoing_them() {
        for url in [
            "SECRET",
            "http://example.org/SECRET",
            "http://localhost.example.org/SECRET",
            "http://[::]/SECRET",
            "ftp://localhost/SECRET",
            "https://user:SECRET@example.org/",
            "https://example.org/?key=SECRET",
            "https://example.org/#SECRET",
        ] {
            let error = Provider::new(url, None, 1000).err().unwrap();
            assert!(!format!("{error:?}").contains("SECRET"));
        }
        let url = "https://example.org/embeddings";
        for key in ["", "SECRET key", "SECRET\r\nx-leak: 1"] {
            let error = Provider::new(url, Some(key), 1000).err().unwrap();
            assert!(!format!("{error:?}").contains("SECRET"));
        }
        assert!(Provider::new(url, None, 0).is_err());
        assert!(Provider::new(url, None, 120_001).is_err());
    }

    #[test]
    fn restores_input_order_and_normalizes() {
        let body = br#"{"data":[
            {"index":1,"embedding":[0,-2],"object":"embedding"},
            {"index":0,"embedding":[3,4]}
        ],"model":"example"}"#;
        assert_eq!(
            decode(body, 2, 2).unwrap(),
            vec![vec![0.6, 0.8], vec![0.0, -1.0]]
        );
    }

    #[test]
    fn rejects_incomplete_or_invalid_batches() {
        for (count, body) in [
            (1, "not JSON"),
            (1, r#"{"data":[]}"#),
            (1, r#"{"data":[{"embedding":[1,0]}]}"#),
            (1, r#"{"data":[{"index":1,"embedding":[1,0]}]}"#),
            (1, r#"{"data":[{"index":0,"embedding":[1]}]}"#),
            (1, r#"{"data":[{"index":0,"embedding":[0,0]}]}"#),
            (1, r#"{"data":[{"index":0,"embedding":[1e100,0]}]}"#),
            (1, r#"{"data":[{"index":0,"embedding":"SECRET"}]}"#),
            (
                2,
                r#"{"data":[{"index":0,"embedding":[1,0]},{"index":0,"embedding":[0,1]}]}"#,
            ),
        ] {
            let error = decode(body.as_bytes(), count, 2).unwrap_err();
            assert!(!format!("{error:?}").contains("SECRET"));
            assert!(!matches!(error.kind, Kind::Temporary(_)));
        }
        let body = br#"{"data":[{"index":0,"embedding":[1,0]},{"index":1,"embedding":[0,0]}]}"#;
        assert_eq!(decode(body, 2, 2).unwrap_err().kind, Kind::Input(Some(1)));
        let error = decode(br#"{"data":[{"index":0,"embedding":[1,0,0]}]}"#, 1, 2).unwrap_err();
        assert_eq!(error.reason, "index expects 2 dimensions, model returned 3");
    }
}
