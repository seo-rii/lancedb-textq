use super::{ADMIN, ALICE, BOB, PUBLIC, admin_search, assert_hits, post, request};
use axum::Router;
use lancedb_textq::{SearchKey, app};
use serde_json::{Value, json};
use tempfile::TempDir;

const SEARCH: &str = "/indexes/products/search";

async fn catalog(dir: &TempDir) -> Router {
    let readers = [(PUBLIC, None), (ALICE, Some("alice")), (BOB, Some("bob"))]
        .into_iter()
        .map(|(key, owner)| SearchKey {
            key: key.into(),
            indexes: vec!["products".into()],
            subject: owner.map(str::to_owned),
        })
        .collect();
    let router = app(dir.path().to_str().unwrap(), ADMIN, readers)
        .await
        .unwrap();
    let config = json!({
        "name":"products",
        "searchableAttributes":[
            {"field":"name","type":"substring"},
            {"field":"description","type":"fulltext"}
        ],
        "filterableAttributes":["colors","price","variants","size","a","b","c","d","e"],
        "sortableAttributes":["id"],
        "access":{"publicField":"published","ownerField":"vendor"}
    });
    request(&router, "POST", "/indexes", ADMIN, config, 201).await;
    let batch = json!({"documents":[
        {"id":"a","_version":1,"name":"River kettle","description":"River collection",
         "published":true,"price":10,"colors":["red","blue","red"],"variants":[true,7,"7",false,-2,"공예"]},
        {"id":"b","_version":1,"name":"Lamp","description":"River collection",
         "published":true,"price":20,"colors":"blue","variants":[true]},
        {"id":"c","_version":1,"name":"River plate","published":true,"price":30,"colors":["red"]},
        {"id":"d","_version":1,"name":"River cup","published":true,"colors":[]},
        {"id":"e","_version":1,"name":"Stone jar","published":true,"price":null,"colors":null},
        {"id":"f","_version":1,"name":"Stone tray","published":true,"price":[15]},
        {"id":"g","_version":1,"name":"River draft","published":false,"vendor":"alice",
         "price":15,"colors":["red","alice-only"]},
        {"id":"h","_version":1,"name":"River concept","published":false,"vendor":"bob",
         "price":40,"colors":["bob-only"]}
    ]});
    post(&router, "/indexes/products/documents", ADMIN, batch).await;
    router
}

#[tokio::test]
async fn negation_and_ranges_include_the_right_missing_and_multivalued_rows() {
    let dir = TempDir::new().unwrap();
    let router = catalog(&dir).await;
    for (filter, expected) in [
        (
            json!({"field":"price","op":"between","value":[10,20]}),
            vec!["a", "b"],
        ),
        (
            json!({"field":"price","op":"between","value":[20,20]}),
            vec!["b"],
        ),
        (
            json!({"field":"price","op":"exists","value":true}),
            vec!["a", "b", "c", "f"],
        ),
        (
            json!({"field":"colors","op":"exists","value":false}),
            vec!["d", "e", "f"],
        ),
        (
            json!({"field":"colors","op":"eq","value":null}),
            vec!["d", "e", "f"],
        ),
        (
            json!({"field":"colors","op":"ne","value":null}),
            vec!["a", "b", "c"],
        ),
        (
            json!({"field":"colors","op":"ne","value":"red"}),
            vec!["b", "d", "e", "f"],
        ),
        (
            json!({"field":"colors","op":"nin","value":["red","blue"]}),
            vec!["d", "e", "f"],
        ),
        (
            json!({"not":{"field":"price","op":"gte","value":20}}),
            vec!["a", "d", "e", "f"],
        ),
        (
            json!({"not":{"or":[
                {"field":"price","op":"between","value":[11,35]},
                {"field":"colors","op":"eq","value":"red"}
            ]}}),
            vec!["d", "e", "f"],
        ),
        (
            json!({"not":{"not":{"field":"price","op":"lt","value":20}}}),
            vec!["a"],
        ),
    ] {
        let query = json!({"filter":filter,"sort":["id:asc"],"attributesToRetrieve":["id"]});
        let page = post(&router, SEARCH, PUBLIC, query).await;
        assert_hits(&page, expected.len(), &expected);
        assert!(page.get("facets").is_none());
    }
}

