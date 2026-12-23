use std::collections::HashSet;

use serde::{Deserialize, Deserializer, Serialize, de::Error as _};
use serde_json::{Map, Value, value::RawValue};

use crate::{
    document::RawDocument,
    error::{Error, Result},
    facets::FacetResults,
    filter::Filter,
    query::{Query, provided},
    schema::Format,
    search::hybrid::{Natural, Semantic},
    text,
    vector::VectorConfig,
};

pub(crate) const MAX_BATCH: usize = 1000;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Config {
    pub name: String,
    #[serde(default = "default_key")]
    pub primary_key: String,
    pub number_field: Option<String>,
    pub searchable_attributes: Vec<Attribute>,
    #[serde(default)]
    pub filterable_attributes: Vec<String>,
    #[serde(default)]
    pub sortable_attributes: Vec<String>,
    pub access: Option<Access>,
    #[serde(
        default,
        deserialize_with = "provided",
        skip_serializing_if = "Option::is_none"
    )]
    pub vector: Option<VectorConfig>,
    /// Stored beside this configuration. A client can neither set nor see it.
    #[serde(skip)]
    pub(crate) format: Format,
}

fn default_key() -> String {
    "id".into()
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Access {
    pub public_field: String,
    pub owner_field: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(
    tag = "type",
    rename_all = "lowercase",
    rename_all_fields = "camelCase",
    deny_unknown_fields
)]
pub enum Attribute {
    Substring {
        field: String,
        #[serde(default)]
        ignore_spaces: bool,
        #[serde(default)]
        korean_initials: bool,
    },
    Fulltext {
        field: String,
        #[serde(default)]
        tokenizer: Tokenizer,
    },
}

impl Attribute {
    pub fn field(&self) -> &str {
        match self {
            Self::Substring { field, .. } | Self::Fulltext { field, .. } => field,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "kebab-case")]
pub enum Tokenizer {
    #[default]
    Simple,
    KoDic,
}

impl Tokenizer {
    pub fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::KoDic => "lindera/ko-dic",
        }
    }
}

pub fn check_index(name: &str) -> Result<()> {
    if !(1..=64).contains(&name.len())
        || !name.as_bytes()[0].is_ascii_lowercase()
        || !name
            .bytes()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, b'_' | b'-'))
    {
        return Err(Error::bad("index names must match [a-z][a-z0-9_-]{0,63}"));
    }
    Ok(())
}

fn check_field(field: &str) -> Result<()> {
    if field.trim().is_empty()
        || field.len() > 128
        || field == "_version"
        || field.chars().any(char::is_control)
    {
        return Err(Error::bad("invalid field name or reserved _version field"));
    }
    Ok(())
}

pub fn identifier(value: &Value) -> Result<String> {
    let id = match value {
        Value::String(v) => v.clone(),
        Value::Number(n) if n.is_i64() || n.is_u64() => n.to_string(),
        _ => return Err(Error::bad("expected a string or integer identifier")),
    };
    check_id(&id)?;
    Ok(id)
}

// Accept the same identifiers everywhere: 7 and "7" name one document.
fn deserialize_id<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<String, D::Error> {
    identifier(&Value::deserialize(deserializer)?).map_err(|e| D::Error::custom(e.message()))
}

pub fn check_id(id: &str) -> Result<()> {
    if id.trim().is_empty() || id.len() > 256 || id.chars().any(char::is_control) {
        return Err(Error::bad("invalid identifier (expected 1 to 256 bytes)"));
    }
    Ok(())
}

impl Config {
    pub fn validate(&self) -> Result<()> {
        check_index(&self.name)?;
        check_field(&self.primary_key)?;
        if let Some(field) = &self.number_field {
            check_field(field)?;
        }
        if let Some(access) = &self.access {
            check_field(&access.public_field)?;
            if let Some(owner) = &access.owner_field {
                check_field(owner)?;
                if owner == &access.public_field {
                    return Err(Error::bad("publicField and ownerField must be different"));
                }
            }
        }
        if !(1..=8).contains(&self.searchable_attributes.len()) {
            return Err(Error::bad("specify 1 to 8 searchable attributes"));
        }
        let mut seen = HashSet::new();
        for attr in &self.searchable_attributes {
            check_field(attr.field())?;
            if !seen.insert((attr.field(), std::mem::discriminant(attr))) {
                return Err(Error::bad("duplicate searchable field and type"));
            }
        }
        for attrs in [&self.filterable_attributes, &self.sortable_attributes] {
            if attrs.len() > 32 || attrs.iter().collect::<HashSet<_>>().len() != attrs.len() {
                return Err(Error::bad(
                    "specify at most 32 distinct fields per attribute list",
                ));
            }
            for field in attrs {
                check_field(field)?;
            }
        }
        if let Some(vector) = &self.vector {
            vector.validate(self)?;
        }
        Ok(())
    }

