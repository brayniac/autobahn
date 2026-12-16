//! Stored journal entries (AB-584): what the server checks of a sync, and
//! what rename, merge and search do with the entries. The client's side is in
//! `crates/autobahn-client/tests/journal_sync.rs`.

use autobahn_server::error::Error;
use autobahn_server::model::{Actor, DocHit, KnowledgeSource};
use autobahn_server::service::{CatchUpQuery, DocScope, MergeOptions, Service};
use autobahn_types::journal::{
    JournalSync, JournalSyncAck, MAX_ENTRIES, MAX_ENTRY_BYTES, SyncEntry,
};
use sha2::{Digest, Sha256};

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

const REPO: &str = "https://example.com/acme/web.git";
const C1: &str = "1111111111111111111111111111111111111111";
const C2: &str = "2222222222222222222222222222222222222222";
const C3: &str = "3333333333333333333333333333333333333333";

async fn world() -> (Service, Actor) {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for key in ["WEB", "API"] {
        svc.create_project(&alice, "acme", key, key, "", Some(REPO))
            .await
            .unwrap();
    }
    (svc, alice)
}

fn entry(name: &str, body: &str) -> SyncEntry {
    SyncEntry {
        path: format!("docs/journal/{name}.md"),
        sha256: hex::encode(Sha256::digest(body.as_bytes())),
        body: Some(body.into()),
    }
}

/// An entry the server is told it already has.
fn kept(name: &str, body: &str) -> SyncEntry {
    SyncEntry {
        body: None,
        ..entry(name, body)
    }
}

fn at(commit: &str, base: Option<&str>, entries: Vec<SyncEntry>) -> JournalSync {
    JournalSync {
        // Another spelling of the project's repo.
        repo: "git@example.com:acme/web".into(),
        commit: commit.into(),
        base_commit: base.map(String::from),
        entries,
    }
}

fn counts(a: JournalSyncAck) -> [usize; 4] {
    [a.added, a.changed, a.removed, a.unchanged]
}

async fn find(svc: &Service, a: &Actor, q: &str, project: Option<&str>) -> Vec<DocHit> {
    let scope = DocScope {
        project: project.map(String::from),
        customer: None,
    };
    svc.search_knowledge(a, q, &scope, 10).await.unwrap()
}

async fn index_rows(svc: &Service) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT count(*) FROM doc_sections_fts WHERE source = 'journal'), \
         (SELECT count(*) FROM knowledge_fts_rowids WHERE source = 'journal')",
    )
    .fetch_one(svc.pool())
    .await
    .unwrap()
}

#[tokio::test]
async fn a_sync_based_on_a_replaced_commit_is_refused() {
    let (svc, a) = world().await;
    let sync = async |s: JournalSync| svc.sync_journal(&a, "WEB", &s).await;
    sync(at(C1, None, vec![entry("a", "first")])).await.unwrap();
    // Two clients read C1. One syncs C3; the other, with the older C2, is
    // late.
    sync(at(C3, Some(C1), vec![entry("a", "third")]))
        .await
        .unwrap();
    for base in [Some(C1), None] {
        let e = sync(at(C2, base, vec![entry("a", "second")]))
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
    }
    assert_eq!(find(&svc, &a, "third", None).await.len(), 1);
    assert!(find(&svc, &a, "second", None).await.is_empty());

    // A request sent again because its response was lost is not refused.
    let again = sync(at(C3, Some(C1), vec![entry("a", "third")])).await;
    assert_eq!(counts(again.unwrap()), [0, 0, 0, 1]);
}

