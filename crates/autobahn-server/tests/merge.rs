//! Merging one project into another (AB-586): `Service::merge_project`.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, TaskState, Verdict,
};
use autobahn_server::service::accounting::{NewLeadUsage, UsageTotals};
use autobahn_server::service::leads::NewLeadClaim;
use autobahn_server::service::{
    CatchUpQuery, DocScope, MergeOptions, NewGroup, NewTask, NewWorkstream, Service, TaskFilter,
    WorkstreamPatch,
};
use autobahn_server::usage::Usage;
use autobahn_types::lead::LeadWindow;

/// 2026-12-01T12:00:00Z.
const START: i64 = 1_796_126_400_000;
const MIN: i64 = 60_000;

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    worker: Actor,
    reviewer: Actor,
}

/// Customer acme with empty projects OLD and NEW; alice and her agents see
/// both.
async fn world() -> World {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (reviewer, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for key in ["OLD", "NEW"] {
        svc.create_project(&alice, "acme", key, key, "What it is.", None)
            .await
            .unwrap();
    }
    World {
        svc,
        clock,
        alice,
        worker,
        reviewer,
    }
}

async fn task(w: &World, project: &str, title: &str, workstream: Option<&str>) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: project.into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                workstream: workstream.map(str::to_string),
                labels: vec!["bug".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn workstream(w: &World, project: &str, slug: &str) {
    w.svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: project.into(),
                slug: slug.into(),
                name: format!("{project} {slug}"),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn scope(project: &str) -> DocScope {
    DocScope {
        project: Some(project.into()),
        customer: None,
    }
}

async fn doc(w: &World, project: &str, path: &str, body: &str) -> Result<String, Error> {
    w.svc
        .write_doc(&w.alice, &scope(project), path, path, body, "", None)
        .await
        .map(|d| d.path)
}

async fn read(w: &World, project: &str, path: &str) -> Result<(String, String), Error> {
    w.svc
        .read_doc(&w.alice, &scope(project), path, None)
        .await
        .map(|d| (d.summary.path, d.body))
}

fn usage(tokens: i64) -> Usage {
    Usage {
        input_tokens: Some(tokens),
        output_tokens: Some(1),
        turns: Some(2),
        cost_usd: Some(tokens as f64),
        ..Default::default()
    }
}

fn new_attempt(task: &str, tokens: i64) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            model: Some("m".into()),
            ..Default::default()
        },
        worker: Some("pi".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: Some(60_000),
        prompt: format!("the prompt of {task}"),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: Some("the diff".into()),
        prompt_template: None,
        prompt_template_version: None,
        usage: Some(usage(tokens)),
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
        default_branch_commit: None,
        sibling_refs: None,
    }
}

/// Claim, hand off and release `task`, then record an accepted attempt and
/// its review. Returns the attempt's id.
async fn work(w: &World, task: &str, tokens: i64) -> String {
    w.svc.claim_task(&w.worker, task, None, None).await.unwrap();
    w.clock.advance(MIN);
    let handoff = NewHandoff {
        body: format!("## Goal\n{task}"),
        ..serde_json::from_value(serde_json::json!({ "body": "x" })).unwrap()
    };
    w.svc
        .release_task(&w.worker, task, None, None, Some(&handoff), false)
        .await
        .unwrap();
    w.clock.advance(MIN);
    let a = w
        .svc
        .record_attempt(&w.worker, &new_attempt(task, tokens))
        .await
        .unwrap();
    w.svc
        .review_attempt(
            &w.reviewer,
            task,
            &a.id,
            &NewReview {
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                }),
                usage: Some(usage(tokens / 10)),
                ..serde_json::from_value(serde_json::json!({ "verdict": Verdict::Accept.as_str() }))
                    .unwrap()
            },
        )
        .await
        .unwrap();
    a.id
}

async fn lead(w: &World, project: &str, session: &str, tokens: i64) {
    let now = w.clock.now();
    w.svc
        .record_lead_usage(
            &w.alice,
            project,
            &NewLeadUsage {
                agent_id: None,
                session_id: session.into(),
                windows: vec![LeadWindow {
                    started_at: now,
                    ended_at: now + 1,
                    model: Some("claude-opus-5-5".into()),
                    usage: usage(tokens),
                }],
            },
        )
        .await
        .unwrap();
}

/// Every usage total of a project, from each of the views.
#[derive(Debug, PartialEq, Clone, Default)]
struct Totals {
    attempts: UsageTotals,
    reviews: UsageTotals,
    lead: UsageTotals,
    days: UsageTotals,
    period: UsageTotals,
    scorecard_tasks: usize,
    scorecard_attempts: usize,
}

async fn totals(w: &World, project: &str) -> Totals {
    let mut t = Totals::default();
    let p = w.svc.project_usage(&w.alice, project).await.unwrap();
    for x in &p.workers {
        t.attempts.merge(&x.attempt_totals);
        t.reviews.merge(&x.review_totals);
    }
    t.lead = p.lead.totals;
    for d in w
        .svc
        .usage_by_day(&w.alice, project, None, None)
        .await
        .unwrap()
        .days
    {
        t.days.merge(&d.total);
    }
    t.period = w
        .svc
        .usage_in_period(&w.alice, project, None)
        .await
        .unwrap()
        .total;
    let s = w
        .svc
        .model_scorecard(&w.alice, Some(&[project.to_string()]), None)
        .await
        .unwrap();
    t.scorecard_tasks = s.rows.iter().map(|r| r.tasks).sum();
    t.scorecard_attempts = s.reviewed_attempts;
    t
}

fn sum(a: &Totals, b: &Totals) -> Totals {
    let mut t = a.clone();
    t.attempts.merge(&b.attempts);
    t.reviews.merge(&b.reviews);
    t.lead.merge(&b.lead);
    t.days.merge(&b.days);
    t.period.merge(&b.period);
    t.scorecard_tasks += b.scorecard_tasks;
    t.scorecard_attempts += b.scorecard_attempts;
    t
}

async fn refer(w: &World, reference: &str) -> String {
    w.svc
        .resolve_task(&w.alice, reference)
        .await
        .unwrap_or_else(|e| panic!("{reference}: {e}"))
        .reference
}

async fn not_found(w: &World, reference: &str) {
    let r = w.svc.resolve_task(&w.alice, reference).await;
    assert!(matches!(r, Err(Error::NotFound(_))), "{reference}: {r:?}");
}

