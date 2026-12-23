//! HTTP handlers. [`crate::request`] has already authenticated and admitted them.
use std::{
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use axum::{
    Extension, Json,
    extract::{FromRequest, FromRequestParts, Path, Query, Request, State},
    http::{StatusCode, header, request::Parts},
    response::{IntoResponse, Response},
};
use futures::{StreamExt, TryStreamExt, stream};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
use tokio::sync::Mutex;

use crate::{
    auth::{Keys, Principal},
    cache::SearchCache,
    error::{Error, Result},
    maintenance::{Maintenance, Work},
    metrics::Metrics,
    model::{
        Config, Deletion, Documents, IndexedSearch, MultiSearch, Search, Tombstone, WriteStats,
    },
    request::Lanes,
    store::{Optimized, Pruned, Stats, Store},
};

const READY_TTL: Duration = Duration::from_secs(5);
const READY_TIMEOUT: Duration = Duration::from_secs(3);
/// Open this many indexes at a time, and start without the rest after this time.
const PRELOADS: usize = 4;
const PRELOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Searches of one request that run at the same time if enough slots are free.
const MAX_PARALLEL_QUERIES: usize = 4;

pub(crate) struct Service {
    pub store: Store,
    pub cache: SearchCache,
    pub keys: Keys,
    pub lanes: Lanes,
    pub metrics: Metrics,
    pub maintenance: Maintenance,
    writer_id: String,
    ready: Mutex<Option<(Instant, bool)>>,
}

pub(crate) type Shared = Arc<Service>;

impl Service {
    pub fn new(store: Store, cache: SearchCache, keys: Keys, maintenance: Maintenance) -> Self {
        Self {
            store,
            cache,
            keys,
            lanes: Lanes::default(),
            metrics: Metrics::default(),
            maintenance,
            writer_id: uuid::Uuid::new_v4().to_string(),
            ready: Mutex::new(None),
        }
    }

    /// Open these indexes and load what every search needs. The server starts even if that
    /// fails or takes too long, and then the first searches do the rest.
    pub async fn preload(&self, indexes: &[String]) {
        let started = Instant::now();
        let load = async |name: &String| {
            let loaded = async {
                let index = self.store.get(name).await?;
                index.warm(&self.cache).await
            };
            match loaded.await {
                Ok(()) => tracing::info!(index = %name, "index is open"),
                Err(e) => {
                    tracing::warn!(index = %name, reason = e.detail(), "cannot open index yet");
                }
            }
        };
        let all = stream::iter(indexes).map(load).buffer_unordered(PRELOADS);
        let all = all.for_each(|()| async {});
        if tokio::time::timeout(PRELOAD_TIMEOUT, all).await.is_err() {
            let seconds = started.elapsed().as_secs();
            tracing::warn!(seconds, "starting before every index is open");
        }
    }
}

// Axum rejects malformed input with plain text. Answer in the API's error format.
pub(crate) struct Body<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let Json(value) = Json::<T>::from_request(request, state)
            .await
            .map_err(|e| Error::bad(e.body_text()))?;
        Ok(Self(value))
    }
}

pub(crate) struct Route<T>(T);

impl<T: DeserializeOwned + Send, S: Send + Sync> FromRequestParts<S> for Route<T> {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        let Path(value) = Path::<T>::from_request_parts(parts, state)
            .await
            .map_err(|e| Error::bad(e.body_text()))?;
        Ok(Self(value))
    }
}

pub(crate) struct Options<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequestParts<S> for Options<T> {
    type Rejection = Error;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self> {
        let Query(value) = Query::<T>::from_request_parts(parts, state)
            .await
            .map_err(|e| Error::bad(e.body_text()))?;
        Ok(Self(value))
    }
}

pub(crate) async fn health() -> Json<Value> {
    Json(json!({"status": "ok"}))
}

/// Unauthenticated, so at most one storage request runs per interval.
pub(crate) async fn ready(State(app): State<Shared>) -> Result<Json<Value>> {
    // A probe with a short timeout must not stop the check that would answer the next one.
    let ready = tokio::spawn(async move { is_ready(&app).await });
    if ready.await.map_err(Error::internal)? {
        Ok(Json(json!({"status": "ready"})))
    } else {
        Err(Error::storage_unavailable())
    }
}

