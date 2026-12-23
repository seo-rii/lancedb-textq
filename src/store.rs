//! Open indexes, versioned writes and index maintenance.
use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use arrow_array::{RecordBatch, RecordBatchIterator, StringArray};
use futures::{
    StreamExt, TryStreamExt,
    future::{Either, ready, select},
    stream,
};
use lance::Dataset;
use lance_core::cache::CacheBackend;
use lancedb::{
    Connection, Session, Table,
    index::{Index, IndexConfig, IndexType},
    query::{ExecutableQuery, QueryBase, Select},
    table::{CompactionOptions, OptimizeAction},
};
use serde::Serialize;
use tokio::sync::{Mutex, MutexGuard, OnceCell, RwLock};

use crate::{
    columns::{self, DOC_KEY},
    commit::{self, SameTable},
    document::{self, RawDocument, Row},
    encryption::{EncryptionConfig, Storage},
    error::{self, Error, Result},
    file_cache::FileCache,
    group::{self, Plan, Queue},
    index_cache::{IndexCache, IndexCaches},
    maintenance::Schedule,
    model::{self, Config, Tombstone, WriteStats},
    profiles::{Profile, SearchProfiles},
    schema::{self, Format, Layout},
};

const TABLE_PREFIX: &str = "textq_";
/// Lance has no type of its own for this error.
const INDEX_EXISTS: &str = "already exists, please specify a different name";

async fn connect(uri: &str, session: Arc<Session>) -> lancedb::Result<Connection> {
    lancedb::connect(uri).session(session).execute().await
}

/// Spread retries over 50% to 150% of the delay. Writers that collided once would
/// otherwise wake together and collide again.
pub(crate) fn jitter(delay: Duration) -> Duration {
    let random = uuid::Uuid::new_v4().as_bytes()[0];
    delay.mul_f64(0.5 + f64::from(random) / 255.)
}

fn index_type(index: &Index) -> Option<IndexType> {
    match index {
        Index::BTree(_) => Some(IndexType::BTree),
        Index::NGram(_) => Some(IndexType::NGram),
        Index::FTS(_) => Some(IndexType::FTS),
        Index::LabelList(_) => Some(IndexType::LabelList),
        Index::Bitmap(_) => Some(IndexType::Bitmap),
        _ => None,
    }
}

fn find<'a>(current: &'a [IndexConfig], column: &str, index: &Index) -> Option<&'a IndexConfig> {
    let expected = index_type(index)?;
    current
        .iter()
        .find(|c| c.columns.len() == 1 && c.columns[0] == column && c.index_type == expected)
}

/// Older versions built full-text indexes that silently drop words of 40 bytes or
/// more. Only optimize replaces them, because a rebuild reads the whole table.
fn outdated(current: &IndexConfig, index: &Index) -> bool {
    let Index::FTS(expected) = index else {
        return false;
    };
    let limit = |details: serde_json::Value| details.get("max_token_length").cloned();
    let stored = current
        .index_details
        .as_deref()
        .and_then(|details| serde_json::from_str(details).ok())
        .and_then(limit);
    let wanted = serde_json::to_value(expected).ok().and_then(limit);
    stored.is_some() && wanted.is_some() && stored != wanted
}

pub struct Store {
    db: Connection,
    profiles: SearchProfiles,
    open: RwLock<HashMap<String, Arc<Collection>>>,
    /// Requests that need the same index wait for one of them to open it.
    opening: std::sync::Mutex<HashMap<String, Arc<Opening>>>,
    caches: IndexCaches,
    storage: Storage,
    remote: bool,
}

type Opening = OnceCell<Result<Arc<Collection>>>;

pub struct Collection {
    pub config: Config,
    pub profile: Arc<Profile>,
    layout: Layout,
    /// Stays on the revision that it last saw. Each check for a newer one lists the
    /// versions in storage, so ask for it with `latest` or `current` where it matters.
    table: Table,
    cache: Arc<IndexCache>,
    writer: Mutex<()>,
    waiting: Queue,
    maintenance: Mutex<()>,
    /// Held by the one request that waits for the maintenance lock.
    next: Mutex<()>,
    pub schedule: Schedule,
    keyed: OnceCell<()>,
    ready: OnceCell<()>,
    identity: HashMap<String, String>,
    same: Arc<SameTable>,
    stale: AtomicBool,
    /// Someone has looked for the latest revision since the last review.
    checked: AtomicBool,
    /// Asking storage for the latest revision takes about as long as a search.
    remote: bool,
    /// The last check found the revision that we knew.
    steady: AtomicBool,
}

/// What became of a request to optimize an index.
#[derive(Debug, PartialEq, Eq)]
pub enum Optimized {
    Done,
    /// Too few rows wait for the search indexes.
    NotNeeded,
    /// Another task or server is optimizing the same index.
    Busy,
    /// This server is about to exit.
    Stopped,
}

