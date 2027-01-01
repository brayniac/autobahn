//! Lead-session usage (AB-151): windows recorded per session, reported
//! unattributed in project_usage, attributed to a task only when that task
//! is the only one with a lease interval that overlaps the window, never
//! counted twice, and summed per day with attempts and reviews.

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, NewAttempt, NewHandoff, NewReview, TaskState,
    Verdict,
};
use autobahn_server::service::accounting::NewLeadUsage;
use autobahn_server::service::{NewTask, Service, TaskPatch};
use autobahn_types::lead::{DAY_MS, LeadWindow, lead_windows};
use autobahn_types::usage::Usage;

/// 2026-12-09T00:00:00Z.
const DAY0: i64 = 1_796_774_400_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    worker: Actor,
    reviewer: Actor,
    carol: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(DAY0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (reviewer, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "carol").await.unwrap();
    for key in ["WEB", "API"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    World {
        svc,
        clock,
        alice,
        worker,
        reviewer,
        carol,
    }
}

async fn task(w: &World, project: &str) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: project.into(),
                title: "t".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

fn set(w: &World, at: i64) {
    w.clock.set(at);
}

fn window(start: i64, end: i64, input: i64) -> LeadWindow {
    LeadWindow {
        started_at: start,
        ended_at: end,
        model: Some("claude-opus-5-5".into()),
        usage: Usage {
            input_tokens: Some(input),
            output_tokens: Some(1),
            turns: Some(1),
            cost_usd: Some(input as f64),
            ..Default::default()
        },
    }
}

async fn record(
    w: &World,
    project: &str,
    session: &str,
    windows: Vec<LeadWindow>,
) -> (usize, usize) {
    let r = w
        .svc
        .record_lead_usage(
            &w.alice,
            project,
            &NewLeadUsage {
                agent_id: None,
                session_id: session.into(),
                windows,
            },
        )
        .await
        .unwrap();
    (r.recorded, r.skipped)
}

/// Lead usage recorded while no task is claimed appears in project_usage,
/// all of it unattributed, and in no task's usage.
#[tokio::test]
async fn recorded_lead_usage_is_unattributed_in_project_usage() {
    let w = world().await;
    let t = task(&w, "WEB").await;
    assert_eq!(
        record(
            &w,
            "WEB",
            "s1",
            vec![window(DAY0 + MIN, DAY0 + 2 * MIN, 100)]
        )
        .await,
        (1, 0)
    );
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.sessions, 1);
    assert_eq!(p.lead.totals.input_tokens, 100);
    assert_eq!(p.lead.unattributed.input_tokens, 100);
    assert_eq!(p.lead.attributed.records, 0);
    assert!((p.lead.totals.cost_usd.unwrap() - 100.0).abs() < 1e-9);
    assert_eq!(p.lead.totals.with_cost, 1);
    // Another project's report does not include it.
    let other = w.svc.project_usage(&w.alice, "API").await.unwrap();
    assert_eq!(other.lead.totals.records, 0);
    let u = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert!(u.lead_windows.is_empty());
    assert_eq!(u.total.records, 0);
}

