//! Compile structured filters against generated columns. Only column ordinals,
//! numbers, and typed, ASCII-encoded tokens enter the SQL expression.

use std::{cmp::Ordering, fmt, sync::Arc};

use arrow_array::{
    ArrayRef,
    builder::{Float64Builder, Int64Builder, ListBuilder, StringBuilder},
};
use arrow_schema::{DataType, Field};
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{self, MapAccess, Visitor},
};
use serde_json::Value;

use crate::{columns, document::Fields, schema::Format};

const MAX_DEPTH: usize = 8;
const MAX_NODES: usize = 64;
const MAX_VALUES: usize = 256;
const MAX_STRING_BYTES: usize = 1024;
const MAX_SORT_TERMS: usize = 8;

#[derive(Debug, Deserialize, Serialize)]
#[serde(transparent)]
pub(crate) struct Filter(Clause);

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum Clause {
    And { and: Vec<Clause> },
    Or { or: Vec<Clause> },
    Not { not: Box<Clause> },
    Test { field: String, op: Op, value: Value },
}

// Serde's untagged enums buffer and copy the rest of the input at every level,
// so memory grows with size times depth. Pick the variant from its keys instead.
impl<'de> Deserialize<'de> for Clause {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(field_identifier, rename_all = "lowercase")]
        enum Key {
            And,
            Or,
            Not,
            Field,
            Op,
            Value,
        }

        struct ClauseVisitor;

        impl<'de> Visitor<'de> for ClauseVisitor {
            type Value = Clause;

            fn expecting(&self, f: &mut fmt::Formatter) -> fmt::Result {
                f.write_str("a filter object")
            }

            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Clause, A::Error> {
                let mut group = None;
                let (mut field, mut op, mut value) = (None, None, None);
                while let Some(key) = map.next_key()? {
                    let repeated = match key {
                        Key::And => group
                            .replace(Clause::And {
                                and: map.next_value()?,
                            })
                            .is_some(),
                        Key::Or => group
                            .replace(Clause::Or {
                                or: map.next_value()?,
                            })
                            .is_some(),
                        Key::Not => group
                            .replace(Clause::Not {
                                not: map.next_value()?,
                            })
                            .is_some(),
                        Key::Field => field.replace(map.next_value()?).is_some(),
                        Key::Op => op.replace(map.next_value()?).is_some(),
                        Key::Value => value.replace(map.next_value()?).is_some(),
                    };
                    if repeated {
                        return Err(de::Error::custom("a filter object allows one operation"));
                    }
                }
                match (group, field, op, value) {
                    (Some(group), None, None, None) => Ok(group),
                    (None, Some(field), Some(op), Some(value)) => {
                        Ok(Clause::Test { field, op, value })
                    }
                    _ => Err(de::Error::custom(
                        "expected one of and, or, not, or all of field, op and value",
                    )),
                }
            }
        }

        deserializer.deserialize_map(ClauseVisitor)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
enum Op {
    Eq,
    Ne,
    In,
    Nin,
    All,
    Exists,
    Between,
    Gt,
    Gte,
    Lt,
    Lte,
}

// The variant order defines the ascending order for mixed-type columns.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Scalar<'a> {
    Bool(bool),
    Number(Number),
    Text(&'a str),
}

/// A decimal always has a fractional part, so its magnitude is below 2^53. An
/// integral value such as 5.0 is the integer 5. Neither comparison can round.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Number {
    Integer(i64),
    Decimal(f64),
}

impl Number {
    fn parse(value: &Value, format: Format) -> Option<Self> {
        let number = value.as_number()?;
        if let Some(n) = number.as_i64() {
            return Some(Self::Integer(n));
        }
        if !format.decimals() || number.is_u64() {
            return None;
        }
        let x = number.as_f64()?;
        if x.fract() != 0. {
            Some(Self::Decimal(x))
        } else {
            // The bounds are exact powers of two. Beyond them i64 would saturate.
            const LIMIT: f64 = 9_223_372_036_854_775_808.;
            (-LIMIT..LIMIT)
                .contains(&x)
                .then_some(Self::Integer(x as i64))
        }
    }

