//! Keeps the autobahn-skills plugin in step with the servers: every tool the
//! skill's tool table names must exist on the server it is listed under.

use std::collections::BTreeSet;

const SKILL: &str = include_str!("../../../plugins/autobahn-skills/skills/autobahn/SKILL.md");

/// Rows of the form "| `tool` | server | ..." from the skill's tool table.
fn table_rows() -> Vec<(String, String)> {
    SKILL
        .lines()
        .filter_map(|l| {
            let cells: Vec<&str> = l.split('|').map(str::trim).collect();
            // ["", "`tool`", "server", "use", ""]
            if cells.len() < 4 {
                return None;
            }
            let tool = cells[1].strip_prefix('`')?.strip_suffix('`')?;
            let server = cells[2];
            matches!(server, "autobahn" | "autobahn-client")
                .then(|| (tool.to_string(), server.to_string()))
        })
        .collect()
}

#[test]
fn every_tool_in_the_skill_exists() {
    let server: BTreeSet<String> = autobahn_server::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let client: BTreeSet<String> = autobahn_client::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let rows = table_rows();
    assert!(
        rows.len() >= 10,
        "tool table not found or too short: {rows:?}"
    );
    let missing: Vec<String> = rows
        .iter()
        .filter(|(tool, srv)| {
            let set = if srv == "autobahn" { &server } else { &client };
            !set.contains(tool)
        })
        .map(|(tool, srv)| format!("{tool} on {srv}"))
        .collect();
    assert!(
        missing.is_empty(),
        "the skill names tools that do not exist: {missing:?}"
    );
}

#[test]
fn every_client_tool_is_in_the_skill() {
    // The client is small and every tool is part of the procedure, so a new
    // client tool without a line in the skill is probably an omission.
    let listed: BTreeSet<String> = table_rows()
        .into_iter()
        .filter(|(_, s)| s == "autobahn-client")
        .map(|(t, _)| t)
        .collect();
    let client: BTreeSet<String> = autobahn_client::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let unlisted: Vec<&String> = client.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "client tools missing from the skill: {unlisted:?}"
    );
}

#[test]
fn frontmatter_names_the_skill() {
    let fm = SKILL
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n"))
        .map(|(f, _)| f);
    let fm = fm.expect("SKILL.md starts with a frontmatter block");
    assert!(fm.lines().any(|l| l == "name: autobahn"), "{fm}");
    assert!(fm.lines().any(|l| l.starts_with("description: ")), "{fm}");
}
