//! Compile structured filters against generated columns. Only column ordinals,
//! integers, and typed, ASCII-encoded tokens enter the SQL expression.

use std::{cmp::Ordering, sync::Arc};

use arrow_array::{
    ArrayRef,
    builder::{Int64Builder, ListBuilder, StringBuilder},
};
use arrow_schema::{DataType, Field};
use serde::Deserialize;
use serde_json::{Map, Value};

const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 64;
const MAX_VALUES: usize = 256;
const MAX_STRING_BYTES: usize = 1024;
const MAX_SORT_TERMS: usize = 8;

type Document = Map<String, Value>;

#[derive(Debug, Deserialize)]
#[serde(transparent)]
pub(crate) struct Filter(Clause);

#[derive(Debug, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Clause {
    And { and: Vec<Clause> },
    Or { or: Vec<Clause> },
    Test { field: String, op: Op, value: Value },
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Op {
    Eq,
    In,
    All,
    Gt,
    Gte,
    Lt,
    Lte,
}

// The variant order defines the ascending order for mixed-type columns.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Scalar<'a> {
    Bool(bool),
    Number(i64),
    Text(&'a str),
}

fn scalar(value: &Value) -> Option<Scalar<'_>> {
    match value {
        Value::Bool(v) => Some(Scalar::Bool(*v)),
        Value::Number(n) => n.as_i64().map(Scalar::Number),
        Value::String(s) if s.len() <= MAX_STRING_BYTES => Some(Scalar::Text(s)),
        _ => None,
    }
}

fn token(value: &Value) -> Result<String, String> {
    match scalar(value) {
        Some(Scalar::Bool(b)) => Ok(format!("b{b}")),
        Some(Scalar::Number(n)) => Ok(format!("i{n}")),
        Some(Scalar::Text(text)) => {
            const HEX: &[u8] = b"0123456789abcdef";
            let mut encoded = String::with_capacity(1 + 2 * text.len());
            encoded.push('s');
            for byte in text.bytes() {
                encoded.push(HEX[(byte >> 4) as usize] as char);
                encoded.push(HEX[(byte & 15) as usize] as char);
            }
            Ok(encoded)
        }
        None => Err(format!(
            "expected a boolean, signed 64-bit integer or string up to {MAX_STRING_BYTES} bytes"
        )),
    }
}

/// Each field has a label list for membership, plus a range column for single integers.
pub(crate) fn fields(allowed: &[String]) -> Vec<Field> {
    (0..allowed.len())
        .flat_map(|i| {
            [
                Field::new_list(
                    format!("f{i}"),
                    Field::new_list_field(DataType::Utf8, true),
                    false,
                ),
                Field::new(format!("f{i}_num"), DataType::Int64, true),
            ]
        })
        .collect()
}

pub(crate) fn columns(allowed: &[String], docs: &[&Document]) -> Result<Vec<ArrayRef>, String> {
    let mut columns: Vec<ArrayRef> = Vec::with_capacity(allowed.len() * 2);
    for field in allowed {
        let mut labels = ListBuilder::new(StringBuilder::new());
        let mut numbers = Int64Builder::with_capacity(docs.len());
        for doc in docs {
            let value = doc.get(field).unwrap_or(&Value::Null);
            let values = match value {
                Value::Null => &[][..],
                Value::Array(items) => items.as_slice(),
                v => std::slice::from_ref(v),
            };
            if values.len() > MAX_VALUES {
                return Err(format!("{field} exceeds {MAX_VALUES} filter values"));
            }
            for v in values {
                labels
                    .values()
                    .append_value(token(v).map_err(|e| format!("{field}: {e}"))?);
            }
            labels.append(true);
            numbers.append_option(value.as_i64());
        }
        columns.push(Arc::new(labels.finish()));
        columns.push(Arc::new(numbers.finish()));
    }
    Ok(columns)
}

#[derive(Default)]
struct Budget {
    nodes: usize,
    values: usize,
}

pub(crate) fn predicate(filter: &Filter, allowed: &[String]) -> Result<String, String> {
    filter.0.compile(allowed, 1, &mut Budget::default())
}

