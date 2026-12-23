//! Translate Lance's logical offsets to fixed-size authenticated records.
//! Never return a file handle: direct local I/O would bypass decryption.
use std::{fmt, mem, ops::Range, sync::Arc};

use bytes::Bytes;
use futures::{
    AsyncReadExt, StreamExt, TryStreamExt,
    future::try_join_all,
    stream::{self, BoxStream},
};
use lance_io::object_store::WrappingObjectStore;
use object_store::{
    CopyMode, CopyOptions, Error, GetOptions, GetRange, GetResult, GetResultPayload, ListResult,
    MultipartUpload, ObjectMeta, ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions,
    PutOptions, PutPayload, PutResult, Result, UploadPart, list::PaginatedListStore, path::Path,
};

use super::{Cipher, OVERHEAD};

// Format v1. Every frame except the last occupies exactly 64 KiB on disk.
// Even an empty object has one authenticated final frame.
const WIRE: u64 = 64 * 1024;
const BLOCK: u64 = WIRE - OVERHEAD as u64;

// R2 rejects an upload unless every part before the last has the same size, and the
// final size is unknown at the start. S3 and GCS allow 10,000 parts, so 10 MiB parts
// reach 97 GiB. Lance starts a new data file at 90 GiB.
const PART_FRAMES: usize = 10 * 1024 * 1024 / WIRE as usize;

fn invalid() -> Error {
    Error::Generic {
        store: "TextQ",
        source: "invalid encrypted object, range or authentication tag".into(),
    }
}

fn logical_size(size: u64) -> Result<u64> {
    let frames = size.div_ceil(WIRE);
    let last = size.saturating_sub(frames.saturating_sub(1) * WIRE);
    if last < OVERHEAD as u64 || (last == OVERHEAD as u64 && frames != 1) {
        return Err(invalid());
    }
    Ok(size - frames * OVERHEAD as u64)
}

fn logical_meta(mut meta: ObjectMeta) -> Result<ObjectMeta> {
    meta.size = logical_size(meta.size)?;
    Ok(meta)
}

fn wire_range(range: &GetRange) -> GetRange {
    let start = |n: u64| (n / BLOCK).saturating_mul(WIRE);
    let end = |n: u64| n.div_ceil(BLOCK).saturating_mul(WIRE);
    match range {
        GetRange::Bounded(r) => GetRange::Bounded(start(r.start)..end(r.end)),
        GetRange::Offset(n) => GetRange::Offset(start(*n)),
        // The final frame may be short. Fetch an extra frame, then skip the
        // unused prefix once we know the object's total size from this GET.
        GetRange::Suffix(n) => GetRange::Suffix(end(*n).saturating_add(WIRE)),
    }
}

#[derive(Clone, Debug)]
pub(super) struct Wrapper {
    base: Path,
    key: Arc<Cipher>,
}

impl Wrapper {
    pub(super) fn new(base: Path, key: Cipher) -> Self {
        Self {
            base,
            key: Arc::new(key),
        }
    }

    fn file(&self, location: &Path) -> Result<FileKey> {
        // The relative path stays stable when a whole backup is relocated.
        let relative: Path = location
            .prefix_match(&self.base)
            .ok_or_else(invalid)?
            .collect();
        Ok(FileKey {
            cipher: self.key.clone(),
            path: blake3::hash(relative.as_ref().as_bytes()),
        })
    }
}

impl WrappingObjectStore for Wrapper {
    fn wrap(&self, _: &str, inner: Arc<dyn ObjectStore>) -> Arc<dyn ObjectStore> {
        Arc::new(Encrypted {
            inner,
            wrapper: self.clone(),
        })
    }

    fn wrap_paginated(
        &self,
        _: &str,
        _: Arc<dyn PaginatedListStore>,
    ) -> Option<Arc<dyn PaginatedListStore>> {
        // Route listings through logical_meta instead of exposing wire sizes.
        None
    }
}

#[derive(Clone, Debug)]
struct FileKey {
    cipher: Arc<Cipher>,
    path: blake3::Hash,
}

