//! Build the service from its settings and assemble the routes.
use std::{sync::Arc, time::Duration};

use anyhow::Context;
use axum::{
    Router,
    extract::DefaultBodyLimit,
    middleware,
    routing::{get, post},
};
use serde::de::DeserializeOwned;

use crate::{
    EncryptionConfig, MaintenanceConfig, SearchProfiles,
    api::{self, Service, Shared},
    auth::{Keys, SearchKey, WriteKey},
    cache::{CacheConfig, SearchCache},
    env,
    error::Error,
    maintenance::Maintenance,
    metrics, request,
    store::Store,
};

/// A running service. Keep it to wait for unfinished writes before exiting.
#[derive(Clone)]
pub struct App {
    service: Shared,
}

/// Every optional setting has a safe default.
pub struct AppBuilder {
    uri: String,
    master_key: String,
    readers: Vec<SearchKey>,
    writers: Vec<WriteKey>,
    optimizer: Option<String>,
    cache: CacheConfig,
    encryption: EncryptionConfig,
    profiles: SearchProfiles,
    maintenance: MaintenanceConfig,
}

impl AppBuilder {
    pub fn new(uri: impl Into<String>, master_key: impl Into<String>) -> Self {
        Self {
            uri: uri.into(),
            master_key: master_key.into(),
            readers: Vec::new(),
            writers: Vec::new(),
            optimizer: None,
            cache: CacheConfig::default(),
            encryption: EncryptionConfig::default(),
            profiles: SearchProfiles::default(),
            maintenance: MaintenanceConfig::default(),
        }
    }

    /// Read every `TEXTQ_*` variable that the server binary supports.
    pub fn from_env() -> anyhow::Result<Self> {
        let uri = env::optional("TEXTQ_URI")?.unwrap_or_else(|| "./data".into());
        let master = env::optional("TEXTQ_MASTER_KEY")?
            .context("set TEXTQ_MASTER_KEY to a strong random value")?;
        let mut builder = Self::new(uri, master);
        builder.optimizer = env::optional("TEXTQ_OPTIMIZE_KEY")?;
        Ok(builder
            .readers(scoped_keys("TEXTQ_SEARCH_KEYS")?)
            .writers(scoped_keys("TEXTQ_WRITE_KEYS")?)
            .cache(CacheConfig::from_env()?)
            .encryption(EncryptionConfig::from_env()?)
            .profiles(SearchProfiles::from_env()?)
            .maintenance(MaintenanceConfig::from_env()?))
    }

    pub fn readers(mut self, keys: Vec<SearchKey>) -> Self {
        self.readers = keys;
        self
    }

    pub fn writers(mut self, keys: Vec<WriteKey>) -> Self {
        self.writers = keys;
        self
    }

    /// A key that may only optimize indexes, for task queues and schedulers.
    pub fn optimize_key(mut self, key: impl Into<String>) -> Self {
        self.optimizer = Some(key.into());
        self
    }

    /// An instance-local result cache and an optional shared Redis cache.
    pub fn cache(mut self, cache: CacheConfig) -> Self {
        self.cache = cache;
        self
    }

    pub fn encryption(mut self, encryption: EncryptionConfig) -> Self {
        self.encryption = encryption;
        self
    }

    /// Natural search rules and embedding settings.
    pub fn profiles(mut self, profiles: SearchProfiles) -> Self {
        self.profiles = profiles;
        self
    }

    /// When to optimize an index in the background.
    pub fn maintenance(mut self, maintenance: MaintenanceConfig) -> Self {
        self.maintenance = maintenance;
        self
    }

    pub async fn build(self) -> anyhow::Result<App> {
        let optimizer = self.optimizer.as_deref();
        let maintenance = Maintenance::new(self.maintenance, optimizer)?;
        let keys = Keys::new(&self.master_key, self.readers, self.writers, optimizer)?;
        let secret = self.encryption.cache_key(&self.master_key);
        let files = self.cache.file_memory_mib;
        let cache = SearchCache::new(self.cache, secret)?;
        let store = Store::connect(&self.uri, &self.encryption, self.profiles, files).await?;
        let service = Arc::new(Service::new(store, cache, keys, maintenance));
        service.start_reviews();
        Ok(App { service })
    }
}

fn scoped_keys<T: DeserializeOwned>(name: &str) -> anyhow::Result<Vec<T>> {
    let Some(raw) = env::optional(name)? else {
        return Ok(Vec::new());
    };
    // Serde type errors can include the value that failed to parse.
    serde_json::from_str(&raw).map_err(|e| {
        anyhow::anyhow!(
            "invalid {name} JSON at line {}, column {}",
            e.line(),
            e.column()
        )
    })
}

