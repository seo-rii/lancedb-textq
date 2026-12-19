use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use lancedb_textq::{SearchKey, app};
use serde_json::{Value, json};
use tempfile::TempDir;
use tower::ServiceExt;

const ADMIN: &str = "test-admin-key-for-textq-http-fixture";
const PUBLIC: &str = "test-public-key-for-textq-http-fixture";
const ALICE: &str = "test-alice-key-for-textq-http-fixture";
const SEARCH: &str = "/indexes/problems/search";
const DOCUMENTS: &str = "/indexes/problems/documents";
const OPTIMIZE: &str = "/indexes/problems/optimize";

async fn open(dir: &TempDir) -> Router {
    let keys = [(PUBLIC, None), (ALICE, Some("alice"))]
        .into_iter()
        .map(|(key, subject)| SearchKey {
            key: key.into(),
            indexes: vec!["problems".into()],
            subject: subject.map(str::to_owned),
        })
        .collect();
    app(dir.path().to_str().unwrap(), ADMIN, keys)
        .await
        .unwrap()
}

async fn request(
    app: &Router,
    method: &str,
    path: &str,
    key: &str,
    body: Value,
    status: u16,
) -> Value {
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
    let actual = response.status();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert_eq!(
        actual,
        status,
        "{method} {path} {body}: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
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
    }
}

#[tokio::test]
#[ignore = "32k synthetic documents; run separately with --ignored --nocapture"]
async fn large_index_smoke() {
    use std::time::Instant;
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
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