/// A window is attributed to a task only when that task is the only one
/// with a lease interval that overlaps it.
#[tokio::test]
async fn lead_usage_is_attributed_only_to_the_sole_overlapping_task() {
    let w = world().await;
    let a = task(&w, "WEB").await;
    let b = task(&w, "WEB").await;
    // A: claimed at 1h, done at 3h. B: claimed at 2h, done at 5h.
    set(&w, DAY0 + HOUR);
    w.svc.claim_task(&w.alice, &a, None, None).await.unwrap();
    set(&w, DAY0 + 2 * HOUR);
    w.svc.claim_task(&w.reviewer, &b, None, None).await.unwrap();
    set(&w, DAY0 + 3 * HOUR);
    w.svc
        .complete_task(&w.alice, &a, "done", None, None)
        .await
        .unwrap();
    set(&w, DAY0 + 5 * HOUR);
    w.svc
        .complete_task(&w.reviewer, &b, "done", None, None)
        .await
        .unwrap();
    set(&w, DAY0 + 7 * HOUR);
    let only_a = window(DAY0 + 70 * MIN, DAY0 + 80 * MIN, 1);
    let both = window(DAY0 + 150 * MIN, DAY0 + 160 * MIN, 10);
    let only_b = window(DAY0 + 4 * HOUR, DAY0 + 4 * HOUR + MIN, 100);
    let neither = window(DAY0 + 6 * HOUR, DAY0 + 6 * HOUR + MIN, 1000);
    assert_eq!(
        record(&w, "WEB", "s1", vec![only_a, both, only_b, neither]).await,
        (4, 0)
    );

    let ua = w.svc.task_usage(&w.alice, &a).await.unwrap();
    assert_eq!(ua.lead_windows.len(), 1, "{:?}", ua.lead_windows);
    assert_eq!(ua.lead_totals.input_tokens, 1);
    assert_eq!(ua.total.input_tokens, 1);
    let ub = w.svc.task_usage(&w.alice, &b).await.unwrap();
    assert_eq!(ub.lead_totals.input_tokens, 100);

    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 1111);
    assert_eq!(p.lead.attributed.input_tokens, 101);
    assert_eq!(p.lead.unattributed.input_tokens, 1010);

    // Lease intervals, not first claim to last completion. C is claimed at
    // 8h and released to ready at 9h: a window after the release is not
    // C's. D is claimed at 11h, completed at 12h, reopened at 13h, claimed
    // again at 14h and completed at 15h: a window while it was reopened and
    // unclaimed is not D's. F is claimed at 16h and moved to blocked at 17h
    // while leased: a window after that is not F's, though F is edited
    // again at 19h. E is claimed at 20h and its 30-minute lease is
    // never renewed; the sweep clears it at 21h, E is edited at 22:30 and
    // claimed again at 23h: a window after the lease expired and before the
    // second claim is not E's. A window from 11:40 to 14:40 overlaps only
    // D's two leases, so it is D's.
    let c = task(&w, "WEB").await;
    let d = task(&w, "WEB").await;
    let e = task(&w, "WEB").await;
    let f = task(&w, "WEB").await;
    set(&w, DAY0 + 8 * HOUR);
    w.svc.claim_task(&w.alice, &c, None, None).await.unwrap();
    set(&w, DAY0 + 9 * HOUR);
    w.svc
        .release_task(&w.alice, &c, None, None, None, false)
        .await
        .unwrap();
    set(&w, DAY0 + 11 * HOUR);
    w.svc.claim_task(&w.alice, &d, None, None).await.unwrap();
    set(&w, DAY0 + 12 * HOUR);
    w.svc
        .complete_task(&w.alice, &d, "done", None, None)
        .await
        .unwrap();
    set(&w, DAY0 + 13 * HOUR);
    w.svc
        .update_task(
            &w.alice,
            &d,
            TaskPatch {
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    set(&w, DAY0 + 14 * HOUR);
    w.svc.claim_task(&w.alice, &d, None, None).await.unwrap();
    set(&w, DAY0 + 15 * HOUR);
    w.svc
        .complete_task(&w.alice, &d, "done", None, None)
        .await
        .unwrap();
    set(&w, DAY0 + 16 * HOUR);
    w.svc.claim_task(&w.alice, &f, None, None).await.unwrap();
    set(&w, DAY0 + 17 * HOUR);
    w.svc
        .update_task(
            &w.alice,
            &f,
            TaskPatch {
                state: Some(TaskState::Blocked),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    set(&w, DAY0 + 19 * HOUR);
    w.svc
        .update_task(
            &w.alice,
            &f,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    set(&w, DAY0 + 20 * HOUR);
    w.svc.claim_task(&w.alice, &e, None, None).await.unwrap();
    set(&w, DAY0 + 21 * HOUR);
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    set(&w, DAY0 + 22 * HOUR + 30 * MIN);
    w.svc
        .update_task(
            &w.alice,
            &e,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    set(&w, DAY0 + 23 * HOUR);
    w.svc.claim_task(&w.alice, &e, None, None).await.unwrap();
    let at =
        |h: i64, m: i64, input| window(DAY0 + h * HOUR + m * MIN, DAY0 + h * HOUR + m * MIN, input);
    record(
        &w,
        "WEB",
        "s1",
        vec![
            at(8, 30, 1 << 10),  // C
            at(10, 0, 1 << 11),  // nobody: C was released at 9h
            at(11, 30, 1 << 12), // D, first lease
            at(13, 30, 1 << 13), // nobody: D was reopened, not claimed
            at(14, 30, 1 << 14), // D, second lease
            at(16, 30, 1 << 17), // F
            at(18, 0, 1 << 18),  // nobody: F was moved to blocked at 17h
            at(20, 10, 1 << 15), // E
            at(22, 0, 1 << 16),  // nobody: E's lease was swept at 21h
            // D only: spans both of D's leases and the gap between them.
            window(
                DAY0 + 11 * HOUR + 40 * MIN,
                DAY0 + 14 * HOUR + 40 * MIN,
                1 << 19,
            ),
        ],
    )
    .await;
    let uc = w.svc.task_usage(&w.alice, &c).await.unwrap();
    assert_eq!(uc.lead_totals.input_tokens, 1 << 10);
    let ud = w.svc.task_usage(&w.alice, &d).await.unwrap();
    assert_eq!(
        ud.lead_totals.input_tokens,
        (1 << 12) + (1 << 14) + (1 << 19)
    );
    let ue = w.svc.task_usage(&w.alice, &e).await.unwrap();
    assert_eq!(ue.lead_totals.input_tokens, 1 << 15);
    let uf = w.svc.task_usage(&w.alice, &f).await.unwrap();
    assert_eq!(uf.lead_totals.input_tokens, 1 << 17);
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(
        p.lead.unattributed.input_tokens,
        1010 + (1 << 11) + (1 << 13) + (1 << 16) + (1 << 18)
    );
}

/// Recording the same session again counts only windows after its mark:
/// a repeated call stores nothing, a window straddling the mark is refused,
/// and the mark carries across projects.
#[tokio::test]
async fn recording_a_session_twice_does_not_double_count() {
    let w = world().await;
    let first = vec![
        window(DAY0 + MIN, DAY0 + 2 * MIN, 10),
        window(DAY0 + 3 * MIN, DAY0 + 4 * MIN, 20),
    ];
    assert_eq!(record(&w, "WEB", "s1", first.clone()).await, (2, 0));
    // The same call again (a retry after a lost response).
    assert_eq!(record(&w, "WEB", "s1", first.clone()).await, (0, 2));
    let mark = w
        .svc
        .lead_usage_mark(&w.alice, "WEB", "s1", None)
        .await
        .unwrap()
        .mark;
    assert_eq!(mark, Some(DAY0 + 4 * MIN));

    let straddle = w
        .svc
        .record_lead_usage(
            &w.alice,
            "WEB",
            &NewLeadUsage {
                agent_id: None,
                session_id: "s1".into(),
                windows: vec![window(DAY0 + 4 * MIN, DAY0 + 5 * MIN, 1)],
            },
        )
        .await
        .unwrap_err();
    assert!(format!("{straddle}").contains("overlaps"), "{straddle}");
    // The mark is the session's in any project.
    assert_eq!(record(&w, "API", "s1", first).await, (0, 2));
    assert_eq!(
        record(
            &w,
            "WEB",
            "s1",
            vec![window(DAY0 + 5 * MIN, DAY0 + 6 * MIN, 40)]
        )
        .await,
        (1, 0)
    );
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 70);
    assert_eq!(p.lead.totals.records, 3);
    let api = w.svc.project_usage(&w.alice, "API").await.unwrap();
    assert_eq!(api.lead.totals.records, 0);

    // Another user cannot record into, or read the mark of, this session.
    let e = w
        .svc
        .lead_usage_mark(&w.carol, "WEB", "s1", None)
        .await
        .unwrap_err();
    assert!(format!("{e}").contains("another user"), "{e}");
}

/// The client's path end to end: windows read from a transcript after the
/// session's mark, recorded, then the transcript grows and is read again.
#[tokio::test]
async fn transcript_read_after_the_mark_counts_each_message_once() {
    let w = world().await;
    let msg = |id: &str, ts: &str, input: i64| {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
        )
    };
    let mut transcript = [
        msg("m1", "2026-12-09T01:00:00Z", 1),
        msg("m1", "2026-12-09T01:00:01Z", 1),
        msg("m2", "2026-12-09T02:00:00Z", 2),
    ]
    .join("\n");
    let read = |t: &str, mark| lead_windows(t, mark);
    // Recorded after the transcript's messages.
    set(&w, DAY0 + 4 * HOUR);
    let mark = w
        .svc
        .lead_usage_mark(&w.alice, "WEB", "s1", None)
        .await
        .unwrap()
        .mark;
    record(&w, "WEB", "s1", read(&transcript, mark)).await;
    transcript.push('\n');
    transcript.push_str(&msg("m3", "2026-12-09T03:00:00Z", 4));
    // The second read, from the mark, sees only m3.
    let mark = w
        .svc
        .lead_usage_mark(&w.alice, "WEB", "s1", None)
        .await
        .unwrap()
        .mark;
    assert_eq!(
        record(&w, "WEB", "s1", read(&transcript, mark)).await,
        (1, 0)
    );
    // A third read with nothing new records nothing.
    let mark = w
        .svc
        .lead_usage_mark(&w.alice, "WEB", "s1", None)
        .await
        .unwrap()
        .mark;
    assert!(read(&transcript, mark).is_empty());
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 7);
    assert_eq!(p.lead.totals.turns, 3);
}

fn pi_turn(input: i64) -> String {
    format!(
        r#"{{"type":"message","id":"x","message":{{"role":"assistant","content":[],"usage":{{"input":{input},"output":1,"cacheRead":0,"cacheWrite":0,"cost":{{"total":0.5}}}}}}}}"#
    )
}

async fn attempt(w: &World, t: &str, input: i64) -> String {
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
    let trajectory = pi_turn(input);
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
        prompt: format!("p {input}"),
        prompt_sources: vec![],
        trajectory: Some(trajectory),
        trajectory_format: Some(autobahn_server::dataset::PI_SESSION.into()),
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

async fn review(w: &World, t: &str, attempt: &str, input: i64) {
    w.svc
        .review_attempt(
            &w.reviewer,
            t,
            attempt,
            &NewReview {
                usage_window: None,
                usage_omitted: None,
                verdict: Verdict::Accept,
                findings: vec![],
                claims: vec![ClaimCheck {
                    claim: "a".into(),
                    supported: true,
                    evidence: None,
                }],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                }),
                prompt_template: None,
                prompt_template_version: None,
                usage: Some(Usage {
                    input_tokens: Some(input),
                    ..Default::default()
                }),
            },
        )
        .await
        .unwrap();
}

/// A review recorded with a subagent's usage window (AB-181): it must start
/// after the agent's previous review, it removes the agent's lead windows
/// inside it, it is refused while a lead window of the agent ends after it,
/// and lead windows of the agent are then recorded only after it.
#[tokio::test]
async fn a_review_window_takes_the_agents_lead_windows_and_moves_its_mark() {
    let w = world().await;
    let t = task(&w, "WEB").await;
    set(&w, DAY0 + HOUR);
    let a = attempt(&w, &t, 1).await;
    set(&w, DAY0 + 10 * HOUR);
    let sub = |windows| NewLeadUsage {
        session_id: "s1".into(),
        agent_id: Some("a1".into()),
        windows,
    };
    let rec = |windows| {
        let n = sub(windows);
        let w = &w;
        async move { w.svc.record_lead_usage(&w.alice, "WEB", &n).await }
    };
    rec(vec![window(DAY0 + 10 * MIN, DAY0 + 20 * MIN, 1)])
        .await
        .unwrap();
    rec(vec![window(DAY0 + 30 * MIN, DAY0 + 40 * MIN, 2)])
        .await
        .unwrap();
    // The agent's windows have their own mark; the session's own has none.
    let m = |agent: Option<&'static str>| {
        let w = &w;
        async move {
            w.svc
                .lead_usage_mark(&w.alice, "WEB", "s1", agent)
                .await
                .unwrap()
        }
    };
    assert_eq!(m(None).await.mark, None);
    assert_eq!(m(Some("a1")).await.mark, Some(DAY0 + 40 * MIN));
    let reviewed = |start: i64, end: i64| {
        let w = &w;
        let (t, a) = (t.clone(), a.clone());
        async move {
            w.svc
                .review_attempt(
                    &w.reviewer,
                    &t,
                    &a,
                    &NewReview {
                        usage_window: Some(autobahn_types::lead::ReviewUsageWindow {
                            session_id: "s1".into(),
                            agent_id: "a1".into(),
                            started_at: start,
                            ended_at: end,
                        }),
                        usage_omitted: None,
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
                        prompt_template_version: None,
                        usage: Some(Usage {
                            input_tokens: Some(3),
                            ..Default::default()
                        }),
                    },
                )
                .await
                .map_err(|e| e.to_string())
        }
    };
    // The second lead window ends after this review window: read again.
    let e = reviewed(DAY0 + 5 * MIN, DAY0 + 35 * MIN).await.unwrap_err();
    assert!(e.contains("read the transcript again"), "{e}");
    reviewed(DAY0 + 5 * MIN, DAY0 + 45 * MIN).await.unwrap();
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(
        p.lead.totals.input_tokens, 0,
        "both lead windows were taken"
    );
    let mark = m(Some("a1")).await;
    assert_eq!(
        (mark.mark, mark.review_mark),
        (Some(DAY0 + 45 * MIN), Some(DAY0 + 45 * MIN))
    );
    // A second review must start after the first.
    let e = reviewed(DAY0 + 45 * MIN, DAY0 + 50 * MIN)
        .await
        .unwrap_err();
    assert!(e.contains("overlaps agent a1's last review"), "{e}");
    // Lead windows inside the review are skipped, one across its end refused.
    let r = rec(vec![window(DAY0 + 41 * MIN, DAY0 + 44 * MIN, 4)])
        .await
        .unwrap();
    assert_eq!((r.recorded, r.skipped), (0, 1));
    let e = rec(vec![window(DAY0 + 44 * MIN, DAY0 + 50 * MIN, 4)])
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("overlaps agent a1 of session s1"),
        "{e}"
    );
    // A usage window without usage is refused.
    let e = w
        .svc
        .review_attempt(
            &w.reviewer,
            &t,
            &a,
            &NewReview {
                usage_window: Some(autobahn_types::lead::ReviewUsageWindow {
                    session_id: "s1".into(),
                    agent_id: "a1".into(),
                    started_at: DAY0 + 60 * MIN,
                    ended_at: DAY0 + 61 * MIN,
                }),
                usage_omitted: None,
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
                prompt_template_version: None,
                usage: None,
            },
        )
        .await
        .unwrap_err();
    assert!(e.to_string().contains("usage is not"), "{e}");
}

