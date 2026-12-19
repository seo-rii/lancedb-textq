use std::{collections::HashSet, sync::Arc};

use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, FromRequest, Path, Query, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json, value::RawValue};
use subtle::ConstantTimeEq;
use tokio::sync::Semaphore;

use crate::{
    EncryptionConfig,
    cache::{CacheConfig, SearchCache},
    error::{Error, Result},
    model::{self, Config, Deletion, Documents, MultiSearch, Search, WriteStats},
    store::Store,
};

/// A read-only key. Its immutable scope is assigned by the server operator.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SearchKey {
    pub key: String,
    pub indexes: Vec<String>,
    pub subject: Option<String>,
}

#[derive(Clone)]
pub enum Principal {
    Admin,
    Reader {
        indexes: Arc<[String]>,
        subject: Option<String>,
    },
}

impl Principal {
    fn admin(&self) -> Result<()> {
        if matches!(self, Self::Admin) {
            Ok(())
        } else {
            Err(Error::forbidden())
        }
    }

    fn authorize(&self, name: &str) -> Result<()> {
        match self {
            Self::Admin => Ok(()),
            Self::Reader { indexes, .. } if indexes.iter().any(|i| i == name) => Ok(()),
            _ => Err(Error::forbidden()),
        }
    }
}

struct Service {
    store: Store,
    cache: SearchCache,
    keys: Vec<(String, Principal)>,
    permits: Semaphore,
    writer_id: String,
}

type App = Arc<Service>;

fn validate_key(key: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        (16..=512).contains(&key.len()) && key.bytes().all(|c| c.is_ascii_graphic()),
        "keys must contain 16 to 512 visible ASCII characters"
    );
    Ok(())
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
    validate_key(master_key)?;
    let mut auth = vec![(master_key.to_owned(), Principal::Admin)];
    let mut unique = HashSet::from([master_key.to_owned()]);
    for SearchKey {
        key,
        indexes,
        subject,
    } in keys
    {
        validate_key(&key)?;
        anyhow::ensure!(unique.insert(key.clone()), "duplicate key");
        anyhow::ensure!(
            !indexes.is_empty() && indexes.iter().all(|i| model::check_index(i).is_ok()),
            "each search key needs a nonempty list of valid indexes"
        );
        if let Some(s) = &subject {
            anyhow::ensure!(model::check_id(s).is_ok(), "invalid key subject");
        }
        auth.push((
            key,
            Principal::Reader {
                indexes: indexes.into(),
                subject,
            },
        ));
    }
    let state = Arc::new(Service {
        cache: SearchCache::new(cache, encryption.cache_key(master_key))?,
        store: Store::connect(uri, &encryption).await?,
        keys: auth,
        permits: Semaphore::new(16),
        writer_id: uuid::Uuid::new_v4().to_string(),
    });
    Ok(Router::new()
        .route("/indexes", post(create))
        .route("/indexes/{index}", get(settings))
        .route("/indexes/{index}/documents", post(upsert))
        .route("/indexes/{index}/documents/{id}", delete(remove))
        .route("/indexes/{index}/search", post(search))
        .route("/indexes/{index}/optimize", post(optimize))
        .route("/multi-search", post(multi_search))
        .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
        .route("/health", get(|| async { Json(json!({"status":"ok"})) }))
        .layer(DefaultBodyLimit::max(8 * 1024 * 1024))
        .with_state(state))
}

async fn authenticate(
    State(app): State<App>,
    mut request: Request,
    next: Next,
) -> Result<Response> {
    let key = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or_else(Error::unauthorized)?;
    let mut principal = None;
    for (secret, value) in &app.keys {
        if bool::from(secret.as_bytes().ct_eq(key.as_bytes())) {
            principal = Some(value.clone());
        }
    }
    request
        .extensions_mut()
        .insert(principal.ok_or_else(Error::unauthorized)?);
    let _permit = app
        .permits
        .try_acquire()
        .map_err(|_| Error::unavailable("server busy, retry later"))?;
    Ok(next.run(request).await)
}

struct Body<T>(T);

impl<T: DeserializeOwned, S: Send + Sync> FromRequest<S> for Body<T> {
    type Rejection = Error;

    async fn from_request(request: Request, state: &S) -> Result<Self> {
        let Json(value) = Json::<T>::from_request(request, state)
            .await
            .map_err(|e| Error::bad(e.body_text()))?;
        Ok(Self(value))
    }
}

async fn create(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Body(config): Body<Config>,
) -> Result<(StatusCode, Json<Value>)> {
    who.admin()?;
    let name = config.name.clone();
    app.store.create(config).await?;
    Ok((StatusCode::CREATED, Json(json!({"name": name}))))
}

async fn settings(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Path(index): Path<String>,
) -> Result<Json<Config>> {
    who.admin()?;
    Ok(Json(app.store.get(&index).await?.config.clone()))
}

async fn upsert(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Path(index): Path<String>,
    Body(batch): Body<Documents>,
) -> Result<impl IntoResponse> {
    who.admin()?;
    let collection = app.store.writable(&index).await?;
    let stats = collection.upsert(batch.documents).await?;
    // Admin-only, random per process. A load test can distinguish concurrent
    // requests served by one instance from writes routed to multiple instances.
    Ok(([("x-textq-writer", app.writer_id.clone())], Json(stats)))
}

async fn remove(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Path((index, id)): Path<(String, String)>,
    Query(delete): Query<Deletion>,
) -> Result<Json<WriteStats>> {
    who.admin()?;
    Ok(Json(
        app.store
            .writable(&index)
            .await?
            .delete(id, delete.version)
            .await?,
    ))
}

async fn optimize(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Path(index): Path<String>,
) -> Result<Json<Value>> {
    who.admin()?;
    app.store.writable(&index).await?.optimize().await?;
    Ok(Json(json!({"status":"ok"})))
}

async fn search(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Path(index): Path<String>,
    Body(request): Body<Search>,
) -> Result<Response> {
    who.authorize(&index)?;
    let page = app
        .store
        .get(&index)
        .await?
        .search(&who, request, &app.cache)
        .await?;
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

async fn multi_search(
    State(app): State<App>,
    Extension(who): Extension<Principal>,
    Body(batch): Body<MultiSearch>,
) -> Result<Response> {
    if !(1..=10).contains(&batch.queries.len()) {
        return Err(Error::bad("expected 1 to 10 queries"));
    }
    for query in &batch.queries {
        who.authorize(&query.index)?;
    }
    let mut results = Vec::with_capacity(batch.queries.len());
    for query in batch.queries {
        results.push(
            app.store
                .get(&query.index)
                .await?
                .search(&who, query.request, &app.cache)
                .await?,
        );
    }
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