    // Compare whole parts first. An integer precedes every decimal above it.
    fn key(self) -> (i64, f64) {
        match self {
            Self::Integer(n) => (n, f64::NEG_INFINITY),
            Self::Decimal(x) => (x.floor() as i64, x),
        }
    }

    /// One row fills either the integer or the decimal column, never both.
    fn compare_sql(self, i: usize, op: Op, format: Format) -> String {
        let (comparison, upper) = match op {
            Op::Gt => (">", false),
            Op::Gte => (">=", false),
            Op::Lt => ("<", true),
            _ => ("<=", true),
        };
        let integers = columns::integer(i);
        let decimals = columns::decimal(i);
        match self {
            Self::Integer(n) if !format.decimals() => format!("{integers} {comparison} {n}"),
            Self::Integer(n) => format!(
                "({integers} {comparison} {n} OR {decimals} {comparison} {:?})",
                n as f64
            ),
            Self::Decimal(x) => format!(
                "({integers} {} {} OR {decimals} {comparison} {x:?})",
                if upper { "<=" } else { ">" },
                x.floor() as i64
            ),
        }
    }
}

impl Ord for Number {
    fn cmp(&self, other: &Self) -> Ordering {
        let (a, b) = (self.key(), other.key());
        a.0.cmp(&b.0).then_with(|| a.1.total_cmp(&b.1))
    }
}

impl PartialOrd for Number {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Number {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Number {}

pub(crate) fn scalar(value: &Value) -> Option<Scalar<'_>> {
    typed(value, Format::CURRENT)
}

fn typed(value: &Value, format: Format) -> Option<Scalar<'_>> {
    match value {
        Value::Bool(v) => Some(Scalar::Bool(*v)),
        Value::Number(_) => Number::parse(value, format).map(Scalar::Number),
        Value::String(s) if s.len() <= MAX_STRING_BYTES => Some(Scalar::Text(s)),
        _ => None,
    }
}

fn number_name(format: Format) -> &'static str {
    if format.decimals() {
        "number (integers must fit 64 bits)"
    } else {
        "signed 64-bit integer (recreate this older index to use decimals)"
    }
}

fn token(value: &Value, format: Format) -> Result<String, String> {
    match typed(value, format) {
        Some(Scalar::Bool(b)) => Ok(format!("b{b}")),
        Some(Scalar::Number(Number::Integer(n))) => Ok(format!("i{n}")),
        // The shortest text that reads back as the same number.
        Some(Scalar::Number(Number::Decimal(x))) => Ok(format!("d{x:e}")),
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
            "expected a boolean, {} or string up to {MAX_STRING_BYTES} bytes",
            number_name(format)
        )),
    }
}

/// Each field has a label list for membership, plus range columns for single numbers.
pub(crate) fn fields(allowed: &[String], format: Format) -> Vec<Field> {
    let mut fields = Vec::with_capacity(allowed.len() * 3);
    for i in 0..allowed.len() {
        fields.push(Field::new_list(
            columns::labels(i),
            Field::new_list_field(DataType::Utf8, true),
            false,
        ));
        fields.push(Field::new(columns::integer(i), DataType::Int64, true));
        if format.decimals() {
            fields.push(Field::new(columns::decimal(i), DataType::Float64, true));
        }
    }
    fields
}

