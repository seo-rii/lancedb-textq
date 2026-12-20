use std::{collections::HashSet, sync::Arc};

use arrow_array::{
    ArrayRef, BooleanArray, Float32Array, StringArray, UInt64Array,
    builder::{ArrayBuilder, FixedSizeListBuilder, Float32Builder},
};
use arrow_schema::{DataType, Field};
use futures::TryStreamExt;
use lancedb::{
    DistanceType,
    query::{ExecutableQuery, Query, QueryBase, Select},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    error::{Error, Result},
    model::{self, Config, Document},
    search::column,
};

pub(crate) const VECTOR_FIELD: &str = "_vector";
pub(crate) const EMBEDDING: &str = "embedding";
pub(crate) const PRESENT: &str = "has_embedding";
pub(crate) const SOURCE: &str = "embedding_source";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct VectorConfig {
    pub model: String,
    pub dimensions: usize,
    pub fields: Vec<String>,
}

impl VectorConfig {
    pub fn validate(&self, config: &Config) -> Result<()> {
        model::check_id(&self.model).map_err(|_| Error::bad("invalid vector model name"))?;
        if !(1..=4096).contains(&self.dimensions) {
            return Err(Error::bad("vector dimensions must be 1 to 4096"));
        }
        if config.primary_key == VECTOR_FIELD
            || config.number_field.as_deref() == Some(VECTOR_FIELD)
            || config.access.as_ref().is_some_and(|access| {
                access.public_field == VECTOR_FIELD
                    || access.owner_field.as_deref() == Some(VECTOR_FIELD)
            })
            || config
                .searchable_attributes
                .iter()
                .any(|a| a.field() == VECTOR_FIELD)
            || config
                .filterable_attributes
                .iter()
                .chain(&config.sortable_attributes)
                .any(|field| field == VECTOR_FIELD)
        {
            return Err(Error::bad("_vector is reserved on vector-enabled indexes"));
        }
        let mut seen = HashSet::new();
        if !(1..=8).contains(&self.fields.len())
            || self.fields.iter().any(|field| {
                !seen.insert(field)
                    || !config
                        .searchable_attributes
                        .iter()
                        .any(|a| a.field() == field)
            })
        {
            return Err(Error::bad(
                "specify 1 to 8 distinct searchable vector fields",
            ));
        }
        Ok(())
    }

    pub fn storage_fields(&self) -> [Field; 3] {
        [
            Field::new(PRESENT, DataType::Boolean, false),
            Field::new(SOURCE, DataType::Utf8, false),
            Field::new(
                EMBEDDING,
                DataType::new_fixed_size_list(DataType::Float32, self.dimensions as i32, true),
                false,
            ),
        ]
    }

    // Remove embeddings before serializing the payload. Missing embeddings and
    // tombstones get zero padding and never participate in cosine search.
    pub fn take_columns<'a>(
        &self,
        docs: impl ExactSizeIterator<Item = Option<&'a mut Document>>,
    ) -> Result<[ArrayRef; 3]> {
        let mut present = Vec::with_capacity(docs.len());
        let floats = Float32Builder::with_capacity(docs.len() * self.dimensions);
        let mut vectors =
            FixedSizeListBuilder::with_capacity(floats, self.dimensions as i32, docs.len());
        for doc in docs {
            let value = doc.and_then(|d| d.remove(VECTOR_FIELD));
            present.push(value.is_some());
            match value {
                Some(value) => vectors
                    .values()
                    .append_slice(&parse_vector(&value, self.dimensions)?),
                None => vectors.values().append_value_n(0., self.dimensions),
            }
            vectors.append(true);
        }
        Ok([
            Arc::new(BooleanArray::from(present)),
            Arc::new(StringArray::from(vec![""; vectors.len()])),
            Arc::new(vectors.finish()),
        ])
    }
}

pub(crate) fn parse_vector(value: &Value, dimensions: usize) -> Result<Vec<f32>> {
    let array = value
        .as_array()
        .filter(|array| array.len() == dimensions)
        .ok_or_else(|| Error::bad(format!("_vector must contain {dimensions} numbers")))?;
    let values = array
        .iter()
        .map(|v| {
            v.as_f64()
                .map(|n| n as f32)
                .ok_or_else(|| Error::bad("_vector must contain only numbers"))
        })
        .collect::<Result<Vec<_>>>()?;
    normalize(values, dimensions)
}

pub(crate) fn normalize(mut values: Vec<f32>, dimensions: usize) -> Result<Vec<f32>> {
    if values.len() != dimensions {
        return Err(Error::bad(format!(
            "expected {dimensions} vector dimensions"
        )));
    }
    // Even the smallest subnormal and largest finite f32 can be squared in f64.
    let norm = values
        .iter()
        .map(|&v| f64::from(v).powi(2))
        .sum::<f64>()
        .sqrt();
    if !norm.is_finite() || norm == 0. {
        return Err(Error::bad("expected a finite, nonzero vector"));
    }
    for value in &mut values {
        *value = (f64::from(*value) / norm) as f32;
    }
    Ok(values)
}

