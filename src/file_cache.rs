//! Keep recently read parts of table files in memory. Lance writes each data, index and
//! deletion file once under a unique name, so a part that was read never changes.
use std::{
    collections::HashMap,
    fmt,
    ops::Range,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
};

use async_trait::async_trait;
use bytes::Bytes;
use futures::{
    FutureExt, StreamExt,
    future::{BoxFuture, Shared, WeakShared},
    stream::{self, BoxStream},
};
use lance_io::object_store::WrappingObjectStore;
use moka::future::Cache;
use object_store::{
    CopyOptions, GetOptions, GetRange, GetResult, GetResultPayload, ListResult, MultipartUpload,
    ObjectMeta, ObjectStore, PutMultipartOptions, PutOptions, PutPayload, PutResult, Result,
    list::PaginatedListStore, path::Path,
};

/// Larger reads come from optimization and full scans, which rarely repeat them.
const MAX_PART: u64 = 1024 * 1024;

type Key = (Path, Option<(u64, u64)>);

/// A read in progress. Everyone who waits for it can drive it, even if the one who started
/// it does nothing for a while. It ends when nobody waits any more.
type Read = BoxFuture<'static, Option<Part>>;

#[derive(Clone)]
struct Part {
    meta: ObjectMeta,
    range: Range<u64>,
    data: Bytes,
}