impl Clause {
    fn compile(
        &self,
        allowed: &[String],
        depth: usize,
        budget: &mut Budget,
    ) -> Result<String, String> {
        budget.nodes += 1;
        if depth > MAX_DEPTH || budget.nodes > MAX_NODES {
            return Err(format!(
                "filter exceeds depth {MAX_DEPTH} or {MAX_NODES} nodes"
            ));
        }
        match self {
            Self::And { and: children } | Self::Or { or: children } => {
                if children.is_empty() {
                    return Err("filter groups cannot be empty".into());
                }
                let joiner = if matches!(self, Self::And { .. }) {
                    " AND "
                } else {
                    " OR "
                };
                let clauses = children
                    .iter()
                    .map(|c| c.compile(allowed, depth + 1, budget))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!("({})", clauses.join(joiner)))
            }
            Self::Test { field, op, value } => {
                let i = allowed
                    .iter()
                    .position(|f| f == field)
                    .ok_or("unknown filterable attribute")?;
                budget.values += value.as_array().map_or(1, Vec::len);
                if budget.values > MAX_VALUES {
                    return Err(format!("filter exceeds {MAX_VALUES} values"));
                }
                op.compile(i, value)
            }
        }
    }
}

impl Op {
    fn compile(&self, i: usize, value: &Value) -> Result<String, String> {
        let comparison = match self {
            Self::Eq => return Ok(format!("array_has(f{i}, '{}')", token(value)?)),
            Self::In | Self::All => {
                let list = value
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .ok_or("in and all require a nonempty array")?;
                let mode = if matches!(self, Self::In) {
                    "any"
                } else {
                    "all"
                };
                let items = list
                    .iter()
                    .map(|v| token(v).map(|s| format!("'{s}'")))
                    .collect::<Result<Vec<_>, _>>()?;
                return Ok(format!("array_has_{mode}(f{i}, [{}])", items.join(", ")));
            }
            Self::Gt => ">",
            Self::Gte => ">=",
            Self::Lt => "<",
            Self::Lte => "<=",
        };
        let n = value
            .as_i64()
            .ok_or("range comparisons require a signed 64-bit integer")?;
        Ok(format!("f{i}_num {comparison} {n}"))
    }
}

pub(crate) fn sort_values(allowed: &[String], doc: &Document) -> Result<Vec<Value>, String> {
    allowed
        .iter()
        .map(|field| {
            let value = doc.get(field).unwrap_or(&Value::Null);
            if !value.is_null() && scalar(value).is_none() {
                return Err(format!(
                    "{field} must be a boolean, signed 64-bit integer, null or string up to {MAX_STRING_BYTES} bytes"
                ));
            }
            Ok(value.clone())
        })
        .collect()
}

#[derive(Debug)]
pub(crate) struct Sort(Vec<(usize, bool)>);

impl Sort {
    pub(crate) fn parse(request: &[String], allowed: &[String]) -> Result<Self, String> {
        if request.len() > MAX_SORT_TERMS {
            return Err(format!("sort exceeds {MAX_SORT_TERMS} terms"));
        }
        let mut terms = Vec::with_capacity(request.len());
        for term in request {
            let (field, direction) = term
                .split_once(':')
                .ok_or("expected field:asc or field:desc")?;
            let i = allowed
                .iter()
                .position(|s| s == field)
                .ok_or("unknown sortable attribute")?;
            if terms.iter().any(|&(index, _)| index == i) {
                return Err("duplicate sort field".into());
            }
            let descending = match direction {
                "asc" => false,
                "desc" => true,
                _ => return Err("expected asc or desc".into()),
            };
            terms.push((i, descending));
        }
        Ok(Self(terms))
    }

