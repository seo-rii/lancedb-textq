//! Key loading, authenticated encryption and the database-wide storage mode.
mod objects;

use std::{env, fs::File, io::Read, sync::Arc, time::SystemTime};

use anyhow::{Context, ensure};
use aws_lc_rs::aead::{AES_256_GCM_SIV, Aad, NONCE_LEN, Nonce, RandomizedNonceKey};
use bytes::Bytes;
use futures::{StreamExt, TryStreamExt};
use lance_io::{
    local::to_local_path,
    object_store::{
        ChainedWrappingObjectStore, ObjectStore, ObjectStoreParams, WrappingObjectStore,
    },
};
use object_store::{GetOptions, ObjectStore as _, PutMode, PutOptions, path::Path};
use tokio::sync::OnceCell;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::{
    error::{Error, Result},
    file_cache::{self, FileCache},
    lease::Lease,
};

const STORAGE_KEY: &str = "TEXTQ_ENCRYPTION_KEY";
const REDIS_KEY: &str = "TEXTQ_REDIS_ENCRYPTION_KEY";
type Key = Zeroizing<[u8; 32]>;

/// Optional, independent secrets for Lance objects and Redis results.
/// Keys are 32 bytes encoded as 64 hexadecimal characters. Keep them out of logs.
#[derive(Default)]
pub struct EncryptionConfig {
    storage: Option<Key>,
    redis: Option<Key>,
}

impl EncryptionConfig {
    pub fn new(storage: Option<&str>, redis: Option<&str>) -> anyhow::Result<Self> {
        Ok(Self {
            storage: storage
                .map(|s| parse_key(STORAGE_KEY, s.as_bytes()))
                .transpose()?,
            redis: redis
                .map(|s| parse_key(REDIS_KEY, s.as_bytes()))
                .transpose()?,
        })
    }

    /// Each variable can also be supplied via a mounted secret with a _FILE suffix.
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            storage: load_key(STORAGE_KEY)?,
            redis: load_key(REDIS_KEY)?,
        })
    }

    pub(crate) fn cache_key<'a>(&'a self, master: &'a str) -> &'a [u8] {
        self.redis
            .as_ref()
            .or(self.storage.as_ref())
            .map_or(master.as_bytes(), |key| key.as_slice())
    }
}

fn parse_key(name: &str, bytes: &[u8]) -> anyhow::Result<Key> {
    let mut key = Key::default();
    hex::decode_to_slice(bytes, key.as_mut_slice())
        .map_err(|_| anyhow::anyhow!("{name} must contain exactly 64 hexadecimal characters"))?;
    Ok(key)
}

fn load_key(name: &str) -> anyhow::Result<Option<Key>> {
    let file = env::var_os(format!("{name}_FILE"));
    match (env::var(name).map(Zeroizing::new), file) {
        (Err(env::VarError::NotPresent), None) => Ok(None),
        (Err(env::VarError::NotPresent), Some(path)) => read_key_file(name, &path).map(Some),
        (Ok(key), None) => parse_key(name, key.as_bytes()).map(Some),
        (Ok(_), Some(_)) => {
            anyhow::bail!("set only one of {name} and {name}_FILE")
        }
        (Err(_), _) => anyhow::bail!("invalid {name}"),
    }
}

fn read_key_file(name: &str, path: &std::ffi::OsStr) -> anyhow::Result<Key> {
    // At most 64 hex digits and a line ending, plus one byte to detect excess.
    let mut bytes = Zeroizing::new(Vec::with_capacity(67));
    File::open(path)
        .and_then(|file| file.take(67).read_to_end(&mut bytes))
        .with_context(|| format!("could not read {name}_FILE"))?;
    let value = bytes
        .strip_suffix(b"\r\n")
        .or_else(|| bytes.strip_suffix(b"\n"))
        .unwrap_or(&bytes);
    parse_key(name, value)
}

// AWS-LC generates a fresh nonce for each AEAD operation. The wire format is
// ciphertext || 16-byte tag || 12-byte nonce for objects, wrapped keys and Redis.
pub(crate) const OVERHEAD: usize = 16 + NONCE_LEN;

