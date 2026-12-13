//! `Repo::push_transport` against real git config files. This is its own
//! test binary with one test because it sets `GIT_CONFIG_GLOBAL`, which is
//! process-global and would leak into tests running beside it.

use autobahn_client::git::{Repo, ScopedValue};
use std::process::Command;

fn git(dir: &std::path::Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// A `core.sshCommand` from the global config is reported with scope
/// `global` and is not repository scope; a local value set after it is the
/// one reported, because git uses the last entry (AB-191).
#[tokio::test]
async fn push_transport_reports_the_scope_and_the_last_entry() {
    let tmp = tempfile::tempdir().unwrap();
    let global = tmp.path().join("gitconfig");
    std::fs::write(&global, "[core]\n\tsshCommand = ssh -o GlobalOption=yes\n").unwrap();
    // SAFETY: this binary has one test, so no other thread reads the
    // environment while it is changed.
    unsafe {
        for (k, _) in std::env::vars_os() {
            if k.to_string_lossy().starts_with("GIT_CONFIG") {
                std::env::remove_var(k);
            }
        }
        std::env::set_var("GIT_CONFIG_GLOBAL", &global);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    }
    let dir = tmp.path().join("repo");
    std::fs::create_dir(&dir).unwrap();
    git(&dir, &["init", "-q"]);
    let repo = Repo::open(&dir).await.unwrap();

    let t = repo.push_transport("origin").await.unwrap();
    let ssh = t.ssh_command.unwrap();
    assert_eq!(
        ssh,
        ScopedValue {
            scope: "global".into(),
            value: "ssh -o GlobalOption=yes".into(),
        }
    );
    assert!(!ssh.in_repository());

    git(
        &dir,
        &["config", "core.sshCommand", "ssh -o LocalOption=yes"],
    );
    let t = repo.push_transport("origin").await.unwrap();
    let ssh = t.ssh_command.unwrap();
    assert_eq!(
        ssh,
        ScopedValue {
            scope: "local".into(),
            value: "ssh -o LocalOption=yes".into(),
        }
    );
    assert!(ssh.in_repository());
}
