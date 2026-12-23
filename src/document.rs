//! Keep a document as the client sent it. Converting numbers through f64 would
//! round long decimals and large integers, so only configured fields are decoded.
use std::collections::HashSet;

use indexmap::IndexMap;
use serde_json::{Map, Value, value::RawValue};

use crate::{
    error::{Error, Result},
    model::{self, Config, Tombstone},
    vector::VECTOR_FIELD,
};

/// Top-level members in request order. A repeated name keeps its last value.
pub(crate) type RawDocument = IndexMap<String, Box<RawValue>>;

/// The decoded values of configured fields, plus `_vector` on a vector index.
pub(crate) type Fields = Map<String, Value>;

pub(crate) struct Row {
    pub key: String,
    pub version: i64,
    /// None records a deletion.
    pub body: Option<Body>,
}

pub(crate) struct Body {
    pub fields: Fields,
    pub payload: String,
}

/// The fields that TextQ itself reads from a document.
fn configured(config: &Config) -> HashSet<&str> {
    let mut names = HashSet::from([config.primary_key.as_str(), "_version"]);
    names.extend(config.number_field.as_deref());
    names.extend(config.searchable_attributes.iter().map(|a| a.field()));
    names.extend(config.filterable_attributes.iter().map(String::as_str));
    names.extend(config.sortable_attributes.iter().map(String::as_str));
    if let Some(access) = &config.access {
        names.insert(&access.public_field);
        names.extend(access.owner_field.as_deref());
    }
    names
}

/// A failure in a batch names the document, by position, that caused it.
pub(crate) fn at(i: usize) -> String {
    format!("documents[{i}]")
}

pub(crate) fn parse_batch(docs: Vec<RawDocument>, config: &Config) -> Result<Vec<Row>> {
    let names = configured(config);
    docs.into_iter()
        .enumerate()
        .map(|(i, doc)| Row::parse(doc, config, &names).map_err(|e| e.within(at(i))))
        .collect()
}

impl Row {
    fn parse(doc: RawDocument, config: &Config, names: &HashSet<&str>) -> Result<Self> {
        let mut fields = Fields::new();
        let mut payload = String::from("{");
        for (name, raw) in &doc {
            // Decode every member, even those we store verbatim, so that invalid
            // numbers, lone surrogates and excessive nesting are never accepted.
            let value: Value =
                serde_json::from_str(raw.get()).map_err(|e| Error::bad(format!("{name}: {e}")))?;
            let vector = name == VECTOR_FIELD && config.vector.is_some();
            if !vector {
                if payload.len() > 1 {
                    payload.push(',');
                }
                payload.push_str(&serde_json::to_string(name).map_err(Error::internal)?);
                payload.push(':');
                minify(raw.get(), &mut payload);
            }
            if vector || names.contains(name.as_str()) {
                fields.insert(name.clone(), value);
            }
        }
        payload.push('}');
        let key = model::identifier(
            fields
                .get(&config.primary_key)
                .ok_or_else(|| Error::bad("missing primary key"))?,
        )?;
        let version = fields
            .get("_version")
            .and_then(Value::as_i64)
            .filter(|n| *n > 0)
            .ok_or_else(|| Error::bad("_version must be a positive 64-bit integer"))?;
        Ok(Self {
            key,
            version,
            body: Some(Body { fields, payload }),
        })
    }

    /// Retain the revision even for a delete that arrived before its insert.
    pub fn deleted(Tombstone { id, version }: Tombstone) -> Result<Self> {
        model::check_id(&id)?;
        if version <= 0 {
            return Err(Error::bad("version must be positive"));
        }
        Ok(Self {
            key: id,
            version,
            body: None,
        })
    }
}

// The input is valid JSON. Drop whitespace between tokens and copy the rest.
fn minify(json: &str, out: &mut String) {
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    for (i, byte) in json.bytes().enumerate() {
        if quoted {
            match byte {
                _ if escaped => escaped = false,
                b'\\' => escaped = true,
                b'"' => quoted = false,
                _ => (),
            }
        } else if byte == b'"' {
            quoted = true;
        } else if matches!(byte, b' ' | b'\t' | b'\n' | b'\r') {
            out.push_str(&json[start..i]);
            start = i + 1;
        }
    }
    out.push_str(&json[start..]);
}

/// Return the stored text, or only the selected members, in the original order.
pub(crate) fn project(payload: &str, fields: Option<&[String]>) -> Result<Box<RawValue>> {
    let selected = match fields {
        None => payload.to_owned(),
        Some(fields) => {
            let mut doc: IndexMap<String, &RawValue> =
                serde_json::from_str(payload).map_err(Error::internal)?;
            doc.retain(|name, _| fields.binary_search(name).is_ok());
            serde_json::to_string(&doc).map_err(Error::internal)?
        }
    };
    RawValue::from_string(selected).map_err(Error::internal)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn config() -> Config {
        serde_json::from_value(json!({
            "name":"items", "searchableAttributes":[{"field":"title","type":"substring"}],
            "vector":{"model":"m","dimensions":2,"fields":["title"]}
        }))
        .unwrap()
    }

    fn parse(text: &str) -> Result<Vec<Row>> {
        parse_batch(serde_json::from_str(text).unwrap(), &config())
    }

    #[test]
    fn payload_keeps_number_text_and_member_order() {
        let input = r#"[{"z": 0.10, "id": 7, "_vector": [1, 2], "_version": 1,
            "big": 123456789012345678901234567890, "title": "a \" b\\",
            "nested": { "x" : [ 1.50 , "s p" ] }, "last": -0.0 }]"#;
        let rows = parse(input).unwrap();
        let body = rows[0].body.as_ref().unwrap();
        assert_eq!(
            body.payload,
            r#"{"z":0.10,"id":7,"_version":1,"big":123456789012345678901234567890,"title":"a \" b\\","nested":{"x":[1.50,"s p"]},"last":-0.0}"#
        );
        assert_eq!(rows[0].key, "7");
        assert!(body.fields.contains_key("_vector"));
        assert!(!body.fields.contains_key("nested"));
        let fields = ["big".to_owned(), "z".to_owned()];
        assert_eq!(
            project(&body.payload, Some(&fields)).unwrap().get(),
            r#"{"z":0.10,"big":123456789012345678901234567890}"#
        );
        assert_eq!(project(&body.payload, None).unwrap().get(), body.payload);
    }

    #[test]
    fn invalid_members_are_rejected_with_their_position() {
        let good = r#"{"id":"a","_version":1}"#;
        for bad in [
            r#"{"id":"b","_version":1,"x":1e999}"#.to_owned(),
            r#"{"id":"b","_version":1,"x":"\ud800"}"#.to_owned(),
            format!(
                r#"{{"id":"b","_version":1,"x":{}{}}}"#,
                "[".repeat(200),
                "]".repeat(200)
            ),
            r#"{"_version":1}"#.to_owned(),
            r#"{"id":"b","_version":0}"#.to_owned(),
            r#"{"id":[],"_version":1}"#.to_owned(),
        ] {
            let error = parse(&format!("[{good},{bad}]")).err().unwrap();
            assert!(error.message().starts_with("documents[1]: "), "{error:?}");
        }
    }

    #[test]
    fn repeated_members_keep_the_last_value() {
        let rows = parse(r#"[{"id":"a","_version":1,"id":"b"}]"#).unwrap();
        assert_eq!(rows[0].key, "b");
        assert_eq!(
            rows[0].body.as_ref().unwrap().payload,
            r#"{"id":"b","_version":1}"#
        );
    }
}
