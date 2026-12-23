use std::time::{Duration, Instant};

use super::*;
use axum::body::Bytes;
use futures::{StreamExt, future::join_all, stream};
use lancedb_textq::{AppBuilder, MaintenanceConfig};

/// A request body that starts and never finishes.
fn stalled() -> Body {
    let start = stream::once(async { Ok::<_, std::io::Error>(Bytes::from_static(b"{")) });
    Body::from_stream(start.chain(stream::pending()))
}

fn json_request(path: &str, authorization: &str, body: Body) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri(path)
        .header("authorization", authorization)
        .header("content-type", "application/json")
        .body(body)
        .unwrap()
}

#[tokio::test]
async fn slow_uploads_never_block_other_requests() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let bearer = format!("Bearer {PUBLIC}");
    let uploads: Vec<_> = (0..200)
        .map(|_| {
            let request = json_request(SEARCH, &bearer, stalled());
            tokio::spawn(app.clone().oneshot(request))
        })
        .collect();
    // Requests over the reader limit fail at once. The others wait.
    while uploads.iter().filter(|upload| upload.is_finished()).count() < 200 - 128 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let batch = json!({"documents":[doc("a", 1, "graph", "")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    assert_hits(
        &post(&app, SEARCH, ADMIN, json!({"q":"graph"})).await,
        1,
        &["a"],
    );
    let busy = request(&app, "POST", SEARCH, PUBLIC, json!({}), 503).await;
    assert_eq!(busy["code"], "busy");
    for upload in &uploads {
        upload.abort();
    }
    join_all(uploads).await;
    post(&app, SEARCH, PUBLIC, json!({})).await;
}

#[tokio::test]
async fn an_interrupted_first_write_still_finishes_the_index() {
    let dir = TempDir::new().unwrap();
    let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
        .readers(keys())
        .build()
        .await
        .unwrap();
    let router = app.router();
    request(&router, "POST", "/indexes", ADMIN, config(), 201).await;
    let batch = json!({"documents":[doc("a", 1, "graph", "words")]});
    let write = json_request(
        DOCUMENTS,
        &format!("Bearer {ADMIN}"),
        Body::from(batch.to_string()),
    );
    let mut write = Box::pin(router.clone().oneshot(write));
    // Disconnect as soon as the server has started to work on it.
    let _ = tokio::time::timeout(Duration::from_millis(1), &mut write).await;
    drop(write);
    assert!(app.drain(Duration::from_secs(30)).await);
    let page = post(&router, SEARCH, PUBLIC, json!({"q":"words"})).await;
    assert_hits(&page, 1, &["a"]);
}

#[tokio::test]
async fn malformed_requests_get_json_errors_with_stable_codes() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut nested = json!({"field":"difficulty","op":"eq","value":1});
    for _ in 0..120 {
        nested = json!({"and":[nested]});
    }
    let filter = json!({"filter":nested});
    let query = "/indexes/problems/documents/x?version=soon";
    let recent = format!("{PRUNE}?olderThanHours=0");
    let typo = format!("{PRUNE}?olderThan=5");
    let misspelled = json!({"queries":[{"index":"problems","filterr":{}}]});
    let position = json!({"queries":[{"index":"problems"},{"index":"problems","limit":0}]});
    for (method, path, body, status, code) in [
        ("GET", "/nowhere", Value::Null, 404, "route_not_found"),
        ("PUT", "/indexes", Value::Null, 405, "method_not_allowed"),
        ("POST", SEARCH, filter, 400, "invalid_request"),
        ("POST", "/multi-search", misspelled, 400, "invalid_request"),
        ("POST", "/multi-search", position, 400, "invalid_request"),
        ("DELETE", query, Value::Null, 400, "invalid_request"),
        ("POST", PRUNE, Value::Null, 400, "invalid_request"),
        ("POST", &recent, Value::Null, 400, "invalid_request"),
        ("POST", &typo, Value::Null, 400, "invalid_request"),
        ("GET", "/indexes/none", Value::Null, 404, "index_not_found"),
        (
            "DELETE",
            "/indexes/none",
            Value::Null,
            404,
            "index_not_found",
        ),
        ("POST", "/indexes", config(), 409, "index_exists"),
    ] {
        let error = request(&app, method, path, ADMIN, body, status).await;
        assert_eq!(error["code"], code, "{method} {path}");
        assert!(error["error"].is_string());
    }
    let position = json!({"queries":[{"index":"problems"},{"index":"problems","limit":0}]});
    let error = request(&app, "POST", "/multi-search", ADMIN, position, 400).await;
    assert!(error["error"].as_str().unwrap().starts_with("queries[1]: "));
}

#[tokio::test]
async fn oversized_bodies_are_rejected_by_route() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let padding = " ".repeat(1 << 20);
    let search = |key: &str, body: Body| {
        app.clone()
            .oneshot(json_request(SEARCH, &format!("Bearer {key}"), body))
    };
    let chunks = stream::iter([padding.clone(), "{}".into()]).map(Ok::<_, std::io::Error>);
    for body in [
        Body::from(format!("{padding}{{}}")),
        Body::from_stream(chunks),
    ] {
        let response = search(PUBLIC, body).await.unwrap();
        assert_eq!(response.status(), 413);
        let body = to_bytes(response.into_body(), 1024).await.unwrap();
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["code"], "body_too_large");
    }
    // Document batches keep the larger limit.
    let batch = json!({"documents":[doc("a", 1, "x", "")]}).to_string();
    let write = json_request(
        DOCUMENTS,
        &format!("Bearer {ADMIN}"),
        Body::from(padding + &batch),
    );
    assert_eq!(app.clone().oneshot(write).await.unwrap().status(), 200);
}

