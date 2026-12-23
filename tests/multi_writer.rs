//! Each writer opens its own LanceDB connection, even when sharing a process.

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream},
    process::{Child, Command, Stdio},
    sync::{Arc, mpsc},
    thread,
    time::Duration,
};

use axum::{
    Router,
    body::{Body, to_bytes},
    http::Request,
};
use lancedb_textq::app;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tower::ServiceExt;

const KEY: &str = "textq-multi-writer-test-admin";

async fn open(dir: &TempDir) -> Router {
    app(dir.path().to_str().unwrap(), KEY, vec![])
        .await
        .unwrap()
}

fn request(path: &str, data: Value) -> Request<Body> {
    Request::builder()
        .method(if data.is_null() { "DELETE" } else { "POST" })
        .uri(path)
        .header("authorization", format!("Bearer {KEY}"))
        .header("content-type", "application/json")
        .body(Body::from(data.to_string()))
        .unwrap()
}

fn create(index: &str) -> Request<Body> {
    request(
        "/indexes",
        json!({
            "name":index,
            "searchableAttributes":[
                {"field":"title","type":"substring"},
                {"field":"body","type":"fulltext"}
            ]
        }),
    )
}

fn doc(id: &str, revision: i64, title: &str) -> Value {
    json!({"id":id, "_version":revision, "title":title, "body":"graph traversal"})
}

fn write(index: &str, docs: &[Value]) -> Request<Body> {
    request(
        &format!("/indexes/{index}/documents"),
        json!({"documents":docs}),
    )
}

async fn send(service: &Router, request: Request<Body>, expected: &[u16]) -> (u16, Value) {
    let path = request.uri().clone();
    let response = service.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
    assert!(
        expected.contains(&status),
        "{path}: HTTP {status}: {}",
        String::from_utf8_lossy(&bytes)
    );
    (status, serde_json::from_slice(&bytes).unwrap())
}

async fn race<const N: usize>(
    requests: [(&Router, Request<Body>); N],
    expected: &'static [u16],
) -> Vec<(u16, Value)> {
    let barrier = Arc::new(Barrier::new(N));
    let tasks = requests.map(|(app, req)| {
        let app = app.clone();
        let start = barrier.clone();
        tokio::spawn(async move {
            start.wait().await;
            send(&app, req, expected).await
        })
    });
    futures::future::try_join_all(tasks).await.unwrap()
}