/// Build the columns declared by [`fields`]. An error names the failed document.
pub(crate) fn arrays(
    allowed: &[String],
    docs: &[&Fields],
    format: Format,
) -> Result<Vec<ArrayRef>, (usize, String)> {
    let mut arrays: Vec<ArrayRef> = Vec::with_capacity(allowed.len() * 3);
    for field in allowed {
        let mut labels = ListBuilder::new(StringBuilder::new());
        let mut integers = Int64Builder::with_capacity(docs.len());
        let mut decimals = Float64Builder::with_capacity(docs.len());
        for (row, doc) in docs.iter().enumerate() {
            let value = doc.get(field).unwrap_or(&Value::Null);
            let values = match value {
                Value::Null => &[][..],
                Value::Array(items) => items.as_slice(),
                v => std::slice::from_ref(v),
            };
            if values.len() > MAX_VALUES {
                return Err((row, format!("{field} exceeds {MAX_VALUES} filter values")));
            }
            for v in values {
                let label = token(v, format).map_err(|e| (row, format!("{field}: {e}")))?;
                labels.values().append_value(label);
            }
            labels.append(true);
            let number = Number::parse(value, format);
            integers.append_option(match number {
                Some(Number::Integer(n)) => Some(n),
                _ => None,
            });
            decimals.append_option(match number {
                Some(Number::Decimal(x)) => Some(x),
                _ => None,
            });
        }
        arrays.push(Arc::new(labels.finish()));
        arrays.push(Arc::new(integers.finish()));
        if format.decimals() {
            arrays.push(Arc::new(decimals.finish()));
        }
    }
    Ok(arrays)
}

struct Compiler<'a> {
    allowed: &'a [String],
    format: Format,
    nodes: usize,
    values: usize,
}

pub(crate) fn predicate(
    filter: &Filter,
    allowed: &[String],
    format: Format,
) -> Result<String, String> {
    let mut compiler = Compiler {
        allowed,
        format,
        nodes: 0,
        values: 0,
    };
    compiler.clause(&filter.0, 1)
}

// SQL NOT would leave an absent numeric value UNKNOWN. A negated filter
// must include every row that did not match the positive filter.
fn complement(condition: String) -> String {
    format!("({condition}) IS NOT TRUE")
}

// Existing indexes encode missing fields, explicit nulls and [] identically.
fn presence(i: usize, present: bool) -> String {
    let comparison = if present { ">" } else { "=" };
    format!("array_length({}) {comparison} 0", columns::labels(i))
}

impl Compiler<'_> {
    fn clause(&mut self, clause: &Clause, depth: usize) -> Result<String, String> {
        self.nodes += 1;
        if depth > MAX_DEPTH || self.nodes > MAX_NODES {
            return Err(format!(
                "filter exceeds depth {MAX_DEPTH} or {MAX_NODES} nodes"
            ));
        }
        match clause {
            Clause::And { and } => self.group(and, " AND ", depth),
            Clause::Or { or } => self.group(or, " OR ", depth),
            Clause::Not { not } => self.clause(not, depth + 1).map(complement),
            Clause::Test { field, op, value } => {
                let i = self
                    .allowed
                    .iter()
                    .position(|f| f == field)
                    .ok_or("unknown filterable attribute")?;
                self.values += value.as_array().map_or(1, Vec::len);
                if self.values > MAX_VALUES {
                    return Err(format!("filter exceeds {MAX_VALUES} values"));
                }
                op.compile(i, value, self.format)
            }
        }
    }

    fn group(&mut self, clauses: &[Clause], joiner: &str, depth: usize) -> Result<String, String> {
        if clauses.is_empty() {
            return Err("filter groups cannot be empty".into());
        }
        let clauses = clauses
            .iter()
            .map(|c| self.clause(c, depth + 1))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(format!("({})", clauses.join(joiner)))
    }
}

