//! End to end (AB-181): a real autobahn-server and a Claude Code profile
//! with a lead session and its subagents' transcripts. A review recorded
//! with a reviewer's agent id gets the agent's usage since its last review,
//! and record_lead_usage counts the session's subagents except the windows
//! a review has taken.

use std::io::Write;
use std::path::{Path, PathBuf};

use autobahn_client::Client;
use autobahn_client::review_usage::ReviewArgs;
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::model::{Actor, AgentInfo, AttemptOutcome, NewAttempt, NewHandoff};
use autobahn_server::service::{NewTask, Service};
use autobahn_types::{TaskState, Verdict};

const SESSION: &str = "lead-1";

/// One assistant message, as Claude Code writes it.
fn msg(id: &str, ts: &str, input: i64, sidechain: bool) -> String {
    format!(
        r#"{{"type":"assistant","isSidechain":{sidechain},"timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","content":[{{"type":"text","text":"not sent"}}],"usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    ) + "\n"
}

fn append(path: &Path, text: &str) {
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
}

struct World {
    svc: Service,
    alice: Actor,
    worker: Actor,
    client: Client,
    base: String,
    profile: PathBuf,
    _tmp: tempfile::TempDir,
}

impl World {
    fn session(&self) -> PathBuf {
        self.profile
            .join("projects/-Users-x-repo")
            .join(format!("{SESSION}.jsonl"))
    }

    fn agent(&self, id: &str) -> PathBuf {
        self.profile
            .join("projects/-Users-x-repo")
            .join(SESSION)
            .join("subagents")
            .join(format!("agent-{id}.jsonl"))
    }
}

async fn world() -> World {
    // In memory is safe here: every request to the server below is made by
    // this test task, which awaits it. Nothing spawns a subprocess or drops a
    // connection with a query in flight, so the pool's one connection is
    // never closed out from under a running query (the failure mode that
    // `dispatch.rs` documents for `sqlite::memory:`).
    let svc = Service::open("sqlite::memory:").await.unwrap();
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
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let client = Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    };
    let profile = tmp.path().join("profile");
    let w = World {
        svc,
        alice,
        worker,
        client,
        base,
        profile,
        _tmp: tmp,
    };
    std::fs::create_dir_all(w.agent("x").parent().unwrap()).unwrap();
    w
}

async fn task(w: &World) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "t".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

/// An attempt at `t` by the worker, so the lead may review it.
async fn attempt(w: &World, t: &str) -> String {
    w.svc.claim_task(&w.worker, t, None, None).await.unwrap();
    let h = w
        .svc
        .write_handoff(
            &w.worker,
            t,
            &NewHandoff {
                body: "## Done\n- a".into(),
                code: None,
                agent: None,
            },
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.worker, t, None, None, None, false)
        .await
        .unwrap();
    let a = NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: t.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            model: Some("m".into()),
            ..Default::default()
        },
        worker: Some("pi-local".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: Some(h.id),
        duration_ms: Some(1000),
        prompt: "p".into(),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    };
    w.svc.record_attempt(&w.worker, &a).await.unwrap().id
}

/// Review input tokens over every worker in a project.
fn reviews(p: &autobahn_server::service::accounting::ProjectUsage) -> i64 {
    p.workers.iter().map(|w| w.review_totals.input_tokens).sum()
}

fn review(t: &str, attempt: &str, agent: Option<&str>) -> ReviewArgs {
    ReviewArgs {
        task: t.into(),
        attempt: attempt.into(),
        verdict: Verdict::Accept,
        findings: vec![],
        claims: vec![],
        corrected_handoff: None,
        corrected_by: None,
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("claude-opus-5-5".into()),
            ..Default::default()
        }),
        prompt_template: None,
        tier: None,
        prompt_template_version: None,
        reviewer_agent_id: agent.map(str::to_string),
        reviewer_session_id: None,
        usage: None,
        no_usage_reason: None,
    }
}

/// A reviewer agent that reviews two rounds (the second through
/// SendMessage, so its transcript holds both): the first review gets the
/// agent's usage so far, the second only what came after the first.
#[tokio::test]
async fn a_second_review_by_the_same_agent_gets_only_the_usage_after_the_first() {
    let w = world().await;
    let t = task(&w).await;
    let a1 = attempt(&w, &t).await;
    append(
        &w.agent("r1"),
        &(msg("r1", "2026-12-10T01:00:00Z", 10, true)
            + &msg("r2", "2026-12-10T01:05:00Z", 20, true)),
    );

    // No usage and no reason is refused before anything is sent.
    let e = w
        .client
        .review_attempt(&w.profile, review(&t, &a1, None))
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("no_usage_reason"), "{e:#}");

    let first = w
        .client
        .review_attempt(&w.profile, review(&t, &a1, Some("r1")))
        .await
        .unwrap();
    let u = first.usage.clone().unwrap();
    assert_eq!((u.input_tokens, u.turns), (Some(30), Some(2)));
    assert_eq!(first.since, None);
    let win = first.usage_window.clone().unwrap();
    assert_eq!(win.session_id, SESSION);

    // Round two: the worker tries again and the same agent re-reviews.
    let a2 = attempt(&w, &t).await;
    append(
        &w.agent("r1"),
        &msg("r3", "2026-12-10T02:00:00Z", 400, true),
    );
    let second = w
        .client
        .review_attempt(&w.profile, review(&t, &a2, Some("r1")))
        .await
        .unwrap();
    let u = second.usage.clone().unwrap();
    assert_eq!((u.input_tokens, u.turns), (Some(400), Some(1)));
    assert_eq!(second.since, Some(win.ended_at));

    // Nothing new since: refused, not recorded as an empty review.
    let e = w
        .client
        .review_attempt(&w.profile, review(&t, &a2, Some("r1")))
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("no messages after"), "{e:#}");

    let tu = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(tu.review_totals.records, 2);
    assert_eq!(tu.review_totals.with_usage, 2);
    assert_eq!(tu.review_totals.input_tokens, 430);

    // A review recorded with an explicit reason has no usage.
    let mut r = review(&t, &a2, None);
    r.no_usage_reason = Some("reviewed in the lead's own turns".into());
    let none = w.client.review_attempt(&w.profile, r).await.unwrap();
    assert!(none.usage.is_none());
}

