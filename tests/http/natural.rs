use super::*;
use lancedb_textq::{SearchProfiles, app_with_profiles};

fn rules() -> Value {
    json!({
        "synonyms":[["DP", "동적 계획법", "dynamic programming"]],
        "related":[{"from":"DP", "to":["memoization"]}],
        "stopWords":["please find","풀 수 있는","찾아줘","문제"],
        "keywords":["배낭","C++"],
        "filters":[{"phrase":"쉬운","filter":{"field":"difficulty","op":"lte","value":5}}]
    })
}

async fn profiled(dir: &TempDir, profile: Value, url: Option<&str>, cache: CacheConfig) -> Router {
    let profiles = SearchProfiles::from_json(
        &json!({"problems": profile}).to_string(),
        url,
        url.map(|_| "fake-test-key"),
        2000,
    )
    .unwrap();
    app_with_profiles(
        dir.path().to_str().unwrap(),
        ADMIN,
        keys(),
        vec![WriteKey {
            key: WRITER.into(),
            indexes: vec!["problems".into()],
        }],
        cache,
        EncryptionConfig::default(),
        profiles,
    )
    .await
    .unwrap()
}

fn vector_config() -> Value {
    let mut index = config();
    index["vector"] = json!({"model":"test-v1","dimensions":2,"fields":["title","content"]});
    index
}

fn vdoc(id: &str, number: i64, title: &str, vector: [f32; 2]) -> Value {
    let mut d = doc(id, number, title, "");
    d["_vector"] = json!(vector);
    d
}

#[tokio::test]
async fn existing_tables_use_rules_only_on_request_and_replace_them_without_reindexing() {
    let dir = TempDir::new().unwrap();
    let legacy = setup(&dir).await;
    let mut hard = doc("hard", 7, "DP 배낭", "");
    hard["difficulty"] = json!(9);
    let mut private = doc("private", 8, "DP 배낭", "");
    private["visible"] = json!(false);
    let mut original = doc("original", 6, "DP", "배낭");
    original["_vector"] = json!("ordinary document data");
    post(&legacy,DOCUMENTS,ADMIN,json!({"documents":[
        original, doc("alias",1,"동적 계획법 배낭","dynamic programming"),
        doc("related",2,"memoization 배낭",""), doc("single",3,"동적 계획법","dynamic programming"),
        hard, private
    ]})).await;
    drop(legacy);
    let app = profiled(&dir, json!({"rules":rules()}), None, CacheConfig::default()).await;
    let simple = post(&app, SEARCH, PUBLIC, json!({"q":"DP"})).await;
    assert_hits(&simple, 2, &["original", "hard"]);
    assert_eq!(simple["hits"][0]["_vector"], "ordinary document data");
    assert!(simple.get("semantic").is_none());
    let q = json!({"q":"DP로 풀 수 있는 쉬운 배낭을 문제 찾아줘?", "natural":{},
        "facets":["difficulty"],"attributesToRetrieve":["id"]});
    let result = post(&app, SEARCH, PUBLIC, q.clone()).await;
    assert_hits(&result, 3, &["original", "alias", "related"]);
    assert_eq!(result["hits"][0], json!({"id":"original"}));
    assert_eq!(
        result["facets"]["difficulty"],
        json!([{"value":5,"count":3}])
    );
    assert_eq!(post(&app, SEARCH, BOB, q.clone()).await["total"], 4);
    let mut title = q;
    title["restrictSearchableAttributes"] = json!(["title"]);
    assert_hits(
        &post(&app, SEARCH, PUBLIC, title).await,
        2,
        &["alias", "related"],
    );
    let reverse = json!({"q":"dynamic programming","natural":{},"sort":["number:asc"]});
    assert_hits(
        &post(&app, SEARCH, PUBLIC, reverse).await,
        4,
        &["alias", "single", "original", "hard"],
    );
    let filter_only =
        json!({"q":"쉬운 문제", "natural":{},"filter":{"field":"difficulty","op":"gt","value":6}});
    assert_hits(&post(&app, SEARCH, PUBLIC, filter_only).await, 0, &[]);
    let relaxed = json!({"q":"DP 배낭","natural":{"minimumMatch":1}});
    let page = post(&app, SEARCH, PUBLIC, relaxed).await;
    assert_eq!(page["total"], 5);
    assert_eq!(page["hits"][4]["id"], "single");
    request(
        &app,
        "POST",
        SEARCH,
        PUBLIC,
        json!({"q":"DP","natural":{"hybrid":{"vector":[1,0]}}}),
        400,
    )
    .await;
    drop(app);
    let app = profiled(
        &dir,
        json!({"rules":{"synonyms":[["DP","memoization"]]}}),
        None,
        CacheConfig::default(),
    )
    .await;
    let changed = json!({"q":"DP","natural":{},"sort":["number:asc"]});
    assert_hits(
        &post(&app, SEARCH, PUBLIC, changed).await,
        3,
        &["related", "original", "hard"],
    );
}