    pub fn check_models(&self) -> Result<()> {
        if self.searchable_attributes.iter().any(|a| {
            matches!(
                a,
                Attribute::Fulltext {
                    tokenizer: Tokenizer::KoDic,
                    ..
                }
            )
        }) {
            text::verify_ko_dic().map_err(|e| {
                tracing::error!(error = %e, "ko-dic missing or invalid");
                Error::misconfigured(
                    "install ko-dic and set LANCE_LANGUAGE_MODEL_HOME before using this index",
                )
            })?;
        }
        Ok(())
    }

    pub fn has_substring(&self) -> bool {
        self.searchable_attributes
            .iter()
            .any(|a| matches!(a, Attribute::Substring { .. }))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Documents<T = RawDocument> {
    pub documents: Vec<T>,
}

impl<T> Documents<T> {
    pub fn into_batch(self) -> Result<Vec<T>> {
        if !(1..=MAX_BATCH).contains(&self.documents.len()) {
            return Err(Error::bad("expected 1 to 1000 documents"));
        }
        Ok(self.documents)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tombstone {
    #[serde(deserialize_with = "deserialize_id")]
    pub id: String,
    pub version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Deletion {
    pub version: i64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    #[serde(default)]
    pub q: String,
    #[serde(default, deserialize_with = "provided")]
    pub query: Option<Query>,
    #[serde(default, deserialize_with = "provided")]
    pub natural: Option<Natural>,
    #[serde(
        default,
        rename = "restrictSearchableAttributes",
        deserialize_with = "provided"
    )]
    pub restrict_searchable_attributes: Option<Vec<String>>,
    pub filter: Option<Filter>,
    #[serde(default)]
    pub facets: Vec<String>,
    #[serde(default = "default_facet_limit", rename = "maxValuesPerFacet")]
    pub max_values_per_facet: usize,
    #[serde(default)]
    pub sort: Vec<String>,
    #[serde(
        default,
        rename = "attributesToRetrieve",
        deserialize_with = "result_fields"
    )]
    pub attributes_to_retrieve: Option<Vec<String>>,
    #[serde(default)]
    pub offset: usize,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default, deserialize_with = "provided")]
    pub fuzzy: Option<bool>,
}

// An omitted projection returns the original document. An invalid projection must
// never silently expand to every field, including when sent through multi-search.
fn result_fields<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> std::result::Result<Option<Vec<String>>, D::Error> {
    let mut fields = Vec::<String>::deserialize(deserializer)?;
    if !(1..=32).contains(&fields.len()) {
        return Err(D::Error::custom("expected 1 to 32 result fields"));
    }
    for field in &fields {
        if field != "_version" && check_field(field).is_err() {
            return Err(D::Error::custom("invalid result field"));
        }
    }
    // A projection is a set. Equivalent requests share a cache key.
    fields.sort_unstable();
    if fields.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(D::Error::custom("duplicate result field"));
    }
    Ok(Some(fields))
}

fn default_limit() -> usize {
    20
}
fn default_facet_limit() -> usize {
    10
}

pub struct IndexedSearch {
    pub index: String,
    pub request: Search,
}

// serde(flatten) silently disables deny_unknown_fields. A misspelled filter would
// return every document, so separate the index name and parse the rest strictly.
impl<'de> Deserialize<'de> for IndexedSearch {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let mut request = Map::<String, Value>::deserialize(deserializer)?;
        let index = match request.remove("index") {
            Some(Value::String(index)) => index,
            Some(_) => return Err(D::Error::custom("index must be a string")),
            None => return Err(D::Error::missing_field("index")),
        };
        let request = serde_json::from_value(Value::Object(request)).map_err(D::Error::custom)?;
        Ok(Self { index, request })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MultiSearch {
    pub queries: Vec<IndexedSearch>,
}

#[derive(Serialize)]
pub struct Results {
    pub hits: Vec<Box<RawValue>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub facets: Option<FacetResults>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
    pub fuzzy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub semantic: Option<Semantic>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct WriteStats {
    pub applied: u64,
    pub ignored: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn grouped_searches_reject_unknown_options() {
        let parse = |text: &str| serde_json::from_str::<IndexedSearch>(text);
        assert_eq!(parse(r#"{"index":"a","q":"x"}"#).unwrap().index, "a");
        for bad in [
            r#"{"index":"a","filterr":{}}"#,
            r#"{"index":"a","limit":"1"}"#,
            r#"{"index":1}"#,
            r#"{"q":"x"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn identifiers_and_config_names() {
        for bad in ["", ".", "1foo", "hello/world", "../bad", "Bad", "a.b"] {
            assert!(check_index(bad).is_err());
        }
        assert!(check_index("a-3_books").is_ok());
        assert!(identifier(&Value::Null).is_err());
        assert!(check_id("abc\n").is_err());
    }
}
