use std::{fs, path::PathBuf};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::{HeaderMap, Request},
};
use lancedb_textq::{
    CacheConfig, EncryptionConfig, SearchKey, WriteKey, app, app_with_cache, app_with_encryption,
    app_with_write_keys,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

#[path = "http/documents.rs"]
mod documents;
#[path = "http/general.rs"]
mod general;
#[path = "http/natural.rs"]
mod natural;
#[path = "http/operations.rs"]
mod operations;
#[path = "http/query.rs"]
mod query;
#[path = "http/text.rs"]
mod text;

const ADMIN: &str = "test-admin-key-for-textq-http-fixture";
const ROTATED_ADMIN: &str = "test-rotated-admin-key-for-textq-http-fixture";
const PUBLIC: &str = "test-public-key-for-textq-http-fixture";
const WRITER: &str = "test-writer-key-for-textq-http-fixture";
const ALICE: &str = "test-alice-key-for-textq-http-fixture";
const BOB: &str = "test-bob-key-for-textq-http-fixture";
const SEARCH: &str = "/indexes/problems/search";
const DOCUMENTS: &str = "/indexes/problems/documents";
const DELETE_BATCH: &str = "/indexes/problems/documents/delete";
const OPTIMIZE: &str = "/indexes/problems/optimize";
const PRUNE: &str = "/indexes/problems/prune";

fn keys() -> Vec<SearchKey> {
    [(PUBLIC, None), (ALICE, Some("alice")), (BOB, Some("bob"))]
        .into_iter()
        .map(|(key, subject)| SearchKey {
            key: key.into(),
            indexes: vec!["problems".into()],
            subject: subject.map(str::to_owned),
        })
        .collect()
}

async fn open(dir: &TempDir) -> Router {
    app(dir.path().to_str().unwrap(), ADMIN, keys())
        .await
        .unwrap()
}

async fn with_writers(dir: &TempDir, writers: Value) -> anyhow::Result<Router> {
    app_with_write_keys(
        dir.path().to_str().unwrap(),
        ADMIN,
        keys(),
        serde_json::from_value::<Vec<WriteKey>>(writers)?,
        CacheConfig::default(),
        EncryptionConfig::default(),
    )
    .await
}

async fn request_with_headers(
    app: &Router,
    method: &str,
    path: &str,
    key: &str,
    body: Value,
    status: u16,
) -> (HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(path);
    if !key.is_empty() {
        builder = builder.header("authorization", format!("Bearer {key}"));
    }
    let request = if body.is_null() {
        builder.body(Body::empty())
    } else {
        builder
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
    }
    .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, response_body) = response.into_parts();
    let bytes = to_bytes(response_body, 1024 * 1024).await.unwrap();
    assert_eq!(
        parts.status,
        status,
        "{method} {path} {body}: {}",
        String::from_utf8_lossy(&bytes)
    );
    if !matches!(key, ADMIN | ROTATED_ADMIN) || status != 200 {
        assert!(!parts.headers.contains_key("x-textq-cache"));
    }
    (
        parts.headers,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    key: &str,
    body: Value,
    status: u16,
) -> Value {
    request_with_headers(app, method, path, key, body, status)
        .await
        .1
}

async fn admin_search(app: &Router, path: &str, body: Value, expected_cache: &str) -> Value {
    let (headers, result) = request_with_headers(app, "POST", path, ADMIN, body, 200).await;
    assert_eq!(headers["x-textq-cache"], expected_cache);
    result
}

async fn post(app: &Router, path: &str, key: &str, body: Value) -> Value {
    request(app, "POST", path, key, body, 200).await
}

fn config() -> Value {
    json!({
        "name": "problems",
        "primaryKey": "id",
        "numberField": "number",
        "searchableAttributes": [
            {"field": "title", "type": "substring", "ignoreSpaces": true, "koreanInitials": true},
            {"field": "content", "type": "fulltext", "tokenizer": "simple"}
        ],
        "filterableAttributes": ["difficulty", "tags"],
        "sortableAttributes": ["number"],
        "access": {"publicField": "visible", "ownerField": "ownerId"}
    })
}

async fn setup(dir: &TempDir) -> Router {
    let app = open(dir).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    app
}

async fn setup_uncached(dir: &TempDir) -> Router {
    let cache = CacheConfig {
        memory_mib: 0,
        ..Default::default()
    };
    let app = app_with_cache(dir.path().to_str().unwrap(), ADMIN, keys(), cache)
        .await
        .unwrap();
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    app
}

fn doc(id: &str, number: i64, title: &str, content: &str) -> Value {
    json!({
        "id": id, "_version": 1, "number": number, "title": title, "content": content,
        "visible": true, "ownerId": "bob", "difficulty": 5, "tags": ["search", "tree"]
    })
}

fn assert_hits(response: &Value, total: usize, ids: &[&str]) {
    assert_eq!(response["total"], total, "{response}");
    let actual: Vec<_> = response["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["id"].as_str().unwrap())
        .collect();
    assert_eq!(actual, ids, "{response}");
}

#[tokio::test]
async fn result_fields_restrict_payloads_after_ranking_and_partition_the_cache() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut visible = doc("a", 1, "graph", "long body");
    visible["nested"] = json!({"id": 1});
    visible["literal.name"] = json!(null);
    let mut hidden = doc("b", 2, "graph", "private");
    hidden["visible"] = json!(false);
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[visible, hidden]}),
    )
    .await;

    let full = json!({"q":"graph","sort":["number:desc"]});
    let mut projected = full.clone();
    projected["attributesToRetrieve"] = json!(["id", "_version"]);
    let original = admin_search(&app, SEARCH, full.clone(), "miss").await;
    assert_eq!(original["hits"][0]["content"], "private");
    let short = admin_search(&app, SEARCH, projected.clone(), "miss").await;
    assert_eq!(
        short["hits"],
        json!([{"id":"b","_version":1},{"id":"a","_version":1}])
    );
    assert_eq!(short["total"], 2);
    projected["attributesToRetrieve"] = json!(["_version", "id"]);
    assert_eq!(
        admin_search(&app, SEARCH, projected.clone(), "memory").await,
        short
    );
    assert_eq!(
        admin_search(&app, SEARCH, full.clone(), "memory").await,
        original
    );

    let public = post(&app, SEARCH, PUBLIC, projected).await;
    assert_eq!(public["hits"], json!([{"id":"a","_version":1}]));
    assert_eq!(public["total"], 1);
    let batch = json!({"queries":[
        {"index":"problems","q":"graph","attributesToRetrieve":["nested","literal.name","absent"]},
        {"index":"problems","q":"graph","attributesToRetrieve":["nested.id"]},
        {"index":"problems","q":"graph"}
    ]});
    let result = post(&app, "/multi-search", PUBLIC, batch).await;
    assert_eq!(
        result["results"][0]["hits"],
        json!([{"nested":{"id":1},"literal.name":null}])
    );
    assert_eq!(result["results"][1]["hits"], json!([{}]));
    assert_eq!(result["results"][2]["hits"][0]["content"], "long body");

    for invalid in [
        json!(null),
        json!("id"),
        json!([]),
        json!(["id", "id"]),
        json!([" "]),
        json!(["a\nb"]),
        json!(["가".repeat(43)]),
        json!((0..33).map(|n| n.to_string()).collect::<Vec<_>>()),
    ] {
        let bad = json!({"q":"graph","attributesToRetrieve":invalid});
        request(&app, "POST", SEARCH, PUBLIC, bad, 400).await;
    }
    let invalid = json!({"queries":[{"index":"problems","attributesToRetrieve":[]}]});
    request(&app, "POST", "/multi-search", PUBLIC, invalid, 400).await;
}