#[tokio::test]
async fn vector_prefilter_precedes_top_k_and_respects_revisions_encryption_and_owners() {
    let dir = TempDir::new().unwrap();
    let storage_key = fixture_key();
    let app = encrypted_app(&dir, ADMIN, &storage_key).await.unwrap();
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    let mut private = vdoc("private", 1, "hidden", [1., 0.]);
    private["visible"] = json!(false);
    let mut excluded = vdoc("excluded", 2, "expensive", [1., 0.]);
    excluded["difficulty"] = json!(10);
    let target = vdoc("visible", 3, "visible", [4., 3.]);
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            private,excluded,target,vdoc("last",4,"other",[3.,4.]),doc("missing",5,"no vector","")
        ]}),
    )
    .await;
    let q = json!({"q":"semantic","natural":{"hybrid":{"vector":[100,0],"k":1}},
        "filter":{"field":"difficulty","op":"lte","value":5},"facets":["difficulty"]});
    for stage in 0..2 {
        if stage == 1 {
            post(&app, OPTIMIZE, ADMIN, json!({})).await;
        }
        let page = post(&app, SEARCH, PUBLIC, q.clone()).await;
        assert_hits(&page, 1, &["visible"]);
        assert_eq!(page["semantic"], "used");
        assert!(page["hits"][0].get("_vector").is_none());
        assert_eq!(page["facets"]["difficulty"], json!([{"value":5,"count":1}]));
        assert_hits(&post(&app, SEARCH, BOB, q.clone()).await, 1, &["private"]);
        assert_hits(&post(&app, SEARCH, ALICE, q.clone()).await, 1, &["visible"]);
    }
    drop(app);
    let app = encrypted_app(&dir, ROTATED_ADMIN, &storage_key)
        .await
        .unwrap();
    assert_hits(
        &post(&app, SEARCH, PUBLIC, q.clone()).await,
        1,
        &["visible"],
    );
    let mut updated = vdoc("visible", 3, "updated", [-1., 0.]);
    updated["_version"] = json!(2);
    post(
        &app,
        DOCUMENTS,
        ROTATED_ADMIN,
        json!({"documents":[updated]}),
    )
    .await;
    post(
        &app,
        DOCUMENTS,
        ROTATED_ADMIN,
        json!({"documents":[target]}),
    )
    .await;
    assert_hits(&post(&app, SEARCH, PUBLIC, q.clone()).await, 1, &["last"]);
    post(
        &app,
        DELETE_BATCH,
        ROTATED_ADMIN,
        json!({"documents":[{"id":"last","version":2}]}),
    )
    .await;
    assert_hits(&post(&app, SEARCH, PUBLIC, q).await, 0, &[]);
}