async fn count(w: &World, sql: &'static str) -> i64 {
    sqlx::query_scalar(sql)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

/// Every row of every table, for comparing the database before and after.
async fn dump(w: &World) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE '%_fts%' \
         ORDER BY name",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();
    let mut out = Vec::new();
    for t in tables {
        let cols: Vec<String> =
            sqlx::query_scalar("SELECT 'quote(\"' || name || '\")' FROM pragma_table_info(?)")
                .bind(&t)
                .fetch_all(w.svc.pool())
                .await
                .unwrap();
        let rows: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
            "SELECT {} FROM \"{t}\" ORDER BY 1",
            cols.join(" || '|' || ")
        )))
        .fetch_all(w.svc.pool())
        .await
        .unwrap();
        out.extend(rows.into_iter().map(|r| format!("{t}: {r}")));
    }
    out
}

/// Refs, doc paths and workstream slugs that overlap between OLD and NEW,
/// with attempts, reviews, handoffs and lead usage on both.
async fn fill(w: &World) -> String {
    workstream(w, "NEW", "core").await;
    workstream(w, "OLD", "core").await;
    workstream(w, "OLD", "search").await;
    for n in 1..=4 {
        task(w, "NEW", &format!("new {n}"), Some("core")).await;
    }
    task(w, "OLD", "old 1", Some("core")).await;
    task(w, "OLD", "old 2", Some("search")).await;
    task(w, "OLD", "old 3", None).await;
    doc(w, "NEW", "notes", "new notes").await.unwrap();
    doc(w, "OLD", "notes", "old notes").await.unwrap();
    doc(w, "OLD", "a/b", "old a/b").await.unwrap();
    work(w, "NEW-1", 1000).await;
    let attempt = work(w, "OLD-1", 300).await;
    work(w, "OLD-2", 70).await;
    w.clock.advance(MIN);
    lead(w, "NEW", "s-new", 11).await;
    lead(w, "OLD", "s-old", 17).await;
    attempt
}

async fn merge(w: &World, from: &str, to: &str) -> autobahn_server::model::ProjectMerge {
    w.svc
        .merge_project(from, to, &MergeOptions::default())
        .await
        .unwrap()
}

