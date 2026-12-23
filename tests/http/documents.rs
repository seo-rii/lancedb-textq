use super::*;

async fn raw(app: &Router, method: &str, path: &str, key: &str, body: &str) -> (u16, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("authorization", format!("Bearer {key}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let body = to_bytes(response.into_body(), 1 << 20).await.unwrap();
    (status, String::from_utf8(body.to_vec()).unwrap())
}

#[tokio::test]
async fn documents_return_exactly_the_json_that_was_stored() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    let mut index = config();
    index["vector"] = json!({"model":"m","dimensions":2,"fields":["title"]});
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    let members = r#""z":1.10,"id":"n","big":123456789012345678901234567890,"tiny":-1.5E-7,"zero":-0.0,"a":{"y":[1.0,2],"x":null},"visible":true,"title":"exact \u00e9""#;
    let sent =
        format!(r#"{{"documents": [{{"_version":1, {members}, "_vector":[3,4], "last":"\/"}}]}}"#);
    let (status, body) = raw(&app, "POST", DOCUMENTS, ADMIN, &sent).await;
    assert_eq!(status, 200, "{body}");
    let stored = format!(r#"{{"_version":1,{members},"last":"\/"}}"#);
    let (status, body) = raw(&app, "GET", "/indexes/problems/documents/n", PUBLIC, "").await;
    assert_eq!((status, &body), (200, &stored));
    let (_, body) = raw(&app, "POST", SEARCH, PUBLIC, r#"{"q":"exact"}"#).await;
    assert!(body.contains(&stored), "{body}");
    let some = r#"{"q":"exact","attributesToRetrieve":["big","z"]}"#;
    let (_, body) = raw(&app, "POST", SEARCH, PUBLIC, some).await;
    assert!(
        body.contains(r#"[{"z":1.10,"big":123456789012345678901234567890}]"#),
        "{body}"
    );
}

#[tokio::test]
async fn single_documents_follow_the_same_visibility_rules_as_searches() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut private = doc("draft/1", 1, "draft", "");
    private["visible"] = json!(false);
    private["ownerId"] = json!("alice");
    let public = doc("delete", 2, "literal", "");
    let batch = json!({"documents":[private, public]});
    post(&app, DOCUMENTS, ADMIN, batch).await;
    let draft = "/indexes/problems/documents/draft%2F1";
    for key in [ADMIN, ALICE] {
        assert_eq!(
            request(&app, "GET", draft, key, Value::Null, 200).await["id"],
            "draft/1"
        );
    }
    let missing = "/indexes/problems/documents/none";
    let hidden = request(&app, "GET", draft, BOB, Value::Null, 404).await;
    assert_eq!(hidden["code"], "document_not_found");
    assert_eq!(
        hidden,
        request(&app, "GET", missing, BOB, Value::Null, 404).await
    );
    let elsewhere = "/indexes/other/documents/none";
    request(&app, "GET", elsewhere, BOB, Value::Null, 403).await;
    let error = request(&app, "GET", elsewhere, ADMIN, Value::Null, 404).await;
    assert_eq!(error["code"], "index_not_found");
    let literal = "/indexes/problems/documents/delete";
    assert_eq!(
        request(&app, "GET", literal, BOB, Value::Null, 200).await["number"],
        2
    );
    let removal = format!("{literal}?version=2");
    request(&app, "DELETE", &removal, ADMIN, Value::Null, 200).await;
    request(&app, "GET", literal, ADMIN, Value::Null, 404).await;
}

#[tokio::test]
async fn writers_cannot_read_single_documents() {
    let dir = TempDir::new().unwrap();
    let app = with_writers(&dir, json!([{"key":WRITER,"indexes":["problems"]}]))
        .await
        .unwrap();
    request(&app, "POST", "/indexes", ADMIN, config(), 201).await;
    let batch = json!({"documents":[doc("a", 1, "x", "")]});
    post(&app, DOCUMENTS, WRITER, batch).await;
    let path = "/indexes/problems/documents/a";
    let error = request(&app, "GET", path, WRITER, Value::Null, 403).await;
    assert_eq!(error["code"], "forbidden");
}

#[tokio::test]
async fn batch_errors_name_the_document_at_fault() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let good = doc("a", 1, "x", "");
    let with = |field: &str, value: Value| {
        let mut bad = doc("b", 2, "x", "");
        bad[field] = value;
        bad
    };
    for bad in [
        with("title", json!(1)),
        with("_version", json!(0)),
        with("id", json!(null)),
        with("visible", json!("yes")),
        with("difficulty", json!({})),
        with("number", json!([1])),
        good.clone(),
    ] {
        let batch = json!({"documents":[good, bad]});
        let error = request(&app, "POST", DOCUMENTS, ADMIN, batch, 400).await;
        let message = error["error"].as_str().unwrap();
        assert!(message.starts_with("documents[1]: "), "{message}");
    }
    let batch = json!({"documents":[{"id":"a","version":1},{"id":"b","version":0}]});
    let error = request(&app, "POST", DELETE_BATCH, ADMIN, batch, 400).await;
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .starts_with("documents[1]: ")
    );
}

#[tokio::test]
async fn batch_deletes_accept_the_same_ids_as_documents() {
    let dir = TempDir::new().unwrap();
    let app = setup(&dir).await;
    let mut numeric = doc("", 7, "seven", "");
    numeric["id"] = json!(7);
    post(&app, DOCUMENTS, ADMIN, json!({"documents":[numeric]})).await;
    let removal = json!({"documents":[{"id":7,"version":2}]});
    let result = post(&app, DELETE_BATCH, ADMIN, removal).await;
    assert_eq!(result, json!({"applied":1,"ignored":0}));
    assert_hits(&post(&app, SEARCH, ADMIN, json!({})).await, 0, &[]);
}

#[tokio::test]
async fn decimals_filter_sort_and_count_with_integers() {
    let dir = TempDir::new().unwrap();
    let app = open(&dir).await;
    let mut index = config();
    index["sortableAttributes"] = json!(["difficulty", "ratio:home"]);
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    let batch: Vec<_> = [
        ("a", json!(2.5)),
        ("b", json!(2)),
        ("c", json!(3)),
        ("e", json!(3.0)),
        ("g", json!(9007199254740993_i64)),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (id, value))| {
        let mut row = doc(id, i as i64, "row", "");
        row["ratio:home"] = json!(-(i as f64) / 4.);
        row["difficulty"] = value;
        row
    })
    .collect();
    post(&app, DOCUMENTS, ADMIN, json!({"documents":batch})).await;
    let search = |body: Value| post(&app, SEARCH, PUBLIC, body);
    let by_id = |filter: Value| json!({"filter":filter,"sort":["difficulty:asc"]});
    for (filter, expected) in [
        (
            json!({"field":"difficulty","op":"eq","value":2.5}),
            vec!["a"],
        ),
        (
            json!({"field":"difficulty","op":"eq","value":3}),
            vec!["c", "e"],
        ),
        (
            json!({"field":"difficulty","op":"gt","value":2.25}),
            vec!["a", "c", "e", "g"],
        ),
        (
            json!({"field":"difficulty","op":"lt","value":2.75}),
            vec!["b", "a"],
        ),
        (
            json!({"field":"difficulty","op":"in","value":[2, 2.5]}),
            vec!["b", "a"],
        ),
        (
            json!({"field":"difficulty","op":"between","value":[2.1, 3]}),
            vec!["a", "c", "e"],
        ),
        // Doubles cannot tell this integer from its neighbor.
        (
            json!({"field":"difficulty","op":"gt","value":9007199254740992_i64}),
            vec!["g"],
        ),
        (
            json!({"field":"difficulty","op":"gte","value":9007199254740994_i64}),
            vec![],
        ),
    ] {
        let page = search(by_id(filter.clone())).await;
        assert_hits(&page, expected.len(), &expected);
    }
    let colon = search(json!({"sort":["ratio:home:asc"]})).await;
    assert_hits(&colon, 5, &["g", "e", "c", "b", "a"]);
    let counts = search(json!({"facets":["difficulty"]})).await["facets"]["difficulty"].clone();
    assert_eq!(
        counts,
        json!([
            {"value":3,"count":2}, {"value":2,"count":1}, {"value":2.5,"count":1},
            {"value":9007199254740993_i64,"count":1}
        ])
    );
}

#[tokio::test]
async fn filters_match_the_same_documents_with_and_without_indexes() {
    let dir = TempDir::new().unwrap();
    let app = setup_uncached(&dir).await;
    let row = |i: usize, version: i64| {
        let mut row = doc(&format!("{i:02}"), i as i64, "row", "");
        row["_version"] = json!(version);
        let level = i as i64 + version;
        row["difficulty"] = match i % 5 {
            0 => json!(null),
            1 => json!(level as f64 + 0.5),
            2 => json!([level, 7]),
            _ => json!(level),
        };
        row["tags"] = json!([format!("t{}", level % 9), "all"]);
        row["visible"] = json!(!i.is_multiple_of(4));
        row["ownerId"] = json!(if i.is_multiple_of(3) { "alice" } else { "bob" });
        row
    };
    let level = |field: &str, op: &str, value: Value| json!({"field":field,"op":op,"value":value});
    let number = |row: &Value| row["difficulty"].as_f64();
    let tagged = |row: &Value, tag: &str| row["tags"][0] == tag;
    type Case<'a> = (Value, Box<dyn Fn(&Value) -> bool + 'a>);
    let cases: Vec<Case> = vec![
        (
            level("tags", "eq", json!("t4")),
            Box::new(|row| tagged(row, "t4")),
        ),
        (
            level("tags", "ne", json!("t4")),
            Box::new(|row| !tagged(row, "t4")),
        ),
        (level("tags", "all", json!(["all"])), Box::new(|_| true)),
        (
            level("tags", "nin", json!(["t1", "t2"])),
            Box::new(|row| !tagged(row, "t1") && !tagged(row, "t2")),
        ),
        (
            level("difficulty", "eq", json!(7)),
            Box::new(|row| {
                let value = &row["difficulty"];
                value == 7 || value.as_array().is_some_and(|v| v.contains(&json!(7)))
            }),
        ),
        (
            level("difficulty", "between", json!([10, 20.5])),
            Box::new(|row| number(row).is_some_and(|n| (10. ..=20.5).contains(&n))),
        ),
        (
            json!({"and":[
                level("difficulty", "gt", json!(12)), level("tags", "ne", json!("t5")),
                level("difficulty", "lte", json!(17))
            ]}),
            Box::new(|row| number(row).is_some_and(|n| n > 12. && n <= 17.) && !tagged(row, "t5")),
        ),
        (
            json!({"not":level("difficulty", "lt", json!(30.25))}),
            Box::new(|row| number(row).is_none_or(|n| n >= 30.25)),
        ),
    ];
    let mut rows: Vec<_> = (0..40).map(|i| row(i, 1)).collect();
    post(&app, DOCUMENTS, ADMIN, json!({"documents":rows})).await;
    for phase in ["no indexes", "indexes", "unindexed writes", "rebuilt"] {
        match phase {
            "indexes" | "rebuilt" => {
                post(&app, OPTIMIZE, ADMIN, Value::Null).await;
            }
            "unindexed writes" => {
                let changed: Vec<_> = (0..45).step_by(7).map(|i| row(i, 2)).collect();
                post(&app, DOCUMENTS, ADMIN, json!({"documents":changed})).await;
                rows.retain(|old| changed.iter().all(|new| new["id"] != old["id"]));
                rows.extend(changed);
                let gone = json!({"documents":[{"id":"01","version":2},{"id":"13","version":2}]});
                post(&app, DELETE_BATCH, ADMIN, gone).await;
                rows.retain(|row| row["id"] != "01" && row["id"] != "13");
                rows.sort_by_key(|row| row["number"].as_i64());
            }
            _ => {}
        }
        for (filter, matches) in &cases {
            for key in [ADMIN, PUBLIC, ALICE] {
                let can_read = |row: &Value| {
                    key == ADMIN
                        || row["visible"] == true
                        || key == ALICE && row["ownerId"] == "alice"
                };
                let expected: Vec<_> = rows
                    .iter()
                    .filter(|row| can_read(row) && matches(row))
                    .map(|row| row["id"].as_str().unwrap())
                    .collect();
                let body = json!({"filter":filter,"sort":["number:asc"],"limit":100});
                let page = post(&app, SEARCH, key, body).await;
                assert_eq!(page["total"], expected.len(), "{phase}: {filter}");
                assert_hits(&page, expected.len(), &expected);
            }
        }
    }
}