#[tokio::test]
async fn reciprocal_rank_fusion_is_before_pagination_projection_and_facet_counting() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    post(
        &app,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            doc("pinned",6,"red",""), doc("only_text",5,"pale red",""),
            vdoc("both",4,"deep red",[3.,4.]), vdoc("vector",3,"scarlet",[1.,0.]),
            vdoc("negative",2,"blue",[-1.,0.]), doc("none",1,"yellow","")
        ]}),
    )
    .await;
    let q = json!({"q":"red","natural":{"hybrid":{"vector":[1,0],"k":2}},
        "attributesToRetrieve":["id","_vector"],"facets":["difficulty"]});
    let page = admin_search(&app, SEARCH, q.clone(), "miss").await;
    assert_hits(&page, 4, &["pinned", "both", "vector", "only_text"]);
    assert_eq!(page["hits"][1], json!({"id":"both"}));
    assert_eq!(page["facets"]["difficulty"], json!([{"value":5,"count":4}]));
    assert_eq!(admin_search(&app, SEARCH, q.clone(), "memory").await, page);
    let mut paged = q.clone();
    paged["limit"] = json!(1);
    paged["offset"] = json!(1);
    let page = post(&app, SEARCH, PUBLIC, paged).await;
    assert_hits(&page, 4, &["both"]);
    assert_eq!(page["facets"]["difficulty"][0]["count"], 4);
    let mut other = q.clone();
    other["natural"]["hybrid"]["vector"] = json!([-1, 0]);
    let page = admin_search(&app, SEARCH, other, "miss").await;
    assert_eq!(page["total"], 4);
    assert!(
        page["hits"]
            .as_array()
            .unwrap()
            .iter()
            .any(|doc| doc["id"] == "negative")
    );
    let mut exact = q.clone();
    exact["q"] = json!("6");
    assert_hits(
        &post(&app, SEARCH, PUBLIC, exact).await,
        3,
        &["pinned", "vector", "both"],
    );
    let mut batch = q;
    batch["index"] = json!("problems");
    batch["sort"] = json!(["number:asc"]);
    let results = post(
        &app,
        "/multi-search",
        PUBLIC,
        json!({"queries":[batch,{"index":"problems","q":"red"}]}),
    )
    .await;
    assert_hits(
        &results["results"][0],
        4,
        &["vector", "both", "only_text", "pinned"],
    );
    assert_hits(&results["results"][1], 3, &["pinned", "both", "only_text"]);
}

#[tokio::test]
async fn validation_never_widens_to_a_browse_or_uses_unselected_embedding_fields() {
    let dir = TempDir::new().unwrap();
    let app = profiled(&dir, json!({"rules":rules()}), None, CacheConfig::default()).await;
    let config = vector_config();
    for vector in [
        json!(null),
        json!({"fields":["title"],"model":"a","dimensions":0}),
        json!({"fields":["title","title"],"model":"a","dimensions":2}),
        json!({"fields":["unknown"],"model":"a","dimensions":2}),
        json!({"fields":["title"],"model":"a","dimensions":4097}),
    ] {
        let mut bad = config.clone();
        bad["vector"] = vector;
        request(&app, "POST", "/indexes", ADMIN, bad, 400).await;
    }
    request(&app, "POST", "/indexes", ADMIN, config, 201).await;
    for q in [
        json!({"natural":{}}),
        json!({"natural":null,"q":"valid"}),
        json!({"natural":{},"q":"문제 찾아줘"}),
        json!({"natural":{},"query":{"q":"valid"}}),
        json!({"natural":{},"q":"valid","fuzzy":true}),
        json!({"natural":{"minimumMatch":0},"q":"valid"}),
        json!({"natural":{"minimumMatch":2},"q":"valid"}),
        json!({"natural":{"hybrid":{}},"q":"valid"}),
        json!({"natural":{"hybrid":{"vector":[1,2]}},"q":"쉬운"}),
        json!({"q":"valid","natural":{"hybrid":{"vector":[1,2]}},"restrictSearchableAttributes":["title"]}),
    ] {
        request(&app, "POST", SEARCH, PUBLIC, q, 400).await;
    }
    for bad in [
        json!(null),
        json!({"vector":[0,0]}),
        json!({"vector":[1e100,1]}),
        json!({"vector":[0]}),
        json!({"vector":[1,2],"k":0}),
        json!({"vector":[1,2],"k":1001}),
        json!({"vector":[1,2],"minScore":1.1}),
        json!({"vector":[1,2],"url":"http://localhost"}),
    ] {
        request(
            &app,
            "POST",
            SEARCH,
            PUBLIC,
            json!({"q":"x","natural":{"hybrid":bad}}),
            400,
        )
        .await;
    }
    for bad in [
        json!(null),
        json!([0, 0]),
        json!([0]),
        json!([1e100, 1]),
        json!([1, "bad"]),
    ] {
        let mut invalid = doc("bad", 2, "bad", "");
        invalid["_vector"] = bad;
        request(
            &app,
            "POST",
            DOCUMENTS,
            WRITER,
            json!({"documents":[doc("good",1,"good",""),invalid]}),
            400,
        )
        .await;
    }
    let empty = post(
        &app,
        SEARCH,
        PUBLIC,
        json!({"q":"x","natural":{"hybrid":{"vector":[1,0]}}}),
    )
    .await;
    assert_hits(&empty, 0, &[]);
    assert_eq!(empty["semantic"], "skipped");
    assert_hits(&post(&app, SEARCH, PUBLIC, json!({})).await, 0, &[]);
}