// Provider calls and the returned semantic status must not reveal whether
// an otherwise empty index contains only tombstones or inaccessible vectors.
pub(crate) async fn has_candidates(base: &Query) -> Result<bool> {
    let mut stream = base
        .clone()
        .only_if(format!("{PRESENT} = true"))
        .select(Select::columns(&[PRESENT]))
        .limit(1)
        .execute()
        .await?;
    while let Some(batch) = stream.try_next().await? {
        if batch.num_rows() != 0 {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(crate) async fn nearest(
    base: &Query,
    vector: &[f32],
    k: usize,
    min_score: f32,
) -> Result<Vec<(u64, f32)>> {
    // Appending to the gated query keeps the pinned revision, ACL and user
    // filter in Lance's prefilter. Flat search orders by distance then row ID
    // before taking k, including ties that straddle the limit.
    let mut batches = base
        .clone()
        .only_if(format!("{PRESENT} = true"))
        .nearest_to(vector)?
        .column(EMBEDDING)
        .distance_type(DistanceType::Cosine)
        .bypass_vector_index()
        .limit(k)
        .select(Select::columns(&["_distance"]))
        .with_row_id()
        .execute()
        .await?;
    let mut hits = Vec::with_capacity(k);
    while let Some(batch) = batches.try_next().await? {
        let rows = column::<UInt64Array>(&batch, "_rowid")?;
        let distances = column::<Float32Array>(&batch, "_distance")?;
        for i in 0..batch.num_rows() {
            let score = (1. - distances.value(i)).clamp(-1., 1.);
            if score >= min_score {
                hits.push((rows.value(i), score));
            }
        }
    }
    Ok(hits)
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::FixedSizeListArray;
    use serde_json::json;

    #[test]
    fn normalization_handles_the_full_f32_range() {
        for x in [f32::from_bits(1), f32::MIN_POSITIVE, f32::MAX] {
            let v = normalize(vec![x, -x], 2).unwrap();
            assert_eq!(v[0], std::f32::consts::FRAC_1_SQRT_2);
            assert_eq!(v[1], -v[0]);
        }
        for x in [0., f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            assert!(normalize(vec![x], 1).is_err());
        }
        assert!(normalize(vec![1.], 2).is_err());
    }

    #[test]
    fn malformed_vectors_are_rejected() {
        for input in [
            json!(null),
            json!([1]),
            json!([0, 0]),
            json!(["1", 2]),
            json!([null, 2]),
            json!([1e100, 2]),
        ] {
            assert!(parse_vector(&input, 2).is_err(), "{input}");
        }
    }

    #[test]
    fn vector_field_is_reserved_only_when_enabled() {
        let mut config: Config = serde_json::from_value(json!({
            "name": "items",
            "searchableAttributes": [{"field": "body", "type": "fulltext"}],
            "filterableAttributes": ["_vector"]
        }))
        .unwrap();
        config.validate().unwrap();
        config.vector = Some(VectorConfig {
            model: "example".into(),
            dimensions: 2,
            fields: vec!["body".into()],
        });
        assert!(config.validate().is_err());
        config.filterable_attributes.clear();
        config.validate().unwrap();
        config.vector.as_mut().unwrap().fields.push("body".into());
        assert!(config.validate().is_err());
    }

    #[test]
    fn embeddings_are_separate_from_payloads_and_missing_rows() {
        let config = VectorConfig {
            model: "example".into(),
            dimensions: 2,
            fields: vec!["body".into()],
        };
        let mut doc: Document = serde_json::from_value(json!({
            "body": "text", "_vector": [3, 4]
        }))
        .unwrap();
        let mut missing = Document::new();
        let [present, sources, vectors] = config
            .take_columns([Some(&mut doc), Some(&mut missing), None].into_iter())
            .unwrap();
        assert_eq!(Value::Object(doc), json!({"body": "text"}));
        let [flag, source, embedding] = config.storage_fields();
        assert_eq!(sources.data_type(), source.data_type());
        assert_eq!(present.data_type(), flag.data_type());
        assert_eq!(vectors.data_type(), embedding.data_type());
        let present = present.as_any().downcast_ref::<BooleanArray>().unwrap();
        assert_eq!(present, &BooleanArray::from(vec![true, false, false]));
        let vectors = vectors
            .as_any()
            .downcast_ref::<FixedSizeListArray>()
            .unwrap();
        let floats = vectors
            .values()
            .as_any()
            .downcast_ref::<Float32Array>()
            .unwrap();
        assert_eq!(floats.values().as_ref(), &[0.6, 0.8, 0., 0., 0., 0.]);
    }
}