#[tokio::test]
async fn bearer_scheme_ignores_case_and_failures_name_it() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    for (authorization, status) in [
        (format!("bearer {PUBLIC}"), 200),
        (format!("BEARER  {PUBLIC}"), 200),
        (format!("Basic {PUBLIC}"), 401),
        (PUBLIC.to_owned(), 401),
        ("Bearer ".to_owned(), 401),
    ] {
        let request = json_request(SEARCH, &authorization, Body::from("{}"));
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), status, "{authorization}");
        let challenge = response.headers().get("www-authenticate");
        assert_eq!(challenge.is_some(), status == 401);
    }
}

#[tokio::test]
async fn administrators_can_list_inspect_and_drop_indexes() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut other = config();
    other["name"] = json!("another");
    request(&app, "POST", "/indexes", ADMIN, other, 201).await;
    let list = request(&app, "GET", "/indexes", ADMIN, Value::Null, 200).await;
    assert_eq!(
        list,
        json!({"indexes":[{"name":"another"},{"name":"problems"}]})
    );

    let stats = "/indexes/problems/stats";
    let empty = request(&app, "GET", stats, ADMIN, Value::Null, 200).await;
    assert_eq!(
        (&empty["documents"], &empty["ready"]),
        (&json!(0), &json!(true))
    );
    let batch = json!({"documents":[doc("a", 1, "x", ""), doc("b", 2, "y", "")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    post(
        &app,
        DELETE_BATCH,
        ADMIN,
        json!({"documents":[{"id":"b","version":2}]}),
    )
    .await;
    let full = request(&app, "GET", stats, ADMIN, Value::Null, 200).await;
    assert_eq!(
        (&full["documents"], &full["tombstones"]),
        (&json!(1), &json!(1))
    );
    assert_eq!((&full["ready"], &full["format"]), (&json!(true), &json!(2)));
    let indexes = full["indexes"].as_array().unwrap();
    assert!(
        indexes
            .iter()
            .any(|i| i["type"] == "FTS" && i["outdated"] == false)
    );
    assert!(indexes.iter().any(|i| i["unindexedRows"] != 0));
    post(&app, OPTIMIZE, ADMIN, Value::Null).await;
    let optimized = request(&app, "GET", stats, ADMIN, Value::Null, 200).await;
    let indexes = optimized["indexes"].as_array().unwrap();
    assert!(
        indexes.iter().all(|i| i["unindexedRows"] == 0),
        "{optimized}"
    );
    let on = |indexes: &[Value], column: &str| indexes.iter().any(|i| i["column"] == column);
    let before = full["indexes"].as_array().unwrap();
    for column in [
        "deleted",
        "doc_public",
        "doc_owner",
        "f0",
        "f0_num",
        "f0_dec",
    ] {
        assert!(on(indexes, column) && !on(before, column), "{column}");
    }

    for (method, path) in [
        ("GET", "/indexes"),
        ("GET", stats),
        ("GET", "/metrics"),
        ("DELETE", "/indexes/problems"),
    ] {
        request(&app, method, path, ALICE, Value::Null, 403).await;
        request(&app, method, path, "", Value::Null, 401).await;
    }
    request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 200).await;
    request(&app, "POST", SEARCH, ALICE, json!({}), 404).await;
    request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 404).await;
}