impl FileKey {
    // Lance publishes immutable objects under unique paths. Bind records to
    // the path, position and finality so reordering or dropping a tail fails.
    fn aad(&self, block: u64, last: bool) -> [u8; 41] {
        let mut aad = [0; 41];
        aad[..32].copy_from_slice(self.path.as_bytes());
        aad[32..40].copy_from_slice(&block.to_le_bytes());
        aad[40] = u8::from(last);
        aad
    }

    fn read(
        self,
        response: GetResult,
        range: Range<u64>,
    ) -> Result<BoxStream<'static, Result<Bytes>>> {
        let size = response.meta.size;
        let first = range.start / BLOCK;
        let stop = range.end.div_ceil(BLOCK).max(1);
        let skip = (first * WIRE)
            .checked_sub(response.range.start)
            .ok_or_else(invalid)?;
        if skip > WIRE * 2 || response.range.end < stop.saturating_mul(WIRE).min(size) {
            return Err(invalid());
        }
        let reader = response
            .into_stream()
            .map_err(std::io::Error::other)
            .into_async_read();
        Ok(stream::try_unfold((reader, first), move |(mut reader, i)| {
            let file = self.clone();
            let range = range.clone();
            async move {
                if i == stop {
                    return Ok(None);
                }
                if i == first && skip != 0 {
                    let mut prefix = vec![0; skip as usize];
                    reader
                        .read_exact(&mut prefix)
                        .await
                        .map_err(|_| invalid())?;
                }
                let remaining = size - i * WIRE;
                let mut data = vec![0; remaining.min(WIRE) as usize];
                reader.read_exact(&mut data).await.map_err(|_| invalid())?;
                let aad = file.aad(i, remaining <= WIRE);
                let len = file.cipher.open(&aad, &mut data).ok_or_else(invalid)?.len();
                data.truncate(len);
                let start = range.start.saturating_sub(i * BLOCK) as usize;
                let end = (range.end - i * BLOCK).min(len as u64) as usize;
                Ok(Some((Bytes::from(data).slice(start..end), (reader, i + 1))))
            }
        })
        .boxed())
    }
}

struct Encoder {
    file: FileKey,
    index: u64,
    pending: Vec<u8>,
}

impl Encoder {
    fn new(file: FileKey) -> Self {
        Self {
            file,
            index: 0,
            pending: Vec::new(),
        }
    }

    fn flush(&mut self, last: bool) -> Result<Bytes> {
        let mut body = mem::take(&mut self.pending);
        let aad = self.file.aad(self.index, last);
        self.file.cipher.seal(&aad, &mut body).ok_or_else(invalid)?;
        self.index += 1;
        Ok(body.into())
    }

    // Hold back one full block so a write ending at a frame boundary can
    // authenticate that frame as final, even across multipart calls.
    fn push(&mut self, data: PutPayload) -> Result<Vec<Bytes>> {
        let mut frames = Vec::new();
        for part in data {
            let mut input = part.as_ref();
            while !input.is_empty() {
                if self.pending.len() == BLOCK as usize {
                    frames.push(self.flush(false)?);
                }
                let n = input.len().min(BLOCK as usize - self.pending.len());
                self.pending.reserve(n + OVERHEAD);
                self.pending.extend_from_slice(&input[..n]);
                input = &input[n..];
            }
        }
        Ok(frames)
    }
}

#[derive(Debug)]
struct Encrypted {
    inner: Arc<dyn ObjectStore>,
    wrapper: Wrapper,
}

impl fmt::Display for Encrypted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TextQ encrypted object store")
    }
}

#[async_trait::async_trait]
impl ObjectStore for Encrypted {
    async fn put_opts(
        &self,
        location: &Path,
        data: PutPayload,
        opts: PutOptions,
    ) -> Result<PutResult> {
        let mut encoder = Encoder::new(self.wrapper.file(location)?);
        let mut frames = encoder.push(data)?;
        frames.push(encoder.flush(true)?);
        self.inner
            .put_opts(location, frames.into_iter().collect(), opts)
            .await
    }

