use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use arrow_array::{
    ArrayRef, BooleanArray, Int64Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use futures::TryStreamExt;
use lance_core::datatypes::LANCE_UNENFORCED_PRIMARY_KEY_POSITION;
use lancedb::{
    Connection, Table,
    index::{Index, IndexConfig, IndexType, scalar::FtsIndexBuilder},
    query::{ExecutableQuery, QueryBase, Select},
    table::OptimizeAction,
};
use serde_json::Value;
use tokio::sync::{Mutex, OnceCell, RwLock};

use crate::{
    encryption::{EncryptionConfig, Storage},
    error::{self, Error, Result},
    filter,
    model::{self, Attribute, Config, Document, Tokenizer, Tombstone, WriteStats},
    profiles::{Profile, SearchProfiles},
    text,
};

const CONFIG: &str = "textq.config.v1";
const DOC_KEY: &str = "doc_key";

// Lance retries row conflicts itself. A concurrent schema/index change can
// instead require planning the entire operation again on a fresh snapshot.
async fn retry_conflicts<T, F: Future<Output = lancedb::Result<T>>>(
    mut operation: impl FnMut() -> F,
) -> lancedb::Result<T> {
    for delay in [15, 40, 100, 250] {
        match operation().await {
            Err(e) if error::can_replan(&e) => {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            result => return result,
        }
    }
    operation().await
}

fn installed(current: &[IndexConfig], column: &str, index: &Index) -> bool {
    let expected = match index {
        Index::BTree(_) => IndexType::BTree,
        Index::NGram(_) => IndexType::NGram,
        Index::FTS(_) => IndexType::FTS,
        _ => return false,
    };
    current
        .iter()
        .any(|c| c.columns.len() == 1 && c.columns[0] == column && c.index_type == expected)
}

pub struct Store {
    db: Connection,
    profiles: SearchProfiles,
    open: RwLock<HashMap<String, Arc<Collection>>>,
    storage: Storage,
}

pub struct Collection {
    pub config: Config,
    pub profile: Arc<Profile>,
    table: Table,
    writer: Mutex<()>,
    keyed: OnceCell<()>,
    ready: OnceCell<()>,
}

impl Store {
    pub async fn connect(uri: &str, encryption: &EncryptionConfig) -> anyhow::Result<Self> {
        let db = lancedb::connect(uri)
            .read_consistency_interval(Duration::ZERO)
            .execute()
            .await?;
        Ok(Self {
            db,
            profiles: SearchProfiles::default(),
            open: RwLock::new(HashMap::new()),
            storage: Storage::open(uri, encryption).await?,
        })
    }

    pub fn with_profiles(mut self, profiles: SearchProfiles) -> Self {
        self.profiles = profiles;
        self
    }

    pub async fn create(&self, config: Config) -> Result<()> {
        config.validate()?;
        self.profiles.get(&config.name).encoder(&config)?;
        config.check_models()?;
        self.storage.writable().await?;
        // The creation handle has a first-version-only commit handler.
        // Normal readers and writers open the winner through get().
        self.db
            .create_empty_table(format!("textq_{}", config.name), schema(&config)?)
            .write_options(crate::create::options(self.db.uri(), self.storage.params()).await?)
            .execute()
            .await?;
        Ok(())
    }

    pub async fn writable(&self, name: &str) -> Result<Arc<Collection>> {
        let index = self.get(name).await?;
        self.storage.writable().await?;
        Ok(index)
    }

    pub async fn get(&self, name: &str) -> Result<Arc<Collection>> {
        model::check_index(name)?;
        if let Some(index) = self.open.read().await.get(name) {
            return Ok(index.clone());
        }
        let table = self
            .db
            .open_table(format!("textq_{name}"))
            .lance_read_params(lancedb::table::ReadParams {
                store_options: self.storage.params(),
                ..Default::default()
            })
            .execute()
            .await?;
        let schema = table.schema().await?;
        let serialized = schema
            .metadata()
            .get(CONFIG)
            .ok_or_else(|| Error::internal("missing TextQ schema metadata"))?;
        let config: Config = serde_json::from_str(serialized).map_err(Error::internal)?;
        if config.name != name {
            return Err(Error::internal(
                "index name does not match its configuration",
            ));
        }
        config.validate()?;
        config.check_models()?;
        let mut open = self.open.write().await;
        Ok(open
            .entry(name.to_owned())
            .or_insert_with(|| Arc::new(Collection::new(config, table, self.profiles.get(name))))
            .clone())
    }
}

enum TextColumn {
    Normal(usize),
    Compact(usize),
    Initials(usize),
    Body(usize, Tokenizer),
    Spelling,
}

impl TextColumn {
    fn name(&self) -> String {
        match self {
            Self::Normal(i) => format!("text{i}"),
            Self::Compact(i) => format!("compact{i}"),
            Self::Initials(i) => format!("initials{i}"),
            Self::Body(i, _) => format!("body{i}"),
            Self::Spelling => "spelling".into(),
        }
    }

    fn index(&self) -> Index {
        let tokenizer = match self {
            Self::Body(_, tokenizer) => *tokenizer,
            Self::Spelling => Tokenizer::Simple,
            _ => return Index::NGram(Default::default()),
        };
        Index::FTS(
            FtsIndexBuilder::default()
                .base_tokenizer(tokenizer.name().to_owned())
                .with_position(true)
                .stem(false)
                .remove_stop_words(false)
                .ascii_folding(false),
        )
    }
}

fn text_columns(config: &Config) -> Vec<TextColumn> {
    let mut columns = Vec::new();
    for (i, attr) in config.searchable_attributes.iter().enumerate() {
        match attr {
            Attribute::Substring {
                ignore_spaces,
                korean_initials,
                ..
            } => {
                columns.push(TextColumn::Normal(i));
                if *ignore_spaces {
                    columns.push(TextColumn::Compact(i));
                }
                if *korean_initials {
                    columns.push(TextColumn::Initials(i));
                }
            }
            Attribute::Fulltext { tokenizer, .. } => columns.push(TextColumn::Body(i, *tokenizer)),
        }
    }
    if config.has_substring() {
        columns.push(TextColumn::Spelling);
    }
    columns
}

fn schema(config: &Config) -> Result<SchemaRef> {
    let mut fields = vec![
        // Match the ON clause exactly. Lance only tracks new-key conflicts
        // across simultaneous merge_insert commits for a declared key.
        Field::new(DOC_KEY, DataType::Utf8, false).with_metadata(HashMap::from([(
            LANCE_UNENFORCED_PRIMARY_KEY_POSITION.to_owned(),
            "1".to_owned(),
        )])),
        Field::new("revision", DataType::Int64, false),
        Field::new("deleted", DataType::Boolean, false),
        Field::new("doc_public", DataType::Boolean, false),
        Field::new("doc_owner", DataType::Utf8, false),
        Field::new("doc_number", DataType::Utf8, false),
        Field::new("payload", DataType::Utf8, false),
        Field::new("sort_data", DataType::Utf8, false),
    ];
    fields.extend(
        text_columns(config)
            .iter()
            .map(|c| Field::new(c.name(), DataType::Utf8, false)),
    );
    fields.extend(filter::fields(&config.filterable_attributes));
    if let Some(vector) = &config.vector {
        fields.extend(vector.storage_fields());
    }
    let metadata = HashMap::from([(
        CONFIG.to_owned(),
        serde_json::to_string(config).map_err(Error::internal)?,
    )]);
    Ok(Arc::new(Schema::new_with_metadata(fields, metadata)))
}

struct Row {
    key: String,
    version: i64,
    document: Option<Document>,
}

impl Row {
    fn parse(doc: Document, config: &Config) -> Result<Self> {
        let key = model::identifier(
            doc.get(&config.primary_key)
                .ok_or_else(|| Error::bad("missing primary key"))?,
        )?;
        let version = doc
            .get("_version")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .ok_or_else(|| Error::bad("_version must be a positive 64-bit integer"))?;
        Ok(Self {
            key,
            version,
            document: Some(doc),
        })
    }
}

fn optional_id(doc: &Document, field: Option<&String>) -> Result<String> {
    match field.and_then(|f| doc.get(f)) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(v) => model::identifier(v),
    }
}

fn strings(values: Vec<String>) -> ArrayRef {
    Arc::new(StringArray::from_iter_values(values))
}

fn batch(config: &Config, mut rows: Vec<Row>) -> Result<RecordBatch> {
    let embeddings = config
        .vector
        .as_ref()
        .map(|vector| vector.take_columns(rows.iter_mut().map(|row| row.document.as_mut())))
        .transpose()?;
    let empty = Document::new();
    let docs: Vec<_> = rows
        .iter()
        .map(|r| r.document.as_ref().unwrap_or(&empty))
        .collect();
    let mut public = Vec::new();
    let mut owners = Vec::new();
    let mut numbers = Vec::new();
    let mut payloads = Vec::new();
    let mut sorts = Vec::new();
    let attributes = text_columns(config);
    let mut texts = vec![Vec::with_capacity(rows.len()); attributes.len()];
    for doc in &docs {
        let (visible, owner) = match &config.access {
            Some(access) => {
                let visible = match doc.get(&access.public_field) {
                    Some(Value::Bool(v)) => *v,
                    None | Some(Value::Null) => false,
                    _ => return Err(Error::bad("publicField must contain a boolean")),
                };
                (visible, optional_id(doc, access.owner_field.as_ref())?)
            }
            None => (true, String::new()),
        };
        public.push(visible);
        owners.push(owner);
        numbers.push(optional_id(doc, config.number_field.as_ref())?);
        payloads.push(serde_json::to_string(doc).map_err(Error::internal)?);
        let sort = filter::sort_values(&config.sortable_attributes, doc).map_err(Error::bad)?;
        sorts.push(serde_json::to_string(&sort).map_err(Error::internal)?);

        let mut normalized = Vec::new();
        let mut spelling = Vec::new();
        for attr in &config.searchable_attributes {
            let value = match doc.get(attr.field()) {
                Some(Value::String(s)) => text::normalize(s),
                Some(Value::Null) | None => String::new(),
                _ => return Err(Error::bad(format!("{} must be a string", attr.field()))),
            };
            if matches!(attr, Attribute::Substring { .. }) {
                spelling.push(value.clone());
            }
            normalized.push(value);
        }
        for (column, values) in attributes.iter().zip(&mut texts) {
            values.push(match column {
                TextColumn::Normal(i) | TextColumn::Body(i, _) => normalized[*i].clone(),
                TextColumn::Compact(i) => text::compact(&normalized[*i]),
                TextColumn::Initials(i) => text::initials(&normalized[*i]),
                TextColumn::Spelling => spelling.join(" "),
            });
        }
    }
    let mut arrays: Vec<ArrayRef> = vec![
        Arc::new(StringArray::from_iter_values(rows.iter().map(|r| &r.key))),
        Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.version))),
        Arc::new(BooleanArray::from(
            rows.iter()
                .map(|r| r.document.is_none())
                .collect::<Vec<_>>(),
        )),
        Arc::new(BooleanArray::from(public)),
        strings(owners),
        strings(numbers),
        strings(payloads),
        strings(sorts),
    ];
    arrays.extend(texts.into_iter().map(strings));
    arrays.extend(filter::columns(&config.filterable_attributes, &docs).map_err(Error::bad)?);
    if let Some(columns) = embeddings {
        arrays.extend(columns);
    }
    RecordBatch::try_new(schema(config)?, arrays).map_err(Error::internal)
}

