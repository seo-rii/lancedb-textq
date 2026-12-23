//! Cache final search pages. Authorization and snapshot selection precede every lookup.
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::ensure;
use blake3::Hash;
use lancedb::Table;
use moka::future::Cache;
use redis::{AsyncConnectionConfig, Client, Cmd, FromRedisValue, aio::MultiplexedConnection};
use serde_json::value::{RawValue, to_raw_value};
use tokio::{sync::watch, time::timeout};
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    encryption::{Cipher, OVERHEAD},
    env,
    error::{Error, Result},
    model::{Config, Results, Search},
    profiles::Encoder,
    search::hybrid::Semantic,
};

const MAX_PAGE: usize = 256 * 1024;
const RETRY_AFTER: Duration = Duration::from_secs(1);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// L1 uses a per-process weight budget. Set memory_mib to zero to disable it.
/// Redis is optional and the URL may contain credentials. Never log this struct.
pub struct CacheConfig {
    pub memory_mib: u32,
    /// Memory for parts of table files in remote storage. Zero disables it.
    pub file_memory_mib: u32,
    pub ttl_seconds: u64,
    pub redis_url: Option<String>,
    pub redis_timeout_ms: u64,
}

impl Default for CacheConfig {
    fn default() -> Self {
        Self {
            memory_mib: 16,
            file_memory_mib: 64,
            ttl_seconds: 60,
            redis_url: None,
            redis_timeout_ms: 100,
        }
    }
}

impl CacheConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let default = Self::default();
        let config = Self {
            memory_mib: env::parsed("TEXTQ_CACHE_MEMORY_MIB")?.unwrap_or(default.memory_mib),
            file_memory_mib: env::parsed("TEXTQ_FILE_CACHE_MEMORY_MIB")?
                .unwrap_or(default.file_memory_mib),
            ttl_seconds: env::parsed("TEXTQ_CACHE_TTL_SECONDS")?.unwrap_or(default.ttl_seconds),
            redis_timeout_ms: env::parsed("TEXTQ_REDIS_TIMEOUT_MS")?
                .unwrap_or(default.redis_timeout_ms),
            redis_url: env::optional("TEXTQ_REDIS_URL")?,
        };
        Ok(config)
    }
}

pub struct Page {
    pub body: Arc<RawValue>,
    pub status: &'static str,
}

fn serialize(results: Results) -> Result<Arc<RawValue>> {
    to_raw_value(&results)
        .map(Arc::from)
        .map_err(Error::internal)
}

pub struct SearchCache {
    memory: Option<Cache<Hash, Arc<RawValue>>>,
    redis: Option<SharedCache>,
    hash_key: Zeroizing<[u8; 32]>,
}

impl SearchCache {
    pub fn new(config: CacheConfig, secret: &[u8]) -> anyhow::Result<Self> {
        ensure!(
            config.memory_mib <= 4096,
            "TEXTQ_CACHE_MEMORY_MIB must be 0..4096"
        );
        ensure!(
            config.file_memory_mib <= 4096,
            "TEXTQ_FILE_CACHE_MEMORY_MIB must be 0..4096"
        );
        ensure!(
            (1..=86400).contains(&config.ttl_seconds),
            "TEXTQ_CACHE_TTL_SECONDS must be 1..86400"
        );
        ensure!(
            (1..=10000).contains(&config.redis_timeout_ms),
            "TEXTQ_REDIS_TIMEOUT_MS must be 1..10000"
        );
        let memory = (config.memory_mib > 0).then(|| {
            Cache::builder()
                .max_capacity(u64::from(config.memory_mib) << 20)
                // Reserve space for the key and per-entry bookkeeping, even for tiny pages.
                .weigher(|_: &Hash, page: &Arc<RawValue>| page.get().len() as u32 + 256)
                .time_to_live(Duration::from_secs(config.ttl_seconds))
                .build()
        });
        let redis = config
            .redis_url
            .as_deref()
            .map(|url| SharedCache::new(url, &config, secret))
            .transpose()?;
        Ok(Self {
            memory,
            redis,
            hash_key: Zeroizing::new(blake3::derive_key(
                "lancedb-textq result cache keys v3",
                secret,
            )),
        })
    }