#[tokio::test]
async fn cache_reuses_normalized_queries_and_distinguishes_search_options() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let batch = json!({"documents": [doc("a", 1, "graph", "a"), doc("b", 2, "graph", "b")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    let first = admin_search(&app, SEARCH, json!({"q": "  GrApH\t"}), "miss").await;
    assert_hits(&first, 2, &["a", "b"]);
    let query = json!({"q": "graph"});
    assert_eq!(
        admin_search(&app, SEARCH, query.clone(), "memory").await,
        first
    );

    // The raw request is invalid even though normalization gives a cached query.
    let overlong = json!({"q": format!("graph{}", " ".repeat(1024))});
    request(&app, "POST", SEARCH, ADMIN, overlong, 400).await;
    request(&app, "POST", SEARCH, "", query, 401).await;

    for mut query in [
        json!({"limit": 1}),
        json!({"offset": 1}),
        json!({"sort": ["number:desc"]}),
        json!({"filter": {"field": "difficulty", "op": "eq", "value": 5}}),
        json!({"filter": {"field": "difficulty", "op": "eq", "value": "5"}}),
        json!({"fuzzy": false}),
    ] {
        query["q"] = json!("graph");
        let result = admin_search(&app, SEARCH, query.clone(), "miss").await;
        assert_eq!(admin_search(&app, SEARCH, query, "memory").await, result);
    }

    let multi = json!({"queries": [
        {"index": "problems", "q": "graph"},
        {"index": "problems", "q": "no matches"},
        {"index": "problems", "q": "NO MATCHES"}
    ]});
    let batch = admin_search(&app, "/multi-search", multi, "memory,miss,memory").await;
    assert_eq!(batch["results"][0], first);
    assert_hits(&batch["results"][1], 0, &[]);
    assert_eq!(batch["results"][1], batch["results"][2]);
}

#[tokio::test]
async fn cache_isolates_subjects_and_tracks_commits_from_other_instances() {
    let dir = TempDir::new().unwrap();
    let reader = setup(&dir).await;
    let writer = open(&dir).await;
    let mut a = doc("a", 1, "graph", "alice");
    a["ownerId"] = json!("alice");
    let mut b = doc("b", 2, "graph", "bob");
    b["visible"] = json!(false);
    post(&writer, DOCUMENTS, ADMIN, json!({"documents": [a, b]})).await;
    let q = json!({"q": "graph"});
    for status in ["miss", "memory"] {
        let all = admin_search(&reader, SEARCH, q.clone(), status).await;
        assert_hits(&all, 2, &["a", "b"]);
        assert_hits(&post(&reader, SEARCH, PUBLIC, q.clone()).await, 1, &["a"]);
        assert_hits(&post(&reader, SEARCH, ALICE, q.clone()).await, 1, &["a"]);
        assert_hits(&post(&reader, SEARCH, BOB, q.clone()).await, 2, &["a", "b"]);
    }

    a["_version"] = json!(2);
    a["visible"] = json!(false);
    post(&writer, DOCUMENTS, ADMIN, json!({"documents": [a]})).await;
    assert_hits(&post(&reader, SEARCH, PUBLIC, q.clone()).await, 0, &[]);
    assert_hits(&post(&reader, SEARCH, ALICE, q.clone()).await, 1, &["a"]);
    assert_hits(&post(&reader, SEARCH, BOB, q.clone()).await, 1, &["b"]);
    let updated = admin_search(&reader, SEARCH, q.clone(), "miss").await;
    assert_eq!(updated["hits"][0]["visible"], false);

    request(
        &writer,
        "DELETE",
        "/indexes/problems/documents/a?version=3",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    assert_hits(&post(&reader, SEARCH, ALICE, q.clone()).await, 0, &[]);
    assert_hits(&admin_search(&reader, SEARCH, q, "miss").await, 1, &["b"]);
}

#[tokio::test]
async fn disabling_both_cache_layers_bypasses_repeated_searches() {
    let dir = TempDir::new().unwrap();
    let app = setup_uncached(&dir).await;
    let batch = json!({"documents": [doc("a", 1, "graph", "")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    for _ in 0..2 {
        let result = admin_search(&app, SEARCH, json!({"q":"graph"}), "bypass").await;
        assert_hits(&result, 1, &["a"]);
    }
}

#[tokio::test]
async fn authentication_and_index_scope_apply_to_every_operation() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    request(&app, "GET", "/health", "", Value::Null, 200).await;
    for key in ["", "test-unrecognized-key-for-textq-http-fixture"] {
        request(&app, "POST", SEARCH, key, json!({"q": ""}), 401).await;
    }
    request(&app, "POST", "/indexes", PUBLIC, config(), 403).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 409).await;
    let batch = json!({"documents": [doc("x", 1, "Isolated", "abc")]});
    request(&app, "POST", DOCUMENTS, ALICE, batch.clone(), 403).await;
    request(&app, "POST", OPTIMIZE, PUBLIC, json!({}), 403).await;
    let prune = format!("{PRUNE}?olderThanHours=1");
    request(&app, "POST", &prune, PUBLIC, Value::Null, 403).await;
    request(
        &app,
        "DELETE",
        "/indexes/problems/documents/x?version=2",
        ALICE,
        Value::Null,
        403,
    )
    .await;
    let mut other = config();
    other["name"] = json!("other");
    request(&app, "POST", "/indexes", ADMIN, other, 201).await;
    post(&app, "/indexes/other/documents", ADMIN, batch).await;
    request(
        &app,
        "POST",
        "/indexes/other/search",
        PUBLIC,
        json!({"q": ""}),
        403,
    )
    .await;
    let mixed = json!({"queries": [
        {"index": "problems", "q": ""}, {"index": "other", "q": ""}
    ]});
    request(&app, "POST", "/multi-search", ALICE, mixed.clone(), 403).await;
    let admin = post(&app, "/multi-search", ADMIN, mixed).await;
    assert_hits(&admin["results"][0], 0, &[]);
    assert_hits(&admin["results"][1], 1, &["x"]);
    assert_eq!(admin["results"][1]["hits"][0]["title"], "Isolated");
}

#[tokio::test]
async fn writers_require_unique_secrets_and_valid_scopes() {
    let dir = TempDir::new().unwrap();
    for writers in [
        json!([{"key":ADMIN, "indexes":["problems"]}]),
        json!([{"key":PUBLIC, "indexes":["problems"]}]),
        json!([{"key":WRITER, "indexes":["problems"]}, {"key":WRITER, "indexes":["other"]}]),
        json!([{"key":"too-short", "indexes":["problems"]}]),
        json!([{"key":WRITER, "indexes":[]}]),
        json!([{"key":WRITER, "indexes":["problems", "*"]}]),
        json!([{"key":WRITER, "indexes":["problems"], "subject":"owner"}]),
    ] {
        assert!(with_writers(&dir, writers).await.is_err());
    }
}

#[tokio::test]
async fn writers_can_only_mutate_documents_in_allowed_indexes() {
    let dir = TempDir::new().unwrap();
    let app = with_writers(&dir, json!([{"key":WRITER, "indexes":["problems"]}]))
        .await
        .unwrap();
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    let batch =
        json!({"documents":[doc("delete", 1, "one", "sample"), doc("x", 2, "two", "sample")]});
    let deletions = json!({"documents":[{"id":"x", "version":2}]});
    let (headers, stats) =
        request_with_headers(&app, "POST", DOCUMENTS, WRITER, batch.clone(), 200).await;
    assert_eq!(stats, json!({"applied":2, "ignored":0}));
    assert!(!headers.contains_key("x-textq-writer"));
    for (method, path, body) in [
        ("POST", "/indexes", config()),
        ("GET", "/indexes/problems", Value::Null),
        ("POST", OPTIMIZE, json!({})),
        ("POST", &format!("{PRUNE}?olderThanHours=1"), Value::Null),
        ("POST", SEARCH, json!({})),
        (
            "POST",
            "/multi-search",
            json!({"queries":[{"index":"problems"}]}),
        ),
        ("POST", "/indexes/other/documents", batch),
        (
            "DELETE",
            "/indexes/other/documents/x?version=2",
            Value::Null,
        ),
        ("POST", "/indexes/other/documents/delete", deletions.clone()),
    ] {
        request(&app, method, path, WRITER, body, 403).await;
    }
    request(&app, "POST", DELETE_BATCH, PUBLIC, deletions.clone(), 403).await;
    request(&app, "POST", DELETE_BATCH, "", deletions.clone(), 401).await;
    assert_hits(
        &post(&app, SEARCH, PUBLIC, json!({})).await,
        2,
        &["delete", "x"],
    );

    // Adding a static POST route must preserve DELETE for this exact ID.
    request(
        &app,
        "DELETE",
        "/indexes/problems/documents/delete?version=2",
        WRITER,
        Value::Null,
        200,
    )
    .await;
    assert_hits(&post(&app, SEARCH, PUBLIC, json!({})).await, 1, &["x"]);
    assert_eq!(
        post(&app, DELETE_BATCH, WRITER, deletions).await["applied"],
        1
    );
    assert_hits(&post(&app, SEARCH, PUBLIC, json!({})).await, 0, &[]);
}

#[tokio::test]
async fn batch_deletes_keep_the_highest_version_for_each_literal_id() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut newer = doc("keep", 1, "current", "sample");
    newer["_version"] = json!(3);
    let original = doc("a/b?c#d", 2, "old", "sample");
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[newer, original]}),
    )
    .await;
    let batch = json!({"documents":[
        {"id":"keep", "version":2},
        {"id":"a/b?c#d", "version":2},
        {"id":"..", "version":3}
    ]});
    assert_eq!(
        post(&app, DELETE_BATCH, ADMIN, batch.clone()).await,
        json!({"applied":2, "ignored":1})
    );
    assert_eq!(
        post(&app, DELETE_BATCH, ADMIN, batch).await,
        json!({"applied":0, "ignored":3})
    );
    drop(app);

    let app = open(&dir).await;
    let mut late = doc("..", 3, "late", "sample");
    late["_version"] = json!(3);
    let replay = json!({"documents":[original, late]});
    assert_eq!(post(&app, DOCUMENTS, ADMIN, replay).await["ignored"], 2);
    assert_hits(&post(&app, SEARCH, ADMIN, json!({})).await, 1, &["keep"]);
    late["_version"] = json!(4);
    post(&app, DOCUMENTS, ADMIN, json!({"documents":[late]})).await;
    assert_hits(
        &post(&app, SEARCH, PUBLIC, json!({})).await,
        2,
        &["..", "keep"],
    );
}