    async fn put_multipart_opts(
        &self,
        location: &Path,
        opts: PutMultipartOptions,
    ) -> Result<Box<dyn MultipartUpload>> {
        let encoder = Encoder::new(self.wrapper.file(location)?);
        let inner = self.inner.put_multipart_opts(location, opts).await?;
        Ok(Box::new(Upload {
            inner,
            encoder,
            queued: Vec::new(),
        }))
    }

    async fn get_opts(&self, location: &Path, mut opts: GetOptions) -> Result<GetResult> {
        let file = self.wrapper.file(location)?;
        let requested = opts.range.take();
        let head = opts.head;
        if !head {
            opts.range = requested.as_ref().map(wire_range);
        }
        let mut response = self.inner.get_opts(location, opts).await?;
        let meta = logical_meta(response.meta.clone())?;
        let range = match requested {
            Some(r) => r.as_range(meta.size).map_err(|_| invalid())?,
            None => 0..meta.size,
        };
        let attributes = mem::take(&mut response.attributes);
        let extensions = mem::take(&mut response.extensions);
        let stream = if head || (range.is_empty() && meta.size != 0) {
            stream::empty().boxed()
        } else {
            file.read(response, range.clone())?
        };
        Ok(GetResult {
            payload: GetResultPayload::Stream(stream),
            meta,
            range,
            attributes,
            extensions,
        })
    }

    fn list(&self, prefix: Option<&Path>) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner
            .list(prefix)
            .map(|entry| entry.and_then(logical_meta))
            .boxed()
    }

    fn list_with_offset(
        &self,
        prefix: Option<&Path>,
        offset: &Path,
    ) -> BoxStream<'static, Result<ObjectMeta>> {
        self.inner
            .list_with_offset(prefix, offset)
            .map(|entry| entry.and_then(logical_meta))
            .boxed()
    }

    async fn list_with_delimiter(&self, prefix: Option<&Path>) -> Result<ListResult> {
        let mut list = self.inner.list_with_delimiter(prefix).await?;
        for entry in &mut list.objects {
            entry.size = logical_size(entry.size)?;
        }
        Ok(list)
    }

    fn delete_stream(
        &self,
        locations: BoxStream<'static, Result<Path>>,
    ) -> BoxStream<'static, Result<Path>> {
        self.inner.delete_stream(locations)
    }

    async fn copy_opts(&self, from: &Path, to: &Path, opts: CopyOptions) -> Result<()> {
        // Lance stages local manifests and publishes them with a conditional
        // rename. Re-seal for the destination path and keep the same precondition.
        let result = self.get(from).await?;
        let mode = match opts.mode {
            CopyMode::Create => PutMode::Create,
            CopyMode::Overwrite => PutMode::Overwrite,
        };
        let put = PutOptions {
            mode,
            attributes: result.attributes.clone(),
            extensions: opts.extensions,
            ..Default::default()
        };
        self.put_opts(to, result.bytes().await?.into(), put).await?;
        Ok(())
    }
}

struct Upload {
    inner: Box<dyn MultipartUpload>,
    encoder: Encoder,
    queued: Vec<Bytes>,
}

impl fmt::Debug for Upload {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TextQ encrypted multipart upload")
    }
}

#[async_trait::async_trait]
impl MultipartUpload for Upload {
    fn put_part(&mut self, data: PutPayload) -> UploadPart {
        // Assign frame and part numbers synchronously. Lance can poll the
        // returned futures concurrently and out of order.
        let frames = match self.encoder.push(data) {
            Ok(frames) => frames,
            Err(e) => return Box::pin(async move { Err(e) }),
        };
        let mut uploads = Vec::new();
        for frame in frames {
            self.queued.push(frame);
            if self.queued.len() == PART_FRAMES {
                uploads.push(self.inner.put_part(self.queued.drain(..).collect()));
            }
        }
        Box::pin(async move {
            try_join_all(uploads).await?;
            Ok(())
        })
    }

