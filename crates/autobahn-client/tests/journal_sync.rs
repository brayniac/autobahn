//! `journal-sync` from a checkout of a temporary bare remote to a real
//! autobahn-server, read back with the `search_knowledge` tool (AB-584).

use std::path::{Path, PathBuf};

use autobahn_client::journal_sync::{Report, sync};
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::service::Service;
use autobahn_types::journal::{MAX_ENTRIES, MAX_ENTRY_BYTES};
use serde_json::{Value, json};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

fn git(dir: &Path, args: &[&str]) -> String {
    let out = hygiene::git_command(dir, args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn entry(status: &str, title: &str, body: &str) -> String {
    format!(
        "---\nstatus: {status}\nopened: 2026-01-02\nupdated: 2026-01-03\n---\n\n# {title}\n\n\
         ## Decisions\n\n{body}\n"
    )
}

struct World {
    tmp: tempfile::TempDir,
    svc: Service,
    base: String,
    /// Trusted agent, member of `acme`.
    alice: Tracker,
    alice_token: String,
    /// Held agent, member of `acme`.
    held: Tracker,
    /// Member of `globex` only.
    carol: Tracker,
    remote: PathBuf,
    /// Pushes entries to the remote, as other people's merges would.
    upstream: PathBuf,
    /// The checkout journal-sync runs in.
    checkout: PathBuf,
}

const CACHE: &str = "docs/journal/2026-01-02-cache-eviction.md";
const QUEUE: &str = "docs/journal/2026-01-05-queue-batching.md";

impl World {
    /// Commit `files` (`None` deletes) to the remote's main and return the
    /// commit.
    fn publish(&self, files: &[(&str, Option<&str>)]) -> String {
        for (path, text) in files {
            let p = self.upstream.join(path);
            match text {
                Some(t) => {
                    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
                    std::fs::write(p, t).unwrap();
                }
                None => std::fs::remove_file(p).unwrap(),
            }
        }
        git(&self.upstream, &["add", "-A"]);
        git(&self.upstream, &["commit", "--quiet", "-m", "change"]);
        git(&self.upstream, &["push", "--quiet", "origin", "main"]);
        git(&self.upstream, &["rev-parse", "HEAD"])
    }

    async fn sync(&self) -> anyhow::Result<Report> {
        sync(&self.alice, "WEB", &self.checkout, false, false).await
    }

    async fn refused(&self, why: &str) {
        let e = format!("{:#}", self.sync().await.unwrap_err());
        assert!(e.contains(why), "{e}");
    }

    async fn stored(&self) -> Vec<(String, String)> {
        sqlx::query_as("SELECT path, body FROM journal_entries ORDER BY path")
            .fetch_all(self.svc.pool())
            .await
            .unwrap()
    }
}

async fn search(t: &Tracker, query: &str) -> Vec<Value> {
    let r: Value = t
        .call("search_knowledge", json!({ "query": query }))
        .await
        .unwrap();
    r["items"].as_array().unwrap().clone()
}

/// A world whose remote has two entries and the journal's README.
async fn world() -> World {
    let tmp = tempfile::tempdir().unwrap();
    // A file database: the `journal-sync` subprocesses below run over HTTP
    // against this in-process server, and one that exits with a request in
    // flight closes its connection. The server drops the query, and with
    // `sqlite::memory:` that can close the pool's one connection and the
    // database with it ("no such table: ..."). Same reason as in
    // `dispatch.rs`.
    let svc = Service::open(&format!(
        "sqlite://{}",
        tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let at = |n: &str| tmp.path().join(n);
    let (remote, upstream, checkout) = (at("web.git"), at("upstream"), at("checkout"));
    let url = remote.to_str().unwrap();
    git(
        tmp.path(),
        &["init", "--quiet", "--bare", "-b", "main", url],
    );

    let user = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&user, "acme", "WEB", "Website", "", Some(url))
        .await
        .unwrap();
    let (_, alice_token) = svc.create_token("alice", Some("lead"), "").await.unwrap();
    let (_, held) = svc.create_token("alice", Some("finder"), "").await.unwrap();
    svc.set_actor_intake("alice", Some("finder"), "held")
        .await
        .unwrap();
    let (_, carol) = svc.create_token("carol", None, "").await.unwrap();

    git(
        tmp.path(),
        &["clone", "--quiet", url, upstream.to_str().unwrap()],
    );
    for (k, v) in [("user.name", "up"), ("user.email", "up@example.com")] {
        git(&upstream, &["config", k, v]);
    }
    git(&upstream, &["checkout", "--quiet", "-B", "main"]);
    let w = World {
        svc,
        alice: Tracker::new(&base, &alice_token),
        alice_token,
        held: Tracker::new(&base, &held),
        carol: Tracker::new(&base, &carol),
        base,
        remote,
        upstream,
        checkout,
        tmp,
    };
    w.publish(&[
        ("docs/journal/README.md", Some("# Index\n\nreadmeword\n")),
        (
            CACHE,
            Some(&entry(
                "no-go",
                "Cache eviction",
                "Segment eviction halved the throughput.",
            )),
        ),
        (
            QUEUE,
            Some(&entry(
                "shipped",
                "Queue batching",
                "Batching removed the wakeups.",
            )),
        ),
    ]);
    git(
        w.tmp.path(),
        &[
            "clone",
            "--quiet",
            w.remote.to_str().unwrap(),
            w.checkout.to_str().unwrap(),
        ],
    );
    for (k, v) in [("user.name", "co"), ("user.email", "co@example.com")] {
        git(&w.checkout, &["config", k, v]);
    }
    w
}

#[tokio::test]
async fn a_synced_entry_is_found_with_its_path_commit_and_status() {
    let w = world().await;
    let head = git(&w.upstream, &["rev-parse", "HEAD"]);
    let r = w.sync().await.unwrap();
    assert_eq!(r.added, [CACHE, QUEUE]);
    assert_eq!((r.branch.as_str(), &r.commit), ("main", &head));
    assert!(
        r.sent && r.skipped.is_empty() && r.problems.is_empty(),
        "{r:?}"
    );

    let hits = search(&w.alice, "segment eviction").await;
    assert_eq!(hits.len(), 1, "{hits:?}");
    let h = &hits[0];
    assert_eq!(h["source"], "journal");
    assert_eq!(h["path"], CACHE);
    assert_eq!(h["commit"], head.as_str());
    assert_eq!(h["status"], "no-go");
    assert_eq!(h["project"], "WEB");
    assert_eq!(h["title"], "Cache eviction");
    assert_eq!(h["section_heading"], "Decisions");
    assert_eq!(h["section_text"], "Segment eviction halved the throughput.");
    // The stored text is the file's, byte for byte.
    let file = std::fs::read_to_string(w.upstream.join(CACHE)).unwrap();
    assert_eq!(w.stored().await[0], (CACHE.to_string(), file));

    // README.md is left out.
    assert!(search(&w.alice, "readmeword").await.is_empty());
    // Another customer's user finds nothing and cannot read the state.
    assert!(search(&w.carol, "segment eviction").await.is_empty());
    let e = w
        .carol
        .get::<Value>("/api/projects/WEB/journal")
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("404"), "{e:#}");
}

#[tokio::test]
async fn journal_entries_are_not_docs() {
    let w = world().await;
    w.sync().await.unwrap();
    let docs: Value = w.alice.call("list_docs", json!({})).await.unwrap();
    assert_eq!(docs["items"], json!([]));
    for detail in ["brief", "full"] {
        let b: Value = w
            .alice
            .call(
                "project_brief",
                json!({ "project": "WEB", "detail": detail }),
            )
            .await
            .unwrap();
        assert_eq!(b["docs"], json!([]), "{b}");
        let text = b.to_string();
        assert!(
            !text.contains("docs/journal") && !text.contains("eviction"),
            "{text}"
        );
    }
    let e = w
        .alice
        .call::<Value>("read_doc", json!({ "project": "WEB", "path": CACHE }))
        .await
        .unwrap_err();
    assert!(e.to_string().contains("not found"), "{e}");
}

#[tokio::test]
async fn only_changes_are_uploaded() {
    let w = world().await;
    w.sync().await.unwrap();
    let synced_at = async || {
        sqlx::query_as::<_, (String, i64)>("SELECT commit_sha, synced_at FROM journal_syncs")
            .fetch_one(w.svc.pool())
            .await
            .unwrap()
    };
    let before = synced_at().await;

    // Nothing changed: nothing is sent.
    let r = w.sync().await.unwrap();
    assert!(!r.sent);
    assert_eq!(r.unchanged, 2);
    assert_eq!(synced_at().await, before);

    // A commit that does not touch the journal uploads no entry, but moves
    // the stored commit, which hits carry and older syncs are refused by.
    let next = w.publish(&[("src.txt", Some("x"))]);
    let r = w.sync().await.unwrap();
    assert_eq!((r.added.len(), r.changed.len(), r.removed.len()), (0, 0, 0));
    assert_eq!(synced_at().await.0, next);
    let syncs = || async {
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM events WHERE kind = 'journal_synced'")
            .fetch_one(w.svc.pool())
            .await
            .unwrap()
    };
    assert_eq!(syncs().await, 1);

    // One entry changes, one is deleted, one is new.
    let new = "docs/journal/2026-02-01-index.md";
    let head = w.publish(&[
        (
            CACHE,
            Some(&entry(
                "superseded",
                "Cache eviction",
                "Replaced by generations.",
            )),
        ),
        (QUEUE, None),
        (new, Some(&entry("open", "Index", "Trigram lookup."))),
    ]);
    let r = w.sync().await.unwrap();
    assert_eq!(r.changed, [CACHE]);
    assert_eq!(r.removed, [QUEUE]);
    assert_eq!(r.added, [new]);
    assert_eq!(syncs().await, 2);
    assert!(search(&w.alice, "halved throughput").await.is_empty());
    assert!(search(&w.alice, "batching wakeups").await.is_empty());
    let hits = search(&w.alice, "generations").await;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["status"], "superseded");
    assert_eq!(hits[0]["commit"], head.as_str());
    assert_eq!(search(&w.alice, "trigram").await.len(), 1);
}

#[tokio::test]
async fn unmerged_and_uncommitted_entries_are_not_uploaded() {
    let w = world().await;
    let put = |name: &str, word: &str| {
        let text = entry("open", name, word);
        std::fs::write(w.checkout.join(format!("docs/journal/{name}.md")), text).unwrap();
    };
    // A branch pushed to the remote and not merged, which the checkout
    // records as the remote's default; a commit on local main; a staged, an
    // untracked and a modified file.
    git(&w.checkout, &["switch", "--quiet", "-c", "feature"]);
    put("pushed", "pushedword");
    git(&w.checkout, &["add", "-A"]);
    git(&w.checkout, &["commit", "--quiet", "-m", "f"]);
    git(&w.checkout, &["push", "--quiet", "-u", "origin", "feature"]);
    git(&w.checkout, &["remote", "set-head", "origin", "feature"]);
    git(&w.checkout, &["switch", "--quiet", "main"]);
    put("local", "localword");
    git(&w.checkout, &["add", "-A"]);
    git(&w.checkout, &["commit", "--quiet", "-m", "l"]);
    put("staged", "stagedword");
    git(&w.checkout, &["add", "-A"]);
    put("untracked", "untrackedword");
    std::fs::write(w.checkout.join(CACHE), "dirtyword").unwrap();

    let r = w.sync().await.unwrap();
    assert_eq!(r.branch, "main");
    assert_eq!(r.added, [CACHE, QUEUE]);
    for word in [
        "pushedword",
        "localword",
        "stagedword",
        "untrackedword",
        "dirtyword",
    ] {
        assert!(search(&w.alice, word).await.is_empty(), "{word}");
    }
    assert_eq!(search(&w.alice, "segment eviction").await.len(), 1);
}

#[tokio::test]
async fn a_checkout_of_another_repository_is_refused() {
    let w = world().await;
    git(
        &w.checkout,
        &[
            "remote",
            "set-url",
            "origin",
            "https://example.com/other.git",
        ],
    );
    w.refused("no remote of").await;
    assert!(w.stored().await.is_empty());

    // Any remote that fetches from the project's repo will do.
    git(
        &w.checkout,
        &["remote", "add", "web", w.remote.to_str().unwrap()],
    );
    assert_eq!(w.sync().await.unwrap().added.len(), 2);

    // A project with no repo has nothing to compare with.
    let user = w.svc.human_actor("alice").await.unwrap();
    w.svc
        .create_project(&user, "acme", "BARE", "No repo", "", None)
        .await
        .unwrap();
    let e = sync(&w.alice, "BARE", &w.checkout, false, false)
        .await
        .unwrap_err();
    assert!(e.to_string().contains("has no repo"), "{e}");
}

#[tokio::test]
async fn a_held_actor_is_refused() {
    let w = world().await;
    let e = sync(&w.held, "WEB", &w.checkout, false, false)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("is held"), "{e:#}");
    assert!(w.stored().await.is_empty());
}