#[tokio::test]
async fn a_merge_moves_everything_and_old_refs_resolve() {
    let w = world().await;
    let attempt = fill(&w).await;
    let (old, new) = (totals(&w, "OLD").await, totals(&w, "NEW").await);
    assert_eq!(old.lead.input_tokens, 17);
    assert_eq!(old.scorecard_tasks, 2);
    let history = w.svc.get_task(&w.alice, "OLD-1").await.unwrap().history;
    let task_usage = w.svc.task_usage(&w.alice, "OLD-1").await.unwrap().total;
    // A lead lease on each project: OLD's goes with the merge, NEW's stays.
    for key in ["OLD", "NEW"] {
        w.svc
            .claim_lead(
                &w.alice,
                key,
                &NewLeadClaim {
                    session: format!("lead-{key}"),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    let m = w
        .svc
        .merge_project(
            "old",
            "new",
            &MergeOptions {
                workstream: Some("search".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!((m.from.as_str(), m.to.as_str()), ("OLD", "NEW"));
    assert_eq!(
        (
            m.tasks,
            m.docs,
            m.workstreams,
            m.lead_usage,
            m.workstream_set
        ),
        (3, 2, 2, 1, 1)
    );
    assert_eq!(m.refs.len(), 1);
    assert_eq!(m.refs[0].to_string(), "OLD-1..OLD-3 are NEW-5..NEW-7");

    // Refs: in order, in either case, and not past OLD's last number, even
    // where NEW has a task of that number.
    for (from, to, title) in [
        ("OLD-1", "NEW-5", "old 1"),
        ("old-2", "NEW-6", "old 2"),
        ("OLD-3", "NEW-7", "old 3"),
        ("NEW-1", "NEW-1", "new 1"),
        ("NEW-5", "NEW-5", "old 1"),
    ] {
        let t = w.svc.resolve_task(&w.alice, from).await.unwrap();
        assert_eq!((t.reference.as_str(), t.title.as_str()), (to, title));
    }
    not_found(&w, "OLD-4").await;
    not_found(&w, "OLD-5").await;
    not_found(&w, "OLD_MERGED-1").await;
    // The old key is the destination, for reads and for new tasks.
    let p = w.svc.get_project(&w.alice, "OLD").await.unwrap();
    assert_eq!((p.key.as_str(), p.status.as_str()), ("NEW", "active"));
    assert_eq!(task(&w, "OLD", "later", None).await, "NEW-8");
    not_found(&w, "OLD-8").await;

    // Usage.
    assert_eq!(totals(&w, "NEW").await, sum(&old, &new));
    assert_eq!(totals(&w, "OLD").await, sum(&old, &new));
    assert_eq!(totals(&w, "OLD_MERGED").await, Totals::default());
    let u = w.svc.task_usage(&w.alice, "OLD-1").await.unwrap();
    assert_eq!((u.task.as_str(), &u.total), ("NEW-5", &task_usage));
    let u = w
        .svc
        .attempt_usage(&w.alice, &attempt, false)
        .await
        .unwrap();
    assert_eq!(u.task, "NEW-5");

    // Docs.
    assert_eq!(
        read(&w, "NEW", "notes").await.unwrap().1,
        "new notes".to_string()
    );
    assert_eq!(read(&w, "NEW", "old/notes").await.unwrap().1, "old notes");
    assert_eq!(read(&w, "NEW", "old/a/b").await.unwrap().1, "old a/b");

    // Workstreams.
    let ws = |r: &'static str| {
        let w = &w;
        async move { w.svc.resolve_task(&w.alice, r).await.unwrap().workstream }
    };
    assert_eq!(ws("NEW-1").await.as_deref(), Some("core"));
    assert_eq!(ws("OLD-1").await.as_deref(), Some("old-core"));
    assert_eq!(ws("OLD-2").await.as_deref(), Some("search"));
    assert_eq!(ws("OLD-3").await.as_deref(), Some("search"));

    // History: the same events, under the new ref.
    let after = w.svc.get_task(&w.alice, "OLD-1").await.unwrap();
    assert_eq!(after.history.len(), history.len());
    for (a, b) in after.history.iter().zip(&history) {
        assert_eq!(
            (a.id, a.at, &a.kind, &a.data),
            (b.id, b.at, &b.kind, &b.data)
        );
        assert_eq!(a.task.as_deref(), Some("NEW-5"));
        assert_eq!(a.project.as_deref(), Some("NEW"));
    }
    assert_eq!(
        after.latest_handoff.unwrap().body,
        "## Goal\nOLD-1".to_string()
    );
    // No event of a moved task, doc or workstream stays behind.
    assert_eq!(
        count(
            &w,
            "SELECT COUNT(*) FROM events e JOIN projects p ON p.id = e.project_id \
             WHERE p.key = 'OLD_MERGED' AND e.kind != 'project_created'"
        )
        .await,
        0
    );

    // The source: in no listing, even with include_inactive, while its own
    // key still reads it and the old key still resolves to the destination.
    for include_inactive in [false, true] {
        let keys: Vec<String> = w
            .svc
            .list_projects(&w.alice, None, include_inactive)
            .await
            .unwrap()
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert!(
            !keys.contains(&"OLD_MERGED".to_string()),
            "include_inactive={include_inactive}: {keys:?}"
        );
        assert!(
            keys.contains(&"NEW".to_string()),
            "include_inactive={include_inactive}: {keys:?}"
        );
    }
    let brief = w.svc.project_brief(&w.alice, "OLD").await.unwrap();
    assert_eq!(brief.project.key, "NEW");
    let p = w.svc.get_project(&w.alice, "OLD_MERGED").await.unwrap();
    assert_eq!((p.status.as_str(), p.open_tasks), ("done", 0));
    assert_eq!(
        p.summary,
        "Merged into NEW on 2026-12-01: OLD-1..OLD-3 are NEW-5..NEW-7.\n\nWhat it is."
    );
    let left = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                project: Some("OLD_MERGED".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(left.is_empty());
    for sql in [
        "SELECT COUNT(*) FROM docs d JOIN projects p ON p.id = d.project_id WHERE p.key = 'OLD_MERGED'",
        "SELECT COUNT(*) FROM workstreams d JOIN projects p ON p.id = d.project_id WHERE p.key = 'OLD_MERGED'",
        "SELECT COUNT(*) FROM lead_usage d JOIN projects p ON p.id = d.project_id WHERE p.key = 'OLD_MERGED'",
        "SELECT COUNT(*) FROM project_key_aliases d JOIN projects p ON p.id = d.project_id WHERE p.key = 'OLD_MERGED'",
        "SELECT COUNT(*) FROM lead_leases d JOIN projects p ON p.id = d.project_id WHERE p.key = 'OLD_MERGED'",
    ] {
        assert_eq!(count(&w, sql).await, 0, "{sql}");
    }
    let new_lease = w.svc.lead_lease(&w.alice, "NEW", None).await.unwrap();
    assert_eq!(new_lease.lease.unwrap().session, "lead-NEW");

    // The event, also in catch_up.
    let c = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(0),
                after_event: None,
                projects: vec!["NEW".into()],
                limit: Some(1000),
            },
        )
        .await
        .unwrap();
    assert!(c.events.iter().any(|e| e.kind == "project_merged"));
    // A catch-up over every project leaves out the events that stay on the
    // leftover row; naming its exact key still reads them.
    let everything = |projects: Vec<String>| CatchUpQuery {
        since: Some(0),
        after_event: None,
        projects,
        limit: Some(1000),
    };
    let all = w.svc.catch_up(&w.alice, &everything(vec![])).await.unwrap();
    assert!(
        all.events
            .iter()
            .all(|e| e.project.as_deref() != Some("OLD_MERGED")),
        "{:?}",
        all.events
    );
    assert!(all.events.iter().any(|e| e.kind == "project_merged"));
    let own = w
        .svc
        .catch_up(&w.alice, &everything(vec!["OLD_MERGED".into()]))
        .await
        .unwrap();
    assert!(
        own.events
            .iter()
            .any(|e| e.kind == "project_created" && e.project.as_deref() == Some("OLD_MERGED")),
        "{:?}",
        own.events
    );
    // Recent activity (`GET /api/activity`) over every project, or over the
    // customer, leaves them out as well; events with no project stay.
    for customer in [None, Some("acme")] {
        let all = w
            .svc
            .recent_activity(&w.alice, customer, None, 500, false)
            .await
            .unwrap();
        assert!(
            all.iter()
                .all(|e| e.project.as_deref() != Some("OLD_MERGED")),
            "{customer:?}: {all:?}"
        );
        assert!(
            all.iter()
                .any(|e| e.kind == "customer_created" && e.project.is_none()),
            "{customer:?}: {all:?}"
        );
        assert!(all.iter().any(|e| e.kind == "project_merged"));
    }
    let own = w
        .svc
        .recent_activity(&w.alice, None, Some("OLD_MERGED"), 500, false)
        .await
        .unwrap();
    assert!(
        own.iter()
            .any(|e| e.kind == "project_created" && e.project.as_deref() == Some("OLD_MERGED")),
        "{own:?}"
    );
    let e = w
        .svc
        .recent_activity(&w.alice, None, Some("NEW"), 100, false)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.kind == "project_merged")
        .unwrap();
    assert_eq!(
        e.data["refs"],
        serde_json::json!([{ "from": "OLD-1", "to": "NEW-5", "count": 3 }])
    );
    assert_eq!(
        e.data["renamed_workstreams"],
        serde_json::json!([{ "from": "core", "to": "old-core" }])
    );
    // OLD had `core` and `search`, so two slug rows for the key OLD.
    assert_eq!(e.data["workstream_slug_aliases"], serde_json::json!(2));
}

/// Knowledge search finds a moved doc at its new path, under either key.
#[tokio::test]
async fn search_knowledge_finds_moved_docs_under_either_key() {
    let w = world().await;
    doc(&w, "OLD", "notes", "# Pump\n\nthe flywheel spins")
        .await
        .unwrap();
    merge(&w, "OLD", "NEW").await;
    for key in ["OLD", "NEW"] {
        let hits = w
            .svc
            .search_knowledge(&w.alice, "flywheel", &scope(key), 10)
            .await
            .unwrap();
        let found: Vec<_> = hits
            .iter()
            .map(|h| (h.project.as_deref(), h.path.as_str()))
            .collect();
        assert_eq!(found, [(Some("NEW"), "old/notes")], "searched {key}");
    }
}

/// A path under the old key means the moved doc, so a writer that still
/// uses the old key does not overwrite the destination's doc.
#[tokio::test]
async fn doc_paths_under_the_old_key_mean_the_moved_docs() {
    let w = world().await;
    doc(&w, "NEW", "notes", "new notes").await.unwrap();
    doc(&w, "NEW", "plan", "new plan").await.unwrap();
    doc(&w, "OLD", "notes", "old notes").await.unwrap();
    merge(&w, "OLD", "NEW").await;

    assert_eq!(read(&w, "OLD", "notes").await.unwrap().1, "old notes");
    // Falls back to the destination's path, as list_docs shows it.
    assert_eq!(read(&w, "OLD", "plan").await.unwrap().1, "new plan");
    assert_eq!(read(&w, "OLD", "old/notes").await.unwrap().1, "old notes");
    assert_eq!(doc(&w, "OLD", "notes", "v2").await.unwrap(), "old/notes");
    assert_eq!(doc(&w, "OLD", "plan", "x").await.unwrap(), "old/plan");
    assert_eq!(
        doc(&w, "OLD", "old/notes", "v3").await.unwrap(),
        "old/notes"
    );
    assert_eq!(read(&w, "NEW", "notes").await.unwrap().1, "new notes");
    assert_eq!(read(&w, "NEW", "plan").await.unwrap().1, "new plan");
    assert_eq!(read(&w, "NEW", "old/notes").await.unwrap().1, "v3");
}

#[tokio::test]
async fn a_taken_doc_path_or_slug_refuses_the_merge() {
    let w = world().await;
    doc(&w, "NEW", "old/notes", "mine").await.unwrap();
    doc(&w, "OLD", "notes", "theirs").await.unwrap();
    let before = dump(&w).await;
    let e = w
        .svc
        .merge_project("OLD", "NEW", &MergeOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Conflict(_)), "{e}");
    assert!(e.to_string().contains("old/notes"), "{e}");
    assert_eq!(dump(&w).await, before);
    for bad in ["Old", "", "a//b"] {
        let o = MergeOptions {
            doc_prefix: Some(bad.into()),
            ..Default::default()
        };
        let r = w.svc.merge_project("OLD", "NEW", &o).await;
        assert!(matches!(r, Err(Error::Invalid(_))), "{bad:?}: {r:?}");
    }
    // The prefixed slug is taken, by either project.
    for holder in ["NEW", "OLD"] {
        let w = world().await;
        workstream(&w, "NEW", "core").await;
        workstream(&w, "OLD", "core").await;
        workstream(&w, holder, "old-core").await;
        let r = w
            .svc
            .merge_project("OLD", "NEW", &MergeOptions::default())
            .await;
        assert!(matches!(r, Err(Error::Conflict(_))), "{holder}: {r:?}");
    }
    // Another prefix gets past the doc.
    let o = MergeOptions {
        doc_prefix: Some("from/old".into()),
        ..Default::default()
    };
    w.svc.merge_project("OLD", "NEW", &o).await.unwrap();
    assert_eq!(read(&w, "NEW", "from/old/notes").await.unwrap().1, "theirs");
    assert_eq!(read(&w, "OLD", "notes").await.unwrap().1, "theirs");
    assert_eq!(read(&w, "NEW", "old/notes").await.unwrap().1, "mine");
}

#[tokio::test]
async fn a_live_lease_in_the_source_refuses_the_merge() {
    let w = world().await;
    task(&w, "OLD", "a", None).await;
    task(&w, "OLD", "b", None).await;
    task(&w, "NEW", "c", None).await;
    w.svc
        .claim_task(&w.worker, "OLD-2", None, None)
        .await
        .unwrap();
    let before = dump(&w).await;
    let e = w
        .svc
        .merge_project("OLD", "NEW", &MergeOptions::default())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Conflict(_)), "{e}");
    assert!(e.to_string().contains("OLD-2") && !e.to_string().contains("OLD-1"));
    assert_eq!(dump(&w).await, before);

    // An expired lease does not count, nor does one in the destination.
    w.clock.advance(31 * MIN);
    w.svc
        .claim_task(&w.worker, "NEW-1", None, None)
        .await
        .unwrap();
    merge(&w, "OLD", "NEW").await;
}