    /// Nulls sort last in both directions. The caller breaks final ties by document ID.
    pub(crate) fn compare(&self, left: &[Value], right: &[Value]) -> Ordering {
        for &(i, descending) in &self.0 {
            let order = match (left.get(i).and_then(scalar), right.get(i).and_then(scalar)) {
                (Some(a), Some(b)) if descending => b.cmp(&a),
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                (None, None) => Ordering::Equal,
            };
            if !order.is_eq() {
                return order;
            }
        }
        Ordering::Equal
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use arrow_array::{RecordBatch, cast::AsArray, types::Int64Type};
    use arrow_schema::Schema;
    use serde_json::json;

    fn compile(value: Value) -> Result<String, String> {
        let filter = serde_json::from_value(value).map_err(|e| e.to_string())?;
        predicate(&filter, &["tags".into(), "level".into()])
    }

    #[test]
    fn stores_typed_lists_and_scalar_ranges_in_schema_order() {
        let allowed = ["tags".into(), "level".into()];
        let first = json!({"tags":["7", 7, true, "그래프"], "level": -3});
        let second = json!({"tags": null, "level": [2]});
        let empty = Document::new();
        let docs = [
            first.as_object().unwrap(),
            second.as_object().unwrap(),
            &empty,
        ];
        let schema = Arc::new(Schema::new(fields(&allowed)));
        let batch = RecordBatch::try_new(schema, columns(&allowed, &docs).unwrap()).unwrap();
        let tags = batch.column(0).as_list::<i32>();
        assert_eq!(tags.value_offsets(), &[0, 4, 4, 4]);
        let values = tags.values().as_string::<i32>();
        assert_eq!(values.value(0), "s37");
        assert_eq!(values.value(1), "i7");
        assert_eq!(values.value(2), "btrue");
        let query = compile(json!({"field":"tags","op":"eq","value":"그래프"})).unwrap();
        assert_eq!(query, format!("array_has(f0, '{}')", values.value(3)));
        let numbers = batch.column(3).as_primitive::<Int64Type>();
        assert_eq!(numbers.iter().collect::<Vec<_>>(), [Some(-3), None, None]);
    }

    #[test]
    fn groups_keep_boolean_precedence_and_typed_literals() {
        let sql = compile(json!({"and":[
            {"field":"level","op":"gte","value":-4},
            {"or":[
                {"field":"tags","op":"in","value":[true,7]},
                {"field":"tags","op":"all","value":["7","a'b"]}
            ]}
        ]}))
        .unwrap();
        assert_eq!(
            sql,
            "(f1_num >= -4 AND (array_has_any(f0, ['btrue', 'i7']) OR array_has_all(f0, ['s37', 's612762'])))"
        );
        for (op, expected) in [("gt", ">"), ("lt", "<"), ("lte", "<=")] {
            let sql = compile(json!({"field":"level","op":op,"value":i64::MIN})).unwrap();
            assert_eq!(sql, format!("f1_num {expected} {}", i64::MIN));
        }
    }

    #[test]
    fn rejects_ambiguous_unknown_and_invalid_filters() {
        for bad in [
            json!({"and":[]}),
            json!({"and":[],"or":[]}),
            json!({"field":"tags","op":"eq","value":1,"unknown":true}),
            json!({"field":"tags","op":"nope","value":"x"}),
            json!({"field":"hidden","op":"eq","value":"x"}),
            json!({"field":"level","op":"gt","value":"1"}),
            json!({"field":"tags","op":"eq","value":[1]}),
            json!({"field":"tags","op":"all","value":[]}),
            json!({"field":"tags","op":"in","value":[null]}),
            json!({"field":"level","op":"lte","value":1.2}),
            json!({"field":"level","op":"eq","value":u64::MAX}),
            json!({"field":"tags","op":"eq","value":"a".repeat(MAX_STRING_BYTES+1)}),
        ] {
            assert!(compile(bad).is_err());
        }
    }

    #[test]
    fn budgets_apply_across_groups() {
        let leaf = json!({"field":"tags","op":"eq","value":1});
        assert!(compile(json!({"or":vec![leaf.clone(); MAX_NODES]})).is_err());
        let many = json!({"field":"tags","op":"in","value":vec![0;MAX_VALUES]});
        assert!(compile(many.clone()).is_ok());
        assert!(compile(json!({"and":[many, leaf]})).is_err());
        let mut nested = leaf;
        for _ in 1..MAX_DEPTH {
            nested = json!({"and":[nested]});
        }
        assert!(compile(nested.clone()).is_ok());
        assert!(compile(json!({"or":[nested]})).is_err());
    }

    #[test]
    fn sorts_numbers_then_text_and_keeps_missing_values_last() {
        let fields = ["name".into(), "score".into()];
        let order = Sort::parse(&["score:desc".into(), "name:asc".into()], &fields).unwrap();
        let values = |doc: Value| sort_values(&fields, doc.as_object().unwrap()).unwrap();
        let a = values(json!({"name":"A","score":10}));
        let b = values(json!({"name":"B","score":10}));
        let c = values(json!({"name":"C","score":2}));
        let d = values(json!({"name":"A"}));
        assert_eq!(order.compare(&a, &b), Ordering::Less);
        assert_eq!(order.compare(&b, &c), Ordering::Less);
        assert_eq!(order.compare(&c, &d), Ordering::Less);
        assert_eq!(order.compare(&d, &d), Ordering::Equal);
        assert_eq!(order.compare(&a, &[]), Ordering::Less);
        assert_eq!(
            Sort::parse(&[], &fields).unwrap().compare(&b, &a),
            Ordering::Equal
        );
        for bad in ["name", "name:ascending", "secret:asc"] {
            assert!(Sort::parse(&[bad.into()], &fields).is_err());
        }
        assert!(Sort::parse(&["score:asc".into(), "score:desc".into()], &fields).is_err());
        let doc = json!({"score":[1]});
        assert!(sort_values(&fields, doc.as_object().unwrap()).is_err());
    }
}