#[tokio::test]
async fn an_older_commit_does_not_replace_newer_content() {
    let w = world().await;
    let old = git(&w.upstream, &["rev-parse", "HEAD"]);
    let new_text = entry("shipped", "Cache eviction", "Generations doubled it.");
    let new = w.publish(&[(CACHE, Some(&new_text))]);
    w.sync().await.unwrap();

    // The remote serves the older commit, as a lagging mirror would.
    git(&w.remote, &["update-ref", "refs/heads/main", &old]);
    w.refused("which is newer than").await;
    assert_eq!(w.stored().await[0].1, new_text);
    let hits = search(&w.alice, "generations").await;
    assert_eq!(hits[0]["commit"], new.as_str());

    // The same from a clone that has never seen the newer commit. A local clone
    // would copy every object, so --no-local.
    let fresh = w.tmp.path().join("fresh");
    git(
        w.tmp.path(),
        &[
            "clone",
            "--no-local",
            "--quiet",
            w.remote.to_str().unwrap(),
            fresh.to_str().unwrap(),
        ],
    );
    let run = |force| sync(&w.alice, "WEB", &fresh, force, false);
    let e = run(false).await.unwrap_err();
    assert!(e.to_string().contains("is not in this checkout"), "{e}");
    assert_eq!(w.stored().await[0].1, new_text);

    // --force is the way out when the branch was moved back on purpose.
    assert_eq!(run(true).await.unwrap().changed, [CACHE]);
    assert!(search(&w.alice, "generations").await.is_empty());

    // A rewritten history: neither commit is an ancestor of the other.
    w.sync().await.unwrap();
    git(&w.upstream, &["reset", "--quiet", "--hard", &old]);
    git(
        &w.upstream,
        &["commit", "--quiet", "--amend", "-m", "rewritten"],
    );
    git(&w.upstream, &["push", "--quiet", "-f", "origin", "main"]);
    w.refused("is not an ancestor of it").await;
}