    /// Read metadata from the pinned native dataset without a second object-store lookup.
    /// Timestamp and transaction identity also distinguish recreated tables at the same URI.
    pub async fn key(
        &self,
        table: &Table,
        index: &Config,
        q: &str,
        gate: &str,
        request: &Search,
        profile_revision: &[u8; 32],
    ) -> Option<Hash> {
        if self.memory.is_none() && self.redis.is_none() {
            return None;
        }
        let dataset = table.dataset()?.get().await.ok()?;
        let manifest = dataset.manifest();
        let mut hasher = blake3::Hasher::new_keyed(&self.hash_key);
        // Length-safe JSON boundaries. The compiled gate already includes the exact
        // document ACL and filter condition. Never put bearer tokens in the tuple.
        serde_json::to_writer(
            &mut hasher,
            &(
                dataset.uri(),
                manifest.version,
                manifest.timestamp_nanos,
                &manifest.transaction_file,
                (index, index.format.number()),
                (q, &request.query, &request.restrict_searchable_attributes),
                request.natural.as_ref().map(|n| (n, profile_revision)),
                gate,
                (&request.facets, request.max_values_per_facet),
                &request.sort,
                &request.attributes_to_retrieve,
                request.offset,
                request.limit,
                request
                    .fuzzy
                    .unwrap_or(request.query.is_none() && request.natural.is_none()),
            ),
        )
        .ok()?;
        Some(hasher.finalize())
    }

    pub async fn resolve(
        &self,
        key: Option<Hash>,
        search: impl Future<Output = Result<Results>>,
    ) -> Result<Page> {
        self.cached(key, async {
            let results = search.await?;
            // A transient provider outage must not replace a healthy hybrid page.
            let keep = results.semantic != Some(Semantic::Unavailable);
            Ok((serialize(results)?, keep))
        })
        .await
    }

    /// Query embeddings depend only on the encoder and input, not the current
    /// table revision, ACL or page. They share the page budget and Redis cipher.
    pub async fn embedding(
        &self,
        table: &Table,
        encoder: &Encoder<'_>,
        q: &str,
    ) -> Result<Vec<f32>> {
        let input = encoder.query(q);
        let key = async {
            if self.memory.is_none() && self.redis.is_none() {
                return None;
            }
            let mut hash = blake3::Hasher::new_keyed(&self.hash_key);
            let dataset = table.dataset()?.get().await.ok()?;
            serde_json::to_writer(
                &mut hash,
                &(
                    "query-vector-v1",
                    dataset.uri(),
                    encoder.vector,
                    encoder.revision,
                    &input,
                ),
            )
            .ok()?;
            Some(hash.finalize())
        }
        .await;
        let page = self
            .cached(key, async {
                let values = encoder.provider.embed(encoder.model(), &[input]).await?;
                let body = to_raw_value(&values[0]).map_err(Error::internal)?;
                Ok((Arc::from(body), true))
            })
            .await?;
        serde_json::from_str(page.body.get()).map_err(Error::internal)
    }

    async fn cached(
        &self,
        key: Option<Hash>,
        compute: impl Future<Output = Result<(Arc<RawValue>, bool)>>,
    ) -> Result<Page> {
        let Some(key) = key else {
            return Ok(Page {
                body: compute.await?.0,
                status: "bypass",
            });
        };
        // Moka coalesces concurrent misses. Only successful, bounded pages are
        // inserted. Coalesced callers can still receive an oversized result.
        enum Skip {
            Failed(Error),
            Uncached(Arc<RawValue>),
        }
        let mut status = "memory";
        let load = async {
            if let Some(redis) = &self.redis
                && let Some(body) = redis.get(key).await
            {
                status = "redis";
                return Ok(body);
            }
            let (body, keep) = compute.await.map_err(Skip::Failed)?;
            if !keep || body.get().len() > MAX_PAGE {
                return Err(Skip::Uncached(body));
            }
            status = "miss";
            if let Some(redis) = &self.redis {
                redis.put(key, &body).await;
            }
            Ok(body)
        };
        let found = match &self.memory {
            Some(memory) => memory.try_get_with(key, load).await,
            None => load.await.map_err(Arc::new),
        };
        match found {
            Ok(body) => Ok(Page { body, status }),
            Err(skipped) => match skipped.as_ref() {
                Skip::Failed(e) => Err(e.clone()),
                Skip::Uncached(body) => Ok(Page {
                    body: body.clone(),
                    status: "bypass",
                }),
            },
        }
    }
}