#[tokio::test]
async fn batch_deletes_reject_invalid_input_before_any_change() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[doc("x", 1, "keep", "sample")]}),
    )
    .await;
    let too_many: Vec<_> = (0..1001)
        .map(|id| json!({"id":id.to_string(),"version":1}))
        .collect();
    for invalid in [json!({"documents":[]}), json!({"documents":too_many})] {
        request(&app, "POST", DELETE_BATCH, ADMIN, invalid, 400).await;
    }
    for invalid in [
        json!({"id":"x","version":3}),
        json!({"id":" ", "version":1}),
        json!({"id":"a\n", "version":1}),
        json!({"id":"한".repeat(86), "version":1}),
        json!({"id":2.5, "version":1}),
        json!({"id":true, "version":1}),
        json!({"id":"y", "version":0}),
        json!({"id":"y", "version":-1}),
        json!({"id":"y", "version":1.5}),
        json!({"id":"y", "version":u64::MAX}),
        json!({"id":"y", "_version":1}),
        json!({"id":"y", "version":1, "extra":true}),
    ] {
        let batch = json!({"documents":[{"id":"x","version":2}, invalid]});
        request(&app, "POST", DELETE_BATCH, ADMIN, batch, 400).await;
    }
    assert_hits(&post(&app, SEARCH, ADMIN, json!({})).await, 1, &["x"]);
}