#[derive(Debug)]
pub(crate) struct Cipher(RandomizedNonceKey);

impl Cipher {
    fn new(key: &[u8]) -> anyhow::Result<Self> {
        RandomizedNonceKey::new(&AES_256_GCM_SIV, key)
            .map(Self)
            .map_err(|_| anyhow::anyhow!("could not initialize encryption"))
    }

    pub(crate) fn derive(domain: &'static str, secret: &[u8]) -> anyhow::Result<Self> {
        Self::new(Zeroizing::new(blake3::derive_key(domain, secret)).as_slice())
    }

    pub(crate) fn seal(&self, aad: &[u8], bytes: &mut Vec<u8>) -> Option<()> {
        let nonce = self
            .0
            .seal_in_place_append_tag(Aad::from(aad), bytes)
            .ok()?;
        bytes.extend_from_slice(nonce.as_ref());
        Some(())
    }

    pub(crate) fn open<'a>(&self, aad: &[u8], bytes: &'a mut [u8]) -> Option<&'a mut [u8]> {
        let (sealed, nonce) = bytes.split_at_mut(bytes.len().checked_sub(NONCE_LEN)?);
        let nonce = Nonce::try_assume_unique_for_key(nonce).ok()?;
        self.0.open_in_place(nonce, Aad::from(aad), sealed).ok()
    }
}

const MARKER: &str = ".textq-storage-v1";
const PLAIN: &[u8] = b"textq:plain:v1";
const ENCRYPTED: &[u8] = b"textq:encrypted:v1";

// Wrap a random per-database data key, binding all objects to this database
// while allowing the complete directory (including the marker) to be restored.
fn new_marker(wrapping: &Cipher) -> anyhow::Result<Bytes> {
    let mut key = Zeroizing::new(vec![0; 32]);
    aws_lc_rs::rand::fill(&mut key).map_err(|_| anyhow::anyhow!("data key generation failed"))?;
    wrapping
        .seal(ENCRYPTED, &mut key)
        .context("data key encryption failed")?;
    Ok([ENCRYPTED, key.as_slice()].concat().into())
}

fn unwrap_marker(wrapping: &Cipher, marker: &[u8]) -> anyhow::Result<Cipher> {
    ensure!(
        marker != PLAIN,
        "cannot enable encryption on a plaintext database, use a new empty TEXTQ_URI"
    );
    let wrapped = marker
        .strip_prefix(ENCRYPTED)
        .context("unrecognized TextQ storage marker")?;
    ensure!(
        wrapped.len() == 32 + OVERHEAD,
        "invalid TextQ storage marker length"
    );
    let mut bytes = Zeroizing::new(wrapped.to_vec());
    let key = wrapping
        .open(ENCRYPTED, &mut bytes)
        .context("incorrect TEXTQ_ENCRYPTION_KEY or damaged storage marker")?;
    Cipher::new(key)
}

// An XML/S3-compatible endpoint can accept a conditional PUT but silently
// replace the current manifest. Check using the same Lance storage stack.
async fn check_conditional_create(store: &ObjectStore, base: &Path) -> Result<()> {
    let path = base
        .clone()
        .join(format!(".textq-write-check-{}", Uuid::new_v4()));
    match store.put_if_absent(&path, "1".into()).await {
        Ok(()) => (),
        Err(
            object_store::Error::NotImplemented { .. } | object_store::Error::NotSupported { .. },
        ) => return Err(Error::unsafe_storage()),
        Err(e) => return Err(Error::internal(e)),
    }
    let second = store.put_if_absent(&path, "2".into()).await;
    store.delete(&path).await.map_err(Error::internal)?;
    match second {
        Err(
            object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. },
        ) => Ok(()),
        Ok(()) | Err(object_store::Error::NotSupported { .. }) => Err(Error::unsafe_storage()),
        Err(e) => Err(Error::internal(e)),
    }
}

pub(crate) struct Storage {
    raw: Arc<ObjectStore>,
    base: Path,
    wrapper: Option<Arc<dyn WrappingObjectStore>>,
    files: Option<Arc<FileCache>>,
    checked: OnceCell<()>,
    needs_plain_marker: bool,
}