struct SharedCache {
    client: Client,
    link: Arc<watch::Sender<Link>>,
    cipher: Cipher,
    timeout: Duration,
    ttl: u64,
}

#[derive(Clone)]
enum Link {
    Idle,
    /// Connecting never counts against a search. A TLS handshake to a distant
    /// server can take longer than the whole request budget.
    Connecting {
        /// The first searches wait within their budget. During an outage, later
        /// ones skip Redis at once.
        wait: bool,
    },
    Ready {
        connection: MultiplexedConnection,
        id: u64,
    },
    Backoff(Instant),
}

impl SharedCache {
    fn new(url: &str, config: &CacheConfig, secret: &[u8]) -> anyhow::Result<Self> {
        ensure!(
            (url.starts_with("redis://") || url.starts_with("rediss://")) && !url.contains('#'),
            "invalid TEXTQ_REDIS_URL, expected redis:// or rediss:// without a fragment"
        );
        let client = Client::open(url).map_err(|_| anyhow::anyhow!("invalid TEXTQ_REDIS_URL"))?;
        let cache = Self {
            client,
            link: Arc::new(watch::Sender::new(Link::Idle)),
            cipher: Cipher::derive("lancedb-textq result cache values v1", secret)?,
            timeout: Duration::from_millis(config.redis_timeout_ms),
            ttl: config.ttl_seconds,
        };
        if url.starts_with("rediss://") {
            // Both ring and AWS-LC are present via LanceDB. Respect an embedding
            // application's provider if it already selected one.
            let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
            // Load the system trust store and connect before the first search.
            cache.connect();
        }
        Ok(cache)
    }

    /// Start one background connection if there is none and no recent failure.
    fn connect(&self) {
        let started = self.link.send_if_modified(|link| {
            let wait = match link {
                Link::Idle => true,
                Link::Backoff(until) if *until <= Instant::now() => false,
                _ => return false,
            };
            *link = Link::Connecting { wait };
            true
        });
        if !started {
            return;
        }
        let client = self.client.clone();
        let link = self.link.clone();
        tokio::spawn(async move {
            // The client's own limits, 1 s to connect and 500 ms to respond, would
            // override a longer TEXTQ_REDIS_TIMEOUT_MS.
            let config = AsyncConnectionConfig::new()
                .set_connection_timeout(None)
                .set_response_timeout(None);
            let connecting = client.get_multiplexed_async_connection_with_config(&config);
            let attempt = timeout(CONNECT_TIMEOUT, connecting).await;
            let reason = match attempt {
                Ok(Ok(connection)) => {
                    let id = Uuid::new_v4().as_u64_pair().0;
                    link.send_replace(Link::Ready { connection, id });
                    return;
                }
                Ok(Err(error)) => format!("{:?}", error.kind()),
                Err(_) => "connection timeout".to_owned(),
            };
            link.send_replace(Link::Backoff(Instant::now() + RETRY_AFTER));
            warn_unavailable(&reason);
        });
    }

    async fn connection(&self) -> Option<(MultiplexedConnection, u64)> {
        self.connect();
        let mut link = self.link.subscribe();
        loop {
            match &*link.borrow_and_update() {
                Link::Ready { connection, id } => return Some((connection.clone(), *id)),
                Link::Connecting { wait: true } => (),
                _ => return None,
            }
            link.changed().await.ok()?;
        }
    }

    async fn query<T: FromRedisValue>(&self, command: &mut Cmd) -> Option<T> {
        let deadline = tokio::time::Instant::now() + self.timeout;
        let (mut connection, id) = tokio::time::timeout_at(deadline, self.connection())
            .await
            .ok()??;
        let operation = command.query_async::<T>(&mut connection);
        let reason = match tokio::time::timeout_at(deadline, operation).await {
            Ok(Ok(value)) => return Some(value),
            Ok(Err(error)) => format!("{:?}", error.kind()),
            Err(_) => "timeout".to_owned(),
        };
        // Overlapping commands can fail together. Only the first one closes the
        // connection, and none of them can close its replacement.
        let closed = self.link.send_if_modified(|link| {
            let current = matches!(link, Link::Ready { id: ready, .. } if *ready == id);
            if current {
                *link = Link::Backoff(Instant::now() + RETRY_AFTER);
            }
            current
        });
        if closed {
            warn_unavailable(&reason);
        }
        None
    }