/// A held actor cannot record lead usage, so its usage_window cannot remove
/// any: a window covering a lead window of the agent is refused and the lead
/// window is kept. A window of an agent with no lead windows is recorded and
/// moves the agent's review mark as a trusted actor's does.
#[tokio::test]
async fn a_held_actors_usage_window_cannot_remove_lead_usage() {
    let w = world().await;
    let t = task(&w, "WEB").await;
    set(&w, DAY0 + HOUR);
    let a = attempt(&w, &t, 1).await;
    set(&w, DAY0 + 10 * HOUR);
    w.svc
        .record_lead_usage(
            &w.alice,
            "WEB",
            &NewLeadUsage {
                session_id: "s1".into(),
                agent_id: Some("a1".into()),
                windows: vec![window(DAY0 + 10 * MIN, DAY0 + 20 * MIN, 7)],
            },
        )
        .await
        .unwrap();
    let (held, _) = w
        .svc
        .create_token_with_intake("alice", Some("finder"), "", true)
        .await
        .unwrap();
    assert!(held.is_held());
    let review = |usage_window| NewReview {
        usage_window,
        usage_omitted: None,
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
        prompt_template_version: None,
        usage: Some(Usage {
            input_tokens: Some(3),
            ..Default::default()
        }),
    };
    let win = |agent: &str, started_at, ended_at| {
        Some(autobahn_types::lead::ReviewUsageWindow {
            session_id: "s1".into(),
            agent_id: agent.into(),
            started_at,
            ended_at,
        })
    };
    let e = w
        .svc
        .review_attempt(
            &held,
            &t,
            &a,
            &review(win("a1", DAY0 + 5 * MIN, DAY0 + 30 * MIN)),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string()
            .contains("is held and usage_window would remove 1 lead usage record(s)"),
        "{e}"
    );
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 7, "the lead window is kept");
    let tu = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(
        tu.review_totals.input_tokens, 0,
        "the review is not recorded"
    );

    // Agent a2 has no lead windows, so the review removes nothing and is
    // recorded.
    w.svc
        .review_attempt(
            &held,
            &t,
            &a,
            &review(win("a2", DAY0 + 25 * MIN, DAY0 + 40 * MIN)),
        )
        .await
        .unwrap();
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 7);
    let tu = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(tu.review_totals.input_tokens, 3);
    // The window moved the agent's review mark: a window overlapping it is
    // refused for a held actor too.
    let e = w
        .svc
        .review_attempt(
            &held,
            &t,
            &a,
            &review(win("a2", DAY0 + 35 * MIN, DAY0 + 50 * MIN)),
        )
        .await
        .unwrap_err();
    assert!(
        e.to_string().contains("overlaps agent a2's last review"),
        "{e}"
    );
}

