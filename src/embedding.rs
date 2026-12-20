//! Only the operator configures the remote endpoint and credentials.
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddr},
    time::Duration,
};

use anyhow::{anyhow, ensure};
use reqwest::{
    Client, Url,
    header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderValue},
    redirect::Policy,
};
use serde::{Deserialize, Serialize};

use crate::{
    error::{Error, Result},
    vector::normalize,
};

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) struct Provider {
    client: Client,
    url: Url,
}

#[derive(Serialize)]
struct Request<'a> {
    model: &'a str,
    input: &'a [String],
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
        let url = Url::parse(url).map_err(|_| anyhow!("invalid embedding endpoint"))?;
        let host = url.host_str().unwrap_or_default();
        let loopback = matches!(host, "localhost" | "[::1]")
            || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback());
        ensure!(
            url.scheme() == "https" || (url.scheme() == "http" && loopback),
            "embedding endpoint requires HTTPS or loopback HTTP"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "embedding endpoint must omit credentials, query and fragment"
        );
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

        // LanceDB brings both ring and AWS-LC. Respect any existing provider.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            // Keep localhost on loopback even with a custom resolver.
            .resolve_to_addrs(
                "localhost",
                &[
                    SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                    SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
                ],
            )
            .default_headers(headers)
            .timeout(Duration::from_millis(timeout_ms))
            .build()
            .map_err(|_| anyhow!("could not initialize embedding client"))?;
        Ok(Self { client, url })
    }

    pub async fn embed(
        &self,
        model: &str,
        inputs: &[String],
        dimensions: usize,
    ) -> Result<Vec<Vec<f32>>> {
        let body = serde_json::to_vec(&Request {
            model,
            input: inputs,
        })
        .map_err(|_| unavailable())?;
        let mut response = self
            .client
            .post(self.url.clone())
            .body(body)
            .send()
            .await
            .map_err(|_| unavailable())?;
        if !response.status().is_success()
            || response
                .content_length()
                .is_some_and(|n| n > MAX_RESPONSE_BYTES as u64)
        {
            return Err(unavailable());
        }

        // A provider can omit Content-Length or stream a chunked response.
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| unavailable())? {
            if chunk.len() > MAX_RESPONSE_BYTES - bytes.len() {
                return Err(unavailable());
            }
            bytes.extend_from_slice(&chunk);
        }
        decode(&bytes, inputs.len(), dimensions)
    }
}

// HTTP and decoding errors can contain provider URLs, credentials or input text.
fn unavailable() -> Error {
    Error::unavailable("embedding provider unavailable")
}

fn decode(body: &[u8], count: usize, dimensions: usize) -> Result<Vec<Vec<f32>>> {
    let Response { mut data } = serde_json::from_slice(body).map_err(|_| unavailable())?;
    if data.len() != count {
        return Err(unavailable());
    }
    // Require a permutation of the input positions before associating vectors
    // with documents. Never trust response order or accept duplicate indices.
    data.sort_unstable_by_key(|item| item.index);
    data.into_iter()
        .enumerate()
        .map(|(index, item)| {
            if index != item.index {
                return Err(unavailable());
            }
            normalize(item.embedding, dimensions).map_err(|_| unavailable())
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use axum::{http::StatusCode, response::IntoResponse};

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
            assert_eq!(
                error.into_response().status(),
                StatusCode::SERVICE_UNAVAILABLE
            );
        }
    }
}
