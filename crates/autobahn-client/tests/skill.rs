//! Keeps the autobahn-skills plugin in step with the servers: every tool a
//! skill's tool table names must exist on the server it is listed under.

use std::collections::BTreeSet;

const SKILL: &str = include_str!("../../../plugins/autobahn-skills/skills/autobahn/SKILL.md");
const DELEGATE: &str = include_str!("../../../plugins/autobahn-skills/skills/delegate/SKILL.md");
const LEAD_SUSPEND: &str =
    include_str!("../../../plugins/autobahn-skills/skills/lead-suspend/SKILL.md");
const LEAD_RESUME: &str =
    include_str!("../../../plugins/autobahn-skills/skills/lead-resume/SKILL.md");
const MAINTAIN: &str = include_str!("../../../plugins/autobahn-skills/skills/maintain/SKILL.md");

/// Each skill's directory name, its SKILL.md, and the fewest rows its tool
/// table may have (a table shorter than that was probably not parsed).
const SKILLS: [(&str, &str, usize); 5] = [
    ("autobahn", SKILL, 10),
    ("delegate", DELEGATE, 10),
    ("lead-suspend", LEAD_SUSPEND, 10),
    ("lead-resume", LEAD_RESUME, 10),
    ("maintain", MAINTAIN, 6),
];

/// Rows of the form "| `tool` | server | ..." from a skill's tool tables:
/// every row whose first cell is a backticked name, in a table headed
/// "| Tool | Server | Use |".
fn table_rows(skill: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut in_table = false;
    for l in skill.lines() {
        if !l.starts_with('|') {
            in_table = false;
            continue;
        }
        if l == "| Tool | Server | Use |" {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        let cells: Vec<&str> = l.split('|').map(str::trim).collect();
        // ["", "`tool`", "server", "use", ""]
        if cells.len() < 4 {
            continue;
        }
        if let Some(tool) = cells[1].strip_prefix('`').and_then(|c| c.strip_suffix('`')) {
            rows.push((tool.to_string(), cells[2].to_string()));
        }
    }
    rows
}

#[test]
fn every_tool_in_the_skills_exists() {
    let server: BTreeSet<String> = autobahn_server::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let client: BTreeSet<String> = autobahn_client::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    for (name, skill, min_rows) in SKILLS {
        let rows = table_rows(skill);
        assert!(
            rows.len() >= min_rows,
            "{name}: tool table not found or too short: {rows:?}"
        );
        let missing: Vec<String> = rows
            .iter()
            .filter(|(tool, srv)| match srv.as_str() {
                "autobahn" => !server.contains(tool),
                "autobahn-client" => !client.contains(tool),
                _ => true,
            })
            .map(|(tool, srv)| format!("{tool} on {srv}"))
            .collect();
        assert!(
            missing.is_empty(),
            "{name} names tools that do not exist: {missing:?}"
        );
    }
}

#[test]
fn every_client_tool_is_in_the_skill() {
    // The client is small and every tool is part of the procedure, so a new
    // client tool without a line in the skill is probably an omission.
    let listed: BTreeSet<String> = table_rows(SKILL)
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
fn frontmatter_names_each_skill() {
    for (name, skill, _) in SKILLS {
        let fm = skill
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .map(|(f, _)| f);
        let fm = fm.unwrap_or_else(|| panic!("{name}: SKILL.md starts with a frontmatter block"));
        assert!(fm.lines().any(|l| l == format!("name: {name}")), "{fm}");
        assert!(fm.lines().any(|l| l.starts_with("description: ")), "{fm}");
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// The maintainer's triage worker is told what it must not do (AB-147).
#[test]
fn the_maintain_skill_states_the_forbidden_actions() {
    let section = MAINTAIN
        .split("## Forbidden actions")
        .nth(1)
        .and_then(|s| s.split("\n## ").next())
        .expect("maintain skill has a Forbidden actions section");
    for must in [
        "Change code",
        "push",
        "merge",
        "Delete a branch",
        "Write anything to GitHub",
        "POST, PATCH, PUT or DELETE",
        "label",
        "close",
    ] {
        assert!(section.contains(must), "Forbidden actions lacks {must:?}");
    }
    // The sweep task's body carries the same section.
    assert!(autobahn_client::maintain::SKILL.contains("## Forbidden actions"));
}
