//! Count values in the visible match set before pagination. Only read the
//! generated filter columns, never the document payload or unselected fields.

use std::collections::{BTreeMap, HashMap, HashSet};

use arrow_array::{Array, ListArray, RecordBatch, StringArray};
use serde::Serialize;
use serde_json::Value;

use crate::{
    columns,
    error::{Error, Result},
    filter,
};

const MAX_FIELDS: usize = 8;
const MAX_BUCKETS: usize = 100_000;
const MAX_TOKEN_BYTES: usize = 8 * 1024 * 1024;

pub(crate) type FacetResults = BTreeMap<String, Vec<Bucket>>;

#[derive(Serialize)]
pub(crate) struct Bucket {
    value: Value,
    count: usize,
}

#[derive(Clone)]
struct Field {
    name: String,
    column: String,
    counts: HashMap<String, usize>,
}

#[derive(Clone)]
pub(crate) struct Facets {
    fields: Vec<Field>,
    max_values: usize,
    buckets: usize,
    token_bytes: usize,
}

impl Facets {
    pub(crate) fn new(fields: &[String], max_values: usize, allowed: &[String]) -> Result<Self> {
        if fields.len() > MAX_FIELDS || fields.iter().collect::<HashSet<_>>().len() != fields.len()
        {
            return Err(Error::bad("specify at most 8 distinct facet fields"));
        }
        if !(1..=100).contains(&max_values) {
            return Err(Error::bad("maxValuesPerFacet must be 1 to 100"));
        }
        let mut selected = Vec::with_capacity(fields.len());
        for name in fields {
            let i = allowed
                .iter()
                .position(|field| field == name)
                .ok_or_else(|| Error::bad("unknown filterable facet field"))?;
            selected.push(Field {
                name: name.clone(),
                column: columns::labels(i),
                counts: HashMap::new(),
            });
        }
        Ok(Self {
            fields: selected,
            max_values,
            buckets: 0,
            token_bytes: 0,
        })
    }

    pub(crate) fn columns(&self) -> impl ExactSizeIterator<Item = &str> {
        self.fields.iter().map(|f| f.column.as_str())
    }

