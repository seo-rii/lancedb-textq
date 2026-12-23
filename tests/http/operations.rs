use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use super::*;
use axum::{
    Json,
    body::Bytes,
    http::StatusCode,
    routing::{get, post as route_post},
};
use chrono::DateTime;
use futures::{StreamExt, future::join_all, stream};
use lancedb_textq::{AppBuilder, MaintenanceConfig, QueueConfig};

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
    // A search key has no use for the larger limit of other routes.
    let write = Body::from(format!("{padding}{{}}"));
    let write = json_request(DOCUMENTS, &format!("Bearer {PUBLIC}"), write);
    let response = app.clone().oneshot(write).await.unwrap();
    assert_eq!(response.status(), 413);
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
async fn requests_that_clients_abandon_are_counted() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let request = json_request(SEARCH, &format!("Bearer {PUBLIC}"), stalled());
    let request = app.clone().oneshot(request);
    let abandoned = tokio::time::timeout(Duration::from_millis(50), request).await;
    assert!(abandoned.is_err());
    let series = "textq_request_duration_seconds_count{method=\"POST\",route=\"/indexes/{index}/search\",status=\"499\"} 1";
    let text = metrics(&app).await;
    assert!(text.contains(series), "{text}");
}

#[tokio::test]
async fn a_server_without_its_storage_is_not_ready() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    drop(dir);
    let error = request(&app, "GET", "/ready", "", Value::Null, 503).await;
    assert_eq!(error["code"], "storage_unavailable");

    // Before its first write a database has no marker, but it is ready.
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    request(&app, "GET", "/ready", "", Value::Null, 200).await;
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
            ..Default::default()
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