#[tokio::test]
async fn the_index_holds_exactly_the_listed_entries() {
    let (svc, a) = world().await;
    let sync = async |s: JournalSync| svc.sync_journal(&a, "WEB", &s).await;
    let two = "---\nstatus: open\n---\n# Alpha\n\none\n\n## More\n\ntwo\n";
    let r = sync(at(C1, None, vec![entry("a", two), entry("b", "bee")])).await;
    assert_eq!(counts(r.unwrap()), [2, 0, 0, 0]);
    assert_eq!(index_rows(&svc).await, (3, 3));

    let r = sync(at(C2, Some(C1), vec![kept("a", two), entry("b", "wasp")])).await;
    assert_eq!(counts(r.unwrap()), [0, 1, 0, 1]);
    assert_eq!(index_rows(&svc).await, (3, 3));
    // The kept entry's hit has the commit of the newest sync.
    let hits = find(&svc, &a, "alpha", None).await;
    assert_eq!(hits.len(), 1, "one hit per entry");
    assert_eq!(hits[0].commit.as_deref(), Some(C2));
    assert_eq!(hits[0].source, KnowledgeSource::Journal);
    // Frontmatter is not indexed, and a title falls back to the file name.
    assert!(find(&svc, &a, "status", None).await.is_empty());
    assert_eq!(find(&svc, &a, "wasp", None).await[0].title, "b");

    let r = sync(at(C3, Some(C2), vec![])).await;
    assert_eq!(counts(r.unwrap()), [0, 0, 2, 0]);
    assert_eq!(index_rows(&svc).await, (0, 0));
}

#[tokio::test]
async fn sources_and_scope_filter_journal_hits() {
    let (svc, a) = world().await;
    let s = at(C1, None, vec![entry("a", "shared words")]);
    svc.sync_journal(&a, "WEB", &s).await.unwrap();
    let web = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    svc.write_doc(&a, &web, "notes", "Notes", "shared words", "", None)
        .await
        .unwrap();
    let acme = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    let of = async |src: &[KnowledgeSource]| {
        let hits = svc
            .search_knowledge_sources(&a, "shared", &acme, src, 10)
            .await
            .unwrap();
        let mut v: Vec<_> = hits.iter().map(|h| h.source.as_str()).collect();
        v.sort();
        v
    };
    use KnowledgeSource::*;
    assert_eq!(of(&[]).await, ["doc", "journal"]);
    assert_eq!(of(&[Journal]).await, ["journal"]);
    assert_eq!(of(&[Doc, Handoff, Review]).await, ["doc"]);
    assert_eq!(of(&[Doc, Handoff, Review, Journal]).await.len(), 2);
    assert_eq!(find(&svc, &a, "shared", Some("WEB")).await.len(), 2);
    assert!(find(&svc, &a, "shared", Some("API")).await.is_empty());
}

#[tokio::test]
async fn malformed_syncs_store_nothing() {
    let (svc, a) = world().await;
    let long = "x".repeat(MAX_ENTRY_BYTES + 1);
    let mut wrong_hash = entry("a", "x");
    wrong_hash.sha256 = "0".repeat(64);
    let mut bad_path = entry("a", "x");
    bad_path.path = "docs/design.md".into();
    let many = (0..=MAX_ENTRIES)
        .map(|i| entry(&i.to_string(), "x"))
        .collect();
    for (why, entries) in [
        ("sha256", vec![wrong_hash]),
        ("not a journal entry's path", vec![bad_path]),
        ("listed twice", vec![entry("a", "x"), entry("a", "x")]),
        ("the limit is", vec![entry("a", &long)]),
        ("the limit is", many),
        // The first entry is inserted before the second is refused.
        ("without its text", vec![entry("a", "x"), kept("b", "x")]),
    ] {
        let e = svc
            .sync_journal(&a, "WEB", &at(C1, None, entries))
            .await
            .unwrap_err();
        assert!(e.to_string().contains(why), "{why}: {e}");
    }
    let short = at("1111111", None, vec![]);
    assert!(svc.sync_journal(&a, "WEB", &short).await.is_err());
    let mut other = at(C1, None, vec![entry("a", "x")]);
    other.repo = "https://example.com/acme/other.git".into();
    let e = svc.sync_journal(&a, "WEB", &other).await.unwrap_err();
    assert!(matches!(e, Error::Conflict(_)), "{e}");
    let state = svc.journal_state(&a, "WEB").await.unwrap();
    assert!(state.entries.is_empty() && state.synced.is_none());
    assert_eq!(index_rows(&svc).await, (0, 0));
}

#[tokio::test]
async fn held_actors_and_other_customers_cannot_sync() {
    let (svc, a) = world().await;
    let (held, _) = svc.create_token("alice", Some("bot"), "").await.unwrap();
    svc.set_actor_intake("alice", Some("bot"), "held")
        .await
        .unwrap();
    let held = svc.actor_by_id(&held.id).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    let s = at(C1, None, vec![entry("a", "secretword")]);
    let e = svc.sync_journal(&held, "WEB", &s).await.unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "{e}");
    let e = svc.sync_journal(&carol, "WEB", &s).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e}");
    svc.sync_journal(&a, "WEB", &s).await.unwrap();
    assert!(find(&svc, &carol, "secretword", None).await.is_empty());
    let e = svc.journal_state(&carol, "WEB").await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e}");
    // A held member reads it like any other knowledge.
    assert_eq!(find(&svc, &held, "secretword", None).await.len(), 1);
}