impl Storage {
    pub async fn open(uri: &str, config: &EncryptionConfig) -> anyhow::Result<Self> {
        let (raw, base) = ObjectStore::from_uri(uri).await?;
        let mut storage = Self {
            raw,
            base,
            wrapper: None,
            files: None,
            checked: OnceCell::new(),
            needs_plain_marker: false,
        };
        let marker = storage.marker().await?;
        let Some(key) = &config.storage else {
            ensure!(
                marker.as_deref().is_none_or(|m| m == PLAIN),
                "encrypted or unknown TextQ storage, check TEXTQ_ENCRYPTION_KEY and the storage marker"
            );
            // Leave legacy and read-only stores untouched until the first write.
            storage.needs_plain_marker = marker.is_none();
            return Ok(storage);
        };

        let wrapping = Cipher::derive("lancedb-textq database key wrapping v1", key.as_slice())?;
        let marker = match marker {
            Some(existing) => existing,
            None => storage.initialize_marker(&wrapping).await?,
        };
        let cipher = unwrap_marker(&wrapping, &marker)?;
        storage.wrapper = Some(Arc::new(objects::Wrapper::new(
            storage.base.clone(),
            cipher,
        )));
        Ok(storage)
    }

    pub fn is_local(&self) -> bool {
        self.raw.is_local()
    }

    /// Keep parts of table files in memory, after decryption. Lance reads local files
    /// directly, but only without a wrapper, so leave those to the operating system.
    pub fn cache_files(&mut self, mib: u32) {
        if mib == 0 || self.is_local() {
            return;
        }
        let files = Arc::new(FileCache::new(self.base.clone(), mib));
        let cache: Arc<dyn WrappingObjectStore> = Arc::new(file_cache::Wrapper(files.clone()));
        let wrappers = self.wrapper.take().into_iter().chain([cache]).collect();
        self.wrapper = Some(Arc::new(ChainedWrappingObjectStore::new(wrappers)));
        self.files = Some(files);
    }

    pub fn files(&self) -> Option<&FileCache> {
        self.files.as_deref()
    }

    async fn initialize_marker(&self, wrapping: &Cipher) -> anyhow::Result<Bytes> {
        // An unmarked nonempty URI could hold plaintext or a damaged backup.
        // Ignore only conditional-write probes from simultaneous initializers.
        let mut entries = self.raw.inner.list(Some(&self.base));
        while let Some(entry) = entries.try_next().await? {
            let probe = entry.location.parent().unwrap_or_default() == self.base
                && entry
                    .location
                    .filename()
                    .and_then(|s| s.strip_prefix(".textq-write-check-"))
                    .is_some_and(|s| Uuid::parse_str(s).is_ok());
            if !probe {
                // Another process could have published the marker after our GET.
                return self.marker().await?.context(
                    "cannot enable encryption on a nonempty unmarked database, use a new empty TEXTQ_URI"
                );
            }
        }
        self.probe().await.map_err(|_| anyhow::anyhow!(
            "cannot safely initialize encrypted storage, check conditional create support and write access"
        ))?;
        let marker = self.claim(new_marker(wrapping)?).await?;
        self.checked.set(()).expect("new storage");
        Ok(marker)
    }

