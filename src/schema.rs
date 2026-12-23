//! The generated table layout: which columns an index stores and how to fill them.
use std::{collections::HashMap, sync::Arc};

use arrow_array::{ArrayRef, BooleanArray, Int64Array, RecordBatch, StringArray};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use lance_core::datatypes::LANCE_UNENFORCED_PRIMARY_KEY_POSITION;
use lancedb::index::Index;
use serde_json::Value;

use crate::{
    columns,
    document::{self, Body, Fields, Row},
    error::{Error, Result},
    filter,
    model::{self, Attribute, Config, Tokenizer},
    text,
};

pub(crate) const CONFIG: &str = "textq.config.v1";
const FORMAT: &str = "textq.format";
const ID: &str = "textq.id";

/// How an index encodes its generated columns. It is fixed at creation and kept
/// beside the configuration, never inside it, so GET still returns what was sent.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Format {
    /// Tables without a marker.
    V1,
    /// Decimal filters and sorts, and full-width ASCII folding.
    #[default]
    V2,
}

impl Format {
    pub const CURRENT: Self = Self::V2;

    pub fn number(self) -> u8 {
        match self {
            Self::V1 => 1,
            Self::V2 => 2,
        }
    }

    pub fn decimals(self) -> bool {
        self != Self::V1
    }

    pub fn normalize(self, s: &str) -> String {
        match self {
            Self::V1 => text::normalize(s),
            Self::V2 => text::normalize(&text::fold_width(s)),
        }
    }

    fn read(metadata: &HashMap<String, String>) -> Result<Self> {
        match metadata.get(FORMAT).map(String::as_str) {
            None => Ok(Self::V1),
            Some("2") => Ok(Self::V2),
            Some(_) => Err(Error::internal("index was created by a newer TextQ")),
        }
    }
}

