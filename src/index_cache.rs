//! Memory for opened search indexes. Lance keeps a replaced index until the cache is
//! full, but the cache does not count the dictionary of a Korean tokenizer, more than
//! 100 MiB for each opened index. Give every TextQ index its own part of one shared
//! budget, so that it can drop all of its entries once its search indexes change.
use std::{
    collections::HashSet,
    fmt,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use lance::{
    dataset::{DEFAULT_INDEX_CACHE_SIZE, DEFAULT_METADATA_CACHE_SIZE, Dataset},
    index::DatasetIndexExt,
    session::{CacheSpec, Session},
};
use lance_core::{
    Result,
    cache::{
        CacheBackend, CacheCodec, CacheEntry, CacheLoader, ImmediateCacheRead, InternalCacheKey,
        QuickCacheBackend,
    },
    error::CloneableError,
};
use lance_io::object_store::ObjectStoreRegistry;
use moka::future::Cache;
use tokio::sync::Mutex;
use uuid::Uuid;

type Key = (u64, InternalCacheKey);

#[derive(Clone)]
struct Entry {
    value: CacheEntry,
    bytes: usize,
}

/// The budgets that all indexes share, with the same sizes as Lance's own caches.
pub(crate) struct IndexCaches {
    entries: Cache<Key, Entry>,
    files: Arc<QuickCacheBackend>,
    stores: Arc<ObjectStoreRegistry>,
    opened: AtomicU64,
}

impl IndexCaches {
    pub fn new() -> Self {
        let entries = Cache::builder()
            .max_capacity(DEFAULT_INDEX_CACHE_SIZE as u64)
            .weigher(|_: &Key, entry: &Entry| {
                u32::try_from(size_of::<Key>() + entry.bytes).unwrap_or(u32::MAX)
            });
        Self {
            entries: entries.build(),
            files: Arc::new(QuickCacheBackend::with_capacity(
                DEFAULT_METADATA_CACHE_SIZE,
            )),
            stores: Arc::default(),
            opened: AtomicU64::new(0),
        }
    }

    pub fn open(&self) -> (Arc<IndexCache>, Arc<Session>) {
        let id = self.opened.fetch_add(1, Ordering::Relaxed);
        let index = Arc::new(IndexCache {
            entries: self.entries.clone(),
            id,
            version: AtomicU64::new(0),
            segments: Mutex::default(),
        });
        let session = Session::with_cache_backends(
            CacheSpec::Backend(index.clone()),
            CacheSpec::Backend(Arc::new(Files {
                entries: self.files.clone(),
                id,
            })),
            self.stores.clone(),
        );
        (index, Arc::new(session))
    }
}

/// The file metadata of one opened index. Lance identifies a cached transaction only by
/// the path and version of the table. After an index was recreated, it would compare a
/// write with a transaction of the old one, find no conflict and store a document twice.
#[derive(Debug)]
struct Files {
    entries: Arc<QuickCacheBackend>,
    id: u64,
}

impl Files {
    /// Keys are hashes, so combined with different numbers they stay distinct.
    fn own(&self, key: &InternalCacheKey) -> InternalCacheKey {
        let id = u128::from(self.id).to_le_bytes();
        let key = key.as_bytes();
        InternalCacheKey::from_bytes(std::array::from_fn(|i| key[i] ^ id[i]))
    }
}

#[async_trait]
impl CacheBackend for Files {
    fn get_immediate(
        &self,
        key: &InternalCacheKey,
        codec: Option<CacheCodec>,
    ) -> ImmediateCacheRead {
        self.entries.get_immediate(&self.own(key), codec)
    }

    async fn get_resident(&self, key: &InternalCacheKey) -> Option<CacheEntry> {
        self.entries.get_resident(&self.own(key)).await
    }

    async fn peek_resident(&self, key: &InternalCacheKey) -> bool {
        self.entries.peek_resident(&self.own(key)).await
    }

    async fn get(&self, key: &InternalCacheKey, codec: Option<CacheCodec>) -> Option<CacheEntry> {
        self.entries.get(&self.own(key), codec).await
    }

    async fn insert(
        &self,
        key: &InternalCacheKey,
        value: CacheEntry,
        bytes: usize,
        codec: Option<CacheCodec>,
    ) {
        let key = self.own(key);
        self.entries.insert(&key, value, bytes, codec).await;
    }

    async fn get_or_insert<'a>(
        &self,
        key: &InternalCacheKey,
        load: CacheLoader<'a>,
        codec: Option<CacheCodec>,
    ) -> Result<(CacheEntry, bool)> {
        self.entries
            .get_or_insert(&self.own(key), load, codec)
            .await
    }

    fn capacity_bytes(&self) -> Option<usize> {
        self.entries.capacity_bytes()
    }

    fn max_entry_bytes(&self) -> Option<u64> {
        self.entries.max_entry_bytes()
    }

    async fn clear(&self) {
        self.entries.clear().await;
    }

    async fn num_entries(&self) -> usize {
        self.entries.num_entries().await
    }

    async fn size_bytes(&self) -> usize {
        self.entries.size_bytes().await
    }
}