impl Collection {
    fn new(config: Config, table: Table, profile: Arc<Profile>) -> Self {
        Self {
            config,
            profile,
            table,
            writer: Mutex::new(()),
            keyed: OnceCell::new(),
            ready: OnceCell::new(),
        }
    }

    fn indexes(&self) -> Vec<(String, Index)> {
        let mut indexes = vec![(DOC_KEY.into(), Index::BTree(Default::default()))];
        if self.config.number_field.is_some() {
            indexes.push(("doc_number".into(), Index::BTree(Default::default())));
        }
        indexes.extend(
            text_columns(&self.config)
                .into_iter()
                .map(|c| (c.name(), c.index())),
        );
        indexes
    }

    pub async fn snapshot(&self) -> Result<Table> {
        // Row IDs are only valid on the revision where we ranked them.
        if self.ready.initialized() {
            return Ok(self.table.checkout_current().await?);
        }
        // A concurrent first write may have committed data while it builds
        // the indexes. Readers must never switch to an unconfigured tokenizer.
        let _guard = self.writer.lock().await;
        let snapshot = self.table.checkout_current().await?;
        if snapshot.count_rows(None).await? != 0 {
            let current = snapshot.list_indices().await?;
            if self
                .indexes()
                .iter()
                .any(|(column, index)| !installed(&current, column, index))
            {
                return Err(Error::unavailable(
                    "index is initializing, retry or run optimize",
                ));
            }
            self.ready.get_or_init(|| async {}).await;
        }
        Ok(snapshot)
    }