/// A held actor's review sends `usage_window` as any actor's does, so its
/// windows move the agent's review mark: a retry with no new messages is
/// refused, and round two gets only the usage after round one.
#[tokio::test]
async fn a_held_actors_reviews_count_each_message_once() {
    let w = world().await;
    let t = task(&w).await;
    let a1 = attempt(&w, &t).await;
    append(&w.agent("r1"), &msg("r1", "2026-12-10T01:00:00Z", 10, true));
    let (_, tok) = w
        .svc
        .create_token_with_intake("alice", Some("held-lead"), "", true)
        .await
        .unwrap();
    let held = Client {
        tracker: Tracker::new(&w.base, &tok),
        agent: "held-lead".into(),
        default_dir: w.client.default_dir.clone(),
        machine: None,
        state_dir: None,
    };
    let first = held
        .review_attempt(&w.profile, review(&t, &a1, Some("r1")))
        .await
        .unwrap();
    assert_eq!(first.usage.unwrap().input_tokens, Some(10));
    let win = first.usage_window.unwrap();

    // A retry with no new messages is refused, not recorded again.
    let e = held
        .review_attempt(&w.profile, review(&t, &a1, Some("r1")))
        .await
        .unwrap_err();
    assert!(
        format!("{e:#}").contains("no messages after its last recorded review"),
        "{e:#}"
    );

    let a2 = attempt(&w, &t).await;
    append(
        &w.agent("r1"),
        &msg("r2", "2026-12-10T02:00:00Z", 400, true),
    );
    let second = held
        .review_attempt(&w.profile, review(&t, &a2, Some("r1")))
        .await
        .unwrap();
    assert_eq!(second.usage.unwrap().input_tokens, Some(400));
    assert_eq!(second.since, Some(win.ended_at));

    let tu = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(tu.review_totals.records, 2);
    assert_eq!(tu.review_totals.input_tokens, 410);
}

/// record_lead_usage reads the session's subagent transcripts. A watcher
/// agent is counted as lead usage. A reviewer's messages a review covers
/// count on the review, not as lead usage: if record_lead_usage recorded them
/// first, the review deletes those lead windows. Later messages of the same
/// agent count as lead usage again.
#[tokio::test]
async fn lead_usage_counts_subagents_except_windows_recorded_on_a_review() {
    let w = world().await;
    let t = task(&w).await;
    let a1 = attempt(&w, &t).await;
    append(&w.session(), &msg("m1", "2026-12-10T01:00:00Z", 1, false));
    append(
        &w.agent("watch"),
        &msg("w1", "2026-12-10T01:01:00Z", 10, true),
    );
    // r1 is recorded as lead usage first, then reviewed.
    append(
        &w.agent("r1"),
        &msg("x1", "2026-12-10T01:02:00Z", 100, true),
    );
    let first = w
        .client
        .record_lead_usage(&w.profile, "WEB", SESSION)
        .await
        .unwrap();
    let agents: Vec<(&str, usize)> = first
        .subagents
        .iter()
        .map(|s| (s.agent_id.as_str(), s.recorded))
        .collect();
    assert_eq!(agents, [("r1", 1), ("watch", 1)], "{first:?}");
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 111);

    w.client
        .review_attempt(&w.profile, review(&t, &a1, Some("r1")))
        .await
        .unwrap();
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(
        p.lead.totals.input_tokens, 11,
        "the review took r1's window"
    );
    assert_eq!(reviews(&p), 100);

    // r2 is reviewed before any lead recording reads it.
    append(
        &w.agent("r2"),
        &msg("y1", "2026-12-10T01:03:00Z", 1_000, true),
    );
    w.client
        .review_attempt(&w.profile, review(&t, &a1, Some("r2")))
        .await
        .unwrap();
    // Later messages of both reviewers, and of the watcher, are lead usage.
    append(
        &w.agent("r1"),
        &msg("x2", "2026-12-10T01:10:00Z", 10_000, true),
    );
    append(
        &w.agent("watch"),
        &msg("w2", "2026-12-10T01:11:00Z", 100_000, true),
    );
    let again = w
        .client
        .record_lead_usage(&w.profile, "WEB", SESSION)
        .await
        .unwrap();
    assert!(again.subagent_errors.is_empty(), "{again:?}");
    assert_eq!(again.recorded, 0, "nothing new in the session's own file");
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 110_011);
    assert_eq!(reviews(&p), 1_100);
    assert_eq!(p.lead.sessions, 1);
}