async fn is_ready(app: &Service) -> bool {
    let mut last = app.ready.lock().await;
    match *last {
        Some((checked, ready)) if checked.elapsed() < READY_TTL => ready,
        _ => {
            let ready = match tokio::time::timeout(READY_TIMEOUT, app.store.ping()).await {
                Ok(Ok(())) => true,
                Ok(Err(error)) => {
                    tracing::warn!(%error, "storage is not ready");
                    false
                }
                Err(_) => {
                    tracing::warn!("storage did not answer in time");
                    false
                }
            };
            *last = Some((Instant::now(), ready));
            ready
        }
    }
}

pub(crate) async fn metrics(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
) -> Result<Response> {
    who.admin()?;
    let content_type = [(header::CONTENT_TYPE, "text/plain; version=0.0.4")];
    Ok((
        content_type,
        app.metrics.render(&app.lanes, app.store.file_reads()),
    )
        .into_response())
}

pub(crate) async fn list(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
) -> Result<Json<Value>> {
    who.admin()?;
    let indexes: Vec<_> = app
        .store
        .list()
        .await?
        .into_iter()
        .map(|name| json!({"name": name}))
        .collect();
    Ok(Json(json!({"indexes": indexes})))
}

pub(crate) async fn create(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Body(config): Body<Config>,
) -> Result<(StatusCode, Json<Value>)> {
    who.admin()?;
    let name = config.name.clone();
    app.store.create(config).await?;
    Ok((StatusCode::CREATED, Json(json!({"name": name}))))
}

pub(crate) async fn settings(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
) -> Result<Json<Config>> {
    who.admin()?;
    let collection = app.store.get(&index).await?;
    Ok(Json(collection.definition().await?.clone()))
}

pub(crate) async fn drop_index(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
) -> Result<Json<Value>> {
    who.admin()?;
    app.store.drop_index(&index).await?;
    Ok(Json(json!({"status": "ok"})))
}

pub(crate) async fn stats(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
) -> Result<Json<Stats>> {
    who.admin()?;
    let collection = app.store.get(&index).await?;
    let stats = collection.stats().await;
    Ok(Json(collection.confirm(stats).await?))
}

pub(crate) async fn upsert(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
    Body(batch): Body<Documents>,
) -> Result<Response> {
    who.write(&index)?;
    let documents = batch.into_batch()?;
    let collection = app.store.writable(&index).await?;
    let stats = collection.upsert(documents).await;
    let stats = collection.confirm(stats).await?;
    app.written(&collection).await;
    let mut response = Json(stats).into_response();
    if matches!(who, Principal::Admin) {
        response.headers_mut().insert(
            "x-textq-writer",
            app.writer_id.parse().map_err(Error::internal)?,
        );
    }
    Ok(response)
}

#[derive(Deserialize)]
pub(crate) struct DocumentPath {
    index: String,
    /// The static batch route also matches the literal ID "delete".
    #[serde(default = "literal_delete")]
    id: String,
}

fn literal_delete() -> String {
    "delete".into()
}

pub(crate) async fn document(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(DocumentPath { index, id }): Route<DocumentPath>,
) -> Result<Json<Box<RawValue>>> {
    who.read(&index)?;
    let collection = app.store.get(&index).await?;
    let document = collection.document(&who, &id).await;
    Ok(Json(collection.confirm(document).await?))
}

pub(crate) async fn remove(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(DocumentPath { index, id }): Route<DocumentPath>,
    Options(delete): Options<Deletion>,
) -> Result<Json<WriteStats>> {
    who.write(&index)?;
    let collection = app.store.writable(&index).await?;
    let stats = collection.delete(id, delete.version).await;
    let stats = collection.confirm(stats).await?;
    app.written(&collection).await;
    Ok(Json(stats))
}