#[tokio::test]
async fn an_attempt_group_that_can_still_run_refuses_the_merge() {
    let w = world().await;
    task(&w, "OLD", "a", None).await;
    let g = format!("g{:08x}-{:05}-{}-{:08x}", 1, 1, 1, 1);
    w.svc
        .create_group(
            &w.alice,
            &NewGroup {
                task: "OLD-1".into(),
                group: g.clone(),
                repo: "https://example.com/r.git".into(),
                base_commit: "0123456789abcdef".into(),
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["pi".into(), "pi".into()],
            },
        )
        .await
        .unwrap();
    for (state, refused) in [("open", true), ("finished", true), ("abandoned", false)] {
        sqlx::query("UPDATE attempt_groups SET state = ?")
            .bind(state)
            .execute(w.svc.pool())
            .await
            .unwrap();
        let o = MergeOptions {
            dry_run: true,
            ..Default::default()
        };
        match w.svc.merge_project("OLD", "NEW", &o).await {
            Err(Error::Conflict(e)) if refused => {
                assert!(e.contains(&g) && e.contains("OLD-1"), "{e}")
            }
            Ok(_) if !refused => {}
            r => panic!("{state}: {r:?}"),
        }
    }
}

#[tokio::test]
async fn a_dry_run_reports_the_merge_and_writes_nothing() {
    let w = world().await;
    fill(&w).await;
    let before = dump(&w).await;
    let dry = w
        .svc
        .merge_project(
            "OLD",
            "NEW",
            &MergeOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dump(&w).await, before);
    assert_eq!(refer(&w, "OLD-1").await, "OLD-1");

    let mut real = merge(&w, "OLD", "NEW").await;
    assert_ne!(dump(&w).await, before);
    real.dry_run = true;
    assert_eq!(
        serde_json::to_value(&dry).unwrap(),
        serde_json::to_value(&real).unwrap()
    );
}