pub(crate) struct FileCache {
    base: Path,
    parts: Cache<Key, Part>,
    reading: Mutex<HashMap<Key, WeakShared<Read>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl FileCache {
    pub fn new(base: Path, mib: u32) -> Self {
        let parts = Cache::builder()
            .max_capacity(u64::from(mib) * 1024 * 1024)
            .weigher(|(path, _): &Key, part: &Part| {
                let fixed = size_of::<Key>() + size_of::<Part>();
                // The path is stored twice, in the key and in the metadata.
                (fixed + 2 * path.as_ref().len() + part.data.len()) as u32
            });
        Self {
            base,
            parts: parts.build(),
            reading: Mutex::default(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }

    pub fn disabled() -> [(&'static str, u64); 2] {
        [("memory", 0), ("storage", 0)]
    }

    /// How many reads the cache answered, and how many it had to pass on.
    pub fn reads(&self) -> [(&'static str, u64); 2] {
        [
            ("memory", self.hits.load(Ordering::Relaxed)),
            ("storage", self.misses.load(Ordering::Relaxed)),
        ]
    }

    fn key(&self, location: &Path, options: &GetOptions) -> Option<Key> {
        // Below the database, a path is table/folder/file. Manifests stay out, because an
        // index that is dropped and created again reuses their names.
        let folder = location.prefix_match(&self.base)?.nth(1)?;
        let fixed = matches!(folder.as_ref(), "data" | "_indices" | "_deletions");
        let conditional = options.if_match.is_some()
            || options.if_none_match.is_some()
            || options.if_modified_since.is_some()
            || options.if_unmodified_since.is_some()
            || options.version.is_some();
        if !fixed || conditional || options.head {
            return None;
        }
        let range = match &options.range {
            None => None,
            Some(GetRange::Bounded(range)) => Some((range.start, range.end)),
            Some(_) => return None,
        };
        Some((location.clone(), range))
    }

    fn reading(&self) -> MutexGuard<'_, HashMap<Key, WeakShared<Read>>> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Searches that start together need the same parts, above all after a change. Let all
    /// of them wait for one request. The others get `false`.
    fn join(
        self: &Arc<Self>,
        key: Key,
        read: impl Future<Output = Option<Part>> + Send + 'static,
    ) -> (Shared<Read>, bool) {
        let mut reading = self.reading();
        if let Some(read) = reading.get(&key).and_then(WeakShared::upgrade) {
            return (read, false);
        }
        let end = End(self.clone(), key.clone());
        let read = async move {
            let part = read.await;
            if let Some(part) = &part {
                end.0.parts.insert(end.1.clone(), part.clone()).await;
            }
            part
        };
        let read = read.boxed().shared();
        reading.extend(read.downgrade().map(|read| (key, read)));
        (read, true)
    }
}

/// Forget a read when it ends, also if everyone has left before.
struct End(Arc<FileCache>, Key);

impl Drop for End {
    fn drop(&mut self) {
        self.0.reading().remove(&self.1);
    }
}

async fn part(result: GetResult) -> Result<Part> {
    Ok(Part {
        meta: result.meta.clone(),
        range: result.range.clone(),
        // A response can be a slice of a much larger network buffer.
        data: Bytes::copy_from_slice(&result.bytes().await?),
    })
}

impl From<Part> for GetResult {
    fn from(Part { meta, range, data }: Part) -> Self {
        Self {
            payload: GetResultPayload::Stream(stream::once(async { Ok(data) }).boxed()),
            meta,
            range,
            attributes: Default::default(),
            extensions: Default::default(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct Wrapper(pub Arc<FileCache>);

impl fmt::Debug for Wrapper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("FileCache")
    }
}

impl WrappingObjectStore for Wrapper {
    fn wrap(&self, _: &str, inner: Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore> {
        let cache = self.clone();
        Arc::new(Cached { inner, cache })
    }

    fn wrap_paginated(
        &self,
        _: &str,
        inner: Arc<dyn PaginatedListStore>,
    ) -> Option<Arc<dyn PaginatedListStore>> {
        Some(inner)
    }
}

#[derive(Debug)]
struct Cached {
    inner: Arc<dyn ObjectStore>,
    cache: Wrapper,
}

impl fmt::Display for Cached {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.fmt(f)
    }
}

#[async_trait]
impl ObjectStore for Cached {
    async fn put_opts(
        &self,
        location: &Path,
        data: PutPayload,
        options: PutOptions,
    ) -> Result<PutResult> {
        self.inner.put_opts(location, data, options).await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        options: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        self.inner.put_multipart_opts(location, options).await
    }

    async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
        let cache = &self.cache.0;
        let Some(key) = cache.key(location, &options) else {
            return self.inner.get_opts(location, options).await;
        };
        if let Some(part) = cache.parts.get(&key).await {
            cache.hits.fetch_add(1, Ordering::Relaxed);
            return Ok(part.into());
        }
        if key
            .1
            .is_some_and(|(start, end)| end.saturating_sub(start) <= MAX_PART)
        {
            let (inner, location, options) =
                (self.inner.clone(), location.clone(), options.clone());
            let read = async move {
                let result = inner.get_opts(&location, options).await.ok()?;
                part(result).await.ok()
            };
            let (read, first) = cache.join(key.clone(), read);
            let count = if first { &cache.misses } else { &cache.hits };
            count.fetch_add(1, Ordering::Relaxed);
            if let Some(part) = read.await {
                return Ok(part.into());
            }
            // An error belongs to one caller only, so each of them gets its own.
        }
        cache.misses.fetch_add(1, Ordering::Relaxed);
        let result = self.inner.get_opts(location, options).await?;
        if result.range.end - result.range.start > MAX_PART {
            return Ok(result);
        }
        let part = part(result).await?;
        cache.parts.insert(key, part.clone()).await;
        Ok(part.into())
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list(prefix)
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner.list_with_offset(prefix, offset)
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        self.inner.list_with_delimiter(prefix).await
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
        self.inner.copy_opts(from, to, options).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::{ObjectStoreExt, memory::InMemory};

    #[tokio::test]
    async fn parts_of_fixed_files_are_read_once() {
        let inner = Arc::new(InMemory::new());
        // The bucket prefix looks like a table folder. It must not matter.
        let base = Path::from("backup.lance/data");
        let cache = Arc::new(FileCache::new(base.clone(), 4));
        let store = Wrapper(cache.clone()).wrap("", inner.clone());
        let put = async |name: &str, bytes: Vec<u8>| {
            let path = Path::from(format!("{base}/textq_a.lance/{name}"));
            inner.put(&path, bytes.into()).await.unwrap();
            path
        };
        let data = put("data/x.lance", b"0123456789".to_vec()).await;
        let manifest = put("_versions/1.manifest", b"old".to_vec()).await;
        let large = put("data/y.lance", vec![1; MAX_PART as usize + 1]).await;

        for _ in 0..2 {
            assert_eq!(store.get_range(&data, 2..5).await.unwrap(), "234");
            // The end is cut off at the size of the file, also from memory.
            let options = GetOptions::new().with_range(Some(8..100));
            let result = store.get_opts(&data, options).await.unwrap();
            assert_eq!((result.range.clone(), result.meta.size), (8..10, 10));
            assert_eq!(result.bytes().await.unwrap(), "89");
        }
        assert_eq!(cache.reads(), [("memory", 2), ("storage", 2)]);

        // Never from memory: manifests, metadata and large parts.
        store.get(&manifest).await.unwrap();
        put("_versions/1.manifest", b"new".to_vec()).await;
        let bytes = store.get(&manifest).await.unwrap().bytes().await.unwrap();
        assert_eq!(bytes, "new");
        store.head(&data).await.unwrap();
        for _ in 0..2 {
            let bytes = store.get(&large).await.unwrap().bytes().await.unwrap();
            assert_eq!(bytes.len() as u64, MAX_PART + 1);
        }
        assert_eq!(cache.reads(), [("memory", 2), ("storage", 4)]);
        cache.parts.run_pending_tasks().await;
        assert_eq!(cache.parts.entry_count(), 2);
    }
    /// Answers no request before it may.
    #[derive(Debug)]
    struct Gate {
        inner: Arc<dyn ObjectStore>,
        open: tokio::sync::Semaphore,
        requests: AtomicU64,
    }

    impl fmt::Display for Gate {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            self.inner.fmt(f)
        }
    }

    #[async_trait]
    impl ObjectStore for Gate {
        async fn put_opts(
            &self,
            location: &Path,
            data: PutPayload,
            options: PutOptions,
        ) -> Result<PutResult> {
            self.inner.put_opts(location, data, options).await
        }

        async fn put_multipart_opts(
            &self,
            location: &Path,
            options: PutMultipartOptions,
        ) -> Result<Box<dyn MultipartUpload>> {
            self.inner.put_multipart_opts(location, options).await
        }

        async fn get_opts(&self, location: &Path, options: GetOptions) -> Result<GetResult> {
            self.requests.fetch_add(1, Ordering::Relaxed);
            self.open.acquire().await.unwrap().forget();
            self.inner.get_opts(location, options).await
        }

        fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
            self.inner.list(prefix)
        }

        async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
            self.inner.list_with_delimiter(prefix).await
        }

        fn delete_stream(
            &self,
            locations: BoxStream<'static, Result<Path>>,
        ) -> BoxStream<'static, Result<Path>> {
            self.inner.delete_stream(locations)
        }

        async fn copy_opts(&self, from: &Path, to: &Path, options: CopyOptions) -> Result<()> {
            self.inner.copy_opts(from, to, options).await
        }
    }

    #[tokio::test]
    async fn simultaneous_reads_share_one_request() {
        let gate = Arc::new(Gate {
            inner: Arc::new(InMemory::new()),
            open: tokio::sync::Semaphore::new(0),
            requests: AtomicU64::new(0),
        });
        let cache = Arc::new(FileCache::new(Path::from("db"), 4));
        let store = Wrapper(cache.clone()).wrap("", gate.clone());
        let path = Path::from("db/textq_a.lance/data/x.lance");
        let data = PutPayload::from_static(b"0123456789");
        gate.inner.put(&path, data).await.unwrap();
        let read = |path: &Path| {
            let (store, path) = (store.clone(), path.clone());
            Box::pin(async move { store.get_range(&path, 2..5).await })
        };

        // The first reader stops halfway without giving up, and another one leaves.
        let mut first = read(&path);
        assert!(futures::poll!(&mut first).is_pending());
        let mut second = read(&path);
        assert!(futures::poll!(&mut second).is_pending());
        let mut left = read(&path);
        assert!(futures::poll!(&mut left).is_pending());
        drop(left);
        gate.open.add_permits(1);
        assert_eq!(second.await.unwrap(), "234");
        assert_eq!(first.await.unwrap(), "234");
        assert_eq!(read(&path).await.unwrap(), "234");
        assert_eq!(gate.requests.load(Ordering::Relaxed), 1);
        assert_eq!(cache.reads(), [("memory", 3), ("storage", 1)]);

        // Nothing remains of a read that everyone has left.
        let other = Path::from("db/textq_a.lance/data/missing.lance");
        let mut left = read(&other);
        assert!(futures::poll!(&mut left).is_pending());
        assert_eq!(cache.reading().len(), 1);
        drop(left);
        assert_eq!(cache.reading().len(), 0);

        // Everyone gets the actual error.
        gate.open.add_permits(10);
        let (one, two) = tokio::join!(read(&other), read(&other));
        for error in [one.unwrap_err(), two.unwrap_err()] {
            assert!(matches!(error, object_store::Error::NotFound { .. }));
        }
        assert_eq!(cache.reading().len(), 0);
    }
}