#[derive(Default, Serialize)]
pub struct Pruned {
    pub versions: u64,
    pub bytes: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Stats {
    documents: usize,
    tombstones: usize,
    version: u64,
    format: u8,
    ready: bool,
    indexes: Vec<IndexStats>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct IndexStats {
    column: String,
    #[serde(rename = "type")]
    kind: String,
    indexed_rows: Option<u64>,
    unindexed_rows: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    outdated: bool,
}

impl Store {
    pub async fn connect(
        uri: &str,
        encryption: &EncryptionConfig,
        profiles: SearchProfiles,
        file_cache_mib: u32,
    ) -> anyhow::Result<Self> {
        let caches = IndexCaches::new();
        let mut storage = Storage::open(uri, encryption).await?;
        storage.cache_files(file_cache_mib);
        Ok(Self {
            db: connect(uri, caches.open().1).await?,
            caches,
            profiles,
            open: RwLock::new(HashMap::new()),
            opening: Default::default(),
            remote: !storage.is_local(),
            storage,
        })
    }

    /// How many reads of table files came from memory and from storage.
    pub fn file_reads(&self) -> [(&'static str, u64); 2] {
        self.storage
            .files()
            .map_or_else(FileCache::disabled, FileCache::reads)
    }

    pub async fn create(&self, mut config: Config) -> Result<()> {
        config.format = Format::CURRENT;
        config.validate()?;
        self.profiles.get(&config.name).check(&config)?;
        config.check_models()?;
        self.storage.writable().await?;
        // The creation handle has a first-version-only commit handler.
        // Normal readers and writers open the winner through get().
        self.db
            .create_empty_table(
                format!("{TABLE_PREFIX}{}", config.name),
                Layout::new(&config)?.unique(),
            )
            .write_options(commit::options(self.db.uri(), self.storage.params()).await?)
            .execute()
            .await?;
        Ok(())
    }

    pub async fn list(&self) -> Result<Vec<String>> {
        // A write that was still running during a drop can leave files behind. Without a
        // version they are no index.
        let exists = async |name: String| {
            let table = format!("{TABLE_PREFIX}{name}.lance");
            let exists = self.storage.has_versions(&table).await?;
            Ok::<_, Error>(exists.then_some(name))
        };
        stream::iter(self.names().await?)
            .map(exists)
            .buffered(16)
            .try_filter_map(|name| ready(Ok(name)))
            .try_collect()
            .await
    }

    async fn names(&self) -> Result<Vec<String>> {
        let names = self.db.table_names().execute().await?;
        Ok(names
            .iter()
            .filter_map(|name| name.strip_prefix(TABLE_PREFIX))
            .filter(|name| model::check_index(name).is_ok())
            .map(str::to_owned)
            .collect())
    }

    /// Permanently remove an index and its files, including deletion records.
    pub async fn drop_index(&self, name: &str) -> Result<()> {
        model::check_index(name)?;
        self.storage.writable().await?;
        // Object stores accept the deletion of a missing prefix. Do not open the
        // index either, so that a damaged one can still be removed.
        if !self.names().await?.iter().any(|existing| existing == name) {
            return Err(Error::index_not_found());
        }
        // Wait for changes in this process. A peer notices on its next request.
        let open = self.open.read().await.get(name).cloned();
        let _guard = match &open {
            Some(collection) => {
                Some((collection.maintain().await?, collection.writer.lock().await))
            }
            None => None,
        };
        // An optimization elsewhere would only notice at its next commit.
        let Some(lease) = self.storage.lease(name).await? else {
            return Err(Error::optimizing());
        };
        let table = format!("{TABLE_PREFIX}{name}");
        lease.hold(self.db.drop_table(table, &[])).await?;
        if let Some(collection) = &open {
            self.forget(name, collection).await;
        }
        Ok(())
    }

    /// Compact files and bring every index up to date. With a minimum, do so only if
    /// that many rows are missing from a search index and nobody else is at it. Give up
    /// on `stop`, which does no harm and lets another server take over.
    pub async fn optimize(
        &self,
        index: &Collection,
        minimum: Option<u64>,
        stop: impl Future<Output = ()>,
    ) -> Result<Optimized> {
        let outcome = self.run_optimize(index, minimum, stop).await;
        index.confirm(outcome).await
    }

    async fn run_optimize(
        &self,
        index: &Collection,
        minimum: Option<u64>,
        stop: impl Future<Output = ()>,
    ) -> Result<Optimized> {
        let _guard = match minimum {
            None => index.maintain().await?,
            Some(minimum) => {
                let Ok(guard) = index.maintenance.try_lock() else {
                    return Ok(Optimized::Busy);
                };
                if index.unindexed_rows().await? < minimum {
                    return Ok(Optimized::NotNeeded);
                }
                guard
            }
        };
        let work = async {
            tokio::select! {
                biased;
                () = stop => Ok(Optimized::Stopped),
                result = index.optimize() => result.map(|()| Optimized::Done),
            }
        };
        match self.storage.lease(&index.config.name).await? {
            Some(lease) => lease.hold(work).await,
            None if minimum.is_some() => Ok(Optimized::Busy),
            // An explicit call promises that earlier writes are indexed on return.
            None => work.await,
        }
    }

    /// Remove the versions that were replaced longer than `age` ago. That reads the metadata
    /// of all versions, so wait until some have been due for the time `spare`. Does nothing
    /// if someone else is at work on the index.
    pub async fn prune_older(
        &self,
        index: &Collection,
        age: Duration,
        spare: Duration,
        stop: impl Future<Output = ()>,
    ) -> Result<Option<Pruned>> {
        let Ok(_guard) = index.maintenance.try_lock() else {
            return Ok(None);
        };
        let name = &index.config.name;
        let before = |age| SystemTime::now().checked_sub(age).unwrap_or(UNIX_EPOCH);
        let table = format!("{TABLE_PREFIX}{name}.lance");
        let due = self
            .storage
            .replaced_by(&table, before(age.saturating_add(spare)));
        if !due.await? {
            return Ok(None);
        }
        let Some(lease) = self.storage.lease(name).await? else {
            return Ok(None);
        };
        let work = async {
            tokio::select! {
                biased;
                () = stop => Ok(None),
                result = index.prune(before(age)) => result.map(Some),
            }
        };
        lease.hold(work).await
    }

    /// Release every open index that another server has dropped or replaced, and return the
    /// others. A request would notice it, too, but perhaps none comes for that name again.
    pub async fn review(&self) -> Vec<Arc<Collection>> {
        let open: Vec<_> = self.open.read().await.values().cloned().collect();
        let mut current = Vec::with_capacity(open.len());
        for index in open {
            if !index.checked.load(Ordering::Acquire) && !index.is_stale() {
                // Any other error tells nothing about the index.
                let _ = index.latest().await;
            }
            index.checked.store(false, Ordering::Release);
            if index.is_stale() {
                self.forget(&index.config.name, &index).await;
            } else {
                current.push(index);
            }
        }
        current
    }

    async fn forget(&self, name: &str, stale: &Arc<Collection>) {
        stale.stale.store(true, Ordering::Release);
        let mut open = self.open.write().await;
        if open.get(name).is_some_and(|c| Arc::ptr_eq(c, stale)) {
            open.remove(name);
        }
        drop(open);
        stale.retire().await;
    }

    /// Whether storage answers. This reads one small object and creates nothing.
    pub async fn ping(&self) -> anyhow::Result<()> {
        self.storage.ping().await
    }

    pub async fn writable(&self, name: &str) -> Result<Arc<Collection>> {
        let index = self.get(name).await?;
        self.storage.writable().await?;
        Ok(index)
    }

    pub async fn get(&self, name: &str) -> Result<Arc<Collection>> {
        model::check_index(name)?;
        let cached = self.open.read().await.get(name).cloned();
        if let Some(index) = cached {
            if !index.is_stale() {
                return Ok(index);
            }
            self.forget(name, &index).await;
        }
        let (index, joined) = self.open_once(name).await;
        if joined && index.is_err() {
            // The other request may have looked before someone created the index. The next
            // attempt starts after this request, whoever makes it.
            return self.open_once(name).await.0;
        }
        index
    }

    /// Open an index or join another request that does. The second value tells which.
    async fn open_once(&self, name: &str) -> (Result<Arc<Collection>>, bool) {
        let (opening, joined) = {
            let mut all = self.opening();
            // Nobody waits for these any more, because every client has left.
            all.retain(|_, opening| Arc::strong_count(opening) > 1);
            let joined = all.contains_key(name);
            (all.entry(name.to_owned()).or_default().clone(), joined)
        };
        let index = opening.get_or_init(|| self.open_index(name)).await.clone();
        let mut all = self.opening();
        if all.get(name).is_some_and(|o| Arc::ptr_eq(o, &opening)) {
            all.remove(name);
        }
        (index, joined)
    }

    fn opening(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<Opening>>> {
        let opening = self.opening.lock();
        opening.unwrap_or_else(PoisonError::into_inner)
    }

    async fn open_index(&self, name: &str) -> Result<Arc<Collection>> {
        if let Some(index) = self.open.read().await.get(name) {
            // Someone else has just opened it.
            return Ok(index.clone());
        }
        // LanceDB takes the session from the connection, never from the read parameters.
        let (cache, session) = self.caches.open();
        let same = SameTable::new(self.db.uri()).await?;
        let table = connect(self.db.uri(), session)
            .await?
            .open_table(format!("{TABLE_PREFIX}{name}"))
            .lance_read_params(lancedb::table::ReadParams {
                store_options: self.storage.params(),
                commit_handler: Some(same.clone()),
                ..Default::default()
            })
            .execute()
            .await?;
        let identity = table.schema().await?.metadata().clone();
        let config = schema::configuration(&identity)?;
        if config.name != name {
            return Err(Error::internal(
                "index name does not match its configuration",
            ));
        }
        config.validate()?;
        config.check_models()?;
        let profile = self.profiles.get(name);
        if let Err(e) = profile.check(&config) {
            // Searches without embeddings still work, so report it and carry on.
            tracing::error!(
                index = name,
                reason = e.message(),
                "embedding profile unusable"
            );
        }
        let collection = Arc::new(Collection::new(
            config,
            table,
            cache,
            profile,
            identity,
            same,
            self.remote,
        )?);
        let mut open = self.open.write().await;
        Ok(open.entry(name.to_owned()).or_insert(collection).clone())
    }
}

impl Collection {
    fn new(
        config: Config,
        table: Table,
        cache: Arc<IndexCache>,
        profile: Arc<Profile>,
        identity: HashMap<String, String>,
        same: Arc<SameTable>,
        remote: bool,
    ) -> Result<Self> {
        Ok(Self {
            layout: Layout::new(&config)?,
            config,
            profile,
            table,
            cache,
            writer: Mutex::new(()),
            waiting: Queue::default(),
            maintenance: Mutex::new(()),
            next: Mutex::new(()),
            schedule: Schedule::default(),
            keyed: OnceCell::new(),
            ready: OnceCell::new(),
            identity,
            same,
            stale: AtomicBool::new(false),
            checked: AtomicBool::new(true),
            remote,
            steady: AtomicBool::new(false),
        })
    }

    pub fn is_stale(&self) -> bool {
        self.stale.load(Ordering::Acquire)
    }

    /// Stop using this handle and free its search indexes. Those of a Korean tokenizer hold
    /// more than 100 MiB each.
    async fn retire(&self) {
        self.stale.store(true, Ordering::Release);
        self.cache.clear().await;
    }

    /// Wait for maintenance in this process to end. The first request that waits also covers
    /// the others, and they would only take slots from writers.
    async fn maintain(&self) -> Result<MutexGuard<'_, ()>> {
        let Ok(_next) = self.next.try_lock() else {
            return Err(Error::optimizing());
        };
        Ok(self.maintenance.lock().await)
    }

    /// Move the handle to the latest revision. Another process can drop this index and
    /// create a different one under its name, so confirm that it is still the same table.
    /// The handle ignores lower versions, so it would never notice by itself.
    async fn latest(&self) -> Result<&Table> {
        let handle = self
            .table
            .dataset()
            .ok_or_else(|| Error::internal("native table required"))?;
        let mut dataset = Dataset::clone(&*handle.get().await?);
        let known = dataset.manifest().version;
        if let Err(e) = dataset.checkout_latest().await {
            let e = lancedb::Error::from(e);
            if error::table_missing(&e) {
                self.retire().await;
            }
            return Err(e.into());
        }
        if dataset.schema().metadata != self.identity {
            self.retire().await;
            return Err(Error::replaced());
        }
        self.same.confirm(dataset.manifest_location());
        self.checked.store(true, Ordering::Release);
        let followed = self.cache.follow(&dataset).await;
        followed.map_err(lancedb::Error::from)?;
        let steady = dataset.manifest().version == known;
        self.steady.store(steady, Ordering::Release);
        handle.update(dataset);
        Ok(&self.table)
    }

    /// Pin the latest revision.
    async fn current(&self) -> Result<Table> {
        Ok(self.latest().await?.checkout_current().await?)
    }

    /// Run a change on the latest revision.
    async fn change<T, F: Future<Output = lancedb::Result<T>>>(
        &self,
        operation: impl FnMut() -> F,
    ) -> Result<T> {
        self.latest().await?;
        self.retry_conflicts(operation).await
    }

    // Lance retries row conflicts itself. A concurrent schema/index change can
    // instead require planning the entire operation again on a fresh snapshot.
    async fn retry_conflicts<T, F: Future<Output = lancedb::Result<T>>>(
        &self,
        mut operation: impl FnMut() -> F,
    ) -> Result<T> {
        for delay in [15, 40, 100, 250] {
            match operation().await {
                Err(e) if error::can_replan(&e) => {
                    tokio::time::sleep(jitter(Duration::from_millis(delay))).await;
                    self.latest().await?;
                }
                result => return Ok(result?),
            }
        }
        Ok(operation().await?)
    }

    /// Read from the latest revision. The read can start `early`, on the revision that we
    /// know, while storage looks for a newer one. If there is one, it runs again on that.
    pub async fn read<T, F: Future<Output = Result<T>>>(
        &self,
        early: bool,
        read: impl Fn(Table) -> F,
    ) -> Result<T> {
        let Some(known) = (if early { self.known().await } else { None }) else {
            return read(self.snapshot().await?).await;
        };
        let (table, result) =
            match select(Box::pin(self.snapshot()), Box::pin(read(known.clone()))).await {
                Either::Left((table, result)) => (table?, Either::Left(result)),
                Either::Right((result, table)) => (table.await?, Either::Right(ready(result))),
            };
        if same_revision(&known, &table).await? {
            return result.await;
        }
        // Others can wait for the same page in the cache. Let one of them take over.
        drop(result);
        read(table).await
    }

    /// The revision for an early read. There is none if that is hardly worth it: storage
    /// is local or another server just wrote.
    async fn known(&self) -> Option<Table> {
        let likely = self.remote && self.ready.initialized() && self.steady.load(Ordering::Acquire);
        if likely {
            self.table.checkout_current().await.ok()
        } else {
            None
        }
    }

    /// The definition, unless another process has replaced the index.
    pub async fn definition(&self) -> Result<&Config> {
        self.current().await?;
        Ok(&self.config)
    }

    /// Another process can drop this index during a request and recreate it with a different
    /// definition. Its files then go missing. Do not report such a symptom, or reject a
    /// request, until it is certain that this is still the same index.
    pub async fn confirm<T>(&self, result: Result<T>) -> Result<T> {
        if result.as_ref().is_err_and(Error::is_doubtful)
            && let Err(e) = self.current().await
            && self.stale.load(Ordering::Acquire)
        {
            return Err(e);
        }
        result
    }

    pub async fn snapshot(&self) -> Result<Table> {
        // Row IDs are only valid on the revision where we ranked them.
        let snapshot = self.current().await?;
        if self.ready.initialized() {
            return Ok(snapshot);
        }
        // Never wait for the writer lock here. Requests for a new index would hold
        // their slots during its whole first build and starve every other index.
        let current = snapshot.list_indices().await?;
        let complete = self
            .layout
            .indexes(&self.config)
            .iter()
            .all(|(column, index)| find(&current, column, index).is_some());
        if complete {
            // A writer in this process may be setting the same cell.
            let _ = self.ready.set(());
        } else if snapshot.count_rows(None).await? != 0 {
            // A first write commits data before it builds the indexes. Readers
            // must never fall back to an unconfigured tokenizer in between.
            return Err(Error::initializing());
        }
        Ok(snapshot)
    }

    pub async fn upsert(&self, docs: Vec<RawDocument>) -> Result<WriteStats> {
        self.merge(document::parse_batch(docs, &self.config)?).await
    }

    pub async fn delete(&self, id: String, version: i64) -> Result<WriteStats> {
        self.merge(vec![Row::deleted(Tombstone { id, version })?])
            .await
    }

    pub async fn delete_many(&self, docs: Vec<Tombstone>) -> Result<WriteStats> {
        let rows = docs
            .into_iter()
            .enumerate()
            .map(|(i, doc)| Row::deleted(doc).map_err(|e| e.within(document::at(i))))
            .collect::<Result<_>>()?;
        self.merge(rows).await
    }

    async fn has_document_key(&self) -> Result<bool> {
        let table = self
            .latest()
            .await?
            .as_native()
            .ok_or_else(|| Error::internal("native table required"))?;
        let manifest = table.manifest().await?;
        match manifest.schema.unenforced_primary_key().as_slice() {
            [] => Ok(false),
            [field] if field.name == DOC_KEY => Ok(true),
            _ => Err(Error::conflict("index has an incompatible primary key")),
        }
    }

    // v0.1 tables predate the key declaration. Only writers migrate them.
    // Validate keys once because Lance's key metadata does not enforce uniqueness.
    async fn ensure_document_key(&self) -> Result<()> {
        self.keyed
            .get_or_try_init(|| async {
                if self.has_document_key().await? {
                    return Ok::<(), Error>(());
                }
                let snapshot = self.current().await?;
                let mut batches = snapshot
                    .query()
                    .select(Select::columns(&[DOC_KEY]))
                    .execute()
                    .await?;
                let mut keys = HashSet::new();
                while let Some(batch) = batches.try_next().await? {
                    let values = batch
                        .column(0)
                        .as_any()
                        .downcast_ref::<StringArray>()
                        .ok_or_else(|| Error::internal("invalid doc_key column"))?;
                    for id in values.iter().flatten() {
                        if !keys.insert(id.to_owned()) {
                            return Err(Error::conflict(
                                "legacy index has duplicate IDs, rebuild it from source",
                            ));
                        }
                    }
                }
                let table = self.latest().await?;
                if let Err(e) = table.set_unenforced_primary_key([DOC_KEY]).await
                    && !self.has_document_key().await?
                {
                    return Err(e.into());
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    async fn merge(&self, rows: Vec<Row>) -> Result<WriteStats> {
        let mut keys = HashSet::with_capacity(rows.len());
        for (i, row) in rows.iter().enumerate() {
            if !keys.insert(row.key.as_str()) {
                return Err(Error::bad("duplicate primary key in batch").within(document::at(i)));
            }
        }
        let upsert = rows.iter().any(|row| row.body.is_some());
        let mut batch = self.layout.batch(&self.config, &rows)?;
        drop(rows);
        if upsert && let Some(encoder) = self.profile.encoder(&self.config)? {
            let snapshot = self.current().await?;
            // Only fully validated documents reach the provider. Don't hold the
            // writer lock while waiting for it. The merge below still arbitrates versions.
            Box::pin(encoder.complete(&snapshot, &self.config, &mut batch)).await?;
        }
        self.submit(batch).await
    }

    /// Wait for the writer. Whoever gets it also commits for all others that wait.
    async fn submit(&self, batch: RecordBatch) -> Result<WriteStats> {
        let interrupted = |_| Error::internal("write was interrupted");
        let mut result = self.waiting.push(batch);
        let _guard = tokio::select! {
            biased;
            result = &mut result => return result.map_err(interrupted)?,
            guard = self.writer.lock() => guard,
        };
        // Older requests go first and can fill a commit without this one.
        while result.is_empty() {
            let (group, replies) = self.waiting.take();
            if group.is_empty() {
                // Another writer took this request and never answered.
                break;
            }
            let results = match self.commit(&group).await {
                Ok(stats) => stats.into_iter().map(Ok).collect(),
                Err(e) => vec![Err(e); group.len()],
            };
            for (reply, result) in replies.into_iter().zip(results) {
                let _ = reply.send(result);
            }
        }
        result.await.map_err(interrupted)?
    }

    /// Merge prepared requests as if they ran one after another. Rows that are not
    /// newer than the stored ones are left out, and without any other there is no commit.
    async fn commit(&self, group: &[RecordBatch]) -> Result<Vec<WriteStats>> {
        if self.is_stale() {
            // This index was dropped while the write waited for the lock.
            return Err(Error::replaced());
        }
        self.ensure_document_key().await?;
        // Look up the stored versions in the revision that we know while we ask for the
        // latest one. Versions never move backwards, so an older revision can only
        // understate them, and the merge compares them again.
        let known = self.table.checkout_current().await?;
        let (latest, stored) = tokio::join!(self.latest(), group::stored(&known, group));
        let latest = latest?.checkout_current().await?;
        let same = known.version().await? == latest.version().await?;
        let stored = match stored {
            Ok(stored) if same || group.len() == 1 => stored,
            // The counts of several requests need exact versions.
            _ => group::stored(&latest, group).await?,
        };
        let applied = self.merge_group(group, &stored, &latest).await?;
        self.ensure_indexes().await?;
        let stats = group
            .iter()
            .zip(applied)
            .map(|(batch, applied)| WriteStats {
                applied,
                ignored: batch.num_rows() as u64 - applied,
            });
        Ok(stats.collect())
    }

    /// Count the changed documents per request. `stored` has the versions in `latest`.
    async fn merge_group(
        &self,
        group: &[RecordBatch],
        stored: &HashMap<String, i64>,
        latest: &Table,
    ) -> Result<Vec<u64>> {
        let plan = Plan::new(group, stored)?;
        let rows = plan.rows(group)?;
        let Some(first) = rows.first() else {
            return Ok(plan.applied);
        };
        let schema = first.schema();
        let stats = self
            .retry_conflicts(|| {
                let rows = rows.clone().into_iter().map(Ok);
                let mut merge = self.table.merge_insert(&[DOC_KEY]);
                merge
                    .when_matched_update_all(Some("source.revision > target.revision".into()))
                    .when_not_matched_insert_all();
                merge.execute(Box::new(RecordBatchIterator::new(rows, schema.clone())))
            })
            .await?;
        if group.len() == 1 {
            return Ok(vec![stats.num_inserted_rows + stats.num_updated_rows]);
        }
        let before = stats.version.saturating_sub(1);
        if before <= latest.version().await? {
            return Ok(plan.applied);
        }
        // Another server committed first, perhaps some of the same documents. Count
        // again with the versions that this merge really met.
        let table = self.table.checkout_current().await?;
        table.checkout(before).await?;
        Ok(Plan::new(group, &group::stored(&table, group).await?)?.applied)
    }

    async fn build_index(&self, column: &str, index: &Index, replace: bool) -> Result<()> {
        let mut attempts = 3;
        loop {
            let result = self
                .change(|| {
                    self.table
                        .create_index(&[column], index.clone())
                        .replace(replace)
                        .execute()
                })
                .await;
            let Err(e) = result else {
                return Ok(());
            };
            // A peer can finish any of the remaining indexes while this process
            // builds one. Confirm the type before reuse.
            let current = self.latest().await?.list_indices().await?;
            if find(&current, column, index)
                .is_some_and(|found| !(replace && outdated(found, index)))
            {
                return Ok(());
            }
            // A peer that optimizes can also have dropped it again to rebuild it.
            attempts -= 1;
            if attempts == 0 || !e.detail().contains(INDEX_EXISTS) {
                return Err(e);
            }
        }
    }

    // Build once on the first nonempty write. Retries can finish a partial build.
    async fn ensure_indexes(&self) -> Result<()> {
        self.ready
            .get_or_try_init(|| async {
                self.build_missing(self.layout.indexes(&self.config)).await
            })
            .await?;
        Ok(())
    }

    async fn build_missing(&self, indexes: Vec<(String, Index)>) -> Result<()> {
        let current = self.latest().await?.list_indices().await?;
        for (column, index) in indexes {
            if find(&current, &column, &index).is_none() {
                self.build_index(&column, &index, false).await?;
            }
        }
        Ok(())
    }

    // Compaction moves rows. Lance then updates a label list one distinct value at a
    // time, which takes far longer than building it again.
    async fn drop_label_lists(&self) -> Result<()> {
        for found in self.latest().await?.list_indices().await? {
            if found.index_type != IndexType::LabelList || found.num_unindexed_rows == Some(0) {
                continue;
            }
            let dropped = self.change(|| self.table.drop_index(&found.name)).await;
            if let Err(e) = dropped {
                // A peer that optimizes the same index can drop it first.
                let current = self.latest().await?.list_indices().await?;
                if current.iter().any(|index| index.name == found.name) {
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    async fn rebuild_outdated(&self) -> Result<()> {
        let current = self.latest().await?.list_indices().await?;
        for (column, index) in self.layout.indexes(&self.config) {
            if find(&current, &column, &index).is_some_and(|found| outdated(found, &index)) {
                tracing::info!(index = %self.config.name, column, "rebuilding outdated index");
                self.build_index(&column, &index, true).await?;
            }
        }
        Ok(())
    }

    /// Rows that searches have to scan because a search index does not cover them.
    async fn unindexed_rows(&self) -> Result<u64> {
        let snapshot = self.current().await?;
        let current = snapshot.list_indices().await?;
        let total = snapshot.count_rows(None).await? as u64;
        let missing = |(column, index): &(String, Index)| match find(&current, column, index) {
            Some(found) => found.num_unindexed_rows.unwrap_or(0),
            None => total,
        };
        let indexes = self.layout.indexes(&self.config);
        Ok(indexes.iter().map(missing).max().unwrap_or(0))
    }

    /// Merge small files. Lance rejects a compaction if a row in one of its source
    /// files has changed meanwhile, so one that includes the large files loses to every
    /// steady writer. Leave those alone until a tenth of their rows are deleted.
    async fn compact(&self) -> Result<()> {
        let rows = self.latest().await?.count_rows(None).await?;
        let mut deletions = true;
        self.change(|| {
            let options = CompactionOptions {
                target_rows_per_fragment: (rows / 8).clamp(1_000, 1 << 20),
                // After a conflict, settle for the small files.
                materialize_deletions: std::mem::take(&mut deletions),
                ..Default::default()
            };
            self.table.optimize(OptimizeAction::Compact {
                options,
                remap_options: None,
            })
        })
        .await?;
        Ok(())
    }

    // Writes continue meanwhile. Lance arbitrates between them and each step.
    async fn optimize(&self) -> Result<()> {
        {
            let _guard = self.writer.lock().await;
            if self.is_stale() {
                return Err(Error::replaced());
            }
            self.current().await?;
            if self.table.count_rows(None).await? == 0 {
                return Ok(());
            }
            self.ensure_document_key().await?;
            self.ensure_indexes().await?;
        }
        self.drop_label_lists().await?;
        // Searches gain most from complete indexes. Update them in any case.
        let compacted = self.compact().await;
        self.rebuild_outdated().await?;
        self.build_missing(self.layout.filter_indexes(&self.config))
            .await?;
        self.change(|| {
            self.table
                .optimize(OptimizeAction::Index(Default::default()))
        })
        .await?;
        // Release the replaced indexes now, even if no search follows on this server.
        self.current().await?;
        compacted
    }

    /// Remove every version that a later one had already replaced at `since`. This
    /// commits nothing, so it never waits for a writer.
    pub async fn prune(&self, since: SystemTime) -> Result<Pruned> {
        self.current().await?;
        let since = since
            .duration_since(UNIX_EPOCH)
            .map_or(0, |age| age.as_micros() as i64);
        // Lance dates a version by its commit and would remove one that was current
        // until a moment ago if it had been written long before. Searches can still
        // read that version, so start at the one that was current at `since`.
        let versions = self.table.list_versions().await?;
        let Some(first) = versions
            .iter()
            .filter(|v| v.timestamp.timestamp_micros() <= since)
            .max_by_key(|v| v.version)
        else {
            return Ok(Pruned::default());
        };
        // Lance keeps unreferenced files under 7 days old. They can belong to a
        // transaction that another process has not committed yet.
        let removed = self
            .table
            .optimize_prune_before(first.timestamp, Some(false), None)
            .await?
            .prune
            .ok_or_else(|| Error::internal("prune returned no statistics"))?;
        Ok(Pruned {
            versions: removed.old_versions,
            bytes: removed.bytes_removed,
        })
    }

    pub async fn stats(&self) -> Result<Stats> {
        let snapshot = self.current().await?;
        let total = snapshot.count_rows(None).await?;
        let tombstones = snapshot
            .count_rows(Some(format!("{} = true", columns::DELETED)))
            .await?;
        let current = snapshot.list_indices().await?;
        let required = self.layout.indexes(&self.config);
        let ready = total == 0
            || required
                .iter()
                .all(|(column, index)| find(&current, column, index).is_some());
        let indexes = required
            .iter()
            .chain(&self.layout.filter_indexes(&self.config))
            .filter_map(|(column, index)| {
                let found = find(&current, column, index)?;
                Some(IndexStats {
                    column: column.clone(),
                    kind: found.index_type.to_string(),
                    indexed_rows: found.num_indexed_rows,
                    unindexed_rows: found.num_unindexed_rows,
                    size_bytes: found.size_bytes,
                    outdated: outdated(found, index),
                })
            })
            .collect::<Vec<_>>();
        Ok(Stats {
            documents: total.saturating_sub(tombstones),
            tombstones,
            version: snapshot.version().await?,
            format: self.config.format.number(),
            ready,
            indexes,
        })
    }
}

/// A recreated index can reach the same version number again.
async fn same_revision(left: &Table, right: &Table) -> Result<bool> {
    let native = || Error::internal("native table required");
    let left = left.dataset().ok_or_else(native)?.get().await?;
    let right = right.dataset().ok_or_else(native)?.get().await?;
    let (left, right) = (left.manifest(), right.manifest());
    Ok(left.version == right.version
        && left.timestamp_nanos == right.timestamp_nanos
        && left.transaction_file == right.transaction_file)
}

#[cfg(test)]
mod tests {
    use std::{future::pending, time::Instant};

    use super::*;
    use crate::{
        auth::Principal,
        cache::{CacheConfig, SearchCache},
        filter,
    };
    use arrow_array::Int64Array;
    use arrow_schema::{DataType, Field, Schema};
    use axum::{http::StatusCode, response::IntoResponse};
    use futures::future::{join_all, try_join_all};
    use lance_index::scalar::FullTextSearchQuery;
    use serde_json::json;
    use tempfile::TempDir;

    async fn connect(dir: &TempDir) -> Store {
        Store::connect(
            dir.path().to_str().unwrap(),
            &EncryptionConfig::default(),
            SearchProfiles::default(),
            0,
        )
        .await
        .unwrap()
    }

    async fn legacy_table(dir: &TempDir, count: usize) -> Arc<Collection> {
        let store = connect(dir).await;
        let mut config: Config = serde_json::from_value(json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        }))
        .unwrap();
        config.format = Format::V1;
        // Old versions wrote unkeyed schemas, including for tombstones.
        let rows = (0..count)
            .map(|_| Row {
                key: "deleted".into(),
                version: 5,
                body: None,
            })
            .collect::<Vec<_>>();
        let data = Layout::new(&config).unwrap().batch(&config, &rows).unwrap();
        let schema = data.schema();
        let mut fields = schema.fields().to_vec();
        fields[0] = Arc::new(Field::new(DOC_KEY, DataType::Utf8, false));
        let legacy = Schema::new_with_metadata(fields, schema.metadata().clone());
        let data = RecordBatch::try_new(Arc::new(legacy), data.columns().to_vec()).unwrap();
        store
            .db
            .create_table("textq_items", data)
            .execute()
            .await
            .unwrap();
        store.get("items").await.unwrap()
    }

    #[tokio::test]
    async fn simultaneous_upgrades_keep_legacy_tombstones() {
        let dir = TempDir::new().unwrap();
        let a = legacy_table(&dir, 1).await;
        let peer = connect(&dir).await;
        let b = peer.get("items").await.unwrap();
        assert!(!a.has_document_key().await.unwrap());
        assert!(!b.has_document_key().await.unwrap());
        tokio::try_join!(a.ensure_document_key(), b.ensure_document_key()).unwrap();
        for collection in [a, b] {
            assert!(collection.has_document_key().await.unwrap());
            let replay = serde_json::from_value(json!({"id":"deleted","_version":4})).unwrap();
            assert_eq!(collection.upsert(vec![replay]).await.unwrap().ignored, 1);
            assert_eq!(collection.table.count_rows(None).await.unwrap(), 1);
        }
    }

    #[tokio::test]
    async fn duplicate_legacy_ids_prevent_mutation_and_key_declaration() {
        let dir = TempDir::new().unwrap();
        let collection = legacy_table(&dir, 2).await;
        let before = collection.table.version().await.unwrap();
        let Err(error) = collection.delete("other".into(), 1).await else {
            panic!("duplicate keys must be rejected");
        };
        assert_eq!(error.into_response().status(), StatusCode::CONFLICT);
        assert_eq!(collection.table.version().await.unwrap(), before);
        assert!(!collection.has_document_key().await.unwrap());
    }

    #[tokio::test]
    async fn searches_never_wait_for_the_first_index_build() {
        let dir = TempDir::new().unwrap();
        let collection = legacy_table(&dir, 1).await;
        let _building = collection.writer.lock().await;
        let limit = Duration::from_secs(5);
        let Ok(Err(error)) = tokio::time::timeout(limit, collection.snapshot()).await else {
            panic!("a search must fail at once while another request builds the indexes");
        };
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }

    #[tokio::test]
    async fn replaced_indexes_leave_the_cache() {
        let dir = TempDir::new().unwrap();
        let config = |name: &str| {
            serde_json::from_value(json!({
                "name":name, "searchableAttributes":[{"field":"body","type":"fulltext"}]
            }))
            .unwrap()
        };
        let store = connect(&dir).await;
        store.create(config("items")).await.unwrap();
        store.create(config("other")).await.unwrap();
        let write = async |index: &Collection, version: i64| {
            let doc = json!({"id":"a","_version":version,"body":"graph"}).to_string();
            let docs = vec![serde_json::from_str(&doc).unwrap()];
            index.upsert(docs).await.unwrap();
        };
        let search = async |table: &Table| {
            let query = FullTextSearchQuery::new("graph".to_owned());
            let query = query.with_column(columns::body(0)).unwrap();
            let rows = table.query().full_text_search(query).execute().await;
            let batches: Vec<_> = rows.unwrap().try_collect().await.unwrap();
            assert_eq!(batches.iter().map(RecordBatch::num_rows).sum::<usize>(), 1);
        };
        let writer = store.get("items").await.unwrap();
        let other = store.get("other").await.unwrap();
        write(&writer, 1).await;
        write(&other, 1).await;
        search(&other.snapshot().await.unwrap()).await;
        let untouched = other.cache.num_entries().await;
        assert_ne!(untouched, 0);
        // A server that only searches follows the changes of another one.
        let reader = connect(&dir).await.get("items").await.unwrap();
        let mut sizes = Vec::new();
        for version in 2..6 {
            let old = reader.snapshot().await.unwrap();
            write(&writer, version).await;
            store.optimize(&writer, None, pending()).await.unwrap();
            search(&writer.snapshot().await.unwrap()).await;
            search(&reader.snapshot().await.unwrap()).await;
            sizes.push((
                writer.cache.num_entries().await,
                reader.cache.num_entries().await,
            ));
            // A search that already runs can still finish on its own version.
            search(&old).await;
        }
        assert_eq!(sizes[1], sizes[3], "{sizes:?}");
        assert_eq!(other.cache.num_entries().await, untouched);
        store.drop_index("other").await.unwrap();
        assert_eq!(other.cache.num_entries().await, 0);
    }

    #[tokio::test]
    async fn a_recreated_index_shares_no_cached_transactions_with_the_old_one() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let peer = connect(&dir).await;
        let create = async |store: &Store| {
            let config = json!({
                "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
            });
            let config = serde_json::from_value(config).unwrap();
            store.create(config).await.unwrap();
            let index = store.get("items").await.unwrap();
            for id in 0..20 {
                index.delete(id.to_string(), 1).await.unwrap();
            }
            index
        };
        let last = async |index: &Collection| {
            let table = index.current().await.unwrap();
            let dataset = table.dataset().unwrap().get().await.unwrap();
            let transaction = dataset.read_transaction().await.unwrap().unwrap();
            (dataset.manifest().version, transaction.uuid)
        };
        let old = create(&store).await;
        let before = last(&old).await;
        peer.drop_index("items").await.unwrap();
        let expected = last(&*create(&peer).await).await;
        assert_eq!(before.0, expected.0);
        assert!(old.current().await.is_err());
        let new = store.get("items").await.unwrap();
        assert_eq!(last(&new).await, expected);
    }

    #[tokio::test]
    async fn optimize_replaces_indexes_that_drop_long_words() {
        let dir = TempDir::new().unwrap();
        let collection = legacy_table(&dir, 1).await;
        let body = columns::body(0);
        let old = lancedb::index::scalar::FtsIndexBuilder::default().max_token_length(Some(40));
        collection
            .table
            .create_index(&[&body], Index::FTS(old))
            .execute()
            .await
            .unwrap();
        let word = "x".repeat(60);
        let doc = json!({"id":"a","_version":1,"body":word}).to_string();
        let doc = serde_json::from_str(&doc).unwrap();
        collection.upsert(vec![doc]).await.unwrap();
        let stats = async || {
            let stats = serde_json::to_value(collection.stats().await.unwrap()).unwrap();
            let indexes = stats["indexes"].as_array().unwrap().clone();
            indexes.into_iter().find(|i| i["type"] == "FTS").unwrap()
        };
        let find = async || {
            let snapshot = collection.snapshot().await.unwrap();
            let query = FullTextSearchQuery::new(word.clone())
                .with_column(body.clone())
                .unwrap();
            let rows = snapshot.query().full_text_search(query);
            let batches: Vec<_> = rows.execute().await.unwrap().try_collect().await.unwrap();
            batches.iter().map(|b| b.num_rows()).sum::<usize>()
        };
        assert_eq!(stats().await["outdated"], true);
        assert_eq!(find().await, 0);
        connect(&dir)
            .await
            .optimize(&collection, None, pending())
            .await
            .unwrap();
        assert_eq!(stats().await["outdated"], false);
        assert_eq!(find().await, 1);
    }

    #[tokio::test]
    async fn pruning_keeps_every_version_that_was_current_in_the_period() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let config = json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        });
        store
            .create(serde_json::from_value(config).unwrap())
            .await
            .unwrap();
        let collection = store.get("items").await.unwrap();
        let write = async |version: i64| {
            let body = format!("revision{version}");
            let doc = json!({"id":"a","_version":version,"body":body}).to_string();
            let doc = serde_json::from_str(&doc).unwrap();
            collection.upsert(vec![doc]).await.unwrap()
        };
        for version in 1..=3 {
            assert_eq!(write(version).await.applied, 1);
        }
        // This version stays current for a while. A search opens it just before the
        // next write replaces it and its only data file.
        tokio::time::sleep(Duration::from_millis(20)).await;
        let since = SystemTime::now();
        let search = collection.snapshot().await.unwrap();
        assert_eq!(write(4).await.applied, 1);
        let pruned = collection.prune(since).await.unwrap();
        assert!(pruned.versions >= 3 && pruned.bytes > 0);
        let rows = search.query().only_if("deleted = false").execute().await;
        let rows: Vec<_> = rows.unwrap().try_collect().await.unwrap();
        assert_eq!(rows.iter().map(|b| b.num_rows()).sum::<usize>(), 1);
        let kept = search.version().await.unwrap();
        let versions = collection.table.list_versions().await.unwrap();
        assert_eq!(versions.iter().map(|v| v.version).min(), Some(kept));
        // Nothing is old enough, not even when the period covers the whole history.
        assert_eq!(collection.prune(since).await.unwrap().versions, 0);
        assert_eq!(collection.prune(UNIX_EPOCH).await.unwrap().versions, 0);

        tokio::time::sleep(Duration::from_millis(20)).await;
        let current = collection.snapshot().await.unwrap();
        collection.prune(SystemTime::now()).await.unwrap();
        let versions = collection.table.list_versions().await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].version, current.version().await.unwrap());

        // A new process can open the rest, and still ignores stale revisions.
        let store = connect(&dir).await;
        let collection = store.get("items").await.unwrap();
        let body = collection
            .document(&crate::auth::Principal::Admin, "a")
            .await;
        assert!(body.unwrap().get().contains("revision4"));
        let stats = serde_json::to_value(collection.stats().await.unwrap()).unwrap();
        assert_eq!(
            (&stats["documents"], &stats["ready"]),
            (&json!(1), &json!(true))
        );
        let stale = json!({"id":"a","_version":3,"body":"old"}).to_string();
        let stale = serde_json::from_str(&stale).unwrap();
        assert_eq!(collection.upsert(vec![stale]).await.unwrap().ignored, 1);
    }

    #[tokio::test]
    async fn optimize_builds_filter_indexes_that_answer_narrow_filters() {
        let dir = TempDir::new().unwrap();
        for format in [Format::V1, Format::V2] {
            let store = connect(&dir).await;
            let name = format!("items{}", format.number());
            let mut config: Config = serde_json::from_value(json!({
                "name":name, "searchableAttributes":[{"field":"body","type":"fulltext"}],
                "filterableAttributes":["tags","year"],
                "access":{"publicField":"public","ownerField":"owner"}
            }))
            .unwrap();
            config.format = format;
            let layout = Layout::new(&config).unwrap();
            store
                .db
                .create_empty_table(format!("{TABLE_PREFIX}{name}"), layout.unique())
                .execute()
                .await
                .unwrap();
            let collection = store.get(&name).await.unwrap();
            let write = async |version: i64| {
                let docs = (0..50).map(|i| {
                    let doc = json!({
                        "id":i, "_version":version, "body":"graph", "public":true, "owner":"bob",
                        "tags":[format!("t{i}"), "all"], "year":2000 + i
                    });
                    serde_json::from_str(&doc.to_string()).unwrap()
                });
                collection.upsert(docs.collect()).await.unwrap()
            };
            let stats = async || serde_json::to_value(collection.stats().await.unwrap()).unwrap();
            let kinds = async || {
                let stats = stats().await;
                assert_eq!(stats["ready"], true);
                let indexes = stats["indexes"].as_array().unwrap().iter();
                indexes
                    .map(|i| (i["column"].to_string(), i["unindexedRows"].clone()))
                    .collect::<HashMap<_, _>>()
            };
            write(1).await;
            // Searches do not wait for these indexes, so the first write skips them.
            assert_eq!(kinds().await.len(), 2);
            store.optimize(&collection, None, pending()).await.unwrap();
            let expected = 2 + layout.filter_indexes(&config).len();
            assert_eq!(expected, if format.decimals() { 11 } else { 9 });
            assert_eq!(kinds().await.len(), expected);
            assert!(kinds().await.values().all(|rows| rows == 0));

            let plan = async |filter: serde_json::Value| {
                let filter = serde_json::from_value(filter).unwrap();
                let sql = filter::predicate(&filter, &config.filterable_attributes, format);
                let query = collection.table.query().only_if(sql.unwrap());
                query.explain_plan(true).await.unwrap()
            };
            let range = plan(json!({"and":[
                {"field":"year","op":"gte","value":2010}, {"field":"year","op":"lt","value":2012}
            ]}))
            .await;
            let label = plan(json!({"field":"tags","op":"eq","value":"t7"})).await;
            assert!(
                range.contains("[f1_num >= 2010 && f1_num < 2012]@"),
                "{range}"
            );
            let decimals = range.contains("[f1_dec >= 2010 && f1_dec < 2012]@");
            assert_eq!(decimals, format.decimals(), "{range}");
            assert!(label.contains("@f0_idx(LabelList)"), "{label}");

            // Nothing changed, so another run neither drops nor builds an index.
            let version = stats().await["version"].clone();
            store.optimize(&collection, None, pending()).await.unwrap();
            assert_eq!(stats().await["version"], version);
            // New rows leave the label list out of date until it is built again.
            write(2).await;
            assert!(kinds().await.values().any(|rows| rows != 0));
            store.optimize(&collection, None, pending()).await.unwrap();
            assert_eq!(kinds().await.len(), expected);
            assert!(kinds().await.values().all(|rows| rows == 0));
        }
    }

    #[tokio::test]
    async fn optimize_finishes_while_a_peer_keeps_writing() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let config = json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        });
        store
            .create(serde_json::from_value(config).unwrap())
            .await
            .unwrap();
        let collection = store.get("items").await.unwrap();
        let docs = |ids: std::ops::Range<usize>, version: usize| {
            let docs = ids.map(|i| {
                let doc = json!({"id":i, "_version":version, "body":"graph"}).to_string();
                serde_json::from_str(&doc).unwrap()
            });
            docs.collect::<Vec<RawDocument>>()
        };
        for batch in [0..1000, 1000..2000, 2000..3000] {
            collection.upsert(docs(batch, 1)).await.unwrap();
        }
        for i in 0..20 {
            collection.upsert(docs(i..i + 1, 2)).await.unwrap();
        }
        let files = async || {
            let table = collection.table.as_native().unwrap();
            table.manifest().await.unwrap().fragments.len()
        };
        assert_eq!(files().await, 23);

        // Every write changes a row in one of the large files.
        let peer = connect(&dir).await.get("items").await.unwrap();
        let done = AtomicBool::new(false);
        let writes = async {
            let mut written = 0;
            while !done.load(Ordering::Relaxed) {
                let id = 20 + written;
                peer.upsert(docs(id..id + 1, 2)).await.unwrap();
                written += 1;
            }
            written
        };
        let optimize = async {
            let result = store.optimize(&collection, None, pending()).await;
            done.store(true, Ordering::Relaxed);
            result.unwrap()
        };
        let (result, written) = tokio::join!(optimize, writes);
        assert_eq!(result, Optimized::Done);
        let unindexed = collection.unindexed_rows().await.unwrap() as usize;
        assert!(unindexed <= written, "{unindexed} of {written}");

        // The small files became one, and the large ones are still in place.
        store.optimize(&collection, None, pending()).await.unwrap();
        assert_eq!(collection.unindexed_rows().await.unwrap(), 0);
        assert!((4..=5).contains(&files().await), "{}", files().await);
        assert_eq!(collection.table.count_rows(None).await.unwrap(), 3000);
        let minimum = async |rows| {
            store
                .optimize(&collection, Some(rows), pending())
                .await
                .unwrap()
        };
        assert_eq!(minimum(1).await, Optimized::NotNeeded);
        let _guard = collection.maintenance.lock().await;
        assert_eq!(minimum(0).await, Optimized::Busy);
    }