/// The entries of one TextQ index.
pub(crate) struct IndexCache {
    entries: Cache<Key, Entry>,
    id: u64,
    version: AtomicU64,
    segments: Mutex<HashSet<Uuid>>,
}

impl IndexCache {
    /// Start over if this version no longer has every search index of the last one.
    /// A running search keeps what it has already opened.
    pub async fn follow(&self, dataset: &Dataset) -> Result<()> {
        let version = dataset.manifest().version;
        if self.version.load(Ordering::Acquire) >= version {
            return Ok(());
        }
        // Others wait here, so that nobody loads an index that is cleared right away.
        let mut segments = self.segments.lock().await;
        if self.version.load(Ordering::Acquire) >= version {
            return Ok(());
        }
        let current = dataset.load_indices().await?;
        let current = current.iter().map(|index| index.uuid).collect();
        if !segments.is_subset(&current) {
            self.clear().await;
        }
        *segments = current;
        self.version.store(version, Ordering::Release);
        Ok(())
    }

    fn own(&self) -> impl Iterator<Item = Key> + '_ {
        let keys = self.entries.iter().map(|(key, _)| *key);
        keys.filter(|key| key.0 == self.id)
    }
}

impl fmt::Debug for IndexCache {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IndexCache").field("id", &self.id).finish()
    }
}

#[async_trait]
impl CacheBackend for IndexCache {
    async fn get_resident(&self, key: &InternalCacheKey) -> Option<CacheEntry> {
        self.get(key, None).await
    }

    async fn get(&self, key: &InternalCacheKey, _: Option<CacheCodec>) -> Option<CacheEntry> {
        let found = self.entries.get(&(self.id, *key)).await;
        found.map(|entry| entry.value)
    }

    async fn insert(
        &self,
        key: &InternalCacheKey,
        value: CacheEntry,
        bytes: usize,
        _: Option<CacheCodec>,
    ) {
        let entry = Entry { value, bytes };
        self.entries.insert((self.id, *key), entry).await;
    }

    async fn get_or_insert<'a>(
        &self,
        key: &InternalCacheKey,
        load: CacheLoader<'a>,
        _: Option<CacheCodec>,
    ) -> Result<(CacheEntry, bool)> {
        let found = self
            .entries
            .entry((self.id, *key))
            .or_try_insert_with(async {
                let (value, bytes) = load.await.map_err(CloneableError::new)?;
                Ok(Entry { value, bytes })
            })
            .await
            .map_err(|e: Arc<CloneableError>| Arc::unwrap_or_clone(e).into_inner())?;
        let cached = !found.is_fresh();
        Ok((found.into_value().value, cached))
    }

    async fn clear(&self) {
        for key in self.own().collect::<Vec<_>>() {
            self.entries.invalidate(&key).await;
        }
        self.entries.run_pending_tasks().await;
    }

    async fn num_entries(&self) -> usize {
        self.own().count()
    }

    async fn size_bytes(&self) -> usize {
        self.entries
            .iter()
            .filter(|(key, _)| key.0 == self.id)
            .map(|(_, entry)| entry.bytes)
            .sum()
    }
}