#[tokio::test]
async fn entries_follow_a_rename_and_a_merge() {
    let (svc, a) = world().await;
    let s = at(C1, None, vec![entry("a", "walrus")]);
    svc.sync_journal(&a, "WEB", &s).await.unwrap();
    svc.rename_project("WEB", "SITE", false).await.unwrap();
    let hits = find(&svc, &a, "walrus", Some("WEB")).await;
    assert_eq!(hits[0].project.as_deref(), Some("SITE"));

    let opts = MergeOptions::default();
    let r = svc.merge_project("SITE", "API", &opts).await.unwrap();
    assert_eq!((r.journal_entries, r.journal_entries_deleted), (1, 0));
    let hits = find(&svc, &a, "walrus", Some("API")).await;
    assert_eq!(hits[0].project.as_deref(), Some("API"));
    assert_eq!(hits[0].commit.as_deref(), Some(C1));
    // The next sync of the destination carries on from it.
    let s = at(C2, Some(C1), vec![kept("a", "walrus")]);
    svc.sync_journal(&a, "API", &s).await.unwrap();

    // A destination with a journal of its own keeps that one, even when
    // both have an entry at the same path.
    svc.create_project(&a, "acme", "OLD", "Old", "", Some(REPO))
        .await
        .unwrap();
    let s = at(C3, None, vec![entry("a", "ostrich"), entry("b", "heron")]);
    svc.sync_journal(&a, "OLD", &s).await.unwrap();
    let r = svc.merge_project("OLD", "API", &opts).await.unwrap();
    assert_eq!((r.journal_entries, r.journal_entries_deleted), (0, 2));
    assert!(find(&svc, &a, "ostrich heron", None).await.is_empty());
    assert_eq!(find(&svc, &a, "walrus", None).await.len(), 1);
    assert_eq!(index_rows(&svc).await, (1, 1));
    let syncs: i64 = sqlx::query_scalar("SELECT count(*) FROM journal_syncs")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    assert_eq!(syncs, 1);
}

#[tokio::test]
async fn catch_up_reports_a_sync_by_counts() {
    let (svc, a) = world().await;
    let s = at(C1, None, vec![entry("a", "walrus")]);
    svc.sync_journal(&a, "WEB", &s).await.unwrap();
    let c = svc.catch_up(&a, &CatchUpQuery::default()).await.unwrap();
    let e = c
        .events
        .iter()
        .find(|e| e.kind == "journal_synced")
        .unwrap();
    assert_eq!(e.data["added"], 1);
    assert_eq!(e.data["commit"], C1);
    assert!(!e.data.to_string().contains("docs/journal"));
}

#[tokio::test]
async fn incremental_syncs_cannot_exceed_the_total_byte_limit() {
    let (svc, a) = world().await;
    let count = autobahn_types::journal::MAX_TOTAL_BYTES / MAX_ENTRY_BYTES;
    let chunk = "x".repeat(MAX_ENTRY_BYTES);
    let first: Vec<_> = (0..count)
        .map(|i| entry(&format!("e{i:03}"), &chunk))
        .collect();
    svc.sync_journal(&a, "WEB", &at(C1, None, first))
        .await
        .unwrap();

    // Keeping all existing entries (body: None) and adding one more byte
    // exceeds MAX_TOTAL_BYTES across stored + incoming entries.
    let mut second: Vec<_> = (0..count)
        .map(|i| kept(&format!("e{i:03}"), &chunk))
        .collect();
    second.push(entry("extra", "y"));
    let err = svc
        .sync_journal(&a, "WEB", &at(C2, Some(C1), second))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    assert!(err.to_string().contains("the limit is"), "{err}");

    let state = svc.journal_state(&a, "WEB").await.unwrap();
    assert_eq!(state.synced.as_ref().unwrap().commit, C1);
    assert_eq!(state.entries.len(), count);
}