use axum::{Json, http::StatusCode, routing::post as route_post};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

#[derive(Default)]
struct Mock {
    calls: Mutex<Vec<Vec<String>>>,
    unavailable: AtomicBool,
    /// Fail this many requests, then recover.
    interruptions: AtomicUsize,
    /// Permanently reject requests that contain this text.
    rejected: Mutex<Option<&'static str>>,
    dimensions: Mutex<Option<Value>>,
    /// How many requests have been in progress at the same time.
    active: AtomicUsize,
    peak: AtomicUsize,
}

impl Mock {
    fn calls(&self) -> Vec<Vec<String>> {
        self.calls.lock().unwrap().clone()
    }
}

async fn provider() -> (String, Arc<Mock>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/v1/embeddings", listener.local_addr().unwrap());
    let mock = Arc::new(Mock::default());
    let state = mock.clone();
    let service = Router::new().route(
        "/v1/embeddings",
        route_post(move |headers: HeaderMap, Json(value): Json<Value>| {
            let state = state.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer fake-test-key");
                assert_eq!(value["model"], "test-v1");
                let inputs: Vec<String> = serde_json::from_value(value["input"].clone()).unwrap();
                assert!((1..=16).contains(&inputs.len()));
                state.calls.lock().unwrap().push(inputs.clone());
                let active = 1 + state.active.fetch_add(1, Ordering::SeqCst);
                state.peak.fetch_max(active, Ordering::SeqCst);
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                state.active.fetch_sub(1, Ordering::SeqCst);
                *state.dimensions.lock().unwrap() = value.get("dimensions").cloned();
                let rejected = *state.rejected.lock().unwrap();
                if rejected.is_some_and(|text| inputs.iter().any(|input| input.contains(text))) {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({"error":"private-error"})),
                    );
                }
                let interrupted = state
                    .interruptions
                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                    .is_ok();
                if interrupted || state.unavailable.load(Ordering::SeqCst) {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(json!({"error":"private-error"})),
                    );
                }
                let data = inputs
                    .iter()
                    .enumerate()
                    .rev()
                    .map(|(index, text)| {
                        let vector = if text.contains("river") {
                            [0, 1]
                        } else {
                            [1, 0]
                        };
                        json!({"index":index,"embedding":vector})
                    })
                    .collect::<Vec<_>>();
                (StatusCode::OK, Json(json!({"data":data})))
            }
        }),
    );
    let handle = tokio::spawn(async move { axum::serve(listener, service).await.unwrap() });
    (url, mock, handle)
}

fn provider_profile() -> Value {
    json!({"rules":rules(), "embedding":{"model":"test-v1","documentPrefix":"passage: ","queryPrefix":"query: "}})
}

#[tokio::test]
async fn provider_batches_only_new_inputs_and_never_commits_a_failed_batch() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    let mut oak = doc("a", 1, "Oak", "A tree");
    oak["sensitive"] = json!("never export this field");
    let river = doc("b", 2, "River", "");
    let explicit = vdoc("c", 3, "manual", [1., 0.]);
    let same = doc("d", 4, "Oak", "A tree");
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[oak,river,explicit,same,doc("empty",5,"","")]}),
    )
    .await;
    assert_eq!(state.calls(), [["passage: oak\na tree", "passage: river"]]);
    drop(app);
    let mut changed = provider_profile();
    changed["embedding"]["queryPrefix"] = json!("search: ");
    let app = profiled(&dir, changed, Some(&url), CacheConfig::default()).await;
    let mut updated = oak.clone();
    updated["_version"] = json!(2);
    updated["tags"] = json!(["changed"]);
    let result = post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[updated,river]}),
    )
    .await;
    assert_eq!(result, json!({"applied":1,"ignored":1}));
    let result = post(&app, DOCUMENTS, WRITER, json!({"documents":[oak]})).await;
    assert_eq!(result["ignored"], 1);
    assert_eq!(state.calls().len(), 1);
    let q = json!({"q":"forest","natural":{"hybrid":{"vector":[1,0]}}});
    assert_hits(
        &post(&app, SEARCH, PUBLIC, q.clone()).await,
        3,
        &["a", "c", "d"],
    );
    updated["title"] = json!("Riverbank");
    updated["_version"] = json!(3);
    state.unavailable.store(true, Ordering::SeqCst);
    let failed = request(
        &app,
        "POST",
        DOCUMENTS,
        WRITER,
        json!({"documents":[updated, vdoc("new",9,"new",[1.,0.])]}),
        503,
    )
    .await;
    assert_eq!(
        failed,
        json!({"error":"embedding provider unavailable","code":"embedding_unavailable"})
    );
    // The first request and two retries.
    assert_eq!(
        state.calls()[1..],
        [["passage: riverbank\na tree"]; 3].map(Vec::from)
    );
    assert_hits(
        &post(&app, SEARCH, PUBLIC, q.clone()).await,
        3,
        &["a", "c", "d"],
    );
    state.unavailable.store(false, Ordering::SeqCst);
    post(&app, DOCUMENTS, WRITER, json!({"documents":[updated]})).await;
    assert_hits(&post(&app, SEARCH, PUBLIC, q).await, 2, &["c", "d"]);
    assert_eq!(state.calls()[4..], [["passage: riverbank\na tree"]]);
    post(
        &app,
        DELETE_BATCH,
        WRITER,
        json!({"documents":[{"id":"d","version":2}]}),
    )
    .await;
    assert_eq!(state.calls().len(), 5);
    handle.abort();
}

