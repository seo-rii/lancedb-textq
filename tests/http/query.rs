use super::{
    ADMIN, ALICE, BOB, PUBLIC, admin_search, assert_hits, doc, post, request, setup_uncached,
};
use axum::Router;
use lancedb_textq::{SearchKey, app};
use serde_json::{Value, json};
use tempfile::TempDir;

const SEARCH: &str = "/indexes/library/search";
const DOCUMENTS: &str = "/indexes/library/documents";

#[tokio::test]
async fn quickstart_catalog_search() {
    let dir = TempDir::new().unwrap();
    let catalog_key = SearchKey {
        key: PUBLIC.into(),
        indexes: vec!["catalog".into()],
        subject: None,
    };
    let router = app(dir.path().to_str().unwrap(), ADMIN, vec![catalog_key])
        .await
        .unwrap();
    let config = serde_json::from_str(include_str!("../../examples/catalog.json")).unwrap();
    let docs = serde_json::from_str(include_str!("../../examples/catalog-documents.json")).unwrap();
    let query = serde_json::from_str(include_str!("../../examples/catalog-search.json")).unwrap();
    request(&router, "POST", "/indexes", ADMIN, config, 201).await;
    let batch = post(&router, "/indexes/catalog/documents", ADMIN, docs).await;
    assert_eq!(batch["applied"], 4);
    let page = post(&router, "/indexes/catalog/search", PUBLIC, query).await;
    assert_eq!(
        page,
        json!({
            "hits": [{"sku":"B2","name":"Daypack","price":65}],
            "total": 2, "limit": 1, "offset": 0, "fuzzy": false,
            "facets": {
                "brand": [{"value":"Maple","count":1},{"value":"Pine","count":1}],
                "tags": [{"value":"bags","count":2},{"value":"cabin","count":1}]
            }
        })
    );
}

async fn library(dir: &TempDir) -> Router {
    let readers = [(PUBLIC, None), (ALICE, Some("alice")), (BOB, Some("bob"))]
        .into_iter()
        .map(|(key, subject)| SearchKey {
            key: key.into(),
            indexes: vec!["library".into()],
            subject: subject.map(str::to_owned),
        })
        .collect();
    let router = app(dir.path().to_str().unwrap(), ADMIN, readers)
        .await
        .unwrap();
    let config = json!({
        "name":"library","numberField":"catalogNo",
        "searchableAttributes":[
            {"field":"title","type":"substring","ignoreSpaces":true,"koreanInitials":true},
            {"field":"author","type":"substring"},
            {"field":"summary","type":"fulltext"}
        ],
        "filterableAttributes":["tags","year"],"sortableAttributes":["id","year"],
        "access":{"publicField":"published","ownerField":"authorId"}
    });
    request(&router, "POST", "/indexes", ADMIN, config, 201).await;
    post(&router,DOCUMENTS,ADMIN,json!({"documents":[
        {"id":"a","_version":1,"title":"Wild birds","catalogNo":12,"author":"Ada","summary":"Arctic travel guide","tags":["nature","nature"],"year":2024,"published":true},
        {"id":"b","_version":1,"title":"Birds in winter","author":"Arctic Research","summary":"A travel diary","tags":["nature","diary"],"year":2022,"published":true},
        {"id":"c","_version":1,"title":"C++ for camera users","author":"Ellis","summary":"Wild birds guide","tags":["code"],"year":2021,"published":true},
        {"id":"d","_version":1,"title":"Art of photography","author":"Camera","summary":"Birds in the wild","tags":["nature","photo"],"year":2025,"published":false,"authorId":"alice"},
        {"id":"e","_version":1,"title":"서울 여행 안내","author":"Kim","summary":"Travel guide to Seoul","year":2023,"published":true},
        {"id":"f","_version":1,"title":"100%_O'Brien","author":"Kim","summary":"C++ and SQL","year":2020,"published":true}
    ]})).await;
    router
}

async fn search(app: &Router, key: &str, query: Value) -> Value {
    post(
        app,
        SEARCH,
        key,
        json!({"query":query,"sort":["id:asc"],"attributesToRetrieve":["id"]}),
    )
    .await
}