    async fn marker(&self) -> anyhow::Result<Option<Bytes>> {
        let result = self
            .raw
            .inner
            .get_opts(
                &self.base.clone().join(MARKER),
                GetOptions::default().with_range(Some(0..128)),
            )
            .await;
        match result {
            Ok(found) => Ok(Some(found.bytes().await?)),
            Err(object_store::Error::NotFound { .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    // Always verify the winner. Concurrent writers must agree on one mode and data key.
    async fn claim(&self, marker: Bytes) -> anyhow::Result<Bytes> {
        let opts = PutOptions {
            mode: PutMode::Create,
            ..Default::default()
        };
        match self
            .raw
            .inner
            .put_opts(&self.base.clone().join(MARKER), marker.clone().into(), opts)
            .await
        {
            Ok(_) => Ok(marker),
            Err(
                object_store::Error::AlreadyExists { .. }
                | object_store::Error::Precondition { .. },
            ) => self
                .marker()
                .await?
                .context("storage marker disappeared during initialization"),
            Err(e) => Err(e.into()),
        }
    }

    async fn probe(&self) -> Result<()> {
        if matches!(self.raw.scheme(), "gs" | "s3") {
            check_conditional_create(&self.raw, &self.base).await?;
        }
        Ok(())
    }

    pub async fn ping(&self) -> anyhow::Result<()> {
        if self.marker().await?.is_some() {
            return Ok(());
        }
        // A database can lack the marker until its first write. A bucket or folder that
        // does not exist lacks it, too, but cannot be listed.
        if self.is_local() {
            tokio::fs::metadata(to_local_path(&self.base)).await?;
        } else {
            self.raw
                .inner
                .list(Some(&self.base))
                .next()
                .await
                .transpose()?;
        }
        Ok(())
    }

    pub async fn writable(&self) -> Result<()> {
        self.checked
            .get_or_try_init(|| async {
                self.probe().await?;
                if self.needs_plain_marker {
                    let winner = self
                        .claim(Bytes::from_static(PLAIN))
                        .await
                        .map_err(Error::internal)?;
                    if winner != PLAIN {
                        return Err(Error::internal(
                            "TextQ storage mode changed, refusing plaintext writes",
                        ));
                    }
                }
                Ok(())
            })
            .await
            .copied()
    }

    pub async fn has_versions(&self, table: &str) -> Result<bool> {
        let versions = self.base.clone().join(table).join("_versions");
        let first = self.raw.inner.list(Some(&versions)).next().await;
        Ok(first.transpose().map_err(Error::internal)?.is_some())
    }

    /// Whether a table had a version at that time that was already replaced by then. This
    /// only lists the versions, unlike everything that Lance can tell about their age.
    pub async fn replaced_by(&self, table: &str, time: SystemTime) -> Result<bool> {
        let versions = self.base.clone().join(table).join("_versions");
        let mut found = self.raw.inner.list(Some(&versions));
        let mut older = 0;
        while let Some(version) = found.try_next().await.map_err(Error::internal)? {
            let manifest = version.location.extension() == Some("manifest");
            older += usize::from(manifest && SystemTime::from(version.last_modified) <= time);
        }
        Ok(older > 1)
    }

    /// Claim the maintenance of an index. The object is not encrypted and holds no data.
    pub async fn lease(&self, index: &str) -> Result<Option<Lease>> {
        let path = self.base.clone().join(format!(".textq-optimize-{index}"));
        Lease::claim(self.raw.clone(), path).await
    }

    pub fn params(&self) -> Option<ObjectStoreParams> {
        self.wrapper.as_ref().map(|wrapper| ObjectStoreParams {
            object_store_wrapper: Some(wrapper.clone()),
            ..Default::default()
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::pending;

    use super::*;
    use crate::profiles::SearchProfiles;

    #[test]
    fn validate_keys_and_apply_cache_precedence_without_logging_secrets() {
        assert_eq!(AES_256_GCM_SIV.tag_len() + NONCE_LEN, OVERHEAD);
        for value in ["", "abc", &"a".repeat(63), &"g".repeat(64), &"1".repeat(65)] {
            for result in [
                EncryptionConfig::new(Some(value), None),
                EncryptionConfig::new(None, Some(value)),
            ] {
                let Err(error) = result else {
                    panic!("invalid key accepted")
                };
                if value.len() >= 16 {
                    assert!(!error.to_string().contains(value));
                }
            }
        }
        let db = "Aa".repeat(32);
        let redis = "B4".repeat(32);
        for (storage, cache, expected) in [
            (None, None, b"master".as_slice()),
            (Some(db.as_str()), None, &[0xaa; 32]),
            (Some(db.as_str()), Some(redis.as_str()), &[0xb4; 32]),
            (None, Some(redis.as_str()), &[0xb4; 32]),
        ] {
            let config = EncryptionConfig::new(storage, cache).unwrap();
            assert_eq!(config.cache_key("master"), expected);
        }
    }

    #[test]
    fn secret_files_accept_only_a_single_hex_key_and_optional_line_ending() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let key = "de".repeat(32);
        let read = || read_key_file(STORAGE_KEY, file.path().as_os_str());
        assert!(read().is_err());
        for ending in ["", "\n", "\r\n"] {
            std::fs::write(file.path(), format!("{key}{ending}")).unwrap();
            assert_eq!(*read().unwrap(), [0xde; 32]);
        }
        for ending in [" ", "\n\n", "\r", "\r\nmore"] {
            std::fs::write(file.path(), format!("{key}{ending}")).unwrap();
            assert!(read().is_err());
        }
    }

    #[tokio::test]
    async fn read_independent_v1_backup_fixture() {
        // Fixed test inputs generated with Python blake3 and cryptography's AESGCMSIV.
        // A coordinated change to both encoder and decoder must not strand backups.
        use object_store::ObjectStoreExt;
        let marker = hex::decode(concat!(
            "74657874713a656e637279707465643a7631df7ca04c1ea5e4ed45df4498c6c4",
            "81d042bc48b6b5e28a990186ac1cb8a4a2d402e42af5c379780058488d8d9e6d",
            "e9ad010101010101010101010101",
        ))
        .unwrap();
        let frame = hex::decode(concat!(
            "9c6e91247fec90cf38ba20efa6a7978778a8fd6c523d89e529f11ada1bdc304c",
            "67020202020202020202020202",
        ))
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(MARKER), marker).unwrap();
        std::fs::create_dir(dir.path().join("table")).unwrap();
        std::fs::write(dir.path().join("table/data.lance"), frame).unwrap();
        let config = EncryptionConfig::new(Some(&"42".repeat(32)), None).unwrap();
        let db = Storage::open(dir.path().to_str().unwrap(), &config)
            .await
            .unwrap();
        let store = db.wrapper.unwrap().wrap("", db.raw.inner.clone());
        let path = db.base.join("table").join("data.lance");
        assert_eq!(
            store.get(&path).await.unwrap().bytes().await.unwrap(),
            "example v1 object"
        );
    }

    #[tokio::test]
    async fn all_persisted_lance_objects_authenticate_after_indexing() {
        use crate::store::Store;
        use object_store::ObjectStoreExt;
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap();
        let config = EncryptionConfig::new(Some(&"c0".repeat(32)), None).unwrap();
        let store = Store::connect(uri, &config, SearchProfiles::default(), 0)
            .await
            .unwrap();
        store
            .create(
                serde_json::from_value(json!({
                    "name": "articles",
                    "searchableAttributes": [
                        {"field": "body", "type": "fulltext"},
                        {"field": "title", "type": "substring"}
                    ]
                }))
                .unwrap(),
            )
            .await
            .unwrap();
        let index = store.writable("articles").await.unwrap();
        for version in 1..=2 {
            let doc = json!({"id": "entry", "_version": version, "title": "한글", "body": "test"});
            index
                .upsert(vec![serde_json::from_value(doc).unwrap()])
                .await
                .unwrap();
        }
        store.optimize(&index, None, pending()).await.unwrap();
        drop(index);
        drop(store);
        let db = Storage::open(uri, &config).await.unwrap();
        let wrapped = db.wrapper.as_ref().unwrap().wrap("", db.raw.inner.clone());
        let mut files = db.raw.inner.list(Some(&db.base));
        let mut count = 0;
        while let Some(file) = files.try_next().await.unwrap() {
            if file.location == db.base.clone().join(MARKER) {
                continue;
            }
            let body = wrapped
                .get(&file.location)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap();
            assert!(body.len() < file.size as usize);
            count += 1;
        }
        assert!(count >= 5);
    }

    #[tokio::test]
    async fn competing_initializers_must_use_the_same_mode_and_data_key() {
        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap();
        let plain = Storage::open(uri, &EncryptionConfig::default())
            .await
            .unwrap();
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
        let key = EncryptionConfig::new(Some(&"aa".repeat(32)), None).unwrap();
        let (a, b) = tokio::join!(Storage::open(uri, &key), Storage::open(uri, &key));
        let (a, b) = (a.unwrap(), b.unwrap());
        assert!(plain.writable().await.is_err());
        let path = a.base.clone().join("secret");
        let store = |s: &Storage| s.wrapper.as_ref().unwrap().wrap("", s.raw.inner.clone());
        use object_store::ObjectStoreExt;
        store(&a).put(&path, "private data".into()).await.unwrap();
        assert_eq!(
            store(&b).get(&path).await.unwrap().bytes().await.unwrap(),
            "private data"
        );
        let marker = dir.path().join(MARKER);
        let mut bytes = std::fs::read(&marker).unwrap();
        bytes[ENCRYPTED.len()] ^= 1;
        std::fs::write(&marker, &bytes).unwrap();
        assert!(Storage::open(uri, &key).await.is_err());
        assert!(
            Storage::open(uri, &EncryptionConfig::default())
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&marker).unwrap(), bytes);
        std::fs::remove_file(&marker).unwrap();
        assert!(Storage::open(uri, &key).await.is_err());
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn independent_databases_and_relocated_backups() {
        use object_store::ObjectStoreExt;
        let first = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let key = EncryptionConfig::new(Some(&"42".repeat(32)), None).unwrap();
        let open = async |path: &std::path::Path| {
            Storage::open(path.to_str().unwrap(), &key).await.unwrap()
        };
        let store = |s: &Storage| s.wrapper.as_ref().unwrap().wrap("", s.raw.inner.clone());
        let a = open(first.path()).await;
        let b = open(other.path()).await;
        let target = b.base.clone().join("test");
        store(&a)
            .put(&a.base.clone().join("test"), "data".into())
            .await
            .unwrap();
        std::fs::copy(first.path().join("test"), other.path().join("test")).unwrap();
        assert!(store(&b).get(&target).await.unwrap().bytes().await.is_err());
        std::fs::copy(first.path().join(MARKER), other.path().join(MARKER)).unwrap();
        let restored = open(other.path()).await;
        assert_eq!(
            store(&restored)
                .get(&target)
                .await
                .unwrap()
                .bytes()
                .await
                .unwrap(),
            "data"
        );
    }

    #[tokio::test]
    async fn storage_check_cleans_its_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (store, base) = ObjectStore::from_uri(dir.path().to_str().unwrap())
            .await
            .unwrap();
        check_conditional_create(&store, &base).await.unwrap();
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[tokio::test]
    async fn cached_file_parts_are_decrypted_and_local_files_are_not_cached() {
        use object_store::ObjectStoreExt;
        let config = EncryptionConfig::new(Some(&"42".repeat(32)), None).unwrap();
        let mut storage = Storage::open("memory:///db", &config).await.unwrap();
        storage.cache_files(1);
        let store = storage.wrapper.as_ref().unwrap();
        let store = store.wrap("", storage.raw.inner.clone());
        let path = storage
            .base
            .clone()
            .join("textq_a.lance")
            .join("data")
            .join("x.lance");
        store.put(&path, "graph theory".into()).await.unwrap();
        for _ in 0..2 {
            assert_eq!(store.get_range(&path, 6..12).await.unwrap(), "theory");
        }
        let reads = storage.files().unwrap().reads();
        assert_eq!(reads, [("memory", 1), ("storage", 1)]);
        let raw = storage.raw.inner.get(&path).await.unwrap();
        let raw = raw.bytes().await.unwrap();
        assert!(!raw.windows(6).any(|part| part == b"theory"));

        let dir = tempfile::tempdir().unwrap();
        let uri = dir.path().to_str().unwrap();
        for (uri, mib, cached) in [
            (uri, 1, false),
            ("memory:///db", 0, false),
            ("memory:///db", 1, true),
        ] {
            let mut storage = Storage::open(uri, &EncryptionConfig::default())
                .await
                .unwrap();
            storage.cache_files(mib);
            assert_eq!(storage.files().is_some(), cached, "{uri} {mib}");
            assert_eq!(storage.params().is_some(), cached, "{uri} {mib}");
        }
    }
}