#[tokio::test]
async fn auto_and_no_hits_save_calls_and_transient_fallback_is_never_cached() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    post(&app,DOCUMENTS,WRITER,json!({"documents":[
        vdoc("a",1,"oak tree",[1.,0.]), vdoc("b",2,"woodland",[1.,0.]),vdoc("c",3,"river trail",[0.,1.])
    ]})).await;
    for word in ["1", "999", "oak", "oak tree", "ㄱㄹㅍ", "C++"] {
        let page = post(
            &app,
            SEARCH,
            PUBLIC,
            json!({"q":word,"natural":{"hybrid":{}}}),
        )
        .await;
        assert_eq!(page["semantic"], "skipped");
    }
    let q = json!({"q":"oak","natural":{"hybrid":{"when":"noHits"}}});
    assert_hits(&post(&app, SEARCH, PUBLIC, q).await, 1, &["a"]);
    assert!(state.calls().is_empty());
    let q = json!({"q":"oak","natural":{"hybrid":{"when":"always"}}});
    state.unavailable.store(true, Ordering::SeqCst);
    let offline = admin_search(&app, SEARCH, q.clone(), "bypass").await;
    assert_eq!(offline["semantic"], "unavailable");
    assert_hits(&offline, 1, &["a"]);
    state.unavailable.store(false, Ordering::SeqCst);
    let online = admin_search(&app, SEARCH, q.clone(), "miss").await;
    assert_eq!(online["semantic"], "used");
    assert_hits(&online, 2, &["a", "b"]);
    assert_eq!(
        online,
        admin_search(&app, SEARCH, q.clone(), "memory").await
    );
    let mut page = q.clone();
    page["limit"] = json!(1);
    assert_hits(&post(&app, SEARCH, BOB, page).await, 2, &["a"]);
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[vdoc("d",4,"green",[1.,0.])]}),
    )
    .await;
    assert_hits(
        &admin_search(&app, SEARCH, q, "miss").await,
        3,
        &["a", "b", "d"],
    );
    assert_eq!(state.calls(), [["query: oak"], ["query: oak"]]);
    let vectors = post(
        &app,
        SEARCH,
        PUBLIC,
        json!({"q":"forest","natural":{"hybrid":{}}}),
    )
    .await;
    assert_hits(&vectors, 3, &["a", "b", "d"]);
    assert_eq!(state.calls()[2], ["query: forest"]);
    handle.abort();
}