impl App {
    pub fn router(&self) -> Router {
        let service = self.service.clone();
        Router::new()
            .route("/indexes", get(api::list).post(api::create))
            .route(
                "/indexes/{index}",
                get(api::settings).delete(api::drop_index),
            )
            .route("/indexes/{index}/stats", get(api::stats))
            .route("/indexes/{index}/documents", post(api::upsert))
            .route(
                "/indexes/{index}/documents/{id}",
                get(api::document).delete(api::remove),
            )
            .route(
                "/indexes/{index}/documents/delete",
                post(api::remove_batch)
                    .get(api::document)
                    .delete(api::remove),
            )
            .route("/indexes/{index}/search", post(api::search))
            .route("/indexes/{index}/optimize", post(api::optimize))
            .route("/indexes/{index}/prune", post(api::prune))
            .route("/multi-search", post(api::multi_search))
            .route("/metrics", get(api::metrics))
            .route_layer(middleware::from_fn_with_state(
                service.clone(),
                request::admit,
            ))
            .route("/health", get(api::health))
            .route("/ready", get(api::ready))
            .method_not_allowed_fallback(|| async { Error::method_not_allowed() })
            .fallback(|| async { Error::route_not_found() })
            // Admission limits every body before a handler can read it.
            .layer(DefaultBodyLimit::disable())
            .layer(middleware::from_fn_with_state(
                service.clone(),
                metrics::observe,
            ))
            .with_state(service)
    }

    /// Call this when a shutdown begins that may take this long. It stops optimizations in
    /// the background at once, and shortly before the end also those that a client waits
    /// for, so that another server can take over right away. Everything else goes on.
    pub fn begin_shutdown(&self, grace: Duration) {
        self.service.maintenance.stop(grace);
    }

    /// Wait for admitted requests. A write continues even if its client is gone, so
    /// call this after the listener has stopped and before the process exits. It includes
    /// [`begin_shutdown`](Self::begin_shutdown).
    pub async fn drain(&self, limit: Duration) -> bool {
        self.begin_shutdown(limit);
        let finished = async {
            self.service.lanes.drain().await;
            self.service.maintenance.drain().await;
        };
        tokio::time::timeout(limit, finished).await.is_ok()
    }
}

pub async fn app(uri: &str, master_key: &str, keys: Vec<SearchKey>) -> anyhow::Result<Router> {
    app_with_cache(uri, master_key, keys, CacheConfig::default()).await
}

/// Build a router with an instance-local cache and optional shared Redis cache.
pub async fn app_with_cache(
    uri: &str,
    master_key: &str,
    keys: Vec<SearchKey>,
    cache: CacheConfig,
) -> anyhow::Result<Router> {
    app_with_encryption(uri, master_key, keys, cache, EncryptionConfig::default()).await
}

/// Build a router with explicit storage and Redis encryption keys.
pub async fn app_with_encryption(
    uri: &str,
    master_key: &str,
    keys: Vec<SearchKey>,
    cache: CacheConfig,
    encryption: EncryptionConfig,
) -> anyhow::Result<Router> {
    app_with_write_keys(uri, master_key, keys, Vec::new(), cache, encryption).await
}

/// Build a router with separate scoped readers and document writers.
pub async fn app_with_write_keys(
    uri: &str,
    master_key: &str,
    readers: Vec<SearchKey>,
    writers: Vec<WriteKey>,
    cache: CacheConfig,
    encryption: EncryptionConfig,
) -> anyhow::Result<Router> {
    app_with_profiles(
        uri,
        master_key,
        readers,
        writers,
        cache,
        encryption,
        SearchProfiles::default(),
    )
    .await
}

/// Build a router with operator-supplied natural search and optional embedding settings.
/// Use [`AppBuilder`] for a service that also waits for writes on shutdown.
pub async fn app_with_profiles(
    uri: &str,
    master_key: &str,
    readers: Vec<SearchKey>,
    writers: Vec<WriteKey>,
    cache: CacheConfig,
    encryption: EncryptionConfig,
    profiles: SearchProfiles,
) -> anyhow::Result<Router> {
    let app = AppBuilder::new(uri, master_key)
        .readers(readers)
        .writers(writers)
        .cache(cache)
        .encryption(encryption)
        .profiles(profiles)
        .build()
        .await?;
    Ok(app.router())
}