    // Count only the row positions accepted by the final collector. The original
    // batch may still contain duplicate hits or rows excluded by a NOT clause.
    pub(crate) fn count(&mut self, batch: &RecordBatch, rows: &[usize]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let mut seen = HashSet::new();
        for field in &mut self.fields {
            let lists = batch
                .column_by_name(&field.column)
                .and_then(|array| array.as_any().downcast_ref::<ListArray>())
                .ok_or_else(|| Error::internal("invalid facet list column"))?;
            let values = lists
                .values()
                .as_any()
                .downcast_ref::<StringArray>()
                .ok_or_else(|| Error::internal("invalid facet label column"))?;
            let offsets = lists.value_offsets();
            for &row in rows {
                if lists.is_null(row) {
                    continue;
                }
                // One document contributes at most once to a given bucket.
                seen.clear();
                let range = offsets[row] as usize..offsets[row + 1] as usize;
                let multiple = range.len() > 1;
                for i in range {
                    if values.is_null(i) {
                        continue;
                    }
                    let token = values.value(i);
                    if multiple && !seen.insert(token) {
                        continue;
                    }
                    if let Some(count) = field.counts.get_mut(token) {
                        *count += 1;
                    } else {
                        self.buckets += 1;
                        self.token_bytes += token.len();
                        if self.buckets > MAX_BUCKETS || self.token_bytes > MAX_TOKEN_BYTES {
                            return Err(Error::bad(
                                "too many distinct facet values, narrow the search or request fewer fields",
                            ));
                        }
                        field.counts.insert(token.to_owned(), 1);
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<Option<FacetResults>> {
        if self.fields.is_empty() {
            return Ok(None);
        }
        let mut result = FacetResults::new();
        for field in self.fields {
            let mut buckets = Vec::with_capacity(field.counts.len());
            for (token, count) in field.counts {
                let value =
                    decode(&token).ok_or_else(|| Error::internal("invalid indexed facet token"))?;
                buckets.push(Bucket { value, count });
            }
            let order = |a: &Bucket, b: &Bucket| {
                b.count
                    .cmp(&a.count)
                    .then_with(|| filter::scalar(&a.value).cmp(&filter::scalar(&b.value)))
            };
            if buckets.len() > self.max_values {
                buckets.select_nth_unstable_by(self.max_values, order);
                buckets.truncate(self.max_values);
            }
            buckets.sort_unstable_by(order);
            result.insert(field.name, buckets);
        }
        Ok(Some(result))
    }
}

// Inverse of filter::token. Keep JSON types distinct even for a mixed field.
fn decode(token: &str) -> Option<Value> {
    match token {
        "btrue" => Some(Value::Bool(true)),
        "bfalse" => Some(Value::Bool(false)),
        _ => match token.split_at_checked(1)? {
            ("d", x) => Some(Value::from(x.parse::<f64>().ok()?)),
            ("i", n) => Some(Value::from(n.parse::<i64>().ok()?)),
            ("s", s) => Some(Value::String(String::from_utf8(hex::decode(s).ok()?).ok()?)),
            _ => None,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use arrow_schema::Schema;
    use serde_json::json;

    use super::*;
    use crate::schema::Format;

    fn batch(fields: &[String], rows: &[Value]) -> RecordBatch {
        let schema = Arc::new(Schema::new(filter::fields(fields, Format::CURRENT)));
        let docs: Vec<_> = rows.iter().map(|row| row.as_object().unwrap()).collect();
        let columns = filter::arrays(fields, &docs, Format::CURRENT).unwrap();
        RecordBatch::try_new(schema, columns).unwrap()
    }

    #[test]
    fn validates_declared_fields_and_limits() {
        let fields: Vec<_> = (0..9).map(|i| format!("category{i}")).collect();
        assert!(Facets::new(&[], 1, &fields).is_ok());
        assert!(Facets::new(&fields[..8], 100, &fields).is_ok());
        assert!(Facets::new(&fields, 1, &fields).is_err());
        assert!(Facets::new(&["private".into()], 1, &fields).is_err());
        assert!(Facets::new(&[fields[0].clone(), fields[0].clone()], 1, &fields).is_err());
        for limit in [0, 101] {
            assert!(Facets::new(&fields[..1], limit, &fields).is_err());
        }
    }

    #[test]
    fn counts_each_document_once_per_value_across_batches_before_truncating() {
        let fields = [
            "unused".into(),
            "tags".into(),
            "in stock".into(),
            "empty".into(),
        ];
        let mut facets = Facets::new(&fields[1..], 2, &fields).unwrap();
        let data = batch(
            &fields,
            &[
                json!({"tags":"not selected"}),
                json!({"tags":["렌즈","렌즈","A"],"in stock":true}),
                json!({"tags":["A","Z"],"in stock":false,"empty":[]}),
                json!({"tags":null,"in stock":true,"empty":null}),
            ],
        );
        facets.count(&data.slice(1, 3), &[0, 1, 2]).unwrap();
        facets
            .count(
                &batch(
                    &fields,
                    &[
                        json!({"tags":"Z","in stock":[false,false]}),
                        json!({"tags":"A","in stock":false}),
                        json!({"tags":"Z"}),
                    ],
                ),
                &[0, 2],
            )
            .unwrap();
        assert_eq!(
            serde_json::to_value(facets.finish().unwrap()).unwrap(),
            json!({
                "tags":[{"value":"Z","count":3},{"value":"A","count":2}],
                "in stock":[{"value":false,"count":2},{"value":true,"count":2}],
                "empty":[]
            })
        );
    }

    #[test]
    fn ties_follow_typed_sort_order_including_negative_integers_and_unicode() {
        let fields = ["category".into()];
        let values = json!([
            "한글",
            "7",
            "",
            11,
            7,
            7.5,
            7.0,
            -2,
            -1.25e-9,
            i64::MIN,
            true,
            false
        ]);
        let rows = batch(&fields, &[json!({"category":values})]);
        let mut facets = Facets::new(&fields, 100, &fields).unwrap();
        facets.count(&rows, &[0]).unwrap();
        let sorted = facets.finish().unwrap().unwrap();
        let categories: Vec<_> = sorted["category"]
            .iter()
            .map(|entry| &entry.value)
            .collect();
        assert_eq!(
            json!(categories),
            json!([
                false,
                true,
                i64::MIN,
                -2,
                -1.25e-9,
                7,
                7.5,
                11,
                "",
                "7",
                "한글"
            ])
        );
    }

    #[test]
    fn budgets_are_shared_across_fields_and_count_only_distinct_tokens() {
        let fields = ["a".into(), "b".into()];
        let data = batch(&fields, &[json!({"a":1,"b":1})]);
        let mut facets = Facets::new(&fields, 1, &fields).unwrap();
        facets.buckets = MAX_BUCKETS - 2;
        facets.token_bytes = MAX_TOKEN_BYTES - 4;
        facets.count(&data, &[0]).unwrap();
        facets.count(&data, &[0]).unwrap();
        assert_eq!(facets.buckets, MAX_BUCKETS);
        assert_eq!(facets.token_bytes, MAX_TOKEN_BYTES);
        let extra = batch(&fields, &[json!({"a":2})]);
        assert!(facets.count(&extra, &[0]).is_err());
        let mut too_many_bytes = Facets::new(&fields, 1, &fields).unwrap();
        too_many_bytes.token_bytes = MAX_TOKEN_BYTES - 1;
        assert!(too_many_bytes.count(&extra, &[0]).is_err());
    }
}
