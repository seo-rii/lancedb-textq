use super::*;

async fn library(dir: &TempDir, tokenizer: &str, documents: Vec<Value>) -> Router {
    let app = open(dir).await;
    let mut index = config();
    index["searchableAttributes"][1]["tokenizer"] = json!(tokenizer);
    request(&app, "POST", "/indexes", ADMIN, index, 201).await;
    post(&app, DOCUMENTS, ADMIN, json!({"documents":documents})).await;
    app
}

async fn assert_finds(app: &Router, q: &str, expected: &[&str]) {
    let body = json!({"q":q,"fuzzy":false,"sort":["number:asc"]});
    let page = post(app, SEARCH, PUBLIC, body).await;
    assert_eq!(page["total"], expected.len(), "{q}: {page}");
    assert_hits(&page, expected.len(), expected);
}

#[tokio::test]
async fn long_words_are_searchable_in_full_text() {
    let dir = TempDir::new().unwrap();
    let hash = "9f86d081884c7d659a2feaa0c55ad015a3bf4f1b2b0b822cd15d6c15b0f00a08";
    let word = "가".repeat(100);
    let app = library(
        &dir,
        "simple",
        vec![
            doc("a", 1, "", &format!("commit {hash} fixed it")),
            doc("b", 2, "", &format!("{word} 입니다")),
        ],
    )
    .await;
    assert_finds(&app, hash, &["a"]).await;
    assert_finds(&app, &format!("fixed {hash}"), &["a"]).await;
    assert_finds(&app, &word, &["b"]).await;
}

#[tokio::test]
async fn fuzzy_search_covers_every_word_within_one_edit() {
    let dir = TempDir::new().unwrap();
    let documents = ('a'..='z')
        .flat_map(|c| ('a'..='z').map(move |d| (c, d)))
        .filter(|(c, d)| *c == 'x' || *d == 'x' || *c == 'q')
        .enumerate()
        .map(|(i, (c, d))| doc(&format!("{c}{d}"), i as i64, "", &format!("gra{c}{d}h")))
        .collect::<Vec<_>>();
    let app = library(&dir, "simple", documents).await;
    // One insertion turns "graxh" into each of the 51 words gra?xh and grax?h.
    let page = post(&app, SEARCH, PUBLIC, json!({"q":"graxh","limit":100})).await;
    assert_eq!(page["total"], 51);
    let page = post(&app, SEARCH, PUBLIC, json!({"q":"graqzz"})).await;
    assert_hits(&page, 1, &["qz"]);
}

#[tokio::test]
async fn punctuation_and_symbols_do_not_hide_full_text_matches() {
    let dir = TempDir::new().unwrap();
    let app = library(
        &dir,
        "simple",
        vec![
            doc(
                "a",
                1,
                "",
                "How does the graph search work? See node.js, please.",
            ),
            doc("b", 2, "", "C++ template search"),
            doc("c", 3, "", "C template search"),
            doc("d", 4, "graph search?", ""),
        ],
    )
    .await;
    assert_finds(&app, "graph search", &["a", "d"]).await;
    assert_finds(&app, "graph search?", &["a", "d"]).await;
    assert_finds(&app, "\"graph\" (search) !", &["a"]).await;
    assert_finds(&app, "search, work.", &["a"]).await;
    assert_finds(&app, "node.js", &["a"]).await;
    assert_finds(&app, "C++ search", &["b"]).await;
    assert_finds(&app, "C++", &["b"]).await;
    assert_finds(&app, "template search", &["b", "c"]).await;
    let page = post(&app, SEARCH, PUBLIC, json!({"q":"serch?"})).await;
    assert_eq!(page["total"], 4);
}

async fn assert_all(app: &Router, q: &str, fields: Value, expected: &[&str]) {
    let query = json!({"q":q,"mode":"all","fields":fields});
    let body = json!({"query":query,"sort":["number:asc"]});
    let page = post(app, SEARCH, PUBLIC, body).await;
    assert_eq!(page["total"], expected.len(), "{q} in {fields}: {page}");
    assert_hits(&page, expected.len(), expected);
}

