//! The manual's tool-set section names the sets the code holds (ADR 0043 §4). The
//! `radian exec --tools` parser reads the same two lists, so the page cannot name a tool the
//! parser refuses or leave out one it accepts.

use radian_host::{BUILT_IN_TOOLS, CORE_TOOLS};

fn backticked(names: &[&str]) -> Vec<String> {
    names.iter().map(|name| format!("`{name}`")).collect()
}

/// "a, b and c", the way the page writes a list.
fn prose_list(names: &[&str]) -> String {
    let ticked = backticked(names);
    let (last, rest) = ticked.split_last().expect("a non-empty list");
    format!("{} and {last}", rest.join(", "))
}

#[test]
fn the_manual_lists_the_catalog_and_the_core_set_from_the_code() {
    let page = include_str!("../../../docs/user/tools.md");
    let section = page
        .split("\n## The tool set\n")
        .nth(1)
        .and_then(|rest| rest.split("\n## ").next())
        .expect("docs/user/tools.md has a `## The tool set` section");

    let catalog = format!(
        "Radian has eleven built-in tools: {}.",
        prose_list(&BUILT_IN_TOOLS)
    );
    assert_eq!(BUILT_IN_TOOLS.len(), 11, "the page says eleven");
    assert!(section.contains(&catalog), "missing: {catalog}");

    let core = format!("| `core` | {}. ", prose_list(&CORE_TOOLS));
    assert!(section.contains(&core), "missing: {core}");
}
