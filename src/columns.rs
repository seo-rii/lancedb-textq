//! Names of the generated table columns. User field names never reach SQL.
//! Changing one of these breaks every existing index.

pub(crate) const DOC_KEY: &str = "doc_key";
pub(crate) const REVISION: &str = "revision";
pub(crate) const DELETED: &str = "deleted";
pub(crate) const PUBLIC: &str = "doc_public";
pub(crate) const OWNER: &str = "doc_owner";
pub(crate) const NUMBER: &str = "doc_number";
pub(crate) const PAYLOAD: &str = "payload";
pub(crate) const SORT: &str = "sort_data";
pub(crate) const SPELLING: &str = "spelling";
pub(crate) const EMBEDDING: &str = "embedding";
pub(crate) const HAS_EMBEDDING: &str = "has_embedding";
pub(crate) const EMBEDDING_SOURCE: &str = "embedding_source";

// Added by Lance to query results.
pub(crate) const ROW_ID: &str = "_rowid";
pub(crate) const SCORE: &str = "_score";
pub(crate) const DISTANCE: &str = "_distance";

// `i` is a position in searchableAttributes.
pub(crate) fn text(i: usize) -> String {
    format!("text{i}")
}
pub(crate) fn compact(i: usize) -> String {
    format!("compact{i}")
}
pub(crate) fn initials(i: usize) -> String {
    format!("initials{i}")
}
pub(crate) fn body(i: usize) -> String {
    format!("body{i}")
}

// `i` is a position in filterableAttributes.
pub(crate) fn labels(i: usize) -> String {
    format!("f{i}")
}
pub(crate) fn integer(i: usize) -> String {
    format!("f{i}_num")
}
pub(crate) fn decimal(i: usize) -> String {
    format!("f{i}_dec")
}