    async fn complete(&mut self) -> Result<PutResult> {
        self.queued.push(self.encoder.flush(true)?);
        self.inner.put_part(self.queued.drain(..).collect()).await?;
        self.inner.complete().await
    }

    async fn abort(&mut self) -> Result<()> {
        self.inner.abort().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use object_store::memory::InMemory;

    fn stores() -> (Arc<InMemory>, Arc<dyn ObjectStore>) {
        let inner = Arc::new(InMemory::new());
        let key = Cipher::new(&[27; 32]).unwrap();
        let store = Wrapper::new("db".into(), key).wrap("", inner.clone());
        (inner, store)
    }

    #[tokio::test]
    async fn logical_sizes_and_ranges_align_across_boundaries() {
        let (raw, store) = stores();
        let path = Path::from("db/data.lance");
        for size in [0, 1, BLOCK - 1, BLOCK, BLOCK + 1, 2 * BLOCK, 3 * BLOCK + 23] {
            let body = Bytes::from((0..size).map(|n| (n % 251) as u8).collect::<Vec<_>>());
            store.put(&path, body.clone().into()).await.unwrap();
            let encoded_size = size + OVERHEAD as u64 * size.div_ceil(BLOCK).max(1);
            assert_eq!(raw.head(&path).await.unwrap().size, encoded_size);
            assert_eq!(store.head(&path).await.unwrap().size, size);
            assert_eq!(
                store.list(None).try_next().await.unwrap().unwrap().size,
                size
            );
            let list = store
                .list_with_delimiter(Some(&Path::from("db")))
                .await
                .unwrap();
            assert_eq!(list.objects[0].size, size);
            assert_eq!(store.get(&path).await.unwrap().bytes().await.unwrap(), body);
            for requested in [
                GetRange::Bounded(0..1),
                GetRange::Bounded(BLOCK - 1..BLOCK + 3),
                GetRange::Bounded(3..size + 100),
                GetRange::Offset(BLOCK),
                GetRange::Suffix(0),
                GetRange::Suffix(13),
                GetRange::Suffix(BLOCK),
                GetRange::Suffix(BLOCK + 17),
                GetRange::Suffix(4 * BLOCK),
            ] {
                let opts = GetOptions::new().with_range(Some(requested.clone()));
                let response = store.get_opts(&path, opts).await;
                let Ok(range) = requested.as_range(size) else {
                    assert!(response.is_err());
                    continue;
                };
                let response = response.unwrap();
                assert_eq!(response.meta.size, size);
                assert_eq!(response.range, range);
                assert_eq!(
                    response.bytes().await.unwrap(),
                    body.slice(range.start as usize..range.end as usize)
                );
            }
        }
    }

    #[tokio::test]
    async fn authenticated_frames_reject_changes_and_keep_other_ranges_readable() {
        let (raw, store) = stores();
        let path = Path::from("db/one");
        let other = Path::from("db/two");
        let body = vec![37u8; 2 * BLOCK as usize + 120];
        store.put(&path, body.clone().into()).await.unwrap();
        let saved = raw.get(&path).await.unwrap().bytes().await.unwrap();
        store.put(&path, body.clone().into()).await.unwrap();
        assert_ne!(raw.get(&path).await.unwrap().bytes().await.unwrap(), saved);
        raw.put(&other, saved.clone().into()).await.unwrap();
        assert!(store.get(&other).await.unwrap().bytes().await.is_err());
        let mut corrupt = saved.to_vec();
        corrupt[2 * WIRE as usize] ^= 1;
        raw.put(&path, corrupt.into()).await.unwrap();
        assert_eq!(
            store.get_range(&path, 0..12).await.unwrap().as_ref(),
            &body[..12]
        );
        assert!(store.get(&path).await.unwrap().bytes().await.is_err());
        let mut reordered = saved.to_vec();
        let (first, rest) = reordered.split_at_mut(WIRE as usize);
        first.swap_with_slice(&mut rest[..WIRE as usize]);
        for bytes in [
            reordered,
            saved[..2 * WIRE as usize].to_vec(),
            saved[..saved.len() - 1].to_vec(),
        ] {
            raw.put(&path, bytes.into()).await.unwrap();
            assert!(store.get(&path).await.unwrap().bytes().await.is_err());
        }
        raw.put(&path, "too short".into()).await.unwrap();
        assert!(store.get(&path).await.is_err());
    }

    #[tokio::test]
    async fn conditional_publish_rebinds_to_destination_and_never_replaces_winner() {
        let (raw, store) = stores();
        let staging = Path::from("db/staging");
        let manifest = Path::from("db/table/_versions/1.manifest");
        store.put(&staging, "first".into()).await.unwrap();
        let before = raw.get(&staging).await.unwrap().bytes().await.unwrap();
        store
            .rename_if_not_exists(&staging, &manifest)
            .await
            .unwrap();
        assert_ne!(
            before,
            raw.get(&manifest).await.unwrap().bytes().await.unwrap()
        );
        store.put(&staging, "second".into()).await.unwrap();
        let failure = store
            .rename_if_not_exists(&staging, &manifest)
            .await
            .unwrap_err();
        assert!(matches!(
            failure,
            Error::AlreadyExists { .. } | Error::Precondition { .. }
        ));
        assert_eq!(
            store.get(&manifest).await.unwrap().bytes().await.unwrap(),
            "first"
        );
        assert_eq!(
            store.get(&staging).await.unwrap().bytes().await.unwrap(),
            "second"
        );
    }

    #[derive(Debug, Default)]
    struct Recorder(Arc<std::sync::Mutex<Vec<usize>>>);

    #[async_trait::async_trait]
    impl MultipartUpload for Recorder {
        fn put_part(&mut self, data: PutPayload) -> UploadPart {
            self.0.lock().unwrap().push(data.content_length());
            Box::pin(async { Ok(()) })
        }

        async fn complete(&mut self) -> Result<PutResult> {
            Err(invalid())
        }

        async fn abort(&mut self) -> Result<()> {
            Ok(())
        }
    }

    #[tokio::test]
    async fn every_part_before_the_last_has_the_same_size() {
        let sizes = Arc::default();
        let wrapper = Wrapper::new("db".into(), Cipher::new(&[27; 32]).unwrap());
        let mut upload = Upload {
            inner: Box::new(Recorder(Arc::clone(&sizes))),
            encoder: Encoder::new(wrapper.file(&Path::from("db/data")).unwrap()),
            queued: Vec::new(),
        };
        // Lance itself sends larger parts as an object grows.
        for mib in [5, 5, 5, 10, 15, 3] {
            let part = Bytes::from(vec![0; mib << 20]);
            upload.put_part(part.into()).await.unwrap();
        }
        assert!(upload.complete().await.is_err());
        let sizes = sizes.lock().unwrap();
        let (last, parts) = sizes.split_last().unwrap();
        assert!(parts.len() == 4 && parts.iter().all(|size| *size == 10 << 20));
        assert!(*last <= 10 << 20);
    }

    #[tokio::test]
    async fn multipart_keeps_submission_order_and_abort_leaves_no_object() {
        let (_, store) = stores();
        let path = Path::from("db/data");
        let mut canceled = store.put_multipart(&path).await.unwrap();
        canceled.put_part("skip".into()).await.unwrap();
        canceled.abort().await.unwrap();
        assert!(store.head(&path).await.is_err());

        let mut upload = store.put_multipart(&path).await.unwrap();
        let mut pending = Vec::new();
        let mut expected = Vec::new();
        for (i, len) in [17, 5 * 1024 * 1024, 5 * 1024 * 1024 + 100, 0, 11]
            .into_iter()
            .enumerate()
        {
            let part = vec![i as u8; len];
            expected.extend_from_slice(&part);
            pending.push(upload.put_part(part.into()));
        }
        try_join_all(pending.into_iter().rev()).await.unwrap();
        upload.complete().await.unwrap();
        assert_eq!(
            store.get(&path).await.unwrap().bytes().await.unwrap(),
            expected
        );
    }
}