/// Restore the configuration from a stored table.
pub(crate) fn configuration(metadata: &HashMap<String, String>) -> Result<Config> {
    let serialized = metadata
        .get(CONFIG)
        .ok_or_else(|| Error::internal("missing TextQ schema metadata"))?;
    let mut config: Config = serde_json::from_str(serialized).map_err(Error::internal)?;
    config.format = Format::read(metadata)?;
    Ok(config)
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
            Self::Normal(i) => columns::text(*i),
            Self::Compact(i) => columns::compact(*i),
            Self::Initials(i) => columns::initials(*i),
            Self::Body(i, _) => columns::body(*i),
            Self::Spelling => columns::SPELLING.into(),
        }
    }

    fn index(&self) -> Index {
        match self {
            Self::Body(_, tokenizer) => Index::FTS(text::analyzer(*tokenizer)),
            Self::Spelling => Index::FTS(text::analyzer(Tokenizer::Simple)),
            _ => Index::NGram(Default::default()),
        }
    }

    // `normalized` has one entry per searchable attribute.
    fn value(&self, config: &Config, normalized: &[String]) -> String {
        match self {
            Self::Normal(i) | Self::Body(i, _) => normalized[*i].clone(),
            Self::Compact(i) => text::compact(&normalized[*i]),
            Self::Initials(i) => text::initials(&normalized[*i]),
            Self::Spelling => config
                .searchable_attributes
                .iter()
                .zip(normalized)
                .filter(|(a, _)| matches!(a, Attribute::Substring { .. }))
                .map(|(_, value)| value.as_str())
                .collect::<Vec<_>>()
                .join(" "),
        }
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

/// Built once per open index and reused for every batch.
pub(crate) struct Layout {
    pub schema: SchemaRef,
    text: Vec<TextColumn>,
}

impl Layout {
    pub fn new(config: &Config) -> Result<Self> {
        let text = text_columns(config);
        let mut fields = vec![
            // Match the ON clause exactly. Lance only tracks new-key conflicts
            // across simultaneous merge_insert commits for a declared key.
            Field::new(columns::DOC_KEY, DataType::Utf8, false).with_metadata(HashMap::from([(
                LANCE_UNENFORCED_PRIMARY_KEY_POSITION.to_owned(),
                "1".to_owned(),
            )])),
            Field::new(columns::REVISION, DataType::Int64, false),
            Field::new(columns::DELETED, DataType::Boolean, false),
            Field::new(columns::PUBLIC, DataType::Boolean, false),
            Field::new(columns::OWNER, DataType::Utf8, false),
            Field::new(columns::NUMBER, DataType::Utf8, false),
            Field::new(columns::PAYLOAD, DataType::Utf8, false),
            Field::new(columns::SORT, DataType::Utf8, false),
        ];
        fields.extend(
            text.iter()
                .map(|c| Field::new(c.name(), DataType::Utf8, false)),
        );
        fields.extend(filter::fields(&config.filterable_attributes, config.format));
        if let Some(vector) = &config.vector {
            fields.extend(vector.storage_fields());
        }
        let mut metadata = HashMap::from([(
            CONFIG.to_owned(),
            serde_json::to_string(config).map_err(Error::internal)?,
        )]);
        if config.format != Format::V1 {
            metadata.insert(FORMAT.to_owned(), config.format.number().to_string());
        }
        Ok(Self {
            schema: Arc::new(Schema::new_with_metadata(fields, metadata)),
            text,
        })
    }

    /// The schema for a new table. Its random ID distinguishes the table from a later
    /// one with the same name and settings.
    pub fn unique(&self) -> SchemaRef {
        let mut metadata = self.schema.metadata().clone();
        metadata.insert(ID.to_owned(), uuid::Uuid::new_v4().to_string());
        Arc::new(self.schema.as_ref().clone().with_metadata(metadata))
    }

    /// Every index that must exist before a nonempty table can be searched.
    pub fn indexes(&self, config: &Config) -> Vec<(String, Index)> {
        let mut indexes = vec![(columns::DOC_KEY.into(), Index::BTree(Default::default()))];
        if config.number_field.is_some() {
            indexes.push((columns::NUMBER.into(), Index::BTree(Default::default())));
        }
        indexes.extend(self.text.iter().map(|c| (c.name(), c.index())));
        indexes
    }

    /// Indexes that only speed up filters. A search never waits for them, and tables
    /// from earlier versions have none until `optimize` builds them.
    pub fn filter_indexes(&self, config: &Config) -> Vec<(String, Index)> {
        // Almost every row passes, but reading one bitmap beats reading a column.
        let mut indexes = vec![(columns::DELETED.into(), Index::Bitmap(Default::default()))];
        if let Some(access) = &config.access {
            indexes.push((columns::PUBLIC.into(), Index::Bitmap(Default::default())));
            if access.owner_field.is_some() {
                indexes.push((columns::OWNER.into(), Index::BTree(Default::default())));
            }
        }
        for i in 0..config.filterable_attributes.len() {
            indexes.push((columns::labels(i), Index::LabelList(Default::default())));
            // A range tests both number columns. Lance ignores an index on just one.
            indexes.push((columns::integer(i), Index::BTree(Default::default())));
            if config.format.decimals() {
                indexes.push((columns::decimal(i), Index::BTree(Default::default())));
            }
        }
        indexes
    }

    pub fn batch(&self, config: &Config, rows: &[Row]) -> Result<RecordBatch> {
        let empty = Fields::new();
        let docs: Vec<_> = rows
            .iter()
            .map(|r| r.body.as_ref().map_or(&empty, |b| &b.fields))
            .collect();
        let mut public = Vec::with_capacity(rows.len());
        let mut owners = Vec::with_capacity(rows.len());
        let mut numbers = Vec::with_capacity(rows.len());
        let mut sorts = Vec::with_capacity(rows.len());
        let mut texts = vec![Vec::with_capacity(rows.len()); self.text.len()];
        for (i, doc) in docs.iter().enumerate() {
            let within = |e: Error| e.within(document::at(i));
            let (visible, owner) = access(config, doc).map_err(within)?;
            public.push(visible);
            owners.push(owner);
            numbers.push(optional_id(doc, config.number_field.as_ref()).map_err(within)?);
            let sort = filter::sort_values(&config.sortable_attributes, doc, config.format)
                .map_err(|e| within(Error::bad(e)))?;
            sorts.push(serde_json::to_string(&sort).map_err(Error::internal)?);
            let normalized = config
                .searchable_attributes
                .iter()
                .map(|attr| match doc.get(attr.field()) {
                    Some(Value::String(s)) => Ok(config.format.normalize(s)),
                    Some(Value::Null) | None => Ok(String::new()),
                    _ => Err(Error::bad(format!("{} must be a string", attr.field()))),
                })
                .collect::<Result<Vec<_>>>()
                .map_err(within)?;
            for (column, values) in self.text.iter().zip(&mut texts) {
                values.push(column.value(config, &normalized));
            }
        }
        let payload = |row: &Row| {
            row.body
                .as_ref()
                .map_or_else(|| "{}".to_owned(), |b: &Body| b.payload.clone())
        };
        let mut arrays: Vec<ArrayRef> = vec![
            Arc::new(StringArray::from_iter_values(rows.iter().map(|r| &r.key))),
            Arc::new(Int64Array::from_iter_values(rows.iter().map(|r| r.version))),
            Arc::new(BooleanArray::from_iter(
                rows.iter().map(|r| Some(r.body.is_none())),
            )),
            Arc::new(BooleanArray::from(public)),
            Arc::new(StringArray::from(owners)),
            Arc::new(StringArray::from(numbers)),
            Arc::new(StringArray::from_iter_values(rows.iter().map(payload))),
            Arc::new(StringArray::from(sorts)),
        ];
        arrays.extend(
            texts
                .into_iter()
                .map(|values| Arc::new(StringArray::from(values)) as ArrayRef),
        );
        arrays.extend(
            filter::arrays(&config.filterable_attributes, &docs, config.format)
                .map_err(|(i, message)| Error::bad(message).within(document::at(i)))?,
        );
        if let Some(vector) = &config.vector {
            arrays.extend(vector.arrays(&docs)?);
        }
        RecordBatch::try_new(self.schema.clone(), arrays).map_err(Error::internal)
    }
}

fn access(config: &Config, doc: &Fields) -> Result<(bool, String)> {
    let Some(access) = &config.access else {
        return Ok((true, String::new()));
    };
    let visible = match doc.get(&access.public_field) {
        Some(Value::Bool(v)) => *v,
        None | Some(Value::Null) => false,
        _ => return Err(Error::bad("publicField must contain a boolean")),
    };
    Ok((visible, optional_id(doc, access.owner_field.as_ref())?))
}

fn optional_id(doc: &Fields, field: Option<&String>) -> Result<String> {
    match field.and_then(|f| doc.get(f)) {
        None | Some(Value::Null) => Ok(String::new()),
        Some(v) => model::identifier(v),
    }
}