#[tokio::test]
async fn search_ranks_exact_matches_before_substrings_and_unique_full_text_hits() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let batch = json!({"documents": [
        doc("tree", 101, "트리", "tree"),
        doc("deep", 102, "이진트리순회", "tree"),
        doc("report", 103, "테스트 리포트", "report"),
        doc("body", 104, "그래프 탐색", "quicksort"),
        doc("plus", 105, "A+B", "addition"),
        doc("minus", 106, "A-B", "subtraction"),
        doc("cpp", 107, "C++", "programming"),
        doc("c", 108, "C", "programming"),
        doc("title", 109, "Quicksort", "quicksort"),
        doc("partial", 110, "Quicksort exercises", "quicksort"),
        doc("digits", 111, "101", "introduction")
    ]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    for (q, ids) in [
        ("트리", vec!["tree", "deep"]),
        ("그래프탐색", vec!["body"]),
        ("ㄱㄹㅍ", vec!["body"]),
        ("A+B", vec!["plus"]),
        ("C++", vec!["cpp"]),
        ("QUICKSORT", vec!["title", "partial", "body"]),
        ("101", vec!["tree", "digits"]),
    ] {
        let result = post(&app, SEARCH, PUBLIC, json!({"q": q})).await;
        assert_hits(&result, ids.len(), &ids);
    }
}

#[tokio::test]
async fn visibility_and_filters_apply_before_counts_ordering_and_pagination() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut mine = doc("mine", 40, "graph", "private");
    mine["visible"] = json!(false);
    mine["ownerId"] = json!("alice");
    let mut other = doc("other", 60, "graph", "private");
    other["visible"] = json!(false);
    let mut easy = doc("easy", 50, "graph", "basic");
    easy["difficulty"] = json!(1);
    let mut single = doc("single", 20, "graph", "basic");
    single["tags"] = json!(["search"]);
    let batch = json!({"documents": [
        mine, other, easy, single,
        doc("first", 10, "graph", "basic"),
        doc("third", 30, "graph", "basic")
    ]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    let mut query = json!({
        "q": "graph",
        "sort": ["number:desc"],
        "filter": {"and": [
            {"field": "tags", "op": "all", "value": ["tree", "search"]},
            {"field": "difficulty", "op": "gte", "value": 2}
        ]}
    });
    let all = post(&app, SEARCH, ADMIN, query.clone()).await;
    assert_hits(&all, 4, &["other", "mine", "third", "first"]);
    let public = post(&app, SEARCH, PUBLIC, query.clone()).await;
    assert_hits(&public, 2, &["third", "first"]);
    query["limit"] = json!(2);
    let page = post(&app, SEARCH, ALICE, query.clone()).await;
    assert_hits(&page, 3, &["mine", "third"]);
    assert_eq!(page["limit"], 2);
    query["offset"] = json!(2);
    let page = post(&app, SEARCH, ALICE, query).await;
    assert_hits(&page, 3, &["first"]);
    assert_eq!(page["offset"], 2);

    let multi = json!({"queries": [
        {"index": "problems", "q": "private"},
        {"index": "problems", "q": "graph", "sort": ["number:asc"], "limit": 1}
    ]});
    let public = post(&app, "/multi-search", PUBLIC, multi.clone()).await;
    assert_hits(&public["results"][0], 0, &[]);
    assert_hits(&public["results"][1], 4, &["first"]);
    let mine = post(&app, "/multi-search", ALICE, multi).await;
    assert_hits(&mine["results"][0], 1, &["mine"]);
    assert_hits(&mine["results"][1], 5, &["first"]);
}

#[tokio::test]
async fn updates_and_tombstones_reject_out_of_order_events_across_restarts() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let old = doc("x", 1, "original", "marble");
    let mut edited = doc("x", 1, "renamed", "granite");
    edited["_version"] = json!(2);
    edited["visible"] = json!(false);
    let mut conflict = old.clone();
    conflict["_version"] = json!(2);
    for event in [&old, &edited, &old, &conflict] {
        post(&app, DOCUMENTS, ADMIN, json!({"documents": [event]})).await;
    }
    let result = post(&app, SEARCH, PUBLIC, json!({"q": ""})).await;
    assert_hits(&result, 0, &[]);
    let result = post(&app, SEARCH, ADMIN, json!({"q": "marble"})).await;
    assert_hits(&result, 0, &[]);
    let result = post(&app, SEARCH, ADMIN, json!({"q": "granite"})).await;
    assert_hits(&result, 1, &["x"]);
    request(
        &app,
        "DELETE",
        "/indexes/problems/documents/x?version=3",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    let live = doc("y", 2, "survivor", "granite");
    post(&app, DOCUMENTS, ADMIN, json!({"documents": [live]})).await;
    post(&app, OPTIMIZE, ADMIN, json!({})).await;
    drop(app);

    let reopened = open(&dir).await;
    post(&reopened, DOCUMENTS, ADMIN, json!({"documents": [edited]})).await;
    for q in ["", "granite", "survivor"] {
        let result = post(&reopened, SEARCH, ADMIN, json!({"q": q})).await;
        assert_hits(&result, 1, &["y"]);
    }
}

#[tokio::test]
async fn invalid_batches_are_atomic_and_queries_are_bounded() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let duplicate = doc("x", 1, "one", "sample");
    for documents in [json!([]), json!([duplicate, duplicate])] {
        request(
            &app,
            "POST",
            DOCUMENTS,
            ADMIN,
            json!({"documents": documents}),
            400,
        )
        .await;
    }
    let empty = post(&app, SEARCH, ADMIN, json!({"q": ""})).await;
    assert_hits(&empty, 0, &[]);
    for invalid in [
        json!({"q": "", "filter": {"field": "unknown", "op": "eq", "value": "abc"}}),
        json!({"q": "", "filter": {"or": []}}),
        json!({"q": "", "sort": ["title:desc"]}),
        json!({"q": "", "limit": 0}),
        json!({"q": "", "limit": 101}),
    ] {
        request(&app, "POST", SEARCH, ADMIN, invalid, 400).await;
    }
}

#[tokio::test]
async fn full_text_has_no_implicit_top_ten_and_pages_are_deterministic() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let docs: Vec<_> = (1..=37)
        .map(|i| doc(&format!("p{i:02}"), i, "misc", "graph traversal"))
        .collect();
    post(&app, DOCUMENTS, ADMIN, json!({"documents": docs})).await;
    let page = json!({"q":"graph traversal","offset":34,"limit":3});
    for _ in 0..2 {
        let result = post(&app, SEARCH, PUBLIC, page.clone()).await;
        assert_hits(&result, 37, &["p35", "p36", "p37"]);
    }
    let result = post(
        &app,
        SEARCH,
        PUBLIC,
        json!({
            "q":"graph","sort":["number:desc"],"limit":2,"offset":10
        }),
    )
    .await;
    assert_hits(&result, 37, &["p27", "p26"]);
}