    #[tokio::test]
    async fn a_write_after_a_peer_starts_from_its_revision() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let config = json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        });
        store
            .create(serde_json::from_value(config).unwrap())
            .await
            .unwrap();
        let docs = |versions: &[(u32, i64)]| {
            let doc = |&(id, version)| {
                let doc = json!({"id":id, "_version":version, "body":"graph"}).to_string();
                serde_json::from_str(&doc).unwrap()
            };
            versions.iter().map(doc).collect::<Vec<RawDocument>>()
        };
        let collection = store.get("items").await.unwrap();
        collection.upsert(docs(&[(1, 1), (2, 1)])).await.unwrap();

        for optimize in [false, true] {
            let peer = connect(&dir).await;
            let writer = peer.get("items").await.unwrap();
            let seen = collection.latest().await.unwrap().version().await.unwrap();
            let base = if optimize { 10 } else { 0 };
            let theirs = [(1, base + 3), (base as u32 + 3, base + 1)];
            writer.upsert(docs(&theirs)).await.unwrap();
            if optimize {
                peer.optimize(&writer, None, pending()).await.unwrap();
            }
            // The handle does not look for a newer revision by itself.
            assert_eq!(collection.table.version().await.unwrap(), seen);

            let ours = [
                (1, base + 2),
                (2, base + 2),
                (base as u32 + 3, base + 2),
                (base as u32 + 4, base + 1),
            ];
            let stats = collection.upsert(docs(&ours)).await.unwrap();
            assert_eq!((stats.applied, stats.ignored), (3, 1));

            let mut stored = HashMap::new();
            let columns = Select::columns(&[DOC_KEY, columns::REVISION]);
            let table = collection.latest().await.unwrap();
            let mut batches = table.query().select(columns).execute().await.unwrap();
            while let Some(batch) = batches.try_next().await.unwrap() {
                let keys = batch.column(0).as_any().downcast_ref::<StringArray>();
                let versions = batch.column(1).as_any().downcast_ref::<Int64Array>();
                for (key, version) in keys.unwrap().iter().zip(versions.unwrap()) {
                    let known = stored.insert(key.unwrap().to_owned(), version.unwrap());
                    assert_eq!(known, None, "duplicate {key:?}");
                }
            }
            assert_eq!(stored.len(), if optimize { 6 } else { 4 });
            assert_eq!(stored["1"], base + 3);
            assert_eq!(stored["2"], base + 2);
            assert_eq!(stored[&(base + 3).to_string()], base + 2);
        }
    }

    async fn items(store: &Store) -> Arc<Collection> {
        let config = json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        });
        store
            .create(serde_json::from_value(config).unwrap())
            .await
            .unwrap();
        store.get("items").await.unwrap()
    }

    fn docs(versions: &[(&str, i64)], body: &str) -> Vec<RawDocument> {
        let doc = |&(id, version): &(&str, i64)| {
            let doc = json!({"id":id, "_version":version, "body":body}).to_string();
            serde_json::from_str(&doc).unwrap()
        };
        versions.iter().map(doc).collect()
    }

    #[tokio::test]
    async fn waiting_writes_share_a_commit_and_get_their_own_counts() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let collection = items(&store).await;
        collection
            .upsert(docs(&[("a", 1), ("b", 5)], "start"))
            .await
            .unwrap();
        let version = async || collection.table.version().await.unwrap();
        let before = version().await;

        let writer = collection.writer.lock().await;
        let mut writes = tokio::task::JoinSet::new();
        let requests = [
            docs(&[("a", 2), ("b", 5), ("c", 1)], "first"),
            docs(&[("a", 4), ("c", 1)], "second"),
            docs(&[("a", 3), ("d", 1)], "third"),
        ];
        for (i, docs) in requests.into_iter().enumerate() {
            let index = collection.clone();
            writes.spawn(async move { (i, index.upsert(docs).await.unwrap()) });
            tokio::task::yield_now().await;
        }
        let index = collection.clone();
        writes.spawn(async move { (3, index.delete("d".into(), 2).await.unwrap()) });
        tokio::task::yield_now().await;
        // A caller that gives up takes its request along.
        let given_up = collection.upsert(docs(&[("x", 1)], "never"));
        let given_up = tokio::time::timeout(Duration::from_millis(5), given_up);
        assert!(given_up.await.is_err());
        drop(writer);

        let mut counts = writes.join_all().await;
        counts.sort_by_key(|(i, _)| *i);
        let counts: Vec<_> = counts.iter().map(|(_, s)| (s.applied, s.ignored)).collect();
        assert_eq!(counts, [(2, 1), (1, 1), (1, 1), (1, 0)]);
        assert_eq!(version().await, before + 1);
        for (id, version, body) in [("a", 4, "second"), ("b", 5, "start"), ("c", 1, "first")] {
            let found = collection.document(&Principal::Admin, id).await.unwrap();
            let found: serde_json::Value = serde_json::from_str(found.get()).unwrap();
            assert_eq!(found, json!({"id":id, "_version":version, "body":body}));
        }
        assert!(collection.document(&Principal::Admin, "d").await.is_err());
        assert_eq!(collection.table.count_rows(None).await.unwrap(), 4);

        // Nothing newer, nothing to commit.
        let stats = collection.upsert(docs(&[("a", 4), ("b", 4), ("d", 2)], "late"));
        assert_eq!(
            stats.await.unwrap(),
            WriteStats {
                applied: 0,
                ignored: 3
            }
        );
        assert_eq!(version().await, before + 1);
    }

    #[tokio::test]
    async fn waiting_writes_share_an_error() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let collection = items(&store).await;
        let writer = collection.writer.lock().await;
        let mut writes = tokio::task::JoinSet::new();
        for id in ["a", "b"] {
            let index = collection.clone();
            writes.spawn(async move { index.upsert(docs(&[(id, 1)], "graph")).await });
            tokio::task::yield_now().await;
        }
        collection.stale.store(true, Ordering::Release);
        drop(writer);
        for result in writes.join_all().await {
            assert_eq!(result.unwrap_err().message(), Error::replaced().message());
        }
    }

    #[tokio::test]
    async fn waiting_writes_count_versions_of_other_servers() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let collection = items(&store).await;
        collection.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let peer = connect(&dir).await.get("items").await.unwrap();
        peer.upsert(docs(&[("a", 7), ("b", 7)], "graph"))
            .await
            .unwrap();

        let writer = collection.writer.lock().await;
        let mut writes = tokio::task::JoinSet::new();
        for docs in [
            docs(&[("a", 5), ("b", 8)], "graph"),
            docs(&[("a", 8), ("b", 6)], "graph"),
        ] {
            let index = collection.clone();
            writes.spawn(async move { index.upsert(docs).await.unwrap() });
            tokio::task::yield_now().await;
        }
        drop(writer);
        let half = WriteStats {
            applied: 1,
            ignored: 1,
        };
        assert_eq!(writes.join_all().await, [half.clone(), half]);

        // The peer writes after this process looked up the versions.
        let batch = |docs| {
            let rows = document::parse_batch(docs, &collection.config).unwrap();
            collection.layout.batch(&collection.config, &rows).unwrap()
        };
        let group = [
            batch(docs(&[("a", 9), ("b", 9)], "graph")),
            batch(docs(&[("a", 10), ("c", 1)], "graph")),
        ];
        let known = collection.current().await.unwrap();
        let stored = group::stored(&known, &group).await.unwrap();
        let before = [("a", 8), ("b", 8)].map(|(key, version)| (key.to_owned(), version));
        assert_eq!(stored, HashMap::from(before));
        peer.upsert(docs(&[("a", 11)], "graph")).await.unwrap();
        collection.latest().await.unwrap();
        let applied = collection.merge_group(&group, &stored, &known).await;
        assert_eq!(applied.unwrap(), [1, 1]);

        // Every row of this merge applies, but the peer already has the first version.
        let group = [
            batch(docs(&[("a", 12), ("d", 1)], "graph")),
            batch(docs(&[("a", 13), ("e", 1)], "graph")),
        ];
        let known = collection.current().await.unwrap();
        let stored = group::stored(&known, &group).await.unwrap();
        peer.upsert(docs(&[("a", 12)], "graph")).await.unwrap();
        let applied = collection.merge_group(&group, &stored, &known).await;
        assert_eq!(applied.unwrap(), [1, 2]);
    }

    #[tokio::test]
    async fn a_late_commit_never_reaches_the_next_index_of_that_name() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let peer = connect(&dir).await;
        for recreate in [true, false] {
            let old = items(&store).await;
            for version in 1..5 {
                old.upsert(docs(&[("a", version)], "graph")).await.unwrap();
            }
            peer.drop_index("items").await.unwrap();
            if recreate {
                let new = items(&peer).await;
                new.upsert(docs(&[("b", 1)], "tree")).await.unwrap();
            }
            // This server lost its CPU after it had looked for the latest revision.
            let rows = document::parse_batch(docs(&[("c", 1)], "graph"), &old.config).unwrap();
            let rows = old.layout.batch(&old.config, &rows).unwrap();
            let late = old
                .retry_conflicts(|| old.table.add(rows.clone()).execute())
                .await;
            let error = old.confirm(late).await.unwrap_err();
            let code = |error: Error| error.into_response().status();
            if recreate {
                assert_eq!(code(error), StatusCode::SERVICE_UNAVAILABLE);
                let new = connect(&dir).await.get("items").await.unwrap();
                let snapshot = new.snapshot().await.unwrap();
                assert_eq!(snapshot.count_rows(None).await.unwrap(), 1);
                peer.drop_index("items").await.unwrap();
            } else {
                assert_eq!(code(error), StatusCode::NOT_FOUND);
            }
            assert!(peer.list().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn missing_files_of_a_dropped_index_are_no_internal_error() {
        let dir = TempDir::new().unwrap();
        let index = items(&connect(&dir).await).await;
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let missing = || Err::<(), _>(Error::internal("a data file is missing"));
        let error = index.confirm(missing()).await.unwrap_err();
        assert_eq!(error.detail(), "a data file is missing");
        connect(&dir).await.drop_index("items").await.unwrap();
        let error = index.confirm(missing()).await.unwrap_err();
        assert_eq!(error.message(), Error::index_not_found().message());
    }

    #[tokio::test]
    async fn simultaneous_requests_open_an_index_once() {
        let dir = TempDir::new().unwrap();
        items(&connect(&dir).await).await;
        let store = connect(&dir).await;
        let first = store.get("items").await.unwrap();
        store.forget("items", &first).await;
        let all = try_join_all((0..8).map(|_| store.get("items"))).await;
        let all = all.unwrap();
        assert!(all.iter().all(|index| Arc::ptr_eq(index, &all[0])));
        assert!(!Arc::ptr_eq(&all[0], &first));
        // The connection has the first number.
        assert_eq!(format!("{:?}", first.cache), "IndexCache { id: 1 }");
        assert_eq!(format!("{:?}", all[0].cache), "IndexCache { id: 2 }");

        let missing = join_all((0..8).map(|_| store.get("missing"))).await;
        for error in missing {
            let error = error.err().unwrap();
            assert_eq!(error.message(), Error::index_not_found().message());
        }
        // A client that leaves early does not keep the others from opening the index.
        store.forget("items", &all[0]).await;
        // Nobody can finish while this lock is held.
        let unfinished = store.open.read().await;
        let mut left = Box::pin(store.get("items"));
        assert!(futures::poll!(&mut left).is_pending());
        let mut other = Box::pin(store.get("items"));
        assert!(futures::poll!(&mut other).is_pending());
        drop((left, unfinished));
        other.await.unwrap();
        assert!(store.opening().is_empty());

        // An attempt that started before the index existed does not count for later requests.
        store
            .forget("items", &store.get("items").await.unwrap())
            .await;
        let early = Err(Error::index_not_found());
        let early = Arc::new(Opening::new_with(Some(early)));
        store.opening().insert("items".into(), early.clone());
        store.get("items").await.unwrap();
        assert!(store.opening().is_empty());
    }

    #[tokio::test]
    async fn dropped_indexes_leave_memory_without_a_request() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let index = items(&store).await;
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let search = async || {
            let request = serde_json::from_value(json!({"q":"graph"})).unwrap();
            let config = CacheConfig {
                memory_mib: 0,
                ..Default::default()
            };
            let cache = SearchCache::new(config, b"").unwrap();
            let result = index.search(&Principal::Admin, request, &cache).await;
            result.map(|_| ())
        };
        search().await.unwrap();
        assert_ne!(index.cache.num_entries().await, 0);
        // The first review only sees that a request has just checked it.
        for _ in 0..2 {
            assert_eq!(store.review().await.len(), 1);
        }
        assert_ne!(index.cache.num_entries().await, 0);

        connect(&dir).await.drop_index("items").await.unwrap();
        assert!(store.review().await.is_empty());
        assert!(index.is_stale());
        assert_eq!(index.cache.num_entries().await, 0);
        assert!(store.open.read().await.is_empty());

        // A request that notices it first frees the memory right away.
        let index = items(&store).await;
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let peer = connect(&dir).await;
        peer.drop_index("items").await.unwrap();
        items(&peer).await;
        index.current().await.unwrap_err();
        assert_eq!(index.cache.num_entries().await, 0);
    }

    #[tokio::test]
    async fn a_stopped_optimization_leaves_the_index_to_others() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let index = items(&store).await;
        for id in ["a", "b", "c"] {
            index.upsert(docs(&[(id, 1)], "graph")).await.unwrap();
        }
        let lease = dir.path().join(".textq-optimize-items");
        // Stop in the middle, once the server has claimed the index.
        let started = async {
            while !lease.exists() {
                tokio::task::yield_now().await;
            }
        };
        let outcome = store.optimize(&index, Some(1), started).await.unwrap();
        assert_eq!(outcome, Optimized::Stopped);
        assert!(!lease.exists());
        let peer = connect(&dir).await;
        let other = peer.get("items").await.unwrap();
        let outcome = peer.optimize(&other, Some(1), pending()).await.unwrap();
        assert_eq!(outcome, Optimized::Done);
        assert_eq!(index.unindexed_rows().await.unwrap(), 0);
        assert_eq!(index.table.count_rows(None).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn only_versions_that_were_replaced_long_ago_are_removed() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let index = items(&store).await;
        let versions = async || index.table.list_versions().await.unwrap().len();
        let prune = async |age, spare| {
            let pruned = store.prune_older(&index, age, spare, pending()).await;
            pruned.unwrap().map(|pruned| pruned.versions as usize)
        };
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let pause = Duration::from_millis(100);
        tokio::time::sleep(pause).await;
        let between = Instant::now();
        tokio::time::sleep(pause).await;
        for version in 2..5 {
            index
                .upsert(docs(&[("a", version)], "graph"))
                .await
                .unwrap();
        }
        let all = versions().await;
        let hour = Duration::from_secs(3600);
        assert_eq!(prune(hour, Duration::ZERO).await, None);
        // Some are old enough, but not for long.
        assert_eq!(prune(between.elapsed(), hour).await, None);
        let lease = store.storage.lease("items").await.unwrap().unwrap();
        assert_eq!(prune(Duration::ZERO, Duration::ZERO).await, None);
        lease.hold(async {}).await;
        assert_eq!(versions().await, all);

        // The version that was current between the writes stays.
        let removed = prune(between.elapsed(), Duration::ZERO).await.unwrap();
        assert_eq!(versions().await, all - removed);
        assert!((1..all - 3).contains(&removed), "{removed} of {all}");
        assert_eq!(prune(Duration::ZERO, Duration::ZERO).await, Some(3));
        assert_eq!(versions().await, 1);
        assert_eq!(prune(Duration::ZERO, Duration::ZERO).await, None);
        assert_eq!(index.table.count_rows(None).await.unwrap(), 1);
    }

    #[tokio::test]
    async fn only_one_request_waits_for_an_optimization() {
        let dir = TempDir::new().unwrap();
        let store = Arc::new(connect(&dir).await);
        let index = items(&store).await;
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let running = index.maintenance.lock().await;
        let waiting = {
            let (store, index) = (store.clone(), index.clone());
            tokio::spawn(async move { store.optimize(&index, None, pending()).await })
        };
        while index.next.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        let busy = Error::optimizing();
        for error in [
            store.optimize(&index, None, pending()).await.unwrap_err(),
            store.drop_index("items").await.unwrap_err(),
        ] {
            assert_eq!(error.message(), busy.message());
        }
        drop(running);
        assert_eq!(waiting.await.unwrap().unwrap(), Optimized::Done);
        store.drop_index("items").await.unwrap();
    }

    #[tokio::test]
    async fn a_name_conflict_between_two_index_builds_is_recognized() {
        let dir = TempDir::new().unwrap();
        let index = items(&connect(&dir).await).await;
        index.upsert(docs(&[("a", 1)], "graph")).await.unwrap();
        let (column, kind) = index.layout.indexes(&index.config).remove(0);
        let again = index.change(|| {
            let build = index.table.create_index(&[&column], kind.clone());
            build.replace(false).execute()
        });
        let error = again.await.unwrap_err();
        assert!(error.detail().contains(INDEX_EXISTS), "{}", error.detail());
        index.build_index(&column, &kind, false).await.unwrap();
    }

    #[tokio::test]
    async fn an_early_read_counts_only_for_the_latest_revision() {
        let dir = TempDir::new().unwrap();
        let mut store = connect(&dir).await;
        items(&store).await;
        let writer = connect(&dir).await.get("items").await.unwrap();
        writer.upsert(docs(&[("a", 1)], "graph")).await.unwrap();

        let local = store.get("items").await.unwrap();
        local.snapshot().await.unwrap();
        local.snapshot().await.unwrap();
        assert!(local.known().await.is_none());

        store.remote = true;
        store.open.write().await.clear();
        let reader = store.get("items").await.unwrap();
        // The first check finds the indexes, and any check can find a new revision.
        assert!(reader.known().await.is_none());
        reader.snapshot().await.unwrap();
        let version = async || {
            let read = async |table: Table| Ok(table.version().await?);
            reader.read(true, read).await.unwrap()
        };
        let known = reader.known().await.unwrap().version().await.unwrap();
        assert_eq!(version().await, known);
        writer.upsert(docs(&[("b", 1)], "graph")).await.unwrap();
        assert_eq!(version().await, known + 1);
        // Another server is writing. Wait until a check finds nothing new.
        assert!(reader.known().await.is_none());
        reader.snapshot().await.unwrap();
        assert!(reader.known().await.is_some());
    }

    #[tokio::test]
    async fn early_searches_return_and_cache_the_latest_documents() {
        let dir = TempDir::new().unwrap();
        let mut store = connect(&dir).await;
        store.remote = true;
        let reader = items(&store).await;
        let writer = connect(&dir).await.get("items").await.unwrap();
        let cache = SearchCache::new(CacheConfig::default(), b"master").unwrap();
        let search = async || {
            let request = serde_json::from_value(json!({"q":"graph"})).unwrap();
            let page = reader.search(&Principal::Admin, request, &cache).await;
            let page = page.unwrap();
            let body: serde_json::Value = serde_json::from_str(page.body.get()).unwrap();
            (
                body["hits"][0]["body"].as_str().unwrap().to_owned(),
                page.status,
            )
        };
        let read = async || {
            let found = reader.document(&Principal::Admin, "a").await.unwrap();
            serde_json::from_str::<serde_json::Value>(found.get()).unwrap()["_version"].clone()
        };
        for version in 1..4 {
            let body = format!("graph {version}");
            let change = docs(&[("a", version)], &body);
            writer.upsert(change).await.unwrap();
            // The reader starts on the revision before this one.
            assert_eq!(reader.known().await.is_some(), version > 1);
            if version % 2 == 0 {
                assert_eq!(read().await, version);
            }
            assert_eq!(search().await, (body.clone(), "miss"));
            assert_eq!(search().await, (body, "memory"));
            assert_eq!(read().await, version);
        }
        assert!(reader.known().await.is_some());
        store.drop_index("items").await.unwrap();
        assert!(reader.document(&Principal::Admin, "a").await.is_err());
    }

    #[tokio::test]
    async fn changes_never_reach_an_index_that_replaced_this_one() {
        let dir = TempDir::new().unwrap();
        let store = connect(&dir).await;
        let config = || {
            let config = json!({
                "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
            });
            serde_json::from_value(config).unwrap()
        };
        let docs = |id: u32| {
            let doc = json!({"id":id, "_version":1, "body":"graph"}).to_string();
            vec![serde_json::from_str::<RawDocument>(&doc).unwrap()]
        };
        store.create(config()).await.unwrap();
        // One change each, because a handle that has noticed answers without a check.
        for optimize in [false, true] {
            let old = store.get("items").await.unwrap();
            old.upsert(docs(1)).await.unwrap();
            old.upsert(docs(2)).await.unwrap();
            let peer = connect(&dir).await;
            peer.drop_index("items").await.unwrap();
            peer.create(config()).await.unwrap();
            let new = peer.get("items").await.unwrap();
            let version = new.table.version().await.unwrap();
            assert!(version < old.table.version().await.unwrap());

            let result = if optimize {
                store.optimize(&old, None, pending()).await.map(|_| ())
            } else {
                old.upsert(docs(3)).await.map(|_| ())
            };
            let error = result.unwrap_err();
            assert_eq!(error.message(), Error::replaced().message());
            assert!(old.is_stale());
            let table = new.latest().await.unwrap();
            assert_eq!(table.version().await.unwrap(), version);
            assert_eq!(table.count_rows(None).await.unwrap(), 0);
        }
    }

    #[tokio::test]
    async fn retries_only_replannable_conflicts() {
        let dir = TempDir::new().unwrap();
        let collection = legacy_table(&dir, 1).await;
        let seen = collection.table.version().await.unwrap();
        let peer = connect(&dir).await.get("items").await.unwrap();
        peer.ensure_document_key().await.unwrap();

        let mut calls = 0;
        let version = collection
            .change(|| {
                calls += 1;
                let first = calls == 1;
                let table = &collection.table;
                async move {
                    if first {
                        let race = "race".into();
                        return Err(
                            lance_core::Error::retryable_commit_conflict_source(1, race).into()
                        );
                    }
                    table.version().await
                }
            })
            .await
            .unwrap();
        assert_eq!(calls, 2);
        assert!(version > seen, "starts from the latest revision");

        let mut calls = 0;
        let exhausted = collection
            .change(|| {
                calls += 1;
                std::future::ready(Err::<(), _>(
                    lance_core::Error::too_much_write_contention("busy").into(),
                ))
            })
            .await
            .unwrap_err();
        assert_eq!(calls, 1);
        let response = exhausted.into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }
}