#[tokio::test]
async fn other_instances_notice_a_dropped_and_recreated_index() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let peer = open(&dir).await;
    let batch = |id: &str| json!({"documents":[doc(id, 1, "graph", "")]});
    post(&app, DOCUMENTS, ADMIN, batch("old")).await;
    let q = json!({"q":"graph"});
    assert_hits(&post(&peer, SEARCH, PUBLIC, q.clone()).await, 1, &["old"]);
    request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 200).await;
    request(&peer, "POST", SEARCH, PUBLIC, q.clone(), 404).await;
    // The new index has the same name, settings and first versions.
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    post(&app, DOCUMENTS, ADMIN, batch("new")).await;
    assert_hits(&post(&peer, SEARCH, PUBLIC, q.clone()).await, 1, &["new"]);

    // This time the peer has no request while the index is missing.
    request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 200).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    let error = request(&peer, "POST", SEARCH, PUBLIC, q.clone(), 503).await;
    assert_eq!(error["code"], "index_replaced");
    assert_hits(&post(&peer, SEARCH, PUBLIC, q).await, 0, &[]);
    post(&peer, DOCUMENTS, ADMIN, batch("peer")).await;
    assert_hits(&post(&app, SEARCH, PUBLIC, json!({})).await, 1, &["peer"]);
}

#[tokio::test]
async fn other_instances_reject_a_request_only_by_the_current_definition() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    let mut changed = config();
    changed["primaryKey"] = json!("slug");
    changed["sortableAttributes"] = json!(["level"]);
    let sorted = json!({"q":"", "sort":["level:asc"]});
    let mut row = doc("a", 1, "graph", "");
    row["slug"] = row["id"].take();
    let queries = json!({"queries":[{"index":"problems", "sort":["level:asc"]}]});
    for (method, path, body) in [
        ("GET", "/indexes/problems", Value::Null),
        ("POST", SEARCH, sorted),
        ("POST", "/multi-search", queries),
        ("POST", DOCUMENTS, json!({"documents":[row]})),
    ] {
        request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
        let peer = open(&dir).await;
        let status = if method == "GET" { 200 } else { 400 };
        request(&peer, method, path, ADMIN, body.clone(), status).await;

        request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 200).await;
        request(&app, "POST", "/indexes", ADMIN, changed.clone(), 201).await;
        let error = request(&peer, method, path, ADMIN, body.clone(), 503).await;
        assert_eq!(error["code"], "index_replaced", "{path}");
        let answer = request(&peer, method, path, ADMIN, body.clone(), 200).await;
        if method == "GET" {
            assert_eq!(answer["primaryKey"], "slug");
        }
        request(&app, "DELETE", "/indexes/problems", ADMIN, Value::Null, 200).await;
        request(&peer, method, path, ADMIN, body, 404).await;
    }
}

#[tokio::test]
async fn pruning_keeps_recent_versions() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    for version in 1..=3 {
        let mut row = doc("a", version, "graph", "");
        row["_version"] = json!(version);
        post(&app, DOCUMENTS, ADMIN, json!({"documents":[row]})).await;
    }
    let path = format!("{PRUNE}?olderThanHours=1");
    let pruned = post(&app, &path, ADMIN, Value::Null).await;
    assert_eq!(pruned, json!({"versions":0,"bytes":0}));
    assert_hits(
        &post(&app, SEARCH, PUBLIC, json!({"q":"graph"})).await,
        1,
        &["a"],
    );
}

async fn metrics(app: &Router) -> String {
    let request = Request::builder()
        .uri("/metrics")
        .header("authorization", format!("Bearer {ADMIN}"))
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let content_type = response.headers()["content-type"].to_str().unwrap();
    assert!(content_type.starts_with("text/plain"));
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    String::from_utf8(body.to_vec()).unwrap()
}

#[tokio::test]
async fn readiness_and_metrics_reveal_no_private_names() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let ready = request(&app, "GET", "/ready", "", Value::Null, 200).await;
    assert_eq!(ready, json!({"status":"ready"}));
    post(&app, SEARCH, PUBLIC, json!({"q":"secret-query"})).await;
    request(&app, "GET", "/secret-path", ADMIN, Value::Null, 404).await;
    let text = metrics(&app).await;
    let series = "textq_request_duration_seconds_count{method=\"POST\",route=\"/indexes/{index}/search\",status=\"200\"} 1";
    assert!(text.contains(series), "{text}");
    assert!(text.contains("route=\"unmatched\",status=\"404\"} 1"));
    assert!(text.contains("textq_result_pages_total{cache=\"miss\"} 1"));
    assert!(!text.contains("secret") && !text.contains("problems"));
}

