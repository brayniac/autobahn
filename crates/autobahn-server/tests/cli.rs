//! The token commands through the real binary, against a database file.

use std::process::{Command, Output};

fn run(db: &std::path::Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_autobahn-server"))
        .arg("--db")
        .arg(db)
        .args(args)
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout.clone()).unwrap()
}

#[test]
fn token_list_never_prints_a_token_and_revoke_takes_three_forms() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("autobahn.db");
    stdout(&run(&db, &["user-add", "brian", "--name", "Brian"]));
    // The user's own token, without a label.
    let own = stdout(&run(&db, &["token-create", "brian"]));
    let mut tokens = Vec::new();
    for (agent, label) in [("claude-code", "laptop"), ("pi", "desk"), ("codex", "desk")] {
        let t = stdout(&run(
            &db,
            &["token-create", "brian", "--agent", agent, "--label", label],
        ));
        tokens.push(t.trim().to_string());
    }

    let list = stdout(&run(&db, &["token-list"]));
    assert!(!list.contains(own.trim()), "token printed: {list}");
    assert!(list.contains("\tbrian\thuman\t-\t"), "{list}");
    for t in &tokens {
        assert!(!list.contains(t.as_str()), "token printed: {list}");
    }
    let lines: Vec<&str> = list.lines().collect();
    assert_eq!(
        lines[0],
        "id\tuser\tagent\tlabel\tcreated\tlast_used\trevoked"
    );
    assert_eq!(lines.len(), 5, "{list}");
    assert!(
        lines.iter().any(|l| l.contains("\tbrian\tpi\tdesk\t")),
        "{list}"
    );

    // The token itself, as scripts/connect-agent sends it.
    assert_eq!(
        stdout(&run(&db, &["token-revoke", &tokens[0]])).trim(),
        "revoked"
    );
    // An ambiguous label fails and changes nothing.
    let amb = run(&db, &["token-revoke", "--label", "desk"]);
    assert!(!amb.status.success());
    assert!(String::from_utf8_lossy(&amb.stderr).contains("revoke one with --id"));
    assert_eq!(stdout(&run(&db, &["token-list"])).lines().count(), 4);
    // By id, taken from the listing.
    let id = stdout(&run(&db, &["token-list"]))
        .lines()
        .find(|l| l.contains("\tpi\t"))
        .and_then(|l| l.split('\t').next())
        .unwrap()
        .to_string();
    stdout(&run(&db, &["token-revoke", "--id", &id]));
    // Now the label is unique.
    stdout(&run(&db, &["token-revoke", "--label", "desk"]));
    assert_eq!(stdout(&run(&db, &["token-list"])).lines().count(), 2);
    let all = stdout(&run(&db, &["token-list", "--all"]));
    assert_eq!(all.lines().count(), 5, "{all}");

    // Exactly one of the three forms is required.
    assert!(!run(&db, &["token-revoke"]).status.success());
    assert!(
        !run(&db, &["token-revoke", "--id", "x", "--label", "y"])
            .status
            .success()
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