/// usage_by_day puts attempts and reviews on the day they were recorded and
/// lead windows on the day of their last message, per project.
#[tokio::test]
async fn usage_by_day_sums_attempts_reviews_and_lead_windows() {
    let w = world().await;
    let t = task(&w, "WEB").await;
    let other = task(&w, "API").await;
    set(&w, DAY0 + HOUR);
    let a1 = attempt(&w, &t, 100).await;
    review(&w, &t, &a1, 10).await;
    attempt(&w, &other, 7_000).await;
    set(&w, DAY0 + DAY_MS + HOUR);
    let a2 = attempt(&w, &t, 200).await;
    review(&w, &t, &a2, 20).await;
    // The lead windows are recorded after their messages.
    set(&w, DAY0 + DAY_MS + 4 * HOUR);
    record(
        &w,
        "WEB",
        "s1",
        vec![
            window(DAY0 + 2 * HOUR, DAY0 + 3 * HOUR, 1),
            window(DAY0 + DAY_MS + 2 * HOUR, DAY0 + DAY_MS + 3 * HOUR, 2),
        ],
    )
    .await;
    record(
        &w,
        "API",
        "s2",
        vec![window(DAY0 + 2 * HOUR, DAY0 + 2 * HOUR, 9_000)],
    )
    .await;

    let d = w
        .svc
        .usage_by_day(&w.alice, "WEB", None, None)
        .await
        .unwrap();
    let days: Vec<_> = d.days.iter().map(|d| d.day.as_str()).collect();
    assert_eq!(days, ["2026-12-09", "2026-12-10"]);
    let (d0, d1) = (&d.days[0], &d.days[1]);
    assert_eq!(d0.attempts.input_tokens, 100);
    assert_eq!(d0.reviews.input_tokens, 10);
    assert_eq!(d0.lead.input_tokens, 1);
    assert_eq!(d0.total.input_tokens, 111);
    assert_eq!(d1.attempts.input_tokens, 200);
    assert_eq!(d1.reviews.input_tokens, 20);
    assert_eq!(d1.lead.input_tokens, 2);
    assert_eq!(d1.total.input_tokens, 222);
    assert_eq!(d1.total.records, 3);

    let only = w
        .svc
        .usage_by_day(&w.alice, "WEB", Some("2026-12-10"), Some("2026-12-10"))
        .await
        .unwrap();
    assert_eq!(only.days.len(), 1);
    assert_eq!(only.days[0].day, "2026-12-10");
    assert!(
        w.svc
            .usage_by_day(&w.alice, "WEB", Some("12/10/2026"), None)
            .await
            .is_err()
    );
    let api = w
        .svc
        .usage_by_day(&w.alice, "API", None, None)
        .await
        .unwrap();
    assert_eq!(api.days.len(), 1);
    assert_eq!(api.days[0].total.input_tokens, 16_000);
}

