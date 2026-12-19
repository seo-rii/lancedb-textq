use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
    time::Duration,
};

use arrow_array::{
    ArrayRef, BooleanArray, Int64Array, RecordBatch, RecordBatchIterator, StringArray,
};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use lancedb::{
    Connection, Table,
    index::{Index, scalar::FtsIndexBuilder},
    table::OptimizeAction,
};
use serde_json::Value;
use tokio::sync::{Mutex, OnceCell, RwLock};

use crate::{
    error::{Error, Result},
    filter,
    model::{self, Attribute, Config, Document, Tokenizer, WriteStats},
    text,
};

const CONFIG: &str = "textq.config.v1";

pub struct Store {
    db: Connection,
    open: RwLock<HashMap<String, Arc<Collection>>>,
}

pub struct Collection {
    pub config: Config,
    table: Table,
    writer: Mutex<()>,
    ready: OnceCell<()>,
}

impl Store {
    pub async fn connect(uri: &str) -> anyhow::Result<Self> {
        let db = lancedb::connect(uri)
            .read_consistency_interval(Duration::ZERO)
            .execute()
            .await?;
        Ok(Self {
            db,
            open: RwLock::new(HashMap::new()),
        })
    }

    pub async fn create(&self, config: Config) -> Result<()> {
        config.validate()?;
        config.check_models()?;
        let name = config.name.clone();
        let table = self
            .db
            .create_empty_table(format!("textq_{name}"), schema(&config)?)
            .execute()
            .await?;
        let collection = Arc::new(Collection::new(config, table));
        self.open.write().await.insert(name, collection);
        Ok(())
    }

    pub async fn get(&self, name: &str) -> Result<Arc<Collection>> {
        model::check_index(name)?;
        if let Some(index) = self.open.read().await.get(name) {
            return Ok(index.clone());
        }
        let table = self
            .db
            .open_table(format!("textq_{name}"))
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
            .or_insert_with(|| Arc::new(Collection::new(config, table)))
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
        Field::new("doc_key", DataType::Utf8, false),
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

fn batch(config: &Config, rows: &[Row]) -> Result<RecordBatch> {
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
    RecordBatch::try_new(schema(config)?, arrays).map_err(Error::internal)
}

impl Collection {
    fn new(config: Config, table: Table) -> Self {
        Self {
            config,
            table,
            writer: Mutex::new(()),
            ready: OnceCell::new(),
        }
    }

    fn indexes(&self) -> Vec<(String, Index)> {
        let mut indexes = vec![("doc_key".into(), Index::BTree(Default::default()))];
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
                .any(|(column, _)| !current.iter().any(|c| c.columns.first() == Some(column)))
            {
                return Err(Error::unavailable(
                    "index is initializing, retry or run optimize",
                ));
            }
            self.ready.get_or_init(|| async {}).await;
        }
        Ok(snapshot)
    }

    pub async fn upsert(&self, docs: Vec<Document>) -> Result<WriteStats> {
        if !(1..=1000).contains(&docs.len()) {
            return Err(Error::bad("expected 1 to 1000 documents"));
        }
        let rows: Vec<_> = docs
            .into_iter()
            .map(|doc| Row::parse(doc, &self.config))
            .collect::<Result<_>>()?;
        if rows.iter().map(|r| &r.key).collect::<HashSet<_>>().len() != rows.len() {
            return Err(Error::bad("duplicate primary keys in batch"));
        }
        self.merge(rows).await
    }

    pub async fn delete(&self, key: String, version: i64) -> Result<WriteStats> {
        model::check_id(&key)?;
        if version <= 0 {
            return Err(Error::bad("version must be positive"));
        }
        // Keep the revision even for a delete that arrived before its insert.
        self.merge(vec![Row {
            key,
            version,
            document: None,
        }])
        .await
    }

    async fn merge(&self, rows: Vec<Row>) -> Result<WriteStats> {
        let total = rows.len() as u64;
        let batch = batch(&self.config, &rows)?;
        let schema = batch.schema();
        let reader = RecordBatchIterator::new(std::iter::once(Ok(batch)), schema);
        let _guard = self.writer.lock().await;
        let mut merge = self.table.merge_insert(&["doc_key"]);
        merge
            .when_matched_update_all(Some("source.revision > target.revision".into()))
            .when_not_matched_insert_all();
        let stats = merge.execute(Box::new(reader)).await?;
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
                let current = self.table.list_indices().await?;
                for (column, index) in self.indexes() {
                    if !current.iter().any(|c| c.columns.first() == Some(&column)) {
                        self.table
                            .create_index(&[column.as_str()], index)
                            .replace(false)
                            .execute()
                            .await?;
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
            self.ensure_indexes().await?;
            self.table
                .optimize(OptimizeAction::Compact {
                    options: Default::default(),
                    remap_options: None,
                })
                .await?;
            self.table
                .optimize(OptimizeAction::Index(Default::default()))
                .await?;
        }
        Ok(())
    }
}