#[tokio::test]
async fn a_changed_project_repo_replaces_the_journal() {
    let w = world().await;
    w.sync().await.unwrap();
    // A second repository with no common history becomes the project's.
    let other = w.tmp.path().join("other.git");
    let url = other.to_str().unwrap();
    git(
        w.tmp.path(),
        &["init", "--quiet", "--bare", "-b", "main", url],
    );
    git(&w.upstream, &["checkout", "--quiet", "--orphan", "o"]);
    git(&w.upstream, &["rm", "-rfq", "."]);
    let p = "docs/journal/2026-03-01-other.md";
    std::fs::create_dir_all(w.upstream.join("docs/journal")).unwrap();
    std::fs::write(w.upstream.join(p), entry("open", "Other", "otherword")).unwrap();
    git(&w.upstream, &["add", "-A"]);
    git(&w.upstream, &["commit", "--quiet", "-m", "o"]);
    git(&w.upstream, &["push", "--quiet", url, "o:main"]);
    git(&w.checkout, &["remote", "add", "other", url]);
    let user = w.svc.human_actor("alice").await.unwrap();
    w.svc
        .update_project(&user, "WEB", None, None, None, Some(url), None, None)
        .await
        .unwrap();
    let r = w.sync().await.unwrap();
    assert_eq!((r.added.len(), r.removed.len()), (1, 2));
    assert_eq!(search(&w.alice, "otherword").await.len(), 1);
}