/// A window that ends more than an hour after the server's time is refused:
/// it would move the session's mark into the future and every later window
/// would be skipped until then.
#[tokio::test]
async fn a_window_in_the_future_is_refused() {
    let w = world().await;
    set(&w, DAY0 + 10 * HOUR);
    let e = w
        .svc
        .record_lead_usage(
            &w.alice,
            "WEB",
            &NewLeadUsage {
                agent_id: None,
                session_id: "s1".into(),
                windows: vec![window(DAY0 + 10 * HOUR, DAY0 + 11 * HOUR + MIN, 1)],
            },
        )
        .await
        .unwrap_err();
    assert!(format!("{e}").contains("more than an hour after"), "{e}");
    assert_eq!(
        w.svc
            .lead_usage_mark(&w.alice, "WEB", "s1", None)
            .await
            .unwrap()
            .mark,
        None
    );
    // Within an hour of the server's time (clock skew) is accepted.
    assert_eq!(
        record(
            &w,
            "WEB",
            "s1",
            vec![window(DAY0 + 10 * HOUR, DAY0 + 11 * HOUR, 1)]
        )
        .await,
        (1, 0)
    );
}

/// Authorization through a real HTTP server: the MCP tool and the daily
/// usage route.
mod http {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
    use rmcp::service::RunningService;
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use serde_json::{Value, json};

