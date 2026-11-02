use anyhow::Result;
use serde_json::json;
use std::fs;
use tempfile::TempDir;
use tst_core::graph::{CodeGraph, SearchPage, SearchPageInput};

fn query(graph: &mut CodeGraph, value: serde_json::Value) -> Result<SearchPage> {
    graph.sync_navigation()?;
    graph.search_page(serde_json::from_value::<SearchPageInput>(value)?)
}
#[test]
fn revision_bound_pages_are_complete_literal_and_query_scoped() -> Result<()> {
    let temp = TempDir::new()?;
    fs::create_dir(temp.path().join("src"))?;
    for i in 0..17 {
        fs::write(
            temp.path().join(format!("src/f{i:02}.txt")),
            "needle.*\nNEEDLE.*\n",
        )?;
    }
    fs::write(temp.path().join("outside.txt"), "needle.*")?;
    let mut graph = CodeGraph::new(temp.path())?;
    let mut input = json!({"query":"needle.*","prefix":"src","limit":3});
    let mut paths = Vec::new();
    loop {
        let page = query(&mut graph, input.clone())?;
        assert_eq!(page.total, 17);
        assert!(!page.truncated);
        paths.extend(page.matches.iter().map(|hit| hit.location.path.clone()));
        if let Some(cursor) = page.next_cursor {
            input["cursor"] = json!(cursor);
        } else {
            break;
        }
    }
    assert_eq!(paths.len(), 17);
    assert!(paths.windows(2).all(|pair| pair[0] < pair[1]));
    let page = query(
        &mut graph,
        json!({"query":"needle.*","prefix":"src","case_sensitive":false,"limit":2}),
    )?;
    assert_eq!(page.total, 34);
    assert!(query(&mut graph, json!({"query":"needle.+","cursor":page.next_cursor})).is_err());
    assert!(query(&mut graph, json!({"query":"needle.*","offset":2})).is_err());
    Ok(())
}
#[test]
fn external_changes_invalidate_cursors_and_exact_symbols_immediately() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(
        temp.path().join("a.js"),
        "function work() {}\nfunction workMore() {}\nfunction work() {}\n",
    )?;
    let mut graph = CodeGraph::new(temp.path())?;
    let page = query(
        &mut graph,
        json!({"query":"work","search_mode":"exact_symbol","limit":1}),
    )?;
    assert_eq!(page.total, 2);
    assert_eq!(page.matches[0].location.symbol, "work");
    let cursor = page.next_cursor.unwrap();
    let revision = graph.navigation_revision();
    graph.sync_navigation()?;
    assert_eq!(revision, graph.navigation_revision());
    fs::write(temp.path().join("a.js"), "function other() {}\n")?;
    assert!(query(
        &mut graph,
        json!({"query":"work","search_mode":"exact_symbol","cursor":cursor})
    )
    .unwrap_err()
    .to_string()
    .contains("stale"));
    assert_eq!(
        query(&mut graph, json!({"query":"work","search_mode":"exact_symbol"}))?.total,
        0
    );
    fs::write(temp.path().join("b.js"), "function work() {}\n")?;
    assert_eq!(
        query(&mut graph, json!({"query":"work","search_mode":"exact_symbol"}))?.total,
        1
    );
    fs::remove_file(temp.path().join("b.js"))?;
    assert_eq!(
        query(&mut graph, json!({"query":"work","search_mode":"exact_symbol"}))?.total,
        0
    );
    Ok(())
}
#[test]
fn native_text_index_has_no_five_thousand_file_ceiling() -> Result<()> {
    let temp = TempDir::new()?;
    for i in 0..5007 {
        fs::write(temp.path().join(format!("f{i:05}.txt")), "needle")?;
    }
    let mut graph = CodeGraph::new(temp.path())?;
    let first = query(&mut graph, json!({"query":"needle","limit":512}))?;
    assert_eq!(first.total, 5007);
    assert!(!first.truncated);
    let mut cursor = first.next_cursor;
    let mut count = first.matches.len();
    while let Some(next) = cursor {
        let page = query(&mut graph, json!({"query":"needle","limit":512,"cursor":next}))?;
        count += page.matches.len();
        cursor = page.next_cursor;
    }
    assert_eq!(count, 5007);
    Ok(())
}
#[test]
fn invalid_and_sensitive_inputs_never_escape_the_index() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(temp.path().join(".env"), "needle")?;
    fs::write(temp.path().join("binary.txt"), b"needle\0secret")?;
    fs::write(temp.path().join("non-utf8.txt"), [255, 254, 252])?;
    fs::write(temp.path().join("ok.md"), "needle\nneedle")?;
    fs::create_dir(temp.path().join("node_modules"))?;
    fs::write(temp.path().join("node_modules/secret.js"), "needle")?;
    #[cfg(unix)]
    std::os::unix::fs::symlink(temp.path().join("ok.md"), temp.path().join("alias.md"))?;
    let mut graph = CodeGraph::new(temp.path())?;
    let page = query(&mut graph, json!({"query":"needle","limit":1}))?;
    assert_eq!(page.total, 2);
    for prefix in ["..", "../secret", "/tmp", "C:\\secret"] {
        assert!(query(&mut graph, json!({"query":"needle","prefix":prefix})).is_err());
    }
    for query_text in ["", "line\nbreak"] {
        assert!(query(&mut graph, json!({"query":query_text})).is_err());
    }
    assert!(query(&mut graph, json!({"query":"needle","cursor":"invalid"})).is_err());
    fs::write(temp.path().join("ok.md"), b"needle\0")?;
    assert!(query(&mut graph, json!({"query":"needle","cursor":page.next_cursor})).is_err());
    assert_eq!(query(&mut graph, json!({"query":"needle"}))?.total, 0);
    Ok(())
}

#[test]
fn exact_search_exceeds_old_per_file_target_cap_and_unicode_columns_are_original() -> Result<()> {
    let temp = TempDir::new()?;
    fs::write(temp.path().join("a.js"), "function work() {}\n".repeat(100))?;
    fs::write(temp.path().join("unicode.txt"), "İneedle\r\n🙂NEEDLE\nÉneedle")?;
    let mut graph = CodeGraph::new(temp.path())?;
    let symbols = query(
        &mut graph,
        json!({"query":"work","search_mode":"exact_symbol","limit":512}),
    )?;
    assert_eq!(symbols.total, 100);
    assert_eq!(symbols.matches.len(), 100);
    let unicode = query(
        &mut graph,
        json!({"query":"needle","prefix":"unicode.txt","case_sensitive":false}),
    )?;
    assert_eq!(unicode.total, 3);
    assert!(unicode.matches.iter().all(|hit| hit.location.column == 2));
    assert!(query(&mut graph, json!({"query":"x".repeat(513)})).is_err());
    let zero = query(&mut graph, json!({"query":"work","limit":0}))?;
    assert_eq!(zero.matches.len(), 1);
    Ok(())
}