async fn hits(app: &Router, index: &str, q: &str) -> Vec<Value> {
    let req = request(
        &format!("/indexes/{index}/search"),
        json!({"q":q,"fuzzy":false,"limit":100}),
    );
    let (_, result) = send(app, req, &[200]).await;
    let rows = result["hits"].as_array().unwrap();
    assert_eq!(result["total"], rows.len());
    rows.clone()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn competing_definitions_have_one_winner_visible_to_every_writer() {
    let dir = TempDir::new().unwrap();
    let apps = [
        open(&dir).await,
        open(&dir).await,
        open(&dir).await,
        open(&dir).await,
    ];
    let requests = std::array::from_fn::<_, 4, _>(|i| {
        let create = request(
            "/indexes",
            json!({
                "name":"items", "primaryKey":format!("key{i}"),
                "searchableAttributes":[{"field":"title","type":"substring"}]
            }),
        );
        (&apps[i], create)
    });
    let responses = race(requests, &[201, 409]).await;
    assert_eq!(responses.iter().filter(|r| r.0 == 201).count(), 1);
    let winner = responses.iter().position(|r| r.0 == 201).unwrap();
    let mut writers = std::collections::HashSet::new();
    for app in &apps {
        let read = Request::get("/indexes/items")
            .header("authorization", format!("Bearer {KEY}"))
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            send(app, read, &[200]).await.1["primaryKey"],
            format!("key{winner}")
        );
        let doc = json!({format!("key{winner}"): "same", "_version":1, "title":"a"});
        let response = app.clone().oneshot(write("items", &[doc])).await.unwrap();
        assert_eq!(response.status(), 200);
        assert!(writers.insert(response.headers()["x-textq-writer"].clone()));
    }
    let fresh = open(&dir).await;
    assert_eq!(hits(&fresh, "items", "").await.len(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn racing_creation_and_first_batches_preserve_each_unique_key() {
    let dir = TempDir::new().unwrap();
    let a = open(&dir).await;
    let b = open(&dir).await;

    let created = race([(&a, create("items")), (&b, create("items"))], &[201, 409]).await;
    assert_eq!(created.iter().filter(|r| r.0 == 201).count(), 1);

    let left = doc("a", 1, "left");
    let right = doc("b", 1, "right");
    let latest = doc("c", 8, "winner");
    race(
        [
            (&a, write("items", &[left.clone(), doc("c", 3, "obsolete")])),
            (&b, write("items", &[right.clone(), latest.clone()])),
        ],
        &[200],
    )
    .await;
    for router in [&a, &b] {
        assert_eq!(
            hits(router, "items", "").await,
            [left.clone(), right.clone(), latest.clone()]
        );
        assert!(hits(router, "items", "obsolete").await.is_empty());
        assert_eq!(hits(router, "items", "traversal").await.len(), 3);
    }

    // Two conflicting payloads at one revision must have exactly one winner.
    let choices = [doc("c", 9, "choice A"), doc("c", 9, "choice B")];
    let results = race(
        [
            (&a, write("items", &choices[..1])),
            (&b, write("items", &choices[1..])),
        ],
        &[200],
    )
    .await;
    let winner = results.iter().position(|r| r.1["applied"] == 1).unwrap();
    assert_eq!(results[1 - winner].1["ignored"], 1);
    drop((a, b));
    assert_eq!(
        hits(&open(&dir).await, "items", "").await,
        [left, right, choices[winner].clone()]
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn deletes_survive_optimization_stale_writes_and_restart() {
    let dir = TempDir::new().unwrap();
    let a = open(&dir).await;
    let b = open(&dir).await;
    let c = open(&dir).await;
    for index in ["items", "other"] {
        send(&a, create(index), &[201]).await;
    }
    send(&a, write("items", &[doc("x", 1, "original")]), &[200]).await;
    // Warm independent handles before changing the underlying table.
    for router in [&b, &c] {
        assert_eq!(hits(router, "items", "").await.len(), 1);
    }

    let survivor = doc("y", 1, "unrelated");
    let independent = doc("x", 1, "isolated");
    race(
        [
            (
                &a,
                request("/indexes/items/documents/x?version=7", Value::Null),
            ),
            (
                &b,
                write("items", &[doc("x", 6, "obsolete"), survivor.clone()]),
            ),
            (&c, request("/indexes/items/optimize", json!({}))),
            (&a, write("other", std::slice::from_ref(&independent))),
        ],
        &[200],
    )
    .await;
    drop((a, b, c));

    let reopened = open(&dir).await;
    let (_, retry) = send(&reopened, write("items", &[doc("x", 7, "replay")]), &[200]).await;
    assert_eq!(retry["ignored"], 1);
    assert_eq!(hits(&reopened, "items", "").await, [survivor]);
    assert_eq!(hits(&reopened, "other", "").await, [independent]);
}

// A process-local mutex would pass tests sharing a global registry. Use two
// service binaries and pre-connect both sockets before releasing the writers.
struct Server(Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A server that listens, its address and the rest of its log.
fn launch(dir: &TempDir) -> (Server, SocketAddr, mpsc::Receiver<String>) {
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_lancedb-textq"))
            .env("TEXTQ_URI", dir.path())
            .env("TEXTQ_MASTER_KEY", KEY)
            .env("TEXTQ_SEARCH_KEYS", "[]")
            .env("TEXTQ_WRITE_KEYS", "[]")
            .env("PORT", "0")
            .env("NO_COLOR", "1")
            .env("RUST_LOG", "lancedb_textq=info")
            .env("TOKIO_WORKER_THREADS", "2")
            .env("RAYON_NUM_THREADS", "2")
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let stdout = server.0.stdout.take().unwrap();
    let (tx, log) = mpsc::channel();
    thread::spawn(move || {
        let lines = BufReader::new(stdout).lines().map_while(Result::ok);
        lines.for_each(|line| drop(tx.send(line)));
    });
    let port = loop {
        let line = log.recv_timeout(Duration::from_secs(30));
        let line = line.expect("server listener address");
        if let Some((_, port)) = line.split_once("0.0.0.0:") {
            break port.trim().parse().unwrap();
        }
    };
    (server, (Ipv4Addr::LOCALHOST, port).into(), log)
}

fn start(dir: &TempDir) -> (Server, TcpStream) {
    let (server, addr, _) = launch(dir);
    let timeout = Duration::from_secs(30);
    let socket = TcpStream::connect_timeout(&addr, timeout).unwrap();
    socket.set_read_timeout(Some(timeout)).unwrap();
    socket.set_write_timeout(Some(timeout)).unwrap();
    (server, socket)
}

#[tokio::test]
async fn independent_processes_cannot_overwrite_disjoint_rows() {
    let dir = TempDir::new().unwrap();
    let control = open(&dir).await;
    send(&control, create("items"), &[201]).await;
    let (a, first) = start(&dir);
    let (b, second) = start(&dir);
    let barrier = std::sync::Barrier::new(2);
    let upload = |mut socket: TcpStream, id: &str, version: i64| {
        let body = json!({"documents":[doc(id,1,id),doc("shared",version,id)]}).to_string();
        barrier.wait();
        write!(socket, "POST /indexes/items/documents HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {KEY}\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",body.len()).unwrap();
        let mut result = String::new();
        socket.read_to_string(&mut result).unwrap();
        assert!(result.starts_with("HTTP/1.1 200 "), "{result}");
    };
    thread::scope(|scope| {
        scope.spawn(|| upload(first, "first", 1));
        upload(second, "second", 2);
    });
    drop((a, b, control));
    let reopened = open(&dir).await;
    assert_eq!(
        hits(&reopened, "items", "").await,
        [
            doc("first", 1, "first"),
            doc("second", 1, "second"),
            doc("shared", 2, "second")
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_server_without_connections_also_shuts_down_in_order() {
    let dir = TempDir::new().unwrap();
    // A wrong order can depend on chance, so stop several of them.
    let servers: Vec<_> = (0..8).map(|_| launch(&dir)).collect();
    for (mut server, _, log) in servers {
        terminate(&server);
        assert!(server.0.wait().unwrap().success());
        let log: Vec<_> = log.iter().collect();
        assert!(
            log.iter().any(|line| line.contains("shutting down")),
            "{log:?}"
        );
    }
}

#[cfg(all(unix, feature = "gcs"))]
#[test]
fn a_signal_counts_while_the_server_opens_indexes() {
    // This storage never answers.
    let storage = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let url = format!("http://{}", storage.local_addr().unwrap());
    let account = json!({
        "gcs_base_url":url, "disable_oauth":true,
        "private_key":"", "private_key_id":"", "client_email":""
    });
    let mut server = Server(
        Command::new(env!("CARGO_BIN_EXE_lancedb-textq"))
            .env("TEXTQ_URI", "gs://bucket/db")
            .env("TEXTQ_MASTER_KEY", KEY)
            .env("TEXTQ_PRELOAD_INDEXES", "items")
            .env("GOOGLE_SERVICE_ACCOUNT_KEY", account.to_string())
            .env("GOOGLE_BASE_URL", url)
            .env("GOOGLE_ALLOW_HTTP", "true")
            .env("NO_PROXY", "127.0.0.1")
            .env("PORT", "0")
            .stdout(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let _waiting = storage.accept().unwrap();
    terminate(&server);
    // Without a handler, the signal itself would end the process.
    assert!(server.0.wait().unwrap().success());
}

#[cfg(unix)]
fn terminate(server: &Server) {
    let id = server.0.id().to_string();
    let sent = Command::new("kill").args(["-TERM", &id]).status().unwrap();
    assert!(sent.success());
}
