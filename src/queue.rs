//! Ask Google Cloud Tasks to call `optimize` later. The work then runs within a request,
//! which gives it CPU time on Cloud Run, and it can run on a server of its own.
use std::time::{Duration, SystemTime};

use anyhow::{Context, anyhow, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use reqwest::{Client, StatusCode, Url, header::HeaderMap};
use serde::Deserialize;
use serde_json::json;

use crate::{auth::KEY_HEADER, outbound};

/// A write waits for this at most once per slot of time.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The longest that Cloud Tasks waits for an answer.
const RUN_LIMIT: &str = "1800s";

/// A Cloud Tasks queue that starts background optimizations.
#[derive(Clone, Debug)]
pub struct QueueConfig {
    /// `projects/<project>/locations/<location>/queues/<queue>`
    pub queue: String,
    /// Base URL of the server that optimizes. It can be this one.
    pub url: String,
    /// Send an ID token of this service account, as a private Cloud Run service needs.
    pub service_account: Option<String>,
    /// Address of the Cloud Tasks API.
    pub api: String,
    /// Address of the metadata server, which supplies the access token.
    pub metadata: String,
}

impl QueueConfig {
    pub fn new(queue: impl Into<String>, url: impl Into<String>) -> Self {
        Self {
            queue: queue.into(),
            url: url.into(),
            service_account: None,
            api: "https://cloudtasks.googleapis.com".into(),
            metadata: "http://metadata.google.internal".into(),
        }
    }
}

pub(crate) struct Queue {
    client: Client,
    name: String,
    tasks: Url,
    token: Url,
    target: Url,
    service_account: Option<String>,
    key: String,
}

#[derive(Deserialize)]
struct Token {
    access_token: String,
}

impl Queue {
    pub fn new(config: QueueConfig, key: &str) -> anyhow::Result<Self> {
        let QueueConfig {
            queue: name,
            url,
            service_account,
            api,
            metadata,
        } = config;
        let parts: Vec<_> = name.split('/').collect();
        let word = |part: &str| {
            let allowed = |c: u8| c.is_ascii_alphanumeric() || b"-_.:".contains(&c);
            !part.is_empty() && part.bytes().all(allowed)
        };
        ensure!(
            matches!(parts[..], ["projects", project, "locations", location, "queues", queue]
                if [project, location, queue].into_iter().all(word)),
            "the queue must look like projects/<project>/locations/<location>/queues/<queue>"
        );
        let token = "computeMetadata/v1/instance/service-accounts/default/token";
        Ok(Self {
            client: outbound::client(HeaderMap::new(), TIMEOUT)
                .map_err(|_| anyhow!("could not initialize the queue client"))?,
            tasks: outbound::endpoint("queue API address", &api)?
                .join(&format!("v2/{name}/tasks"))
                .context("invalid queue API address")?,
            // Google serves this only within the machine, without TLS.
            token: Url::parse(&metadata)
                .and_then(|url| url.join(token))
                .context("invalid metadata server address")?,
            target: outbound::endpoint("optimization URL", &url)?,
            name,
            service_account,
            key: key.to_owned(),
        })
    }

    /// Have an index checked at the given time. Everyone who asks for the same index and
    /// slot shares one task. The error is safe to log.
    pub async fn check(
        &self,
        index: &str,
        rows: u64,
        slot: u64,
        at: SystemTime,
    ) -> Result<(), String> {
        let mut url = self.target.clone();
        if let Ok(mut path) = url.path_segments_mut() {
            path.pop_if_empty().extend(["indexes", index, "optimize"]);
        }
        url.set_query(Some(&format!("minUnindexedRows={rows}")));
        // Google advises against sequential names, which slow a queue down.
        let id = blake3::hash(format!("{url} {slot}").as_bytes()).to_hex();
        let mut request = json!({
            "url": url.as_str(),
            "httpMethod": "POST",
            "headers": {KEY_HEADER: self.key},
        });
        if let Some(account) = &self.service_account {
            request["oidcToken"] = json!({
                "serviceAccountEmail": account,
                "audience": self.target.origin().ascii_serialization(),
            });
        }
        let task = json!({"task": {
            "name": format!("{}/tasks/{id}", self.name),
            "scheduleTime": DateTime::<Utc>::from(at).to_rfc3339_opts(SecondsFormat::Millis, true),
            "dispatchDeadline": RUN_LIMIT,
            "httpRequest": request,
        }});
        tokio::time::timeout(TIMEOUT, self.create(task.to_string()))
            .await
            .unwrap_or_else(|_| Err("timeout".into()))
    }

    async fn create(&self, task: String) -> Result<(), String> {
        // The metadata server keeps the token until shortly before it expires.
        let token = self
            .client
            .get(self.token.clone())
            .header("metadata-flavor", "Google")
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map_err(|e| reason("access token", &e))?
            .bytes()
            .await
            .map_err(|e| reason("access token", &e))?;
        let Token { access_token } = serde_json::from_slice(&token)
            .map_err(|_| "access token: unexpected answer".to_owned())?;
        let response = self
            .client
            .post(self.tasks.clone())
            .bearer_auth(access_token)
            .header("content-type", "application/json")
            .body(task)
            .send()
            .await
            .map_err(|e| reason("Cloud Tasks", &e))?;
        // Another write or server was first.
        if response.status() == StatusCode::CONFLICT {
            return Ok(());
        }
        match response.error_for_status() {
            Ok(_) => Ok(()),
            Err(e) => Err(reason("Cloud Tasks", &e)),
        }
    }
}

/// The error itself can contain addresses.
fn reason(service: &str, error: &reqwest::Error) -> String {
    match error.status() {
        Some(status) => format!("{service}: HTTP {}", status.as_u16()),
        None if error.is_timeout() => format!("{service}: timeout"),
        None if error.is_connect() => format!("{service}: connection failed"),
        None => format!("{service}: transfer failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_are_checked_at_startup() {
        let queue = "projects/p-1/locations/asia-northeast3/queues/textq";
        let url = "https://optimizer.example";
        let build = |queue: &str, url: &str| Queue::new(QueueConfig::new(queue, url), "key").err();
        assert!(build(queue, url).is_none());
        assert!(build(queue, "http://127.0.0.1:8080").is_none());
        for name in [
            "textq",
            "projects/p/locations/l/queues/",
            "projects/p?/locations/l/queues/q",
        ] {
            let error = build(name, url).unwrap().to_string();
            assert!(error.starts_with("the queue must look like"), "{error}");
        }
        for url in ["http://optimizer.example", "https://a:b@optimizer.example"] {
            let error = build(queue, url).unwrap().to_string();
            assert!(error.starts_with("optimization URL"), "{error}");
        }
    }
}