    use autobahn_server::api;
    use autobahn_server::service::Service;

    type Conn = RunningService<rmcp::RoleClient, ClientConfig>;

    struct Http {
        base: String,
        /// alice's token.
        alice: String,
        /// alice's held agent.
        held: String,
        /// carol, a member of the project's customer.
        carol: String,
        /// dave, not a member.
        dave: String,
    }

    async fn serve() -> Http {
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
        svc.create_user("carol", "Carol", false).await.unwrap();
        svc.create_user("dave", "Dave", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.add_member("acme", "carol").await.unwrap();
        svc.create_project(&alice, "acme", "WEB", "Web", "", None)
            .await
            .unwrap();
        let (_, alice_tok) = svc.create_token("alice", None, "").await.unwrap();
        let (held, held_tok) = svc
            .create_token_with_intake("alice", Some("finder"), "", true)
            .await
            .unwrap();
        assert_eq!(held.intake, "held");
        let (_, carol_tok) = svc.create_token("carol", None, "").await.unwrap();
        let (_, dave_tok) = svc.create_token("dave", None, "").await.unwrap();
        Http {
            base,
            alice: alice_tok,
            held: held_tok,
            carol: carol_tok,
            dave: dave_tok,
        }
    }

    async fn connect(base: &str, token: &str) -> Conn {
        let cfg =
            StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
        ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .unwrap()
    }

    async fn call(c: &Conn, tool: &'static str, args: Value) -> CallToolResult {
        let params =
            CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
        c.call_tool(params).await.unwrap()
    }

    fn record_args(session: &str, start: i64) -> Value {
        json!({
            "project": "WEB",
            "session_id": session,
            "windows": [{
                "started_at": start,
                "ended_at": start,
                "model": "claude-opus-5-5",
                "usage": { "input_tokens": 1, "output_tokens": 1, "turns": 1 },
            }],
        })
    }

    /// The error text of a call that must fail.
    async fn err(c: &Conn, tool: &'static str, args: Value) -> String {
        let r = call(c, tool, args).await;
        assert_eq!(r.is_error, Some(true), "{tool} succeeded: {r:?}");
        serde_json::to_string(&r.content).unwrap()
    }

    #[tokio::test]
    async fn record_lead_usage_refuses_a_held_actor_and_another_users_session() {
        let h = serve().await;
        let now = chrono::Utc::now().timestamp_millis();
        let held = connect(&h.base, &h.held).await;
        let e = err(&held, "record_lead_usage", record_args("s1", now - 1000)).await;
        assert!(
            e.contains("is held and cannot call record_lead_usage"),
            "{e}"
        );

        let alice = connect(&h.base, &h.alice).await;
        let r = call(&alice, "record_lead_usage", record_args("s1", now - 1000)).await;
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        assert_eq!(r.structured_content.unwrap()["recorded"], 1);

        // carol can see the project but not record into alice's session, or
        // read its mark.
        let carol = connect(&h.base, &h.carol).await;
        let e = err(&carol, "record_lead_usage", record_args("s1", now)).await;
        assert!(e.contains("recorded by another user"), "{e}");
        let e = err(
            &carol,
            "lead_usage_mark",
            json!({ "project": "WEB", "session_id": "s1" }),
        )
        .await;
        assert!(e.contains("recorded by another user"), "{e}");
    }

    async fn get(base: &str, path: &str, token: Option<&str>) -> (u16, String) {
        let mut r = reqwest::Client::new().get(format!("{base}{path}"));
        if let Some(t) = token {
            r = r.bearer_auth(t);
        }
        let resp = r.send().await.unwrap();
        (resp.status().as_u16(), resp.text().await.unwrap())
    }

    #[tokio::test]
    async fn the_daily_usage_route_needs_a_token_and_the_project() {
        let h = serve().await;
        let path = "/api/projects/WEB/usage/daily";
        assert_eq!(get(&h.base, path, None).await.0, 401);
        let (status, body) = get(&h.base, path, Some(&h.dave)).await;
        assert!(matches!(status, 403 | 404), "{status} {body}");
        let (status, body) = get(&h.base, &format!("{path}?from=12/09/2026"), Some(&h.alice)).await;
        assert_eq!(status, 400, "{body}");
        let (status, body) = get(&h.base, &format!("{path}?from=2026-12-09"), Some(&h.alice)).await;
        assert_eq!(status, 200, "{body}");
        let v: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(v["project"], "WEB");
    }
}
