//! Never mix two tables that share a name. Other processes can create, drop and recreate
//! an index at any time, and Lance tells its tables apart by nothing but the path.

use std::{
    sync::{Arc, Mutex, PoisonError},
    time::{Duration, Instant},
};

use lance_io::object_store::{ObjectStore, ObjectStoreParams};
use lance_table::{
    format::{IndexMetadata, Manifest, Transaction},
    io::{
        commit::{
            CommitError, CommitHandler, ManifestLocation, ManifestNamingScheme, ManifestWriter,
            commit_handler_from_url,
        },
        manifest::read_manifest,
    },
};
use lancedb::table::WriteOptions;
use object_store::{ObjectStoreExt, path::Path};

/// An answer from storage that took longer can be outdated.
const FRESH: Duration = Duration::from_secs(2);

pub async fn options(
    uri: &str,
    storage: Option<ObjectStoreParams>,
) -> lancedb::Result<WriteOptions> {
    let inner = commit_handler_from_url(uri, &None).await?;
    let mut options = WriteOptions::default();
    let params = options.lance_write_params.get_or_insert_default();
    params.store_params = storage;
    params.commit_handler = Some(Arc::new(CreateOnly(inner)));
    Ok(options)
}

/// A racing CREATE must never replace a table another process just published.
#[derive(Debug)]
struct CreateOnly(Arc<dyn CommitHandler>);

#[async_trait::async_trait]
impl CommitHandler for CreateOnly {
    fn is_version_not_found_definitive(&self) -> bool {
        self.0.is_version_not_found_definitive()
    }

    fn propagate_commit_error_after_success(&self) -> bool {
        self.0.propagate_commit_error_after_success()
    }

    async fn commit(
        &self,
        manifest: &mut Manifest,
        indices: Option<Vec<IndexMetadata>>,
        base_path: &Path,
        store: &ObjectStore,
        writer: ManifestWriter,
        scheme: ManifestNamingScheme,
        transaction: Option<Transaction>,
    ) -> Result<ManifestLocation, CommitError> {
        // Lance 15 represents a create as an Overwrite. If another process
        // wins between the initial existence check and commit, Lance can
        // rebase that operation onto the new table as version 2 or later.
        if manifest.version != 1 {
            return Err(lance_core::Error::dataset_already_exists(base_path.to_string()).into());
        }
        self.0
            .commit(
                manifest,
                indices,
                base_path,
                store,
                writer,
                scheme,
                transaction,
            )
            .await
    }
}

/// Commit only on top of the table that was opened. A server can lose its CPU for minutes
/// during an optimization. If the index is dropped and recreated meanwhile, Lance would
/// put the next version of the old table on top of the new one.
#[derive(Debug)]
pub(crate) struct SameTable {
    inner: Arc<dyn CommitHandler>,
    /// The manifest that last turned out to belong to this table.
    known: Mutex<Option<(Path, String)>>,
}

impl SameTable {
    pub async fn new(uri: &str) -> lancedb::Result<Arc<Self>> {
        Ok(Arc::new(Self {
            inner: commit_handler_from_url(uri, &None).await?,
            known: Mutex::default(),
        }))
    }

    /// Remember a manifest of this table, so that the next commit need not read it.
    pub fn confirm(&self, manifest: &ManifestLocation) {
        if let Some(tag) = &manifest.e_tag {
            let known = Some((manifest.path.clone(), tag.clone()));
            *self.known.lock().unwrap_or_else(PoisonError::into_inner) = known;
        }
    }

    fn is_known(&self, path: &Path, tag: &str) -> bool {
        let known = self.known.lock().unwrap_or_else(PoisonError::into_inner);
        known
            .as_ref()
            .is_some_and(|known| known.0 == *path && known.1 == tag)
    }

    /// Whether storage still holds the version before this one, from the same table.
    async fn follows(
        &self,
        manifest: &Manifest,
        base: &Path,
        store: &ObjectStore,
        scheme: ManifestNamingScheme,
    ) -> lance_core::Result<bool> {
        let version = manifest.version - 1;
        let path = scheme.manifest_path(base, version);
        let found = match store.inner.head(&path).await {
            Ok(found) => found,
            Err(object_store::Error::NotFound { .. }) => return Ok(false),
            Err(e) => return Err(e.into()),
        };
        if found.e_tag.is_some_and(|tag| self.is_known(&path, &tag)) {
            return Ok(true);
        }
        let previous = match read_manifest(store, &path, Some(found.size)).await {
            Ok(previous) => previous,
            Err(e) if e.is_not_found() => return Ok(false),
            Err(e) => return Err(e),
        };
        // The configuration in there never changes and has a unique ID.
        Ok(previous.schema.metadata == manifest.schema.metadata)
    }
}

#[async_trait::async_trait]
impl CommitHandler for SameTable {
    fn is_version_not_found_definitive(&self) -> bool {
        self.inner.is_version_not_found_definitive()
    }

    fn propagate_commit_error_after_success(&self) -> bool {
        self.inner.propagate_commit_error_after_success()
    }

    async fn commit(
        &self,
        manifest: &mut Manifest,
        indices: Option<Vec<IndexMetadata>>,
        base_path: &Path,
        store: &ObjectStore,
        writer: ManifestWriter,
        scheme: ManifestNamingScheme,
        transaction: Option<Transaction>,
    ) -> Result<ManifestLocation, CommitError> {
        for _ in 0..3 {
            let asked = Instant::now();
            if !self.follows(manifest, base_path, store, scheme).await? {
                let reason = "the table was dropped or replaced".into();
                let error = lance_core::Error::dataset_not_found(base_path.to_string(), reason);
                return Err(error.into());
            }
            // Platforms suspend a process while it waits. Ask again after a long wait.
            if asked.elapsed() < FRESH {
                break;
            }
        }
        let committed = self
            .inner
            .commit(
                manifest,
                indices,
                base_path,
                store,
                writer,
                scheme,
                transaction,
            )
            .await?;
        self.confirm(&committed);
        Ok(committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{Int64Array, RecordBatch};

    #[tokio::test]
    async fn late_create_cannot_commit_an_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let db = lancedb::connect(dir.path().to_str().unwrap())
            .execute()
            .await
            .unwrap();
        let data = RecordBatch::try_from_iter([(
            "id",
            Arc::new(Int64Array::from(vec![1])) as arrow_array::ArrayRef,
        )])
        .unwrap();
        let schema = data.schema();
        db.create_table("items", data).execute().await.unwrap();

        // Keep the outer LanceDB operation in Create mode and force Lance's
        // internal Overwrite transaction, as happens after a stale preflight.
        let mut late = options(db.uri(), None).await.unwrap();
        late.lance_write_params.as_mut().unwrap().mode = "overwrite".try_into().unwrap();
        let result = db
            .create_empty_table("items", schema)
            .write_options(late)
            .execute()
            .await;
        assert!(
            matches!(result, Err(lancedb::Error::TableAlreadyExists { .. })),
            "{result:?}"
        );
        let table = db.open_table("items").execute().await.unwrap();
        assert_eq!(table.version().await.unwrap(), 1);
        assert_eq!(table.count_rows(None).await.unwrap(), 1);
    }
}