impl Op {
    fn compile(self, i: usize, value: &Value, format: Format) -> Result<String, String> {
        let labels = columns::labels(i);
        match self {
            Self::Eq | Self::Ne if value.is_null() => Ok(presence(i, matches!(self, Self::Ne))),
            Self::Exists => Ok(presence(
                i,
                value.as_bool().ok_or("exists requires a boolean")?,
            )),
            Self::Ne => Self::Eq.compile(i, value, format).map(complement),
            Self::Nin => Self::In.compile(i, value, format).map(complement),
            Self::Eq => Ok(format!("array_has({labels}, '{}')", token(value, format)?)),
            Self::In | Self::All => {
                let list = value
                    .as_array()
                    .filter(|v| !v.is_empty())
                    .ok_or("in, nin and all require a nonempty array")?;
                let mode = if matches!(self, Self::In) {
                    "any"
                } else {
                    "all"
                };
                let items = list
                    .iter()
                    .map(|v| token(v, format).map(|s| format!("'{s}'")))
                    .collect::<Result<Vec<_>, _>>()?;
                Ok(format!(
                    "array_has_{mode}({labels}, [{}])",
                    items.join(", ")
                ))
            }
            Self::Between => {
                let Some([lo, hi]) = value.as_array().map(Vec::as_slice) else {
                    return Err("between requires exactly two bounds".into());
                };
                let (Some(lo), Some(hi)) = (Number::parse(lo, format), Number::parse(hi, format))
                else {
                    return Err(format!("between requires a {}", number_name(format)));
                };
                if lo > hi {
                    return Err("between bounds must be in ascending order".into());
                }
                Ok(format!(
                    "({} AND {})",
                    lo.compare_sql(i, Self::Gte, format),
                    hi.compare_sql(i, Self::Lte, format)
                ))
            }
            Self::Gt | Self::Gte | Self::Lt | Self::Lte => {
                let n = Number::parse(value, format).ok_or_else(|| {
                    format!("range comparisons require a {}", number_name(format))
                })?;
                Ok(n.compare_sql(i, self, format))
            }
        }
    }
}