    fn check_batch_size(len: usize) -> Result<()> {
        if !(1..=1000).contains(&len) {
            return Err(Error::bad("expected 1 to 1000 documents"));
        }
        Ok(())
    }

    pub async fn upsert(&self, docs: Vec<Document>) -> Result<WriteStats> {
        Self::check_batch_size(docs.len())?;
        let rows: Vec<_> = docs
            .into_iter()
            .map(|doc| Row::parse(doc, &self.config))
            .collect::<Result<_>>()?;
        self.merge(rows).await
    }

    pub async fn delete(&self, key: String, version: i64) -> Result<WriteStats> {
        self.delete_many(vec![Tombstone { id: key, version }]).await
    }

    pub async fn delete_many(&self, docs: Vec<Tombstone>) -> Result<WriteStats> {
        Self::check_batch_size(docs.len())?;
        let mut rows = Vec::with_capacity(docs.len());
        for Tombstone { id, version } in docs {
            model::check_id(&id)?;
            if version <= 0 {
                return Err(Error::bad("version must be positive"));
            }
            // Retain the revision even for a delete that arrived before its insert.
            rows.push(Row {
                key: id,
                version,
                document: None,
            });
        }
        self.merge(rows).await
    }

    async fn has_document_key(&self) -> Result<bool> {
        let table = self
            .table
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
                let snapshot = self.table.checkout_current().await?;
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
                if let Err(e) = self.table.set_unenforced_primary_key([DOC_KEY]).await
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
        if rows.iter().map(|r| &r.key).collect::<HashSet<_>>().len() != rows.len() {
            return Err(Error::bad("duplicate primary keys in batch"));
        }
        let total = rows.len() as u64;
        let upsert = rows.iter().any(|row| row.document.is_some());
        let mut batch = batch(&self.config, rows)?;
        if upsert && let Some(encoder) = self.profile.encoder(&self.config)? {
            // Only fully validated documents reach the provider. Don't hold the
            // writer lock while waiting for it. The merge below still arbitrates versions.
            Box::pin(encoder.complete(&self.table, &self.config, &mut batch)).await?;
        }
        let _guard = self.writer.lock().await;
        self.ensure_document_key().await?;
        let stats = retry_conflicts(|| {
            let reader =
                RecordBatchIterator::new(std::iter::once(Ok(batch.clone())), batch.schema());
            let mut merge = self.table.merge_insert(&[DOC_KEY]);
            merge
                .when_matched_update_all(Some("source.revision > target.revision".into()))
                .when_not_matched_insert_all();
            merge.execute(Box::new(reader))
        })
        .await?;
        self.ensure_indexes().await?;
        let applied = stats.num_inserted_rows + stats.num_updated_rows;
        Ok(WriteStats {
            applied,
            ignored: total.saturating_sub(applied),
        })
    }