#[tokio::test]
async fn all_mode_requires_a_term_that_only_the_body_skips() {
    let dir = TempDir::new().unwrap();
    let app = library(
        &dir,
        "simple",
        vec![
            doc("a", 1, "graph", "about trees"),
            doc("b", 2, "graph ?", "about trees"),
            doc("c", 3, "notes", "graph theory"),
            doc("d", 4, "graph", "graph theory"),
            doc("e", 5, "what ?", "about trees"),
            doc("f", 6, "graph", "theory ?"),
        ],
    )
    .await;
    // The title of a contains one of the two terms and its body neither.
    let both = json!(["title", "content"]);
    assert_all(&app, "graph ?", both.clone(), &["b", "c", "d"]).await;
    assert_all(&app, "? theory graph", both.clone(), &["c", "d", "f"]).await;
    assert_all(&app, "graph ?", json!(["content"]), &["c", "d"]).await;
    assert_all(&app, "graph ?", json!(["title"]), &["b"]).await;
    // A matching number says nothing about the body either.
    assert_all(&app, "3 ?", json!(["number", "content"]), &[]).await;
    assert_all(&app, "graph theory", both, &["c", "d", "f"]).await;
    // Everything a plain search finds is still included.
    assert_finds(&app, "graph ?", &["b", "c", "d"]).await;
    let terms = format!("graph {}", ["?"; 15].join(" "));
    assert_all(&app, &terms, json!(["title", "content"]), &["b", "c", "d"]).await;
    let not = json!({"query":{"not":{"q":"graph ?"}},"sort":["number:asc"]});
    let page = post(&app, SEARCH, PUBLIC, not).await;
    assert_hits(&page, 3, &["a", "e", "f"]);
}

#[tokio::test]
async fn full_width_text_and_combined_initials_match() {
    let dir = TempDir::new().unwrap();
    let app = library(
        &dir,
        "simple",
        vec![
            doc("a", 1, "ＡＰＩ　설계", "ｇｒａｐｈ １２３"),
            doc("b", 2, "감사 인사", "api"),
        ],
    )
    .await;
    assert_finds(&app, "api", &["a", "b"]).await;
    assert_finds(&app, "ＡＰＩ 설계", &["a"]).await;
    assert_finds(&app, "graph 123", &["a"]).await;
    // Typing ㄱ then ㅅ on a Korean keyboard produces the single letter ㄳ.
    assert_finds(&app, "ㄳ", &["b"]).await;
    assert_finds(&app, "ㄱㅅ", &["b"]).await;
}

#[tokio::test]
#[ignore = "requires ko-dic and LANCE_LANGUAGE_MODEL_HOME"]
async fn korean_words_without_tokens_do_not_empty_the_result() {
    let dir = TempDir::new().unwrap();
    let app = library(
        &dir,
        "ko-dic",
        vec![
            doc("a", 1, "", "C++ 그래프에서 최단 경로를 구한다."),
            doc("b", 2, "", "그래프에서 최단 경로를 구한다."),
            doc("c", 3, "그래프", "관련 없는 글"),
            doc("d", 4, "그래프 에서", "관련 없는 글"),
        ],
    )
    .await;
    assert_finds(&app, "그래프 에서", &["a", "b", "d"]).await;
    assert_finds(&app, "C++ 에서", &["a"]).await;
    let both = json!(["title", "content"]);
    assert_all(&app, "그래프 에서", both, &["a", "b", "d"]).await;
    let natural = json!({"q":"그래프 에서 최단 경로?","natural":{},"sort":["number:asc"]});
    assert_hits(&post(&app, SEARCH, PUBLIC, natural).await, 2, &["a", "b"]);
}