    fn name(key: Hash) -> String {
        format!("textq:v1:{key}")
    }

    async fn get(&self, key: Hash) -> Option<Arc<RawValue>> {
        // GETRANGE bounds the reply even if another application wrote an
        // oversized value. Read one extra byte to reject truncated envelopes.
        let max = MAX_PAGE + OVERHEAD;
        let data: Vec<u8> = self
            .query(redis::cmd("GETRANGE").arg(Self::name(key)).arg(0).arg(max))
            .await?;
        self.open(key, data)
    }

    fn open(&self, key: Hash, mut data: Vec<u8>) -> Option<Arc<RawValue>> {
        if !(OVERHEAD..=MAX_PAGE + OVERHEAD).contains(&data.len()) {
            return None;
        }
        let len = self.cipher.open(key.as_bytes(), &mut data)?.len();
        data.truncate(len);
        RawValue::from_string(String::from_utf8(data).ok()?)
            .ok()
            .map(Arc::from)
    }

    fn seal(&self, key: Hash, body: &RawValue) -> Option<Vec<u8>> {
        let mut data = body.get().as_bytes().to_owned();
        // Bind each encrypted page to its key, including the ACL and revision.
        self.cipher.seal(key.as_bytes(), &mut data)?;
        Some(data)
    }

    async fn put(&self, key: Hash, body: &RawValue) {
        let Some(data) = self.seal(key, body) else {
            return;
        };
        self.query::<()>(
            redis::cmd("SET")
                .arg(Self::name(key))
                .arg(data)
                .arg("EX")
                .arg(self.ttl),
        )
        .await;
    }
}