#[tokio::test]
async fn facets_count_distinct_visible_matches_even_outside_the_result_window() {
    let dir = TempDir::new().unwrap();
    let router = catalog(&dir).await;
    let mut query = json!({
        "q":"river","limit":1,"offset":1,"sort":["id:asc"],
        "attributesToRetrieve":["id"],"facets":["colors","variants","size"]
    });
    let page = post(&router, SEARCH, PUBLIC, query.clone()).await;
    assert_eq!(page["hits"], json!([{"id":"b"}]));
    assert_eq!(page["total"], 4);
    // The kettle matches both text fields and has two red labels. Count it once.
    assert_eq!(
        page["facets"],
        json!({
            "colors":[{"value":"blue","count":2},{"value":"red","count":2}],
            "variants":[
                {"value":true,"count":2},{"value":false,"count":1},
                {"value":-2,"count":1},{"value":7,"count":1},
                {"value":"7","count":1},{"value":"공예","count":1}
            ],
            "size":[]
        })
    );
    query["offset"] = json!(99);
    let past_end = post(&router, SEARCH, PUBLIC, query.clone()).await;
    assert_hits(&past_end, 4, &[]);
    assert_eq!(past_end["facets"], page["facets"]);
    query["filter"] = json!({"field":"price","op":"between","value":[10,20]});
    let filtered = post(&router, SEARCH, PUBLIC, query.clone()).await;
    assert_hits(&filtered, 2, &[]);
    assert_eq!(
        filtered["facets"]["colors"],
        json!([
            {"value":"blue","count":2},{"value":"red","count":1}
        ])
    );
    query["q"] = json!("nonexistent");
    let empty = post(&router, SEARCH, PUBLIC, query).await;
    assert_hits(&empty, 0, &[]);
    assert_eq!(
        empty["facets"],
        json!({"colors":[],"variants":[],"size":[]})
    );
}

#[tokio::test]
async fn facet_cache_tracks_fields_limits_visibility_and_deletes_in_single_and_multi_search() {
    let dir = TempDir::new().unwrap();
    let router = catalog(&dir).await;
    let mut query = json!({"q":"river","facets":["colors"],"limit":1});
    let all = admin_search(&router, SEARCH, query.clone(), "miss").await;
    assert_eq!(all["facets"]["colors"].as_array().unwrap().len(), 4);
    assert_eq!(
        admin_search(&router, SEARCH, query.clone(), "memory").await,
        all
    );
    let prices = json!({"q":"river","facets":["price"],"limit":1});
    let other = admin_search(&router, SEARCH, prices, "miss").await;
    assert!(other["facets"].get("colors").is_none());
    assert_eq!(other["facets"]["price"].as_array().unwrap().len(), 5);
    query["maxValuesPerFacet"] = json!(1);
    let top = admin_search(&router, SEARCH, query.clone(), "miss").await;
    assert_eq!(top["facets"], json!({"colors":[{"value":"red","count":3}]}));
    let multi = json!({"queries":[
        {"index":"products","q":"river","facets":["colors"],"limit":1},
        {"index":"products","q":"river","facets":["colors"],"limit":1,"maxValuesPerFacet":1}
    ]});
    let cached = admin_search(&router, "/multi-search", multi.clone(), "memory,memory").await;
    assert_eq!(cached["results"], json!([all, top]));
    for (reader, expected) in [
        (
            ALICE,
            json!([{"value":"red","count":3},{"value":"blue","count":2},{"value":"alice-only","count":1}]),
        ),
        (
            BOB,
            json!([{"value":"blue","count":2},{"value":"red","count":2},{"value":"bob-only","count":1}]),
        ),
        (
            PUBLIC,
            json!([{"value":"blue","count":2},{"value":"red","count":2}]),
        ),
    ] {
        let batch = post(&router, "/multi-search", reader, multi.clone()).await;
        assert_eq!(batch["results"][0]["facets"]["colors"], expected);
        assert_eq!(
            batch["results"][1]["facets"]["colors"],
            json!([expected[0]])
        );
    }
    request(
        &router,
        "DELETE",
        "/indexes/products/documents/a?version=2",
        ADMIN,
        Value::Null,
        200,
    )
    .await;
    let edited = admin_search(&router, SEARCH, query, "miss").await;
    assert_eq!(
        edited["facets"],
        json!({"colors":[{"value":"red","count":2}]})
    );
}

#[tokio::test]
async fn invalid_filters_and_facet_options_reject_the_whole_request() {
    let dir = TempDir::new().unwrap();
    let router = catalog(&dir).await;
    let plain = post(&router, SEARCH, PUBLIC, json!({"facets":[]})).await;
    assert!(plain.get("facets").is_none());
    for invalid in [
        json!({"filter":{"not":[]}}),
        json!({"filter":{"not":{"field":"vendor","op":"eq","value":"bob"}}}),
        json!({"filter":{"field":"price","op":"between","value":[20,10]}}),
        json!({"filter":{"field":"price","op":"between","value":[10,"20"]}}),
        json!({"filter":{"field":"colors","op":"exists","value":"true"}}),
        json!({"filter":{"field":"colors","op":"nin","value":[]}}),
        json!({"facets":["vendor"]}),
        json!({"facets":["price","price"]}),
        json!({"facets":["colors","price","variants","size","a","b","c","d","e"]}),
        json!({"facets":["price"],"maxValuesPerFacet":0}),
        json!({"facets":["price"],"maxValuesPerFacet":101}),
    ] {
        request(&router, "POST", SEARCH, PUBLIC, invalid, 400).await;
    }
    let invalid = json!({"queries":[
        {"index":"products","facets":["price"]},
        {"index":"products","facets":["vendor"]}
    ]});
    request(&router, "POST", "/multi-search", PUBLIC, invalid, 400).await;
}