#[tokio::test]
#[ignore = "requires a disposable TEXTQ_TEST_REDIS_URL"]
async fn shared_redis_scopes_profiles_and_reuses_encrypted_query_embeddings() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let cache = || CacheConfig {
        memory_mib: 0,
        redis_url: Some(std::env::var("TEXTQ_TEST_REDIS_URL").unwrap()),
        ..Default::default()
    };
    let first = profiled(&dir, provider_profile(), Some(&url), cache()).await;
    request(&first, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    post(
        &first,
        DOCUMENTS,
        WRITER,
        json!({"documents":[vdoc("a",1,"wood",[1.,0.]),vdoc("b",2,"river",[0.,1.])]}),
    )
    .await;
    let q = json!({"q":"forest","natural":{"hybrid":{"when":"always"}}});
    assert_hits(
        &admin_search(&first, SEARCH, q.clone(), "miss").await,
        1,
        &["a"],
    );
    let second = profiled(&dir, provider_profile(), Some(&url), cache()).await;
    assert_hits(
        &admin_search(&second, SEARCH, q.clone(), "redis").await,
        1,
        &["a"],
    );
    state.unavailable.store(true, Ordering::SeqCst);
    let mut changed = provider_profile();
    changed["rules"] = json!({"synonyms":[["forest","river"]]});
    let third = profiled(&dir, changed, Some(&url), cache()).await;
    let page = admin_search(&third, SEARCH, q.clone(), "miss").await;
    assert_eq!(page["semantic"], "used");
    assert_eq!(page["total"], 2);
    assert_eq!(state.calls().len(), 1);
    handle.abort();
}

#[tokio::test]
async fn bilingual_guide_examples_cover_filter_intent_for_both_retrievers() {
    let dir = TempDir::new().unwrap();
    let profiles = SearchProfiles::from_json(
        include_str!("../../examples/natural-profiles.json"),
        None,
        None,
        2000,
    )
    .unwrap();
    let reader = SearchKey {
        key: PUBLIC.into(),
        indexes: vec!["guides".into()],
        subject: None,
    };
    let app = app_with_profiles(
        dir.path().to_str().unwrap(),
        ADMIN,
        vec![reader],
        Vec::new(),
        CacheConfig::default(),
        EncryptionConfig::default(),
        profiles,
    )
    .await
    .unwrap();
    let index = serde_json::from_str(include_str!("../../examples/guides.json")).unwrap();
    let documents =
        serde_json::from_str(include_str!("../../examples/guide-documents.json")).unwrap();
    let query: Value =
        serde_json::from_str(include_str!("../../examples/guide-search.json")).unwrap();
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    post(&app, "/indexes/guides/documents", ADMIN, documents).await;
    let search = "/indexes/guides/search";
    let page = post(&app, search, PUBLIC, query).await;
    assert_hits(&page, 4, &["b", "a", "c", "d"]);
    assert_eq!(page["semantic"], "used");
    let ko = post(
        &app,
        search,
        PUBLIC,
        json!({"q":"저렴한 등산 코스를 찾아줘","natural":{}}),
    )
    .await;
    assert_hits(&ko, 2, &["a", "b"]);
    let filter = post(&app, search, PUBLIC, json!({"q":"affordable","natural":{}})).await;
    assert_hits(&filter, 4, &["a", "b", "c", "d"]);
}

#[tokio::test]
#[ignore = "requires ko-dic and LANCE_LANGUAGE_MODEL_HOME"]
async fn korean_morphology_with_natural_rules_preserves_symbols_and_inflected_terms() {
    let dir = TempDir::new().unwrap();
    let app = profiled(&dir, json!({"rules":rules()}), None, CacheConfig::default()).await;
    let mut index = config();
    index["searchableAttributes"][1]["tokenizer"] = json!("ko-dic");
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[
            doc("a",1,"C++","그래프에서 동적 계획법을 사용한다."),
            doc("b",2,"C","그래프에서 최단 경로를 구한다."),
            doc("c",3,"C++","트리의 지름을 구한다.")
        ]}),
    )
    .await;
    for stage in 0..2 {
        if stage == 1 {
            post(&app, OPTIMIZE, ADMIN, json!({})).await;
        }
        for q in ["DP로 그래프를 찾아줘", "C++로 그래프를 찾아줘"] {
            let page = post(&app, SEARCH, PUBLIC, json!({"q":q,"natural":{}})).await;
            assert_hits(&page, 1, &["a"]);
        }
    }
}

