//! A racing CREATE must never replace a table another process just published.

use std::sync::Arc;

use lance_io::object_store::{ObjectStore, ObjectStoreParams};
use lance_table::{
    format::{IndexMetadata, Manifest, Transaction},
    io::commit::{
        CommitError, CommitHandler, ManifestLocation, ManifestNamingScheme, ManifestWriter,
        commit_handler_from_url,
    },
};
use lancedb::table::WriteOptions;
use object_store::path::Path;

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