#[tokio::test]
async fn fields_and_boolean_groups_can_cross_text_and_metadata() {
    let dir = TempDir::new().unwrap();
    let app = library(&dir).await;
    let query = json!({"and":[
        {"or":[
            {"and":[{"q":"birds","fields":["title"]},{"q":"travel","fields":["summary"]}]},
            {"filter":{"field":"tags","op":"eq","value":"photo"}}
        ]},
        {"not":{"q":"diary","fields":["summary"]}}
    ]});
    let page = search(&app, PUBLIC, query.clone()).await;
    assert_hits(&page, 1, &["a"]);
    assert_eq!(page["hits"], json!([{"id":"a"}]));
    assert_eq!(page["fuzzy"], false);
    assert_hits(&search(&app, ALICE, query.clone()).await, 2, &["a", "d"]);
    let filtered = post(
        &app,
        SEARCH,
        ALICE,
        json!({
            "query":query, "filter":{"field":"year","op":"gte","value":2025}, "facets":["tags"]
        }),
    )
    .await;
    assert_hits(&filtered, 1, &["d"]);
    assert_eq!(
        filtered["facets"]["tags"],
        json!([{"value":"nature","count":1},{"value":"photo","count":1}])
    );
    // No positive query clause is needed for a complement. The universe is
    // always the reader's own authorized, live and filtered rows.
    let exclude =
        json!({"not":{"or":[{"q":"travel"},{"filter":{"field":"year","op":"lt","value":2021}}]}});
    assert_hits(&search(&app, BOB, exclude.clone()).await, 1, &["c"]);
    assert_hits(&search(&app, ALICE, exclude).await, 2, &["c", "d"]);
    assert_hits(
        &search(&app, ALICE, json!({"not":{"not":{"q":"photography"}}})).await,
        1,
        &["d"],
    );
    let body = json!({"query":{"not":{"q":"absent"}},"filter":{"field":"year","op":"between","value":[2024,2025]}});
    assert_hits(&post(&app, SEARCH, PUBLIC, body.clone()).await, 1, &["a"]);
    assert_hits(
        &post(&app, SEARCH, ALICE, body.clone()).await,
        2,
        &["a", "d"],
    );
    request(
        &app,
        "DELETE",
        "/indexes/library/documents/a?version=2",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    assert_hits(&post(&app, SEARCH, PUBLIC, body).await, 0, &[]);
}

#[tokio::test]
async fn literals_normalization_and_cross_field_words_have_distinct_meanings() {
    let dir = TempDir::new().unwrap();
    let app = library(&dir).await;
    for (query, expected) in [
        (json!({"q":"birds arctic"}), vec!["a", "b"]),
        (
            json!({"q":"birds arctic","fields":["title","summary"]}),
            vec!["a"],
        ),
        (
            json!({"q":"art travel","mode":"any","fields":["title","summary"]}),
            vec!["a", "b", "e"],
        ),
        (json!({"q":"Wild  BIRDS","mode":"phrase"}), vec!["a", "c"]),
        (json!({"q":"Wild  BIRDS","mode":"exact"}), vec!["a"]),
        (
            json!({"q":"travel guide","mode":"phrase","fields":["summary"]}),
            vec!["a", "e"],
        ),
        (
            json!({"q":"c++","mode":"prefix","fields":["title"]}),
            vec!["c"],
        ),
        (json!({"q":"100%_o'b","mode":"prefix"}), vec!["f"]),
        (json!({"q":"100x","mode":"prefix"}), vec![]),
        (json!({"q":"x' OR true --","mode":"phrase"}), vec![]),
        (json!({"q":"12","fields":["catalogNo"]}), vec!["a"]),
        (json!({"q":"12","fields":["title"]}), vec![]),
        (json!({"q":"ㅅㅇ","fields":["title"]}), vec!["e"]),
        (json!({"q":"서울여행","fields":["title"]}), vec!["e"]),
        (
            json!({"q":"birds","mode":"prefix","fields":["title"]}),
            vec!["b"],
        ),
    ] {
        let result = search(&app, PUBLIC, query).await;
        assert_hits(&result, expected.len(), &expected);
    }
}

#[tokio::test]
async fn scoped_search_partitions_queries_cache_and_spelling_matches() {
    let dir = TempDir::new().unwrap();
    let app = library(&dir).await;
    let title = json!({"q":"camera","restrictSearchableAttributes":["title"]});
    let author = json!({"q":"camera","restrictSearchableAttributes":["author"]});
    assert_hits(
        &admin_search(&app, SEARCH, title.clone(), "miss").await,
        1,
        &["c"],
    );
    assert_hits(
        &admin_search(&app, SEARCH, author.clone(), "miss").await,
        1,
        &["d"],
    );
    assert_hits(
        &admin_search(&app, SEARCH, title, "memory").await,
        1,
        &["c"],
    );
    let complex =
        json!({"query":{"q":"Camera","fields":["title","author"]},"facets":["tags","year"]});
    let canonical = json!({"query":{"q":" camera  ","fields":["author","title"],"mode":"all"},"facets":["year","tags"]});
    let combined = admin_search(&app, SEARCH, complex, "miss").await;
    assert_eq!(
        admin_search(&app, SEARCH, canonical, "memory").await,
        combined
    );
    assert_hits(&post(&app, SEARCH, PUBLIC, author).await, 0, &[]);
    let fuzzy = json!({"q":"camara","restrictSearchableAttributes":["author"]});
    let page = post(&app, SEARCH, ALICE, fuzzy.clone()).await;
    assert_hits(&page, 1, &["d"]);
    assert_eq!(page["fuzzy"], true);
    assert_hits(&post(&app, SEARCH, PUBLIC, fuzzy).await, 0, &[]);
    let batch=post(&app,"/multi-search",PUBLIC,json!({"queries":[
        {"index":"library","query":{"q":"birds","fields":["title"]},"sort":["id:desc"],"facets":["tags"]},
        {"index":"library","query":{"q":"birds","fields":["summary"]},"attributesToRetrieve":["id"]},
        {"index":"library","q":"birds","restrictSearchableAttributes":["author"]}
    ]})).await;
    assert_hits(&batch["results"][0], 2, &["b", "a"]);
    assert_eq!(
        batch["results"][0]["facets"]["tags"][0],
        json!({"value":"nature","count":2})
    );
    assert_eq!(batch["results"][1]["hits"], json!([{"id":"c"}]));
    assert_hits(&batch["results"][2], 0, &[]);
}

#[tokio::test]
async fn field_selection_uses_declared_names_and_relevance_counts_positive_terms() {
    let dir = TempDir::new().unwrap();
    let router = app(dir.path().to_str().unwrap(), ADMIN, vec![])
        .await
        .unwrap();
    request(
        &router,
        "POST",
        "/indexes",
        ADMIN,
        json!({
            "name":"library","searchableAttributes":[
                {"field":"heading.en","type":"substring"},
                {"field":"heading.en","type":"fulltext"},
                {"field":"release notes","type":"fulltext"}
            ],"sortableAttributes":["id"]
        }),
        201,
    )
    .await;
    post(
        &router,
        DOCUMENTS,
        ADMIN,
        json!({"documents":[
            {"id":"a","_version":1,"heading.en":"Blue river","release notes":"Fresh water"},
            {"id":"b","_version":1,"heading.en":"Blue sky","release notes":"River wildlife"},
            {"id":"c","_version":1,"heading.en":"Snow fall","release notes":"Blue sky"}
        ]}),
    )
    .await;
    let scoped = json!({"q":"blue","restrictSearchableAttributes":["release notes"]});
    assert_hits(&post(&router, SEARCH, ADMIN, scoped).await, 1, &["c"]);
    assert_hits(
        &search(&router, ADMIN, json!({"q":"lue","fields":["heading.en"]})).await,
        2,
        &["a", "b"],
    );
    let expression = json!({"or":[
        {"q":"blue","fields":["heading.en"]},
        {"q":"river","fields":["release notes"]}
    ]});
    // a and b have the same heading match class. b also matches the second text clause.
    assert_hits(
        &post(&router, SEARCH, ADMIN, json!({"query":expression})).await,
        2,
        &["b", "a"],
    );
    assert_hits(&search(&router, ADMIN, expression).await, 2, &["a", "b"]);
    let either = json!({"q":"blue river","mode":"all"});
    assert_hits(&search(&router, ADMIN, either).await, 2, &["a", "b"]);
}

#[tokio::test]
async fn invalid_programs_never_widen_search_or_reuse_cached_pages() {
    let dir = TempDir::new().unwrap();
    let app = library(&dir).await;
    let _ = admin_search(&app, SEARCH, json!({}), "miss").await;
    let mut nested = json!({"q":"birds"});
    for _ in 0..8 {
        nested = json!({"not":nested});
    }
    for bad in [
        json!({"query":null}),
        json!({"query":{}}),
        json!({"query":{"and":[]}}),
        json!({"query":{"or":[]}}),
        json!({"query":{"q":"  "}}),
        json!({"query":{"q":"birds","fields":[]}}),
        json!({"query":{"q":"birds","fields":null}}),
        json!({"query":{"q":"birds","fields":["title","title"]}}),
        json!({"query":{"q":"birds","fields":["published"]}}),
        json!({"query":{"q":"birds","mode":"regex"}}),
        json!({"query":{"q":"birds","not":{"q":"travel"}}}),
        json!({"query":{"q":"birds"},"q":"other"}),
        json!({"query":{"q":"birds"},"fuzzy":true}),
        json!({"query":{"q":"birds"},"restrictSearchableAttributes":["title"]}),
        json!({"query":{"q":"x ".repeat(17)}}),
        json!({"query":{"q":"x\u{0}y"}}),
        json!({"query":{"q":"x"},"fuzzy":null}),
        json!({"query":{"and":[{"q":"x ".repeat(16)},{"filter":{"field":"year","op":"exists","value":true}}]}}),
        json!({"query":{"or":vec![json!({"q":"travel"});17]}}),
        json!({"query":{"or":[{"q":"x".repeat(520)},{"q":"y".repeat(510)}]}}),
        json!({"query":{"filter":{"field":"unindexed","op":"eq","value":0}}}),
        json!({"query":nested}),
        json!({"q":"x","restrictSearchableAttributes":null}),
        json!({"q":"x","restrictSearchableAttributes":[]}),
        json!({"q":"x","restrictSearchableAttributes":["title","title"]}),
        json!({"q":"x","restrictSearchableAttributes":["unindexed"]}),
    ] {
        request(&app, "POST", SEARCH, ADMIN, bad.clone(), 400).await;
        let mut item = bad;
        item["index"] = json!("library");
        request(
            &app,
            "POST",
            "/multi-search",
            ADMIN,
            json!({"queries":[item]}),
            400,
        )
        .await;
    }
}

#[tokio::test]
async fn counts_and_sorting_span_multiple_batches_and_never_count_a_row_twice() {
    let dir = TempDir::new().unwrap();
    let app = library(&dir).await;
    let documents= (0..333).map(|i|json!({
        "id":format!("book-{i:03}"),"_version":1,"title":"new release","summary":"new release",
        "year":3000+i,"tags":["book","book",i%2],"published":i%3!=0,"authorId":"alice"
    })).collect::<Vec<_>>();
    post(&app, DOCUMENTS, ADMIN, json!({"documents":documents})).await;
    for (key, total) in [(ALICE, 333), (PUBLIC, 222)] {
        let page = post(
            &app,
            SEARCH,
            key,
            json!({
                "query":{"or":[{"q":"release"},{"q":"new","fields":["summary"]}]},
                "sort":["year:desc"], "offset":200,"limit":5,"facets":["tags"],
                "attributesToRetrieve":["id"],"maxValuesPerFacet":1
            }),
        )
        .await;
        assert_eq!(page["total"], total);
        assert_eq!(page["hits"].as_array().unwrap().len(), 5);
        assert_eq!(
            page["facets"]["tags"],
            json!([{"value":"book","count":total}])
        );
    }
}

#[tokio::test]
async fn many_terms_and_queries_keep_their_order_and_their_errors() {
    let dir = TempDir::new().unwrap();
    let app = setup_uncached(&dir).await;
    // Document n contains the words 0 to n, half of them in the title.
    let words: Vec<_> = (0..12).map(|i| format!("word{i:02}")).collect();
    let docs: Vec<_> = (0..12)
        .map(|n| {
            let part = |odd| {
                let words = words[..=n].iter().enumerate();
                let words = words.filter(|(i, _)| i % 2 == odd).map(|(_, w)| w.clone());
                words.collect::<Vec<_>>().join(" ")
            };
            doc(&format!("{n:02}"), n as i64, &part(0), &part(1))
        })
        .collect();
    post(&app, super::DOCUMENTS, ADMIN, json!({"documents":docs})).await;

    // Every term is a scan of two fields, more than may run at the same time.
    let term = |word: &String| json!({"q":word});
    let terms: Vec<_> = words.iter().map(term).collect();
    let all = json!({"query":{"and":terms}});
    assert_hits(&post(&app, super::SEARCH, ADMIN, all).await, 1, &["11"]);
    let any = post(&app, super::SEARCH, ADMIN, json!({"query":{"or":terms}})).await;
    assert_eq!(any["total"], 12);
    let most = json!({"q":words.join(" "), "natural":{"minimumMatch":7}});
    let most = post(&app, super::SEARCH, ADMIN, most).await;
    let ids = ["11", "10", "09", "08", "07", "06"];
    assert_hits(&most, 6, &ids);

    let single = |word: &String| json!({"index":"problems","q":word,"limit":100});
    let mut queries: Vec<_> = words[2..].iter().map(single).collect();
    let batch = post(&app, "/multi-search", ADMIN, json!({"queries":queries})).await;
    for (i, page) in batch["results"].as_array().unwrap().iter().enumerate() {
        assert_eq!(page["total"], 10 - i, "{page}");
    }
    // The first error by position counts, whichever comes first.
    queries[8]["limit"] = json!(0);
    queries[3]["sort"] = json!(["title:asc"]);
    let error = request(
        &app,
        "POST",
        "/multi-search",
        ADMIN,
        json!({"queries":queries}),
        400,
    );
    let message = error.await["error"].as_str().unwrap().to_owned();
    assert!(message.starts_with("queries[3]: "), "{message}");
}