#[tokio::test]
async fn quotes_are_literal_and_fuzzy_is_only_a_fallback() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut private = doc("hidden", 9, "Dijkstra", "graph");
    private["visible"] = json!(false);
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            private, doc("quote",2,"O'Reilly","C++ primer"),
            doc("plain",3,"거리","C programming"),
            doc("korean",4,"다익스트라 알고리즘","graph")
        ]}),
    )
    .await;
    for (q, ids) in [
        ("O'Reilly", vec!["quote"]),
        ("' OR true --", vec![]),
        ("C++", vec!["quote"]),
        ("트리", vec![]),
        ("dijkstrb", vec![]),
    ] {
        let found = post(&app, SEARCH, PUBLIC, json!({"q":q})).await;
        assert_hits(&found, ids.len(), &ids);
    }
    let strict = post(
        &app,
        SEARCH,
        PUBLIC,
        json!({"q":"다익스티라","fuzzy":false}),
    )
    .await;
    assert_hits(&strict, 0, &[]);
    let corrected = post(&app, SEARCH, PUBLIC, json!({"q":"다익스티라"})).await;
    assert_hits(&corrected, 1, &["korean"]);
    assert_eq!(corrected["fuzzy"], true);
}

#[tokio::test]
async fn delete_before_insert_and_concurrent_updates_keep_the_latest_revision() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    request(
        &app,
        "DELETE",
        "/indexes/problems/documents/a?version=4",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    let event = |version: i64| {
        let mut d = doc("a", 1, &format!("revision {version}"), "v");
        d["_version"] = json!(version);
        json!({"documents":[d]})
    };
    let stale = post(&app, DOCUMENTS, ADMIN, event(3)).await;
    assert_eq!(stale["ignored"], 1);
    assert_hits(&post(&app, SEARCH, ADMIN, json!({})).await, 0, &[]);
    let _ = tokio::join!(
        post(&app, DOCUMENTS, ADMIN, event(6)),
        post(&app, DOCUMENTS, ADMIN, event(5))
    );
    let top = post(&app, SEARCH, PUBLIC, json!({})).await;
    assert_hits(&top, 1, &["a"]);
    assert_eq!(top["hits"][0]["_version"], 6);
}

#[tokio::test]
#[ignore = "requires scripts/install-ko-dic.sh and LANCE_LANGUAGE_MODEL_HOME"]
async fn korean_morphology_works_before_and_after_optimization() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    let mut definition = config();
    definition["searchableAttributes"][1]["tokenizer"] = json!("ko-dic");
    request(&app, "POST", "/indexes", ADMIN, definition, 201).await;
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            doc("a",1,"문제 1","그래프에서 최단 경로를 구하시오."),
            doc("b",2,"문제 2","트리의 지름을 구하는 문제다.")
        ]}),
    )
    .await;
    for query in ["그래프", "그래프를", "그래프에서"] {
        assert_hits(
            &post(&app, SEARCH, PUBLIC, json!({"q":query})).await,
            1,
            &["a"],
        );
    }
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            doc("c",3,"문제 3","그래프를 너비 우선 탐색으로 순회한다.")
        ]}),
    )
    .await;
    for optimized in [false, true] {
        if optimized {
            post(&app, OPTIMIZE, ADMIN, json!({})).await;
        }
        assert_hits(
            &post(&app, SEARCH, PUBLIC, json!({"q":"그래프 탐색"})).await,
            1,
            &["c"],
        );
        let combined = json!({"query":{"and":[
            {"q":"그래프","fields":["content"]},
            {"not":{"q":"문제 1","fields":["title"],"mode":"exact"}}
        ]},"facets":["difficulty"]});
        let page = post(&app, SEARCH, PUBLIC, combined).await;
        assert_hits(&page, 1, &["c"]);
        assert_eq!(page["facets"]["difficulty"], json!([{"value":5,"count":1}]));
    }
}