// Redis errors and URLs may contain credentials or data. Log only the kind.
fn warn_unavailable(reason: &str) {
    tracing::warn!(reason, "Redis cache unavailable, falling back to LanceDB");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn sample() -> Results {
        Results {
            hits: vec![to_raw_value(&serde_json::json!({"id":"secret-한글"})).unwrap()],
            facets: None,
            total: 1,
            offset: 0,
            limit: 20,
            fuzzy: false,
            semantic: None,
        }
    }

    #[test]
    fn invalid_settings_fail_without_logging_the_url() {
        for url in [
            "http://:password@localhost",
            "rediss://:password@localhost/#insecure",
            "redis://:password@localhost:bad",
        ] {
            let config = CacheConfig {
                redis_url: Some(url.into()),
                ..Default::default()
            };
            let Err(error) = SearchCache::new(config, b"master") else {
                panic!("invalid URL accepted");
            };
            assert!(!format!("{error:?}").contains("password"));
        }
        for config in [
            CacheConfig {
                memory_mib: 4097,
                ..Default::default()
            },
            CacheConfig {
                file_memory_mib: 4097,
                ..Default::default()
            },
            CacheConfig {
                ttl_seconds: 0,
                ..Default::default()
            },
            CacheConfig {
                ttl_seconds: 86401,
                ..Default::default()
            },
            CacheConfig {
                redis_timeout_ms: 0,
                ..Default::default()
            },
            CacheConfig {
                redis_timeout_ms: 10001,
                ..Default::default()
            },
        ] {
            assert!(SearchCache::new(config, b"master").is_err());
        }
    }

    #[test]
    fn legacy_redis_envelope_remains_readable_without_overrides() {
        // Independent v1 fixture generated with Python blake3 and AESGCMSIV.
        let cache = SharedCache::new(
            "redis://localhost",
            &CacheConfig::default(),
            b"test-bearer-material",
        )
        .unwrap();
        let value = hex::decode(
            "9ae7d775f804681ff5f931d5662face75d477fab55cb1a59cde6e1030303030303030303030303",
        )
        .unwrap();
        let body = cache.open(blake3::hash(b"page"), value).unwrap();
        assert_eq!(body.get(), r#"{"hits":[]}"#);
    }

    #[test]
    fn redis_envelopes_are_bound_to_the_key_and_master() {
        let make = |master: &str| {
            SharedCache::new(
                "redis://localhost",
                &CacheConfig::default(),
                master.as_bytes(),
            )
            .unwrap()
        };
        let cache = make("first");
        let body = serialize(sample()).unwrap();
        let key = blake3::hash(b"page");
        let mut sealed = cache.seal(key, &body).unwrap();
        assert_ne!(sealed, cache.seal(key, &body).unwrap());
        assert_eq!(
            make("first").open(key, sealed.clone()).unwrap().get(),
            body.get()
        );
        assert!(make("second").open(key, sealed.clone()).is_none());
        assert!(cache.open(blake3::hash(b"other"), sealed.clone()).is_none());
        sealed[0] ^= 1;
        assert!(cache.open(key, sealed).is_none());
        assert!(cache.open(key, vec![]).is_none());
        assert!(cache.open(key, vec![0; MAX_PAGE + 100]).is_none());
    }

    #[tokio::test]
    async fn concurrent_misses_coalesce_and_failures_are_not_cached() {
        let cache = SearchCache::new(CacheConfig::default(), b"master").unwrap();
        let key = Some(blake3::hash(b"search"));
        let failure = cache
            .resolve(key, async { Err(Error::bad("invalid")) })
            .await;
        assert!(failure.is_err());
        let calls = AtomicUsize::new(0);
        let run = || {
            cache.resolve(key, async {
                calls.fetch_add(1, Ordering::Relaxed);
                tokio::task::yield_now().await;
                Ok(sample())
            })
        };
        let (left, right) = tokio::join!(run(), run());
        let (left, right) = (left.unwrap(), right.unwrap());
        assert_eq!(left.body.get(), right.body.get());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_ne!(left.status, right.status);
    }

    #[tokio::test]
    async fn memory_entries_expire_without_a_write() {
        let config = CacheConfig {
            ttl_seconds: 1,
            ..Default::default()
        };
        let cache = SearchCache::new(config, b"master").unwrap();
        let key = Some(blake3::hash(b"page"));
        let run = || cache.resolve(key, async { Ok(sample()) });
        assert_eq!(run().await.unwrap().status, "miss");
        assert_eq!(run().await.unwrap().status, "memory");
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert_eq!(run().await.unwrap().status, "miss");
    }

    #[tokio::test]
    #[ignore = "requires TEXTQ_TEST_REDIS_URL for an explicitly selected writable Redis or Valkey"]
    async fn redis_entries_expire_without_a_flush() {
        let url = std::env::var("TEXTQ_TEST_REDIS_URL").expect("set TEXTQ_TEST_REDIS_URL");
        let config = CacheConfig {
            ttl_seconds: 3,
            redis_timeout_ms: 2000,
            ..Default::default()
        };
        let cache = SharedCache::new(&url, &config, uuid::Uuid::new_v4().as_bytes()).unwrap();
        let key = blake3::hash(uuid::Uuid::new_v4().as_bytes());
        let body = serialize(sample()).unwrap();
        assert!(cache.get(key).await.is_none());
        cache.put(key, &body).await;
        let raw: Vec<u8> = cache
            .query(
                redis::cmd("GETRANGE")
                    .arg(SharedCache::name(key))
                    .arg(0)
                    .arg(MAX_PAGE),
            )
            .await
            .unwrap();
        assert_eq!(raw.len(), body.get().len() + OVERHEAD);
        assert!(!raw.windows(6).any(|part| part == b"secret"));
        assert_eq!(cache.open(key, raw).unwrap().get(), body.get());
        assert_eq!(cache.get(key).await.unwrap().get(), body.get());
        let remaining = cache
            .query::<i64>(redis::cmd("PTTL").arg(SharedCache::name(key)))
            .await
            .unwrap();
        assert!((1..=3000).contains(&remaining));
        tokio::time::sleep(Duration::from_millis(remaining as u64 + 100)).await;
        assert_eq!(
            cache
                .query::<i64>(redis::cmd("PTTL").arg(SharedCache::name(key)))
                .await,
            Some(-2)
        );
    }
}