#[tokio::test]
async fn refusals_by_project() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "THIRD", "Third", "", None)
        .await
        .unwrap();
    let root = w.svc.create_user("root", "Root", true).await.unwrap();
    w.svc
        .create_customer(None, "globex", "Globex")
        .await
        .unwrap();
    w.svc
        .create_project(&root, "globex", "FAR", "Far", "", None)
        .await
        .unwrap();
    let go = |a: &'static str, b: &'static str| {
        let w = &w;
        async move { w.svc.merge_project(a, b, &MergeOptions::default()).await }
    };
    assert!(matches!(go("OLD", "FAR").await, Err(Error::Conflict(_))));
    assert!(matches!(go("OLD", "old").await, Err(Error::Invalid(_))));
    assert!(matches!(go("OLD", "NOPE").await, Err(Error::NotFound(_))));
    assert!(matches!(go("NOPE", "NEW").await, Err(Error::NotFound(_))));
    let o = MergeOptions {
        workstream: Some("nope".into()),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.merge_project("OLD", "NEW", &o).await,
        Err(Error::NotFound(_))
    ));

    go("OLD", "NEW").await.unwrap();
    // OLD names NEW now: merging it again must not move NEW.
    let e = go("OLD", "THIRD").await.unwrap_err();
    assert!(e.to_string().contains("already merged into NEW"), "{e}");
    for (a, b) in [("OLD_MERGED", "THIRD"), ("THIRD", "OLD_MERGED")] {
        assert!(matches!(go(a, b).await, Err(Error::Conflict(_))), "{a} {b}");
    }
    // The old key stays reserved, for NEW too.
    for from in ["NEW", "THIRD"] {
        let r = w.svc.rename_project(from, "OLD", false).await;
        assert!(matches!(r, Err(Error::Conflict(_))), "{from}: {r:?}");
    }
    let r = w.svc.rename_project("OLD_MERGED", "FREE", false).await;
    assert!(matches!(r, Err(Error::Conflict(_))), "{r:?}");
    let r = w
        .svc
        .create_project(&w.alice, "acme", "OLD", "Old", "", None)
        .await;
    assert!(matches!(r, Err(Error::Conflict(_))), "{r:?}");
}

/// What a request that resolved OLD before the merge, and writes after it,
/// gets: the same as one that names the emptied project.
#[tokio::test]
async fn the_emptied_project_takes_no_writes() {
    let w = world().await;
    workstream(&w, "OLD", "core").await;
    merge(&w, "OLD", "NEW").await;
    let before = dump(&w).await;
    let key = "OLD_MERGED";
    let new = NewTask {
        project: key.into(),
        title: "t".into(),
        ..Default::default()
    };
    let ws = NewWorkstream {
        project: key.into(),
        slug: "s".into(),
        name: "S".into(),
        ..Default::default()
    };
    let usage = NewLeadUsage {
        agent_id: None,
        session_id: "s".into(),
        windows: vec![],
    };
    for (what, e) in [
        ("create_task", w.svc.create_task(&w.alice, new).await.err()),
        ("write_doc", doc(&w, key, "notes", "x").await.err()),
        (
            "create_workstream",
            w.svc.create_workstream(&w.alice, ws).await.err(),
        ),
        (
            "update_workstream",
            w.svc
                .update_workstream(&w.alice, key, "core", WorkstreamPatch::default())
                .await
                .err(),
        ),
        (
            "update_project",
            w.svc
                .update_project(&w.alice, key, Some("x"), None, None, None, None, None)
                .await
                .err(),
        ),
        (
            "record_lead_usage",
            w.svc.record_lead_usage(&w.alice, key, &usage).await.err(),
        ),
    ] {
        match e {
            Some(Error::Conflict(e)) => assert!(e.contains("merged into NEW"), "{what}: {e}"),
            e => panic!("{what}: {e:?}"),
        }
    }
    assert_eq!(dump(&w).await, before);
}

/// Renames before and after, and a second merge of the destination.
#[tokio::test]
async fn aliases_survive_renames_and_a_second_merge() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    for (p, n) in [("OLD", 2), ("NEW", 3), ("TOP", 4)] {
        for i in 1..=n {
            task(&w, p, &format!("{p} {i}"), None).await;
        }
    }
    doc(&w, "OLD", "notes", "old notes").await.unwrap();
    w.svc.rename_project("OLD", "MID", false).await.unwrap();
    let m = merge(&w, "MID", "NEW").await;
    assert_eq!(m.keys, ["MID", "OLD"]);
    assert_eq!(m.ref_aliases, 4);
    for r in ["OLD-2", "MID-2"] {
        assert_eq!(refer(&w, r).await, "NEW-5");
    }
    not_found(&w, "OLD-3").await;

    w.svc.rename_project("NEW", "NOW", false).await.unwrap();
    for (r, to) in [("OLD-2", "NOW-5"), ("NEW-2", "NOW-2"), ("NEW-5", "NOW-5")] {
        assert_eq!(refer(&w, r).await, to);
    }

    let m = merge(&w, "NOW", "TOP").await;
    assert_eq!(m.keys, ["MID", "NEW", "NOW", "OLD"]);
    for (r, to) in [
        ("OLD-1", "TOP-8"),
        ("MID-2", "TOP-9"),
        ("NEW-2", "TOP-6"),
        ("NEW-5", "TOP-9"),
        ("NOW-1", "TOP-5"),
        ("TOP-1", "TOP-1"),
    ] {
        assert_eq!(refer(&w, r).await, to, "{r}");
    }
    for key in ["OLD", "MID", "NEW", "NOW"] {
        let p = w.svc.get_project(&w.alice, key).await.unwrap();
        assert_eq!(p.key, "TOP", "{key}");
    }
    // MID's docs went to mid/ in NOW, and NOW's to now/ in TOP.
    let want = ("now/mid/notes".to_string(), "old notes".to_string());
    for (key, path) in [("OLD", "notes"), ("MID", "notes"), ("NOW", "mid/notes")] {
        assert_eq!(read(&w, key, path).await.unwrap(), want, "{key}");
    }
}

/// Tasks with no work recorded, a project with nothing in it, and gaps in
/// the numbers.
#[tokio::test]
async fn empty_projects_and_gaps() {
    let w = world().await;
    for n in 1..=4 {
        task(&w, "OLD", &format!("{n}"), None).await;
    }
    sqlx::query("UPDATE tasks SET number = 9 WHERE number = 2")
        .execute(w.svc.pool())
        .await
        .unwrap();
    let m = merge(&w, "OLD", "NEW").await;
    let refs: Vec<String> = m.refs.iter().map(|r| r.to_string()).collect();
    assert_eq!(
        refs,
        [
            "OLD-1 is NEW-1",
            "OLD-3..OLD-4 are NEW-2..NEW-3",
            "OLD-9 is NEW-4"
        ]
    );
    assert_eq!(refer(&w, "OLD-9").await, "NEW-4");
    not_found(&w, "OLD-2").await;

    let w = world().await;
    let m = merge(&w, "OLD", "NEW").await;
    assert_eq!((m.tasks, m.docs, m.refs.len()), (0, 0, 0));
    let p = w.svc.get_project(&w.alice, "OLD_MERGED").await.unwrap();
    assert_eq!(p.summary, "Merged into NEW on 2026-12-01.\n\nWhat it is.");
}