pub(crate) fn sort_values(
    allowed: &[String],
    doc: &Fields,
    format: Format,
) -> Result<Vec<Value>, String> {
    allowed
        .iter()
        .map(|field| {
            let value = doc.get(field).unwrap_or(&Value::Null);
            if !value.is_null() && typed(value, format).is_none() {
                return Err(format!(
                    "{field} must be null, a boolean, a {} or string up to {MAX_STRING_BYTES} bytes",
                    number_name(format)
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
            // A field name can contain a colon. The direction cannot.
            let (field, direction) = term
                .rsplit_once(':')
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
        predicate(&filter, &["tags".into(), "level".into()], Format::V1)
    }

    fn decimal(value: Value) -> Result<String, String> {
        let filter = serde_json::from_value(value).map_err(|e| e.to_string())?;
        predicate(&filter, &["tags".into(), "level".into()], Format::V2)
    }

    #[test]
    fn stores_typed_lists_and_scalar_ranges_in_schema_order() {
        let allowed = ["tags".into(), "level".into()];
        let first = json!({"tags":["7", 7, true, "그래프"], "level": -3});
        let second = json!({"tags": null, "level": [2]});
        let empty = Fields::new();
        let docs = [
            first.as_object().unwrap(),
            second.as_object().unwrap(),
            &empty,
        ];
        let schema = Arc::new(Schema::new(fields(&allowed, Format::V1)));
        let batch =
            RecordBatch::try_new(schema, arrays(&allowed, &docs, Format::V1).unwrap()).unwrap();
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
    fn negation_preserves_nested_groups_and_missing_ranges() {
        let input = json!({"not": {"or": [
            {"field": "level", "op": "between", "value": [-2, 5]},
            {"field": "tags", "op": "eq", "value": "a'b"}
        ]}});
        let filter: Filter = serde_json::from_value(input.clone()).unwrap();
        assert_eq!(serde_json::to_value(&filter).unwrap(), input);
        assert_eq!(
            compile(input).unwrap(),
            "(((f1_num >= -2 AND f1_num <= 5) OR array_has(f0, 's612762'))) IS NOT TRUE"
        );
        let range = json!({"field": "level", "op": "gt", "value": 0});
        assert_eq!(
            compile(json!({"not": range})).unwrap(),
            "(f1_num > 0) IS NOT TRUE"
        );
        for (positive, negative, value) in
            [("eq", "ne", json!(7)), ("in", "nin", json!(["7", true, 7]))]
        {
            let test = |op| json!({"field": "tags", "op": op, "value": value});
            assert_eq!(
                compile(test(negative)).unwrap(),
                compile(json!({"not": test(positive)})).unwrap()
            );
        }
    }

    #[test]
    fn existence_and_null_compare_the_indexed_values() {
        let docs = [
            json!({}),
            json!({"tags": null}),
            json!({"tags": []}),
            json!({"tags": false}),
            json!({"tags": 0}),
            json!({"tags": ""}),
        ];
        let docs = docs.each_ref().map(|doc| doc.as_object().unwrap());
        let arrays = self::arrays(&["tags".into()], &docs, Format::V1).unwrap();
        assert_eq!(
            arrays[0].as_list::<i32>().value_offsets(),
            &[0, 0, 0, 0, 1, 2, 3]
        );
        for (op, present, sql) in [
            ("eq", false, "array_length(f0) = 0"),
            ("ne", true, "array_length(f0) > 0"),
        ] {
            assert_eq!(
                compile(json!({"field":"tags", "op":op, "value":null})).unwrap(),
                sql
            );
            assert_eq!(
                compile(json!({"field":"tags", "op":"exists", "value":present})).unwrap(),
                sql
            );
        }
    }

    #[test]
    fn between_is_inclusive_and_accepts_equal_endpoints() {
        for (lo, hi) in [(i64::MIN, i64::MAX), (0, 0)] {
            let query = json!({"field":"level", "op":"between", "value":[lo, hi]});
            assert_eq!(
                compile(query).unwrap(),
                format!("(f1_num >= {lo} AND f1_num <= {hi})")
            );
        }
    }

    #[test]
    fn rejects_ambiguous_unknown_and_invalid_filters() {
        for bad in [
            json!({"and":[]}),
            json!({"and":[],"or":[]}),
            json!({"not":[]}),
            json!({"not":null}),
            json!({"not":{"field":"hidden","op":"ne","value":null}}),
            json!({"not":{"field":"tags","op":"ne","value":"x"},"and":[]}),
            json!({"field":"tags","op":"ne","value":[]}),
            json!({"field":"tags","op":"nin","value":[]}),
            json!({"field":"tags","op":"nin","value":[null]}),
            json!({"field":"tags","op":"exists","value":1}),
            json!({"field":"tags","op":"exists","value":null}),
            json!({"field":"level","op":"between","value":[1]}),
            json!({"field":"level","op":"between","value":[0,1,2]}),
            json!({"field":"level","op":"between","value":[1,0]}),
            json!({"field":"level","op":"between","value":[0,1.5]}),
            json!({"field":"level","op":"between","value":[0,u64::MAX]}),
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
        let between = json!({"field":"level","op":"between","value":[0,1]});
        let almost = json!({"field":"tags","op":"nin","value":vec![0;MAX_VALUES-1]});
        assert!(compile(json!({"or":[almost, {"not":between}]})).is_err());
        assert!(compile(json!({"not":{"and": vec![leaf.clone(); MAX_NODES-1]}})).is_err());
        let mut nested = leaf;
        for _ in 1..MAX_DEPTH {
            nested = json!({"and":[nested]});
        }
        assert!(compile(nested.clone()).is_ok());
        assert!(compile(json!({"or":[nested]})).is_err());
        assert!(compile(json!({"not":nested})).is_err());
    }

    #[test]
    fn sorts_numbers_then_text_and_keeps_missing_values_last() {
        let fields = ["name".into(), "score".into()];
        let order = Sort::parse(&["score:desc".into(), "name:asc".into()], &fields).unwrap();
        let values =
            |doc: Value| sort_values(&fields, doc.as_object().unwrap(), Format::V1).unwrap();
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
        assert!(sort_values(&fields, doc.as_object().unwrap(), Format::V1).is_err());
    }

    #[test]
    fn decimals_and_integers_share_one_exact_order() {
        let max = i64::MAX;
        for (value, sql) in [
            (json!(5), "(f1_num > 5 OR f1_dec > 5.0)"),
            (json!(5.0), "(f1_num > 5 OR f1_dec > 5.0)"),
            (json!(-2.5), "(f1_num > -3 OR f1_dec > -2.5)"),
            (json!(1e-7), "(f1_num > 0 OR f1_dec > 1e-7)"),
        ] {
            let query = json!({"field":"level","op":"gt","value":value});
            assert_eq!(decimal(query).unwrap(), sql);
        }
        assert_eq!(
            decimal(json!({"field":"level","op":"between","value":[0.5,3]})).unwrap(),
            "((f1_num > 0 OR f1_dec >= 0.5) AND (f1_num <= 3 OR f1_dec <= 3.0))"
        );
        assert_eq!(
            decimal(json!({"field":"level","op":"lt","value":2.5})).unwrap(),
            "(f1_num <= 2 OR f1_dec < 2.5)"
        );
        assert_eq!(
            decimal(json!({"field":"tags","op":"in","value":[2.50, 2.0, -0.0]})).unwrap(),
            "array_has_any(f0, ['d2.5e0', 'i2', 'i0'])"
        );
        for bad in [json!(u64::MAX), json!(1e30), json!("1.5"), json!([1.5])] {
            assert!(decimal(json!({"field":"level","op":"gt","value":bad})).is_err());
        }
        let ordered = json!([
            i64::MIN,
            -2.5,
            -2,
            -1e-20,
            -1e-21,
            0,
            1e-21,
            0.1,
            1,
            1.5,
            9_007_199_254_740_992_i64,
            9_007_199_254_740_993_i64,
            max
        ]);
        let numbers: Vec<_> = ordered
            .as_array()
            .unwrap()
            .iter()
            .map(|v| Number::parse(v, Format::V2).unwrap())
            .collect();
        assert!(numbers.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn decimal_columns_hold_single_values_only() {
        let allowed = ["level".into()];
        let docs = [
            json!({"level":1.5}),
            json!({"level":2.0}),
            json!({"level":[1.5, 2]}),
        ];
        let docs = docs.each_ref().map(|doc| doc.as_object().unwrap());
        let columns = arrays(&allowed, &docs, Format::V2).unwrap();
        assert_eq!(columns.len(), fields(&allowed, Format::V2).len());
        let integers = columns[1].as_primitive::<Int64Type>();
        assert_eq!(integers.iter().collect::<Vec<_>>(), [None, Some(2), None]);
        let decimals = columns[2].as_primitive::<arrow_array::types::Float64Type>();
        assert_eq!(decimals.iter().collect::<Vec<_>>(), [Some(1.5), None, None]);
        // Older tables have no decimal column, so the value must be refused.
        assert_eq!(arrays(&allowed, &docs, Format::V1).unwrap_err().0, 0);
        assert!(sort_values(&allowed, docs[0], Format::V1).is_err());
        assert!(sort_values(&allowed, docs[0], Format::V2).is_ok());
    }

    #[test]
    fn a_field_name_can_contain_a_colon() {
        let fields = ["dc:date".into()];
        assert!(Sort::parse(&["dc:date:desc".into()], &fields).is_ok());
        assert!(Sort::parse(&["dc:date".into()], &fields).is_err());
    }

    #[test]
    fn nested_input_takes_linear_memory() {
        // An untagged enum would copy this string once per level.
        let mut text = format!(
            r#"{{"field":"tags","op":"eq","value":"{}"}}"#,
            "x".repeat(1 << 20)
        );
        for _ in 0..60 {
            text = format!(r#"{{"and":[{text}]}}"#);
        }
        let filter: Filter = serde_json::from_str(&text).unwrap();
        assert!(predicate(&filter, &["tags".into()], Format::V1).is_err());
        assert_eq!(serde_json::to_string(&filter).unwrap(), text);
    }
}