#[tokio::test]
async fn odd_files_are_stored_without_a_status_or_skipped_and_reported() {
    let w = world().await;
    let journal = w.upstream.join("docs/journal");
    std::fs::write(journal.join("big.md"), "x".repeat(MAX_ENTRY_BYTES + 1)).unwrap();
    std::fs::write(journal.join("max.md"), "y".repeat(MAX_ENTRY_BYTES)).unwrap();
    std::fs::write(journal.join("binary.md"), b"\xff\xfe").unwrap();
    std::fs::write(journal.join("empty.md"), "").unwrap();
    std::fs::write(journal.join("notes.txt"), "textword").unwrap();
    std::fs::create_dir(journal.join("sub")).unwrap();
    std::fs::write(journal.join("sub/nested.md"), "nestedword").unwrap();
    std::os::unix::fs::symlink("/etc/hosts", journal.join("link.md")).unwrap();
    std::fs::write(journal.join("bad\tname.md"), "x").unwrap();
    w.publish(&[
        ("docs/journal/plain.md", Some("no frontmatter, plainword\n")),
        (
            "docs/journal/broken.md",
            Some("---\nstatus: open\n# never closed, brokenword\n"),
        ),
    ]);
    let r = w.sync().await.unwrap();
    let j = |n: &str| format!("docs/journal/{n}");
    assert_eq!(
        r.skipped,
        [
            (
                "docs/journal/bad\\tname.md".to_string(),
                "the file name is too long, or has control or non-UTF-8 characters".to_string()
            ),
            (
                j("big.md"),
                format!(
                    "{} bytes; the limit is {MAX_ENTRY_BYTES}",
                    MAX_ENTRY_BYTES + 1
                )
            ),
            (j("binary.md"), "not UTF-8 text".into()),
            (j("link.md"), "not a regular file".into()),
        ]
    );
    assert_eq!(
        r.problems,
        [
            (j("broken.md"), "frontmatter is not closed".to_string()),
            (j("empty.md"), "no frontmatter".into()),
            (j("max.md"), "no frontmatter".into()),
            (j("plain.md"), "no frontmatter".into()),
        ]
    );
    for (word, name) in [("plainword", "plain"), ("brokenword", "broken")] {
        let hits = search(&w.alice, word).await;
        assert_eq!(hits.len(), 1, "{word}");
        assert_eq!(hits[0]["path"], j(&format!("{name}.md")));
        assert!(hits[0].get("status").is_none(), "{}", hits[0]);
    }
    for word in ["textword", "nestedword"] {
        assert!(search(&w.alice, word).await.is_empty(), "{word}");
    }
    let text = r.render(false);
    assert!(text.contains("skipped\tdocs/journal/link.md\tnot a regular file\n"));
    assert!(text.contains("problem\tdocs/journal/plain.md\tno frontmatter\n"));

    // An entry that grows over the limit is removed, not left as it was.
    w.publish(&[(CACHE, Some(&"z".repeat(MAX_ENTRY_BYTES + 1)))]);
    let r = w.sync().await.unwrap();
    assert_eq!(r.removed, [CACHE]);
    assert!(r.skipped.iter().any(|s| s.0 == CACHE));
}