pub(crate) async fn remove_batch(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
    Body(batch): Body<Documents<Tombstone>>,
) -> Result<Json<WriteStats>> {
    who.write(&index)?;
    let documents = batch.into_batch()?;
    let collection = app.store.writable(&index).await?;
    let stats = collection.delete_many(documents).await;
    let stats = collection.confirm(stats).await?;
    app.written(&collection).await;
    Ok(Json(stats))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Threshold {
    min_unindexed_rows: Option<u64>,
}

pub(crate) async fn optimize(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
    Options(options): Options<Threshold>,
) -> Result<Json<Value>> {
    who.optimize()?;
    let collection = app.store.writable(&index).await?;
    let outcome = match options.min_unindexed_rows {
        Some(rows) => app.check(&collection, rows).await?,
        None => {
            let stop = app.maintenance.stopped(Work::Requested);
            app.store.optimize(&collection, None, stop).await?
        }
    };
    let status = match outcome {
        Optimized::Done => "ok",
        Optimized::NotNeeded | Optimized::Busy => "skipped",
        Optimized::Stopped => return Err(Error::stopping()),
    };
    Ok(Json(json!({"status": status})))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct Retention {
    older_than_hours: u32,
}

pub(crate) async fn prune(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
    Options(options): Options<Retention>,
) -> Result<Json<Pruned>> {
    who.admin()?;
    // A search pins a version. Never remove one that can still be in use.
    if options.older_than_hours == 0 {
        return Err(Error::bad("olderThanHours must be at least 1"));
    }
    let age = Duration::from_secs(3600 * u64::from(options.older_than_hours));
    let since = SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
    let collection = app.store.writable(&index).await?;
    let pruned = collection.prune(since).await;
    Ok(Json(collection.confirm(pruned).await?))
}

pub(crate) async fn search(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Route(index): Route<String>,
    Body(request): Body<Search>,
) -> Result<Response> {
    who.read(&index)?;
    let collection = app.store.get(&index).await?;
    let page = collection.search(&who, request, &app.cache).await;
    let page = collection.confirm(page).await?;
    app.metrics.page(page.status);
    response(&who, page.status, &*page.body)
}

fn response(who: &Principal, status: &str, body: impl Serialize) -> Result<Response> {
    let mut response = Json(body).into_response();
    if matches!(who, Principal::Admin) {
        response
            .headers_mut()
            .insert("x-textq-cache", status.parse().map_err(Error::internal)?);
    }
    Ok(response)
}

pub(crate) async fn multi_search(
    State(app): State<Shared>,
    Extension(who): Extension<Principal>,
    Body(batch): Body<MultiSearch>,
) -> Result<Response> {
    if !(1..=10).contains(&batch.queries.len()) {
        return Err(Error::bad("expected 1 to 10 queries"));
    }
    for query in &batch.queries {
        who.read(&query.index)?;
    }
    let share = app.lanes.of(&who).share();
    // One request takes only one of the few places at the embedding endpoint.
    let embedding = tokio::sync::Mutex::new(());
    let search = async |(i, query): (usize, IndexedSearch)| {
        let natural = query.request.natural.as_ref();
        let _embedding = match natural.is_some_and(|natural| natural.may_embed()) {
            true => Some(embedding.lock().await),
            false => None,
        };
        let _slot = share.slot().await?;
        let within = |e: Error| e.within(format_args!("queries[{i}]"));
        let collection = app.store.get(&query.index).await.map_err(within)?;
        let page = collection.search(&who, query.request, &app.cache).await;
        let page = collection.confirm(page).await.map_err(within)?;
        app.metrics.page(page.status);
        Ok::<_, Error>(page)
    };
    let queries = batch.queries.into_iter().enumerate();
    let results: Vec<_> = stream::iter(queries.map(search))
        .buffered(MAX_PARALLEL_QUERIES)
        .try_collect()
        .await?;
    #[derive(Serialize)]
    struct Batch<'a> {
        results: Vec<&'a RawValue>,
    }
    let statuses = results
        .iter()
        .map(|page| page.status)
        .collect::<Vec<_>>()
        .join(",");
    response(
        &who,
        &statuses,
        Batch {
            results: results.iter().map(|page| page.body.as_ref()).collect(),
        },
    )
}