#[tokio::test]
async fn optimize_can_wait_for_enough_changes_and_for_other_servers() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let optimize = async |query: &str| {
        let path = format!("{OPTIMIZE}{query}");
        post(&app, &path, ADMIN, Value::Null).await["status"].clone()
    };
    let unindexed = async || {
        let stats = "/indexes/problems/stats";
        let stats = request(&app, "GET", stats, ADMIN, Value::Null, 200).await;
        let indexes = stats["indexes"].as_array().unwrap().clone();
        let rows = indexes.iter().map(|i| i["unindexedRows"].as_u64().unwrap());
        rows.max().unwrap()
    };
    for id in ["a", "b", "c"] {
        let batch = json!({"documents":[doc(id, 1, "graph", "")]});
        post(&app, DOCUMENTS, ADMIN, batch).await;
    }
    // The first write built the indexes, and the other two are not in them yet.
    assert_eq!(unindexed().await, 2);
    assert_eq!(optimize("?minUnindexedRows=3").await, "skipped");
    assert_eq!(unindexed().await, 2);

    // Another server is at work. An explicit call does not depend on it.
    let lease = dir.path().join(".textq-optimize-problems");
    fs::write(&lease, "1").unwrap();
    assert_eq!(optimize("?minUnindexedRows=2").await, "skipped");
    assert_eq!(optimize("").await, "ok");
    assert_eq!(unindexed().await, 0);
    // What it still commits must not reach an index that replaces this one.
    let index = "/indexes/problems";
    let error = request(&app, "DELETE", index, ADMIN, Value::Null, 503).await;
    assert_eq!(error["code"], "busy");
    request(&app, "GET", index, ADMIN, Value::Null, 200).await;
    assert!(lease.exists());
    fs::remove_file(&lease).unwrap();

    let batch = json!({"documents":[doc("d", 1, "graph", "")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    assert_eq!(optimize("?minUnindexedRows=1").await, "ok");
    assert_eq!(unindexed().await, 0);
    assert!(!lease.exists());
    for query in ["?minUnindexedRows=-1", "?minUnindexed=1"] {
        let path = format!("{OPTIMIZE}{query}");
        request(&app, "POST", &path, ADMIN, Value::Null, 400).await;
    }
    request(&app, "DELETE", index, ADMIN, Value::Null, 200).await;
    assert!(!lease.exists());
}

#[tokio::test]
async fn accumulated_writes_start_an_optimization_in_the_background() {
    let dir = TempDir::new().unwrap();
    let start = async |optimize_after_rows| {
        let maintenance = MaintenanceConfig {
            optimize_after_rows,
            delay: Duration::from_millis(20),
        };
        let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
            .maintenance(maintenance)
            .build();
        app.await.unwrap().router()
    };
    let status = async |app: &Router| {
        let stats = "/indexes/problems/stats";
        let stats = request(app, "GET", stats, ADMIN, Value::Null, 200).await;
        let rows = stats["indexes"][0]["unindexedRows"].as_u64().unwrap();
        (rows, metrics(app).await)
    };
    let write = async |app: &Router, id: usize| {
        let batch = json!({"documents":[doc(&id.to_string(), 1, "graph", "")]});
        post(app, DOCUMENTS, ADMIN, batch).await;
    };
    let runs = "textq_automatic_optimizations_total{outcome=\"ok\"}";

    let manual = start(0).await;
    request(&manual, "POST", "/indexes", ADMIN, config(), 201).await;
    for id in 0..6 {
        write(&manual, id).await;
    }
    // This server sees 5 rows from its peer and one of its own.
    let automatic = start(6).await;
    write(&automatic, 6).await;
    let started = Instant::now();
    let deadline = started + Duration::from_secs(30);
    while status(&automatic).await.0 != 0 {
        assert!(Instant::now() < deadline, "no optimization");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    while !status(&automatic).await.1.contains(runs) {
        assert!(Instant::now() < deadline, "not counted");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let first = started.elapsed();

    // Below the limit nothing runs.
    write(&automatic, 7).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let (rows, text) = status(&automatic).await;
    assert_eq!(rows, 1);
    assert!(text.contains(&format!("{runs} 1\n")), "{text}");

    // The next run starts without another write, once the server has rested for nine
    // times as long as the first one took.
    let deadline = Instant::now() + first * 10 + Duration::from_secs(30);
    for id in 8..13 {
        write(&automatic, id).await;
    }
    while status(&automatic).await.0 != 0 {
        assert!(Instant::now() < deadline, "no second optimization");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!status(&manual).await.1.contains(runs));
}