#[tokio::test]
async fn the_newest_entries_are_kept_over_the_entry_limit() {
    let w = world().await;
    let dir = w.upstream.join("docs/journal");
    for i in 0..MAX_ENTRIES {
        std::fs::write(dir.join(format!("2027-{i:04}.md")), "x").unwrap();
    }
    w.publish(&[]);
    let r = w.sync().await.unwrap();
    assert_eq!(r.added.len(), MAX_ENTRIES);
    let skipped: Vec<_> = r.skipped.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(skipped, [CACHE, QUEUE]);
    assert!(!w.sync().await.unwrap().sent);
}

#[tokio::test]
async fn the_newest_entries_are_kept_over_the_total_size_limit() {
    let w = world().await;
    let dir = w.upstream.join("docs/journal");
    // 64 entries of 256 KiB are exactly the total limit.
    for i in 0..65 {
        let mut text = format!("{i}\n");
        text.push_str(&"x".repeat(MAX_ENTRY_BYTES - text.len()));
        std::fs::write(dir.join(format!("2027-{i:02}.md")), text).unwrap();
    }
    w.publish(&[]);
    let r = w.sync().await.unwrap();
    assert_eq!(r.added.len(), 64);
    let skipped: Vec<_> = r.skipped.iter().map(|s| s.0.as_str()).collect();
    assert_eq!(skipped, [CACHE, QUEUE, "docs/journal/2027-00.md"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_lists_changes_with_dry_run_and_sends_nothing() {
    let w = world().await;
    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
            .args(["journal-sync", "--project", "web", "--repo"])
            .arg(&w.checkout)
            .args(args)
            .env("AUTOBAHN_URL", &w.base)
            .env("AUTOBAHN_TOKEN", &w.alice_token)
            .output()
            .unwrap();
        (
            out.status.code(),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    };
    w.sync().await.unwrap();
    let before = w.stored().await;
    let new = "docs/journal/2026-02-01-index.md";
    let head = w.publish(&[
        (CACHE, Some(&entry("open", "Cache", "x"))),
        (QUEUE, None),
        (new, Some(&entry("open", "Index", "y"))),
    ]);
    let plan = format!("added\t{new}\nchanged\t{CACHE}\nremoved\t{QUEUE}\n");
    let sum = format!(
        "WEB journal at {head} (main): 1 added, 1 changed, 1 removed, 0 unchanged, 0 skipped, \
         0 with frontmatter problems\n"
    );
    let (code, out, err) = run(&["--dry-run"]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, format!("{plan}dry run, nothing sent: {sum}"));
    assert_eq!(w.stored().await, before);

    let (code, out, err) = run(&[]);
    assert_eq!(code, Some(0), "{err}");
    assert_eq!(out, format!("{plan}{sum}"));
    assert_eq!(w.stored().await.len(), 2);
    assert_ne!(w.stored().await, before);

    git(&w.checkout, &["remote", "remove", "origin"]);
    let (code, out, err) = run(&[]);
    assert_eq!((code, out.as_str()), (Some(1), ""));
    assert!(
        err.starts_with("journal-sync: project WEB records"),
        "{err}"
    );
}