#[tokio::test]
#[ignore = "32k synthetic documents; run separately with --ignored --nocapture"]
async fn large_index_smoke() {
    use std::time::Instant;
    let dir = TempDir::new().unwrap();
    // Keep repeated latency samples representative of direct LanceDB searches.
    let app = setup_uncached(&dir).await;
    let titles = [
        "트리",
        "이진트리순회",
        "테스트 리포트",
        "그래프 탐색",
        "그래프에서 찾기",
        "C++",
        "A+B",
        "최단 경로",
    ];
    let start = Instant::now();
    for batch in 0..32 {
        let rows = (0..1000)
            .map(|index| {
                let i = batch * 1000 + index;
                let title = format!("{} {i:05}", titles[i % titles.len()]);
                let content = if i % 3 == 0 {
                    "shortest route"
                } else {
                    "dynamic programming"
                };
                doc(&format!("p{i:05}"), i as i64, &title, content)
            })
            .collect::<Vec<_>>();
        let result = post(&app, DOCUMENTS, ADMIN, json!({"documents":rows})).await;
        assert_eq!(result["applied"], 1000);
    }
    eprintln!("32k writes in {:?}", start.elapsed());
    let start = Instant::now();
    post(&app, OPTIMIZE, ADMIN, json!({})).await;
    eprintln!("optimize in {:?}", start.elapsed());
    let start = Instant::now();
    let page = post(
        &app,
        SEARCH,
        PUBLIC,
        json!({
            "query":{"and":[
                {"q":"트리","fields":["title"]},
                {"q":"shortest route","fields":["content"]}
            ]},
            "facets":["tags"], "sort":["number:desc"], "limit":2, "attributesToRetrieve":["id"]
        }),
    )
    .await;
    let expected: Vec<_> = (0..32_000)
        .rev()
        .filter(|i| i % 8 <= 1 && i % 3 == 0)
        .map(|i| format!("p{i:05}"))
        .collect();
    assert_hits(&page, expected.len(), &[&expected[0], &expected[1]]);
    assert_eq!(page["facets"]["tags"][0]["count"], expected.len());
    eprintln!(
        "combined query with facets over 32k documents in {:?}",
        start.elapsed()
    );
    let cases = [
        ("트리", 8000),
        ("ㄱㄹㅍ", 8000),
        ("최단경로", 4000),
        ("C++", 4000),
        ("shortest route", 10667),
        ("27128", 1),
    ];
    for (q, expected) in cases {
        let mut elapsed = Vec::new();
        for _ in 0..11 {
            let start = Instant::now();
            let result = post(&app, SEARCH, PUBLIC, json!({"q":q})).await;
            elapsed.push(start.elapsed());
            assert_eq!(result["total"], expected, "{q}");
            assert_eq!(result["hits"].as_array().unwrap().len(), expected.min(20));
        }
        elapsed.sort_unstable();
        eprintln!(
            "{q}: {} matches; median {:?}; max {:?}",
            expected, elapsed[5], elapsed[10]
        );
    }
}

#[tokio::test]
async fn oversized_pages_are_returned_intact_but_never_cached() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut large = doc("big", 1, "graph", "content");
    large["unindexed"] = json!("X".repeat(256 * 1024));
    post(&app, DOCUMENTS, ADMIN, json!({"documents": [large]})).await;
    for _ in 0..2 {
        let page = admin_search(&app, SEARCH, json!({"q":"graph"}), "bypass").await;
        assert_eq!(page["hits"][0], large);
    }
}

#[tokio::test]
async fn unresponsive_redis_does_not_block_search_or_memory_caching() {
    let dir = TempDir::new().unwrap();
    // A real listening socket that never replies to any Redis commands.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let cache = CacheConfig {
        redis_url: Some(format!("redis://{}", listener.local_addr().unwrap())),
        redis_timeout_ms: 20,
        ..Default::default()
    };
    let app = app_with_cache(dir.path().to_str().unwrap(), ADMIN, keys(), cache)
        .await
        .unwrap();
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[doc("a", 1, "graph", "")]}),
    )
    .await;
    let q = json!({"q":"graph"});
    let page = admin_search(&app, SEARCH, q.clone(), "miss").await;
    assert_hits(&page, 1, &["a"]);
    assert_eq!(admin_search(&app, SEARCH, q, "memory").await, page);
    listener.set_nonblocking(true).unwrap();
    assert!(
        listener.accept().is_ok(),
        "the Redis connection was never attempted"
    );
}