    // Build once on the first nonempty write. Retries can finish a partial build.
    async fn ensure_indexes(&self) -> Result<()> {
        self.ready
            .get_or_try_init(|| async {
                let mut current = self.table.list_indices().await?;
                for (column, index) in self.indexes() {
                    if installed(&current, &column, &index) {
                        continue;
                    }
                    let result = retry_conflicts(|| {
                        self.table
                            .create_index(&[column.as_str()], index.clone())
                            .replace(false)
                            .execute()
                    })
                    .await;
                    if let Err(e) = result {
                        // A peer can finish any of the remaining indexes while
                        // this process builds one. Confirm the type before reuse.
                        current = self.table.list_indices().await?;
                        if !installed(&current, &column, &index) {
                            return Err(e.into());
                        }
                    }
                }
                Ok::<(), Error>(())
            })
            .await?;
        Ok(())
    }

    pub async fn optimize(&self) -> Result<()> {
        let _guard = self.writer.lock().await;
        if self.table.count_rows(None).await? != 0 {
            self.ensure_document_key().await?;
            self.ensure_indexes().await?;
            retry_conflicts(|| {
                self.table.optimize(OptimizeAction::Compact {
                    options: Default::default(),
                    remap_options: None,
                })
            })
            .await?;
            retry_conflicts(|| {
                self.table
                    .optimize(OptimizeAction::Index(Default::default()))
            })
            .await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{http::StatusCode, response::IntoResponse};
    use serde_json::json;
    use tempfile::TempDir;

    async fn legacy_table(dir: &TempDir, count: usize) -> Arc<Collection> {
        let store = Store::connect(dir.path().to_str().unwrap(), &EncryptionConfig::default())
            .await
            .unwrap();
        let config = serde_json::from_value(json!({
            "name":"items", "searchableAttributes":[{"field":"body","type":"fulltext"}]
        }))
        .unwrap();
        // Old versions wrote unkeyed schemas, including for tombstones.
        let rows = (0..count)
            .map(|_| Row {
                key: "deleted".into(),
                version: 5,
                document: None,
            })
            .collect::<Vec<_>>();
        let data = batch(&config, rows).unwrap();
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
        let peer = Store::connect(dir.path().to_str().unwrap(), &EncryptionConfig::default())
            .await
            .unwrap();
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
    async fn retries_only_replannable_conflicts() {
        let mut calls = 0;
        retry_conflicts(|| {
            calls += 1;
            std::future::ready(if calls == 1 {
                Err(lance_core::Error::retryable_commit_conflict_source(1, "race".into()).into())
            } else {
                Ok(())
            })
        })
        .await
        .unwrap();
        assert_eq!(calls, 2);

        let mut calls = 0;
        let exhausted = retry_conflicts(|| {
            calls += 1;
            std::future::ready(Err::<(), _>(
                lance_core::Error::too_much_write_contention("busy").into(),
            ))
        })
        .await
        .unwrap_err();
        assert_eq!(calls, 1);
        let response = Error::from(exhausted).into_response();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(response.headers()["retry-after"], "1");
    }
}