#[tokio::test]
async fn a_profile_filter_that_no_longer_fits_blames_the_server() {
    let dir = TempDir::new().unwrap();
    let profile = json!({"rules":{"filters":[
        {"phrase":"cheap","filter":{"field":"price","op":"lt","value":10}}
    ]}});
    let app = profiled(&dir, profile, None, CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    let body = json!({"q":"cheap oak","natural":{}});
    let error = request(&app, "POST", SEARCH, PUBLIC, body, 503).await;
    assert_eq!(error["code"], "server_misconfigured");
    post(&app, SEARCH, PUBLIC, json!({"q":"oak","natural":{}})).await;
}

#[tokio::test]
async fn auto_recognizes_words_and_initials_despite_punctuation() {
    let dir = TempDir::new().unwrap();
    let (url, _, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[vdoc("a", 1, "river", [1., 0.])]}),
    )
    .await;
    for (q, expected) in [
        ("forest", "used"),
        ("forest?", "used"),
        ("\"forest\"", "used"),
        ("ㄳ", "skipped"),
        ("404?", "skipped"),
        ("node.js", "skipped"),
    ] {
        let body = json!({"q":q,"natural":{"hybrid":{"when":"auto"}}});
        let page = post(&app, SEARCH, PUBLIC, body).await;
        assert_eq!(page["semantic"], expected, "{q}");
    }
    handle.abort();
}

#[tokio::test]
async fn providers_that_never_work_blame_the_server() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    let mut index = vector_config();
    index["vector"]["dimensions"] = json!(3);
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    let batch = json!({"documents":[doc("a", 1, "Oak", "")]});
    // The provider returns vectors with two dimensions.
    let error = request(&app, "POST", DOCUMENTS, WRITER, batch.clone(), 503).await;
    assert_eq!(error["code"], "server_misconfigured");
    assert_eq!(state.calls().len(), 1);
    // It rejects every text, as it would with a wrong model.
    *state.rejected.lock().unwrap() = Some("");
    let error = request(&app, "POST", DOCUMENTS, WRITER, batch, 503).await;
    assert_eq!(error["code"], "server_misconfigured");
    assert_eq!(state.calls().len(), 3);
    handle.abort();
}

#[tokio::test]
async fn searches_leave_a_failing_provider_alone_for_a_while() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[vdoc("a", 1, "oak", [1., 0.])]}),
    )
    .await;
    let search = async |q: String| {
        let body = json!({"q":q,"natural":{"hybrid":{"when":"always"}}});
        post(&app, SEARCH, PUBLIC, body).await["semantic"].clone()
    };
    // A success in between starts the count again.
    state.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(search("one".into()).await, "unavailable");
    assert_eq!(search("two".into()).await, "unavailable");
    state.unavailable.store(false, Ordering::SeqCst);
    assert_eq!(search("three".into()).await, "used");
    state.unavailable.store(true, Ordering::SeqCst);
    for i in 0..5 {
        assert_eq!(search(format!("word{i}")).await, "unavailable");
    }
    assert_eq!(state.calls().len(), 6);
    handle.abort();
}

#[tokio::test]
async fn a_multi_search_takes_one_place_at_the_provider() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    let docs = json!({"documents":[vdoc("a", 1, "oak", [1., 0.])]});
    post(&app, DOCUMENTS, WRITER, docs).await;
    let queries: Vec<_> = (0..6)
        .map(|i| {
            let natural = json!({"hybrid":{"when":"always"}});
            json!({"index":"problems","q":format!("word{i}"),"natural":natural})
        })
        .collect();
    let batch = json!({"queries":queries});
    let pages = post(&app, "/multi-search", PUBLIC, batch).await;
    let pages = pages["results"].as_array().unwrap();
    assert!(pages.iter().all(|page| page["semantic"] == "used"));
    assert_eq!(state.calls().len(), 6);
    assert_eq!(state.peak.load(Ordering::SeqCst), 1);
    handle.abort();
}

#[tokio::test]
async fn auto_pins_the_original_title_and_no_provider_call_discloses_hidden_rows() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    let q = json!({"q":"forest","natural":{"hybrid":{"when":"always"}}});
    let empty = post(&app, SEARCH, PUBLIC, q.clone()).await;
    let mut hidden = vdoc("hidden", 1, "forest", [1., 0.]);
    hidden["visible"] = json!(false);
    post(&app, DOCUMENTS, WRITER, json!({"documents":[hidden]})).await;
    assert_eq!(empty, post(&app, SEARCH, PUBLIC, q.clone()).await);
    post(
        &app,
        DELETE_BATCH,
        WRITER,
        json!({"documents":[{"id":"hidden","version":2}]}),
    )
    .await;
    assert_eq!(empty, post(&app, SEARCH, PUBLIC, q.clone()).await);
    post(
        &app,
        DOCUMENTS,
        WRITER,
        json!({"documents":[vdoc("z",3,"please find red",[0.,1.]),vdoc("a",2,"red",[1.,0.])]}),
    )
    .await;
    let mut filtered = q;
    filtered["filter"] = json!({"field":"difficulty","op":"gt","value":10});
    assert_eq!(empty, post(&app, SEARCH, PUBLIC, filtered).await);
    let pin = json!({"q":"please find red","natural":{"hybrid":{}}});
    let result = post(&app, SEARCH, PUBLIC, pin).await;
    assert_eq!(result["semantic"], "skipped");
    assert_hits(&result, 2, &["z", "a"]);
    assert!(state.calls().is_empty());
    handle.abort();
}