#[tokio::test]
#[ignore = "requires TEXTQ_TEST_REDIS_URL for an explicitly selected writable Redis or Valkey"]
async fn shared_redis_promotes_hits_and_observes_cross_instance_updates() {
    let dir = TempDir::new().unwrap();
    let url = std::env::var("TEXTQ_TEST_REDIS_URL").expect("set TEXTQ_TEST_REDIS_URL");
    let open_cached = |memory_mib| {
        app_with_cache(
            dir.path().to_str().unwrap(),
            ADMIN,
            keys(),
            CacheConfig {
                memory_mib,
                redis_url: Some(url.clone()),
                ttl_seconds: 15,
                ..Default::default()
            },
        )
    };
    let writer = open_cached(0).await.unwrap();
    let reader = open_cached(1).await.unwrap();
    request(&writer, "POST", "/indexes", ADMIN, config(), 201).await;
    let mut a = doc("a", 1, "graph", "old");
    post(&writer, DOCUMENTS, ADMIN, json!({"documents":[a]})).await;
    let q = json!({"q":"graph"});
    let original = admin_search(&writer, SEARCH, q.clone(), "miss").await;
    assert_hits(&original, 1, &["a"]);
    assert_eq!(
        admin_search(&reader, SEARCH, q.clone(), "redis").await,
        original
    );
    assert_eq!(
        admin_search(&reader, SEARCH, q.clone(), "memory").await,
        original
    );
    assert_hits(&post(&reader, SEARCH, PUBLIC, q.clone()).await, 1, &["a"]);

    let structured = json!({
        "query":{"q":"graph","fields":["title"],"mode":"prefix"},
        "facets":["tags"],"maxValuesPerFacet":1
    });
    let counted = admin_search(&writer, SEARCH, structured.clone(), "miss").await;
    assert_eq!(
        counted["facets"]["tags"],
        json!([{"value":"search","count":1}])
    );
    assert_eq!(
        admin_search(&reader, SEARCH, structured.clone(), "redis").await,
        counted
    );
    assert_hits(
        &admin_search(
            &reader,
            SEARCH,
            json!({
                "query":{"q":"graph","fields":["content"],"mode":"prefix"},
                "facets":["tags"],"maxValuesPerFacet":1
            }),
            "miss",
        )
        .await,
        0,
        &[],
    );

    a["_version"] = json!(2);
    a["visible"] = json!(false);
    a["content"] = json!("new");
    post(&writer, DOCUMENTS, ADMIN, json!({"documents":[a]})).await;
    assert_hits(&post(&reader, SEARCH, PUBLIC, q.clone()).await, 0, &[]);
    let latest = admin_search(&reader, SEARCH, q.clone(), "miss").await;
    assert_eq!(latest["hits"][0]["content"], "new");
    assert_eq!(
        admin_search(&writer, SEARCH, q.clone(), "redis").await,
        latest
    );
    assert_hits(&post(&writer, SEARCH, PUBLIC, q.clone()).await, 0, &[]);
    assert_hits(&post(&writer, SEARCH, ALICE, q.clone()).await, 0, &[]);
    assert_hits(&post(&writer, SEARCH, BOB, q.clone()).await, 1, &["a"]);

    request(
        &writer,
        "DELETE",
        "/indexes/problems/documents/a?version=3",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    let deleted = admin_search(&reader, SEARCH, q.clone(), "miss").await;
    assert_hits(&deleted, 0, &[]);
    assert_eq!(admin_search(&writer, SEARCH, q, "redis").await, deleted);
    let empty = admin_search(&reader, SEARCH, structured, "miss").await;
    assert_eq!(empty["facets"]["tags"], json!([]));
}

fn fixture_key() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

async fn encrypted_app(dir: &TempDir, master: &str, storage_key: &str) -> anyhow::Result<Router> {
    app_with_encryption(
        dir.path().to_str().unwrap(),
        master,
        keys(),
        CacheConfig::default(),
        EncryptionConfig::new(Some(storage_key), None)?,
    )
    .await
}

fn storage_files(dir: &TempDir) -> Vec<PathBuf> {
    let mut pending = vec![dir.path().to_owned()];
    let mut files = Vec::new();
    while let Some(parent) = pending.pop() {
        for entry in fs::read_dir(parent).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                pending.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files
}

#[tokio::test]
async fn encrypted_store_preserves_search_and_permissions_across_master_rotation() {
    const FIELD: &str = "schemaonlyprivatemarker";
    const TERM: &str = "confidentialbodymarker";
    const TITLE: &str = "privatetitlemarker";
    const ID: &str = "privateidentifiermarker";
    let dir = TempDir::new().unwrap();
    let key = fixture_key();
    let writer = encrypted_app(&dir, ADMIN, &key).await.unwrap();
    let mut schema = config();
    // This name only occurs in the schema, never in a document.
    schema["filterableAttributes"] = json!([FIELD]);
    request(&writer, "POST", "/indexes", ADMIN, schema.clone(), 201).await;
    let mut private = doc(ID, 1, TITLE, TERM);
    private["ownerId"] = json!("alice");
    private["visible"] = json!(false);
    let removed = doc("removed", 2, "deletedtitlemarker", TERM);
    let batch = json!({"documents": [private, removed]});
    assert_eq!(post(&writer, DOCUMENTS, ADMIN, batch).await["applied"], 2);
    let q = json!({"q": TERM, "fuzzy": false});
    assert_hits(
        &post(&writer, SEARCH, PUBLIC, q.clone()).await,
        1,
        &["removed"],
    );
    private["_version"] = json!(2);
    private["number"] = json!(3);
    post(&writer, DOCUMENTS, ADMIN, json!({"documents": [private]})).await;
    request(
        &writer,
        "DELETE",
        "/indexes/problems/documents/removed?version=2",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    post(&writer, OPTIMIZE, ADMIN, json!({})).await;
    drop(writer);

    let files = storage_files(&dir);
    for folder in ["data", "_versions", "_indices"] {
        assert!(
            files.iter().any(|p| p.iter().any(|part| part == folder)),
            "no files under {folder}"
        );
    }
    for path in files {
        let bytes = fs::read(&path).unwrap();
        for marker in [
            ID,
            TITLE,
            TERM,
            FIELD,
            "deletedtitlemarker",
            "textq.config.v1",
            &key,
        ] {
            assert!(
                !bytes.windows(marker.len()).any(|w| w == marker.as_bytes()),
                "plaintext marker in {}",
                path.display()
            );
        }
    }

    let reader = encrypted_app(&dir, ROTATED_ADMIN, &key).await.unwrap();
    request(&reader, "POST", SEARCH, ADMIN, q.clone(), 401).await;
    let settings = request(
        &reader,
        "GET",
        "/indexes/problems",
        ROTATED_ADMIN,
        Value::Null,
        200,
    )
    .await;
    assert_eq!(settings, schema);
    for principal in [PUBLIC, BOB] {
        assert_hits(&post(&reader, SEARCH, principal, q.clone()).await, 0, &[]);
    }
    let result = post(&reader, SEARCH, ALICE, q).await;
    assert_hits(&result, 1, &[ID]);
    assert_eq!(result["hits"][0], private);
    let stale = post(
        &reader,
        DOCUMENTS,
        ROTATED_ADMIN,
        json!({"documents": [removed]}),
    )
    .await;
    assert_eq!(stale["ignored"], 1);
    assert_hits(
        &post(&reader, SEARCH, ROTATED_ADMIN, json!({})).await,
        1,
        &[ID],
    );
}

#[tokio::test]
async fn encrypted_store_refuses_missing_or_wrong_keys_at_startup() {
    let dir = TempDir::new().unwrap();
    let key = fixture_key();
    let writer = encrypted_app(&dir, ADMIN, &key).await.unwrap();
    request(&writer, "POST", "/indexes", ADMIN, config(), 201).await;
    drop(writer);

    assert!(
        app(dir.path().to_str().unwrap(), ADMIN, keys())
            .await
            .is_err()
    );
    assert!(encrypted_app(&dir, ADMIN, &fixture_key()).await.is_err());
    let reader = encrypted_app(&dir, ADMIN, &key).await.unwrap();
    assert_hits(&post(&reader, SEARCH, ADMIN, json!({})).await, 0, &[]);
}

#[tokio::test]
async fn encryption_cannot_be_enabled_in_place_on_plaintext_data() {
    let dir = TempDir::new().unwrap();
    let plain = setup(&dir).await;
    let row = doc("plain", 1, "archive", "retained");
    post(&plain, DOCUMENTS, ADMIN, json!({"documents": [row]})).await;
    drop(plain);

    assert!(encrypted_app(&dir, ADMIN, &fixture_key()).await.is_err());
    let reopened = open(&dir).await;
    let results = post(&reopened, SEARCH, ADMIN, json!({"q": "retained"})).await;
    assert_eq!(results["hits"], json!([row]));
}

#[tokio::test]
#[ignore = "writes a 7.5 MiB batch and checks reads across encrypted object boundaries"]
async fn encrypted_large_batch_round_trips_across_multipart_boundaries() {
    let dir = TempDir::new().unwrap();
    let key = fixture_key();
    let writer = encrypted_app(&dir, ADMIN, &key).await.unwrap();
    request(&writer, "POST", "/indexes", ADMIN, config(), 201).await;
    // Make the unindexed payload hard to compress, keeping each search page below 1 MiB.
    let alphabet = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+-";
    let mut stream = blake3::Hasher::new().finalize_xof();
    let rows: Vec<_> = (0..10)
        .map(|i| {
            let mut data = vec![0; 768 * 1024];
            stream.fill(&mut data);
            for b in &mut data {
                *b = alphabet[usize::from(*b & 63)];
            }
            let mut row = doc(&i.to_string(), i, "archive", "test");
            row["attachment"] = Value::String(String::from_utf8(data).unwrap());
            row
        })
        .collect();
    let stats = post(&writer, DOCUMENTS, ADMIN, json!({"documents": rows})).await;
    assert_eq!(stats["applied"], rows.len());
    drop(writer);
    assert!(
        storage_files(&dir)
            .iter()
            .any(|path| fs::metadata(path).unwrap().len() > 5 * 1024 * 1024)
    );
    let reader = encrypted_app(&dir, ADMIN, &key).await.unwrap();
    for offset in [0, 6, 9] {
        let page = post(
            &reader,
            SEARCH,
            ADMIN,
            json!({"limit": 1, "offset": offset}),
        )
        .await;
        assert_eq!(page["total"], rows.len());
        assert!(
            page["hits"][0] == rows[offset],
            "wrong document at {offset}"
        );
    }
}

#[tokio::test]
#[ignore = "requires TEXTQ_TEST_REDIS_URL for an explicitly selected writable Redis or Valkey"]
async fn shared_redis_dedicated_key_is_independent_of_http_master_rotation() {
    let dir = TempDir::new().unwrap();
    let url = std::env::var("TEXTQ_TEST_REDIS_URL").expect("set TEXTQ_TEST_REDIS_URL");
    let storage_key = fixture_key();
    let redis_key = fixture_key();
    let other_key = fixture_key();
    let writer = encrypted_app(&dir, ADMIN, &storage_key).await.unwrap();
    request(&writer, "POST", "/indexes", ADMIN, config(), 201).await;
    let mut row = doc("private", 1, "archive", "retained");
    row["visible"] = json!(false);
    post(&writer, DOCUMENTS, ADMIN, json!({"documents": [row]})).await;
    drop(writer);
    for (master, key, status) in [
        (ADMIN, None, "miss"),
        (ROTATED_ADMIN, None, "redis"),
        (ADMIN, Some(redis_key.as_str()), "miss"),
        (ROTATED_ADMIN, Some(redis_key.as_str()), "redis"),
        (ROTATED_ADMIN, Some(other_key.as_str()), "miss"),
        (ADMIN, Some(other_key.as_str()), "redis"),
        (ADMIN, Some(redis_key.as_str()), "redis"),
    ] {
        let cache = CacheConfig {
            memory_mib: 0,
            redis_url: Some(url.clone()),
            ttl_seconds: 15,
            redis_timeout_ms: 2000,
            ..Default::default()
        };
        let encryption = EncryptionConfig::new(Some(&storage_key), key).unwrap();
        let reader = app_with_encryption(
            dir.path().to_str().unwrap(),
            master,
            keys(),
            cache,
            encryption,
        )
        .await
        .unwrap();
        let (headers, result) = request_with_headers(
            &reader,
            "POST",
            SEARCH,
            master,
            json!({"q": "retained"}),
            200,
        )
        .await;
        assert_eq!(headers["x-textq-cache"], status);
        assert_eq!(result["hits"], json!([row]));
    }
}