async fn exported(w: &World) -> Vec<String> {
    let mut t: Vec<String> = w
        .svc
        .training_attempts()
        .await
        .unwrap()
        .into_iter()
        .map(|a| a.task)
        .collect();
    t.sort();
    t
}

#[tokio::test]
async fn different_training_settings_refuse_the_merge() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    w.svc
        .set_project_training("OLD", Some(false))
        .await
        .unwrap();
    task(&w, "OLD", "a", None).await;
    let before = dump(&w).await;
    for dry_run in [false, true] {
        let o = MergeOptions {
            dry_run,
            ..Default::default()
        };
        let e = w.svc.merge_project("OLD", "NEW", &o).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        let e = e.to_string();
        assert!(
            e.contains("OLD is opted out (set on the project)")
                && e.contains("NEW is opted in (set on the customer)")
                && e.contains("--force-training"),
            "{e}"
        );
    }
    assert_eq!(dump(&w).await, before);
    // The effective settings count, not where they are set.
    w.svc.set_project_training("OLD", Some(true)).await.unwrap();
    let m = merge(&w, "OLD", "NEW").await;
    assert_eq!(m.withheld_tasks, 0);
}

/// Content recorded while OLD was opted in, and left out of the export
/// since OLD opted out, stays out after a merge into an opted-in project. So
/// does an attempt at a moved task recorded after the merge.
#[tokio::test]
async fn a_merge_never_starts_exporting_an_opted_out_projects_content() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    task(&w, "OLD", "a", None).await;
    task(&w, "NEW", "b", None).await;
    work(&w, "OLD-1", 100).await;
    work(&w, "NEW-1", 100).await;
    assert_eq!(exported(&w).await, ["NEW-1", "OLD-1"]);
    w.svc
        .set_project_training("OLD", Some(false))
        .await
        .unwrap();
    assert_eq!(exported(&w).await, ["NEW-1"]);

    let o = MergeOptions {
        force_training: true,
        ..Default::default()
    };
    let m = w.svc.merge_project("OLD", "NEW", &o).await.unwrap();
    assert_eq!(m.withheld_tasks, 1);
    assert_eq!(exported(&w).await, ["NEW-1"]);

    // A job that ran before the merge uploads after it.
    w.svc
        .record_attempt(&w.worker, &new_attempt("OLD-1", 5))
        .await
        .unwrap();
    assert_eq!(
        count(
            &w,
            "SELECT COUNT(*) FROM attempts WHERE prompt IS NOT NULL OR diff IS NOT NULL"
        )
        .await,
        2
    );
    assert_eq!(exported(&w).await, ["NEW-1"]);
    // A task created after the merge follows NEW's setting.
    let t = task(&w, "OLD", "later", None).await;
    work(&w, &t, 5).await;
    assert_eq!(exported(&w).await, ["NEW-1", "NEW-3"]);
}

/// Both opted out: the merge needs no force, and NEW opting in later does
/// not export OLD's content, even after a second merge.
#[tokio::test]
async fn withheld_tasks_stay_withheld() {
    let w = world().await;
    w.svc.set_project_training("OLD", Some(true)).await.unwrap();
    task(&w, "OLD", "a", None).await;
    work(&w, "OLD-1", 100).await;
    w.svc.set_project_training("OLD", None).await.unwrap();
    merge(&w, "OLD", "NEW").await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    assert!(exported(&w).await.is_empty());
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    merge(&w, "NEW", "TOP").await;
    assert!(exported(&w).await.is_empty());
}

/// After a chain of merges (`OLD` -> `NEW` -> `TOP`), refusing a write to
/// `OLD_MERGED` follows `merged_into` to `TOP` instead of naming `NEW_MERGED`.
#[tokio::test]
async fn refusal_after_a_second_merge_names_the_final_project() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    merge(&w, "OLD", "NEW").await;
    merge(&w, "NEW", "TOP").await;

    for key in ["OLD_MERGED", "NEW_MERGED"] {
        let e = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: key.into(),
                    title: "t".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err();
        match e {
            Error::Conflict(msg) => {
                assert!(msg.contains("merged into TOP"), "{key}: {msg}");
                assert!(msg.contains("with project TOP"), "{key}: {msg}");
                assert!(!msg.contains("into NEW_MERGED"), "{key}: {msg}");
                assert!(!msg.contains("project NEW_MERGED"), "{key}: {msg}");
            }
            other => panic!("{key}: {other:?}"),
        }
    }
}