#[tokio::test]
async fn document_embeddings_survive_interruptions_and_partial_failures() {
    let dir = TempDir::new().unwrap();
    let (url, state, handle) = provider().await;
    let app = profiled(&dir, provider_profile(), Some(&url), CacheConfig::default()).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    state.interruptions.store(1, Ordering::SeqCst);
    let first = json!({"documents":[doc("a", 1, "Oak", "")]});
    post(&app, DOCUMENTS, WRITER, first).await;
    assert_eq!(state.calls().len(), 2);

    // 40 inputs need three requests. One of them can never succeed.
    let batch: Vec<_> = (0..40)
        .map(|i| doc(&format!("n{i}"), i, &format!("title {i:02}"), ""))
        .collect();
    let batch = json!({"documents": batch});
    *state.rejected.lock().unwrap() = Some("title 20");
    state.calls.lock().unwrap().clear();
    let error = request(&app, "POST", DOCUMENTS, WRITER, batch.clone(), 400).await;
    assert_eq!(error["code"], "invalid_request");
    assert_eq!(
        error["error"],
        "documents[20]: the embedding provider rejects this text"
    );
    // One more with an ordinary text and five to find the document among 16.
    assert_eq!(state.calls().len(), 9);
    assert_eq!(post(&app, SEARCH, ADMIN, json!({})).await["total"], 1);
    *state.rejected.lock().unwrap() = None;
    state.calls.lock().unwrap().clear();
    post(&app, DOCUMENTS, WRITER, batch).await;
    let calls = state.calls();
    assert_eq!(calls.len(), 1, "embedded again: {calls:?}");
    assert!(calls[0].contains(&"passage: title 20".to_owned()));
    assert_eq!(post(&app, SEARCH, ADMIN, json!({})).await["total"], 41);
    handle.abort();
}

#[tokio::test]
async fn embedding_dimensions_are_sent_only_on_request() {
    let (url, state, handle) = provider().await;
    for (requested, expected) in [(false, None), (true, Some(json!(2)))] {
        let dir = TempDir::new().unwrap();
        let mut profile = provider_profile();
        profile["embedding"]["sendDimensions"] = json!(requested);
        let app = profiled(&dir, profile, Some(&url), CacheConfig::default()).await;
        request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
        let batch = json!({"documents":[doc("a", 1, "Oak", "")]});
        post(&app, DOCUMENTS, WRITER, batch).await;
        assert_eq!(*state.dimensions.lock().unwrap(), expected);
    }
    handle.abort();
}

#[tokio::test]
async fn mismatched_embedding_profiles_blame_the_server_once_the_index_exists() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    request(&app, "POST", "/indexes", ADMIN, vector_config(), 201).await;
    drop(app);
    let (url, state, handle) = provider().await;
    let profile = json!({"embedding":{"model":"other"}});
    let app = profiled(&dir, profile.clone(), Some(&url), CacheConfig::default()).await;
    let batch = json!({"documents":[doc("a", 1, "Oak", "")]});
    let error = request(&app, "POST", DOCUMENTS, WRITER, batch, 503).await;
    assert_eq!(error["code"], "server_misconfigured");
    // Searches that need no embedding continue.
    assert_hits(
        &post(&app, SEARCH, PUBLIC, json!({"q":"oak"})).await,
        0,
        &[],
    );
    drop(app);

    // The caller can still correct an index that does not exist yet.
    let dir = TempDir::new().unwrap();
    let app = profiled(&dir, profile, Some(&url), CacheConfig::default()).await;
    for index in [vector_config(), config()] {
        let error = request(&app, "POST", "/indexes", ADMIN, index, 400).await;
        assert_eq!(error["code"], "invalid_request");
    }
    assert!(state.calls().is_empty());
    handle.abort();
}