#[tokio::test]
async fn a_server_that_writes_removes_old_versions_in_the_background() {
    let dir = TempDir::new().unwrap();
    let start = async |prune_after| {
        let maintenance = MaintenanceConfig {
            // Never reached here. Few changed rows can still mean many versions.
            optimize_after_rows: 1000,
            delay: Duration::from_millis(20),
            prune_after,
            ..Default::default()
        };
        let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
            .maintenance(maintenance)
            .build();
        app.await.unwrap().router()
    };
    let versions = || {
        let versions = dir.path().join("textq_problems.lance/_versions");
        let files = fs::read_dir(versions).unwrap();
        let manifests = files.filter(|file| {
            let path = file.as_ref().unwrap().path();
            path.extension().is_some_and(|kind| kind == "manifest")
        });
        manifests.count()
    };
    let write = async |app: &Router, version: i64| {
        let mut document = doc("a", 1, "graph", "");
        document["_version"] = json!(version);
        post(app, DOCUMENTS, ADMIN, json!({"documents":[document]})).await;
    };
    let runs = "textq_automatic_prunes_total{outcome=\"ok\"}";

    let keep = start(Duration::ZERO).await;
    request(&keep, "POST", "/indexes", ADMIN, config(), 201).await;
    for version in 1..6 {
        write(&keep, version).await;
    }
    let all = versions();
    assert!(all > 5);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(versions(), all);
    assert!(!metrics(&keep).await.contains(runs));

    let prune = start(Duration::from_millis(50)).await;
    write(&prune, 6).await;
    let deadline = Instant::now() + Duration::from_secs(30);
    while !metrics(&prune).await.contains(runs) {
        assert!(Instant::now() < deadline, "no old versions removed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(versions() <= 2, "{}", versions());
    let page = post(&keep, SEARCH, ADMIN, json!({"q":"graph"})).await;
    assert_hits(&page, 1, &["a"]);
    assert_eq!(page["hits"][0]["_version"], 6);
}

#[tokio::test]
async fn a_shutdown_stops_optimizations_but_no_other_requests() {
    let dir = TempDir::new().unwrap();
    let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
        .build()
        .await
        .unwrap();
    let router = app.router();
    request(&router, "POST", "/indexes", ADMIN, config(), 201).await;
    for id in ["a", "b", "c"] {
        write(&router, id).await;
    }
    app.begin_shutdown(Duration::from_secs(3600));
    post(&router, OPTIMIZE, ADMIN, Value::Null).await;
    write(&router, "d").await;

    // The end is now.
    app.begin_shutdown(Duration::ZERO);
    for query in ["", "?minUnindexedRows=1"] {
        let path = format!("{OPTIMIZE}{query}");
        let error = request(&router, "POST", &path, ADMIN, Value::Null, 503).await;
        assert_eq!(error["code"], "busy");
        assert!(error["error"].as_str().unwrap().contains("shutting down"));
        assert!(!dir.path().join(".textq-optimize-problems").exists());
    }
    write(&router, "e").await;
    let page = post(&router, SEARCH, ADMIN, json!({"q":"graph"})).await;
    assert_eq!(page["total"], 5);
    assert!(app.drain(Duration::from_secs(30)).await);
}

const OPTIMIZER: &str = "optimizer-key-0123456789";

#[tokio::test]
async fn the_optimization_key_never_blocks_writers_and_administrators() {
    let dir = TempDir::new().unwrap();
    let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
        .optimize_key(OPTIMIZER)
        .build()
        .await
        .unwrap()
        .router();
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    let bearer = format!("Bearer {OPTIMIZER}");
    let calls: Vec<_> = (0..40)
        .map(|_| {
            tokio::spawn(
                app.clone()
                    .oneshot(json_request(OPTIMIZE, &bearer, stalled())),
            )
        })
        .collect();
    while calls.iter().filter(|call| call.is_finished()).count() < 40 - 32 {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let busy = request(&app, "POST", OPTIMIZE, OPTIMIZER, Value::Null, 503).await;
    assert_eq!(busy["code"], "busy");
    let batch = json!({"documents":[doc("a", 1, "graph", "")]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    post(&app, OPTIMIZE, ADMIN, Value::Null).await;
    for call in &calls {
        call.abort();
    }
    join_all(calls).await;
    post(&app, OPTIMIZE, OPTIMIZER, Value::Null).await;
}

/// A stand-in for Cloud Tasks and the metadata server.
#[derive(Default)]
struct Tasks {
    created: Mutex<Vec<Value>>,
    requests: AtomicUsize,
    broken: AtomicBool,
}

async fn cloud_tasks() -> (QueueConfig, Arc<Tasks>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = format!("http://{}", listener.local_addr().unwrap());
    let tasks = Arc::new(Tasks::default());
    let state = tasks.clone();
    let token = get(|headers: HeaderMap| async move {
        assert_eq!(headers["metadata-flavor"], "Google");
        Json(json!({"access_token":"fake-token", "expires_in":3599, "token_type":"Bearer"}))
    });
    let create = route_post(
        move |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer fake-token");
            state.requests.fetch_add(1, Ordering::SeqCst);
            if state.broken.load(Ordering::SeqCst) {
                return StatusCode::FORBIDDEN;
            }
            let mut created = state.created.lock().unwrap();
            if created.iter().any(|t| t["name"] == body["task"]["name"]) {
                return StatusCode::CONFLICT;
            }
            created.push(body["task"].clone());
            StatusCode::OK
        },
    );
    let queue = "projects/p/locations/l/queues/q";
    let service = Router::new()
        .route(
            "/computeMetadata/v1/instance/service-accounts/default/token",
            token,
        )
        .route(&format!("/v2/{queue}/tasks"), create);
    tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    let config = QueueConfig {
        service_account: Some("runner@p.iam.gserviceaccount.com".into()),
        api: address.clone(),
        metadata: address,
        ..QueueConfig::new(queue, "https://optimizer.example/")
    };
    (config, tasks)
}

async fn queued_app(dir: &TempDir, delay: Duration, queue: Option<QueueConfig>) -> Router {
    let maintenance = MaintenanceConfig {
        optimize_after_rows: if queue.is_some() { 3 } else { 0 },
        delay,
        queue,
        ..Default::default()
    };
    let app = AppBuilder::new(dir.path().to_str().unwrap(), ADMIN)
        .optimize_key(OPTIMIZER)
        .maintenance(maintenance)
        .build();
    app.await.unwrap().router()
}

async fn write(app: &Router, id: &str) {
    let batch = json!({"documents":[doc(id, 1, "graph", "")]});
    post(app, DOCUMENTS, ADMIN, batch).await;
}

#[tokio::test]
async fn writes_in_one_slot_queue_one_task_and_survive_a_broken_queue() {
    let dir = TempDir::new().unwrap();
    let (queue, tasks) = cloud_tasks().await;
    // Long enough that the whole test stays within one slot.
    let slot = Duration::from_secs(1000 * 24 * 3600);
    let first = queued_app(&dir, slot, Some(queue.clone())).await;
    let second = queued_app(&dir, slot, Some(queue.clone())).await;
    request(&first, "POST", "/indexes", ADMIN, config(), 201).await;
    for (app, id) in [(&first, "a"), (&second, "b"), (&first, "c"), (&second, "d")] {
        write(app, id).await;
    }
    assert_eq!(tasks.requests.load(Ordering::SeqCst), 2);
    let created = tasks.created.lock().unwrap().clone();
    assert_eq!(created.len(), 1);
    let task = &created[0];
    let name = task["name"].as_str().unwrap();
    let id = name.strip_prefix("projects/p/locations/l/queues/q/tasks/");
    assert!(id.is_some_and(|id| id.len() == 64), "{name}");
    let at = DateTime::parse_from_rfc3339(task["scheduleTime"].as_str().unwrap()).unwrap();
    assert!(SystemTime::from(at) > SystemTime::now());
    assert_eq!(task["dispatchDeadline"], "1800s");
    assert_eq!(
        task["httpRequest"],
        json!({
            "url": "https://optimizer.example/indexes/problems/optimize?minUnindexedRows=3",
            "httpMethod": "POST",
            "headers": {"x-textq-key": OPTIMIZER},
            "oidcToken": {
                "serviceAccountEmail": "runner@p.iam.gserviceaccount.com",
                "audience": "https://optimizer.example",
            },
        })
    );
    let series = "textq_optimization_tasks_total{outcome=";
    let text = metrics(&first).await;
    assert!(text.contains(&format!("{series}\"ok\"}} 1\n")), "{text}");

    // Writes still succeed, and only one of them waits for the failure.
    tasks.broken.store(true, Ordering::SeqCst);
    let third = queued_app(&dir, slot, Some(queue)).await;
    write(&third, "e").await;
    write(&third, "f").await;
    assert_eq!(tasks.requests.load(Ordering::SeqCst), 3);
    let text = metrics(&third).await;
    assert!(
        text.contains(&format!("{series}\"failed\"}} 1\n")),
        "{text}"
    );
}

#[tokio::test]
async fn queued_checks_continue_until_nothing_is_left() {
    let dir = TempDir::new().unwrap();
    let (queue, tasks) = cloud_tasks().await;
    let app = queued_app(&dir, Duration::from_millis(50), Some(queue)).await;
    let silent = queued_app(&dir, Duration::ZERO, None).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    // The first write builds the indexes, and the others wait for them.
    for id in ["a", "b", "c", "d"] {
        write(&app, id).await;
    }
    // Deliver tasks as Cloud Tasks does, at their time but without the allowance for
    // clocks that disagree.
    let deliver = async |task: Value| {
        let at = DateTime::parse_from_rfc3339(task["scheduleTime"].as_str().unwrap()).unwrap();
        let at = SystemTime::from(at) - Duration::from_secs(5);
        tokio::time::sleep(at.duration_since(SystemTime::now()).unwrap_or_default()).await;
        let call = &task["httpRequest"];
        let url: axum::http::Uri = call["url"].as_str().unwrap().parse().unwrap();
        let request = Request::builder()
            .method(call["httpMethod"].as_str().unwrap())
            .uri(url.path_and_query().unwrap().as_str())
            // Cloud Tasks fills this header with an ID token.
            .header("authorization", "Bearer id-token")
            .header(
                "x-textq-key",
                call["headers"]["x-textq-key"].as_str().unwrap(),
            )
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        body["status"].as_str().unwrap().to_owned()
    };
    let (mut delivered, mut runs) = (0, 0);
    loop {
        let next = tasks.created.lock().unwrap().get(delivered).cloned();
        let Some(task) = next else { break };
        delivered += 1;
        if deliver(task).await == "ok" {
            runs += 1;
            if runs == 1 {
                // This server queues nothing, so only a later check can find these.
                for id in ["e", "f", "g"] {
                    write(&silent, id).await;
                }
            }
        }
        assert!(delivered < 1000, "the checks never end");
    }
    assert_eq!(runs, 2);
    let stats = "/indexes/problems/stats";
    let stats = request(&app, "GET", stats, ADMIN, Value::Null, 200).await;
    let mut indexes = stats["indexes"].as_array().unwrap().iter();
    assert!(indexes.all(|index| index["unindexedRows"] == 0), "{stats}");
}

#[tokio::test]
async fn the_optimization_key_opens_nothing_else() {
    let dir = TempDir::new().unwrap();
    let app = queued_app(&dir, Duration::ZERO, None).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    write(&app, "a").await;
    let batch = json!({"documents":[doc("b", 1, "graph", "")]});
    for (method, path, body) in [
        ("GET", "/indexes", Value::Null),
        ("GET", "/indexes/problems", Value::Null),
        ("DELETE", "/indexes/problems", Value::Null),
        ("GET", "/indexes/problems/stats", Value::Null),
        ("GET", "/indexes/problems/documents/a", Value::Null),
        (
            "DELETE",
            "/indexes/problems/documents/a?version=2",
            Value::Null,
        ),
        ("POST", DOCUMENTS, batch),
        ("POST", SEARCH, json!({"q":"graph"})),
        (
            "POST",
            "/indexes/problems/prune?olderThanHours=1",
            Value::Null,
        ),
        ("GET", "/metrics", Value::Null),
    ] {
        request(&app, method, path, OPTIMIZER, body, 403).await;
    }
    post(&app, OPTIMIZE, OPTIMIZER, Value::Null).await;

    // The separate header wins, because a platform may own the other one.
    let status = async |key: &str, bearer: &str| {
        let request = Request::builder()
            .uri("/indexes")
            .header("x-textq-key", key)
            .header("authorization", format!("Bearer {bearer}"))
            .body(Body::empty())
            .unwrap();
        app.clone().oneshot(request).await.unwrap().status()
    };
    assert_eq!(status(ADMIN, "id-token").await, StatusCode::OK);
    assert_eq!(status("unknown", ADMIN).await, StatusCode::UNAUTHORIZED);
    assert_eq!(status("", ADMIN).await, StatusCode::UNAUTHORIZED);
}