/// Colliding workstream slugs in `create_task` and `update_task`: a merged key
/// (or an old task ref) picks the moved workstream, while the destination's
/// key (or current ref) picks the destination's, and a slug with no alias
/// falls back to the destination.
#[tokio::test]
async fn create_task_and_update_task_resolve_colliding_workstreams_under_old_keys() {
    use autobahn_server::service::TaskPatch;

    let w = world().await;
    workstream(&w, "NEW", "core").await;
    workstream(&w, "NEW", "ops").await;
    workstream(&w, "OLD", "core").await;
    task(&w, "OLD", "old none", None).await;
    merge(&w, "OLD", "NEW").await;

    for (proj, slug, want) in [
        ("OLD", "core", "old-core"),
        ("old", "CORE", "old-core"),
        ("NEW", "core", "core"),
        ("OLD", "ops", "ops"),
        ("OLD", "old-core", "old-core"),
    ] {
        let created = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: proj.into(),
                    title: format!("created {proj} {slug}"),
                    state: Some(TaskState::Ready),
                    workstream: Some(slug.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            created.workstream.as_deref(),
            Some(want),
            "create_task {proj} {slug}"
        );
    }

    // update_task uses the key from the task ref: `OLD-1` picks `old-core`,
    // while `NEW-1` picks `core`.
    let t = w
        .svc
        .update_task(
            &w.alice,
            "OLD-1",
            TaskPatch {
                workstream: Some("core".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.reference, "NEW-1");
    assert_eq!(t.workstream.as_deref(), Some("old-core"));
    let t = w
        .svc
        .update_task(
            &w.alice,
            "NEW-1",
            TaskPatch {
                workstream: Some("core".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("core"));
}

/// `update_workstream` under a merged key acts on the moved workstream on a
/// colliding slug, leaving the destination's untouched, and falls back to the
/// destination when there is no alias.
#[tokio::test]
async fn update_workstream_resolves_colliding_slug_under_old_key() {
    let w = world().await;
    workstream(&w, "NEW", "core").await;
    workstream(&w, "NEW", "ops").await;
    workstream(&w, "OLD", "core").await;
    merge(&w, "OLD", "NEW").await;

    let updated = w
        .svc
        .update_workstream(
            &w.alice,
            "OLD",
            "core",
            WorkstreamPatch {
                name: Some("Old Core Updated".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.slug, "old-core");
    assert_eq!(updated.name, "Old Core Updated");

    let list = w.svc.list_workstreams(&w.alice, "NEW", None).await.unwrap();
    assert_eq!(
        list.iter().find(|ws| ws.slug == "core").unwrap().name,
        "NEW core"
    );

    let updated_ops = w
        .svc
        .update_workstream(
            &w.alice,
            "OLD",
            "ops",
            WorkstreamPatch {
                name: Some("Ops Updated".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated_ops.slug, "ops");
    assert_eq!(updated_ops.name, "Ops Updated");
}

/// `search_tasks`, `search_tasks_page` and `workstream_state_counts` under a
/// merged key filter to the moved workstream on a colliding slug, and fall
/// back to the destination's slug when there is no alias.
#[tokio::test]
async fn search_tasks_and_counts_resolve_colliding_workstream_under_old_key() {
    let w = world().await;
    workstream(&w, "NEW", "core").await;
    workstream(&w, "NEW", "ops").await;
    workstream(&w, "OLD", "core").await;
    task(&w, "NEW", "new core 1", Some("core")).await;
    task(&w, "NEW", "new core 2", Some("core")).await;
    task(&w, "NEW", "new ops 1", Some("ops")).await;
    task(&w, "OLD", "old core 1", Some("core")).await;
    merge(&w, "OLD", "NEW").await;

    let old_core = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                project: Some("OLD".into()),
                workstream: Some("core".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(old_core.len(), 1);
    assert_eq!(old_core[0].workstream.as_deref(), Some("old-core"));

    let (paged, _) = w
        .svc
        .search_tasks_page(
            &w.alice,
            &TaskFilter {
                project: Some("OLD".into()),
                workstream: Some("core".into()),
                ..Default::default()
            },
            "",
        )
        .await
        .unwrap();
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].workstream.as_deref(), Some("old-core"));

    let counts = w
        .svc
        .workstream_state_counts(&w.alice, "OLD", "core")
        .await
        .unwrap();
    assert_eq!(counts.get("ready").copied(), Some(1));

    let new_core = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                project: Some("NEW".into()),
                workstream: Some("core".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(new_core.len(), 2);
    assert!(
        new_core
            .iter()
            .all(|t| t.workstream.as_deref() == Some("core"))
    );

    let fallback = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                project: Some("OLD".into()),
                workstream: Some("ops".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(fallback.len(), 1);
    assert_eq!(fallback[0].workstream.as_deref(), Some("ops"));
}

/// Workstream slug aliases survive a rename before the merge and a second
/// merge that renames both a previously-colliding slug and a slug that did
/// not collide in the first merge.
#[tokio::test]
async fn workstream_aliases_survive_a_second_merge_that_renames_again() {
    use autobahn_server::service::TaskPatch;

    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    workstream(&w, "NEW", "core").await;
    workstream(&w, "OLD", "core").await;
    workstream(&w, "OLD", "search").await;
    // Rename OLD -> MID so both keys get alias rows at the first merge.
    w.svc.rename_project("OLD", "MID", false).await.unwrap();
    task(&w, "MID", "old core 1", Some("core")).await;
    task(&w, "MID", "old search 1", Some("search")).await;
    task(&w, "MID", "old none", None).await;
    task(&w, "NEW", "new core 1", Some("core")).await;
    merge(&w, "MID", "NEW").await;
    // MID's `core` became `mid-core`; `search` was not renamed.

    // TOP has `core`, `mid-core` and `search`, so the second merge renames
    // all three of NEW's workstreams.
    workstream(&w, "TOP", "core").await;
    workstream(&w, "TOP", "mid-core").await;
    workstream(&w, "TOP", "search").await;
    task(&w, "TOP", "top core", Some("core")).await;
    task(&w, "TOP", "top mid-core", Some("mid-core")).await;
    task(&w, "TOP", "top search", Some("search")).await;
    merge(&w, "NEW", "TOP").await;

    for (proj, slug, want) in [
        ("OLD", "core", "new-mid-core"),
        ("MID", "core", "new-mid-core"),
        ("OLD", "search", "new-search"),
        ("NEW", "core", "new-core"),
        ("NEW", "mid-core", "new-mid-core"),
        ("NEW", "search", "new-search"),
        ("TOP", "core", "core"),
        ("TOP", "mid-core", "mid-core"),
        ("TOP", "search", "search"),
    ] {
        let created = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: proj.into(),
                    title: format!("after2 {proj} {slug}"),
                    state: Some(TaskState::Ready),
                    workstream: Some(slug.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            created.workstream.as_deref(),
            Some(want),
            "create_task {proj} {slug}"
        );
    }

    let w1 = w
        .svc
        .update_workstream(
            &w.alice,
            "OLD",
            "core",
            WorkstreamPatch {
                name: Some("Twice Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(w1.slug, "new-mid-core");
    let w2 = w
        .svc
        .update_workstream(
            &w.alice,
            "OLD",
            "search",
            WorkstreamPatch {
                name: Some("Renamed On Second Merge".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(w2.slug, "new-search");
    let top_ws = w.svc.list_workstreams(&w.alice, "TOP", None).await.unwrap();
    assert_eq!(
        top_ws.iter().find(|ws| ws.slug == "search").unwrap().name,
        "TOP search"
    );
    assert_eq!(
        top_ws.iter().find(|ws| ws.slug == "mid-core").unwrap().name,
        "TOP mid-core"
    );

    for (proj, slug, want) in [
        ("OLD", "core", "new-mid-core"),
        ("OLD", "search", "new-search"),
        ("NEW", "core", "new-core"),
        ("TOP", "search", "search"),
    ] {
        let found = w
            .svc
            .search_tasks(
                &w.alice,
                &TaskFilter {
                    project: Some(proj.into()),
                    workstream: Some(slug.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(!found.is_empty(), "{proj} {slug}");
        assert!(
            found.iter().all(|t| t.workstream.as_deref() == Some(want)),
            "{proj} {slug}: {found:?}"
        );
    }

    let t = w
        .svc
        .update_task(
            &w.alice,
            "OLD-3",
            TaskPatch {
                workstream: Some("search".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("new-search"));
}

/// A key merged into the source of a merge keeps naming the workstream it
/// named before, at the second merge too: for a slug the first merge renamed
/// and for one created after it (AB-591).
#[tokio::test]
async fn a_chained_merge_keeps_a_merged_into_source_keys_slugs() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    workstream(&w, "NEW", "core").await;
    workstream(&w, "OLD", "core").await;
    doc(&w, "OLD", "plan", "old plan").await.unwrap();
    doc(&w, "NEW", "plan", "new plan").await.unwrap();
    let old_task = task(&w, "OLD", "old task", Some("core")).await;
    merge(&w, "OLD", "NEW").await;
    // OLD's `core` is NEW's `old-core`; the key OLD still names it.
    assert_eq!(read(&w, "OLD", "plan").await.unwrap().1, "old plan");

    // TOP has `viaold` and `old-core` as well, so the second merge renames
    // NEW's, both slugs NEW had since OLD's merge.
    workstream(&w, "TOP", "viaold").await;
    workstream(&w, "TOP", "old-core").await;
    task(&w, "TOP", "top viaold", Some("viaold")).await;
    // A slug created after the first merge, through the key merged into NEW.
    workstream(&w, "OLD", "viaold").await;
    let second = merge(&w, "NEW", "TOP").await;
    // 3 workstreams for NEW plus 2 for OLD (`(OLD, core)` already existed).
    assert_eq!(second.workstream_slug_aliases, 5);

    for (proj, slug, want) in [
        // Both of these name the workstream that came from OLD, not TOP's own
        // `old-core`: the key OLD kept its row for `core`, and the merge
        // writes the one for `old-core`, which OLD never had as a slug.
        ("OLD", "viaold", "new-viaold"),
        ("OLD", "old-core", "new-old-core"),
        ("OLD", "core", "new-old-core"),
        ("NEW", "viaold", "new-viaold"),
        ("NEW", "old-core", "new-old-core"),
        ("TOP", "viaold", "viaold"),
        ("TOP", "old-core", "old-core"),
    ] {
        let created = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: proj.into(),
                    title: format!("chained {proj} {slug}"),
                    state: Some(TaskState::Ready),
                    workstream: Some(slug.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            created.workstream.as_deref(),
            Some(want),
            "create_task {proj} {slug}"
        );
    }
    // OLD's docs are still under the prefix its key names, which now stacks
    // on NEW's; a path OLD never had falls back to the project OLD names now.
    assert_eq!(read(&w, "OLD", "plan").await.unwrap().1, "old plan");
    doc(&w, "TOP", "top-only", "top only").await.unwrap();
    assert_eq!(read(&w, "OLD", "top-only").await.unwrap().1, "top only");
    assert_eq!(read(&w, "NEW", "new/old/plan").await.unwrap().1, "old plan");
    // OLD's own task kept its workstream, and OLD-1 still names it.
    let t = w.svc.get_task(&w.alice, &old_task).await.unwrap();
    assert_eq!(t.task.workstream.as_deref(), Some("new-old-core"));
    assert_eq!(
        w.svc.resolve_task(&w.alice, "OLD-1").await.unwrap().id,
        t.task.id
    );
    // `update_task` under an old key takes the same workstream.
    use autobahn_server::service::TaskPatch;
    let t = w
        .svc
        .update_task(
            &w.alice,
            "OLD-1",
            TaskPatch {
                workstream: Some("viaold".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("new-viaold"));
}

/// Project-scoped memories follow their project (docs/memory.md Section 1),
/// in the same transaction as the rest of the merge; other scopes stay put.
#[tokio::test]
async fn a_merge_moves_project_scoped_memories() {
    let w = world().await;
    task(&w, "OLD", "cited", None).await;
    let ids: Vec<(String, String)> =
        sqlx::query_as("SELECT p.key, p.id FROM projects p WHERE p.key IN ('OLD', 'NEW')")
            .fetch_all(w.svc.pool())
            .await
            .unwrap();
    let id = |k: &str| ids.iter().find(|(key, _)| key == k).unwrap().1.clone();
    let customer: String = sqlx::query_scalar("SELECT id FROM customers WHERE slug = 'acme'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    let task_id: String = sqlx::query_scalar("SELECT id FROM tasks WHERE project_id = ? LIMIT 1")
        .bind(id("OLD"))
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    for (mid, scope, project, repo, source_task) in [
        (
            "m-old",
            "project",
            Some(id("OLD")),
            None,
            Some(task_id.clone()),
        ),
        ("m-new", "project", Some(id("NEW")), None, None),
        ("m-cust", "customer", None, None, None),
        (
            "m-repo",
            "repository",
            None,
            Some("github.com/acme/web"),
            None,
        ),
    ] {
        sqlx::query(
            "INSERT INTO memories (id, scope, customer_id, project_id, repo_norm, mem_type, \
             authority, status, description, body, source_kind, source_ref, source_task_id, \
             author_actor_id, created_at, updated_at, last_verified_at, verified_by_actor_id) \
             VALUES (?, ?, ?, ?, ?, 'project', 'agent', 'active', 'd', 'b', 'conversation', \
             'session:x', ?, ?, 1, 1, 1, ?)",
        )
        .bind(mid)
        .bind(scope)
        .bind(&customer)
        .bind(project)
        .bind(repo)
        .bind(source_task)
        .bind(&w.alice.id)
        .bind(&w.alice.id)
        .execute(w.svc.pool())
        .await
        .unwrap();
    }
    // A dry run changes nothing.
    w.svc
        .merge_project(
            "OLD",
            "NEW",
            &MergeOptions {
                dry_run: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let owner = |mid: &'static str| {
        let pool = w.svc.pool().clone();
        async move {
            sqlx::query_scalar::<_, Option<String>>("SELECT project_id FROM memories WHERE id = ?")
                .bind(mid)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    assert_eq!(owner("m-old").await, Some(id("OLD")));
    merge(&w, "OLD", "NEW").await;
    assert_eq!(owner("m-old").await, Some(id("NEW")));
    assert_eq!(owner("m-new").await, Some(id("NEW")));
    assert_eq!(owner("m-cust").await, None);
    assert_eq!(owner("m-repo").await, None);
    assert_eq!(
        count(
            &w,
            "SELECT count(*) FROM memories WHERE project_id IS NOT NULL"
        )
        .await,
        2
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
