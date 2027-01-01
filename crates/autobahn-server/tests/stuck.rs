//! The stuck-state scan (AB-4879): each detector sees the stuck shape it is
//! built for and stays quiet on the healthy shapes next to it; findings
//! clear when the shape goes and stay open while a detector may not file;
//! a silenced detector is honored; every filing records an event naming its
//! detector, none on a task; a finding is pushed once.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, NewAttempt, NewHandoff, NewReview, Role,
    TaskState, Verdict,
};
use autobahn_server::service::clients::{LeadSettingsUpdate, NewClientRegistration};
use autobahn_server::service::lead_demand::LeadDemandQuery;
use autobahn_server::service::leads::NewLeadClaim;
use autobahn_server::service::stuck::{STUCK_DETECTORS, StuckConfig, StuckFinding, format_report};
use autobahn_server::service::{
    ActorSettings, DocScope, GroupClaim, NewGroup, NewTask, Service, TaskPatch,
};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;
const HOUR: i64 = 60 * MIN;
const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    lead: Actor,
    pi: Actor,
    bob: Actor,
    cfg: StuckConfig,
}

/// A world whose first scan has run (with nothing to find), so later
/// filings push.
async fn world() -> World {
    let w = cold_world().await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    w
}

/// A world no scan has run in.
async fn cold_world() -> World {
    cold_world_at("sqlite::memory:").await
}

async fn cold_world_at(url: &str) -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock(url, clock.clone()).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    svc.create_project(&bob, "globex", "OPS", "Ops", "", None)
        .await
        .unwrap();
    let w = World {
        svc,
        clock,
        alice,
        lead,
        pi,
        bob,
        cfg: StuckConfig::default(),
    };
    client_alive(&w).await;
    w
}

/// Register (or re-register) client-1, leading every project of acme (WEB,
/// unless the test makes more): alive for 5 minutes.
async fn client_alive(w: &World) {
    let lead_projects: Vec<String> = sqlx::query_scalar(
        "SELECT p.key FROM projects p JOIN customers c ON c.id = p.customer_id \
         WHERE c.slug = 'acme' AND p.merged_into IS NULL",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();
    w.svc
        .register_client(
            &w.lead,
            "client-1",
            &NewClientRegistration {
                display: "mac".into(),
                version: "0.1.36".into(),
                lead_projects,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn task(w: &World, title: &str) -> String {
    task_with(w, title, TaskState::Ready, vec![]).await
}

async fn task_with(w: &World, title: &str, state: TaskState, labels: Vec<String>) -> String {
    task_in(w, "WEB", title, state, labels).await
}

async fn task_in(
    w: &World,
    project: &str,
    title: &str,
    state: TaskState,
    labels: Vec<String>,
) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: project.into(),
                title: title.into(),
                state: Some(state),
                labels,
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn set_state(w: &World, r: &str, state: TaskState) {
    set_state_as(w, &w.alice, r, state).await;
}

async fn set_state_as(w: &World, actor: &Actor, r: &str, state: TaskState) {
    w.svc
        .update_task(
            actor,
            r,
            TaskPatch {
                state: Some(state),
                force: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn sql(w: &World, q: &str) {
    sqlx::query(sqlx::AssertSqlSafe(q.to_string()))
        .execute(w.svc.pool())
        .await
        .unwrap();
}

/// A task of `project` that goes to review now.
async fn in_review(w: &World, project: &str, title: &str) -> String {
    let t = task_in(w, project, title, TaskState::Ready, vec![]).await;
    set_state(w, &t, TaskState::Review).await;
    t
}

/// Run a scan and return the open findings of `detector` in WEB.
async fn scan(w: &World, detector: &str) -> Vec<StuckFinding> {
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    open(w, detector).await
}

async fn open(w: &World, detector: &str) -> Vec<StuckFinding> {
    open_in(w, "WEB", detector).await
}

async fn open_in(w: &World, project: &str, detector: &str) -> Vec<StuckFinding> {
    w.svc
        .stuck_report(&w.alice, Some(project), false)
        .await
        .unwrap()
        .open
        .into_iter()
        .filter(|f| f.detector == detector)
        .collect()
}

/// The (kind, data) of every stuck_* event, oldest first. None is on a
/// task.
async fn stuck_events(w: &World) -> Vec<(String, serde_json::Value)> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT kind, task_id, data FROM events WHERE kind LIKE 'stuck%' ORDER BY id",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(k, t, d)| {
            assert_eq!(t, None, "{k} was written to a task");
            (k, serde_json::from_str(&d).unwrap())
        })
        .collect()
}

async fn found_events(w: &World) -> Vec<serde_json::Value> {
    stuck_events(w)
        .await
        .into_iter()
        .filter(|e| e.0 == "stuck_found")
        .map(|e| e.1)
        .collect()
}

async fn pushes(w: &World) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM notifications WHERE kind = 'lead_alert'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

async fn task_id(w: &World, r: &str) -> String {
    let n: i64 = r.rsplit_once('-').unwrap().1.parse().unwrap();
    sqlx::query_scalar(
        "SELECT t.id FROM tasks t JOIN projects p ON p.id = t.project_id \
         WHERE p.key = ? AND t.number = ?",
    )
    .bind(r.rsplit_once('-').unwrap().0)
    .bind(n)
    .fetch_one(w.svc.pool())
    .await
    .unwrap()
}

/// WEB's lead demand has no reasons: a quiet ready_undemanded is quiet for
/// its own check, not because other demand hides it.
async fn assert_no_demand(w: &World) {
    let d = w
        .svc
        .lead_demand(&w.alice, "WEB", &LeadDemandQuery::default())
        .await
        .unwrap();
    assert!(d.reasons.is_empty(), "{:?}", d.reasons);
    assert!(d.lead_lease.is_none());
}

fn agent(session: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(session.into()),
        machine: None,
    }
}

fn attempt(t: &str, job: &str) -> NewAttempt {
    NewAttempt {
        task: t.into(),
        agent: agent(job),
        worker: Some("pi-local".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: BASE.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/{job}")),
            commit: "abcdef1".into(),
        }),
        handoff_id: None,
        duration_ms: Some(1000),
        prompt: "prompt".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: None,
        trajectory_format: None,
        diff: None,
        usage: None,
        job_id: Some(job.into()),
        served_models: None,
        agent_session_id: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

/// A job's run of `t` as a supervisor makes it: claim, release to `to`,
/// then the attempt. Returns the attempt id.
async fn job_run(w: &World, t: &str, job: &str, to: TaskState) -> String {
    w.svc
        .claim_task(&w.pi, t, None, Some(&agent(job)))
        .await
        .unwrap();
    release(w, t, job, to).await;
    w.svc
        .record_attempt(&w.pi, &attempt(t, job))
        .await
        .unwrap()
        .id
}

/// A job's run of `t` with the attempt recorded before the release.
async fn job_run_recorded_first(w: &World, t: &str, job: &str, to: TaskState) -> String {
    w.svc
        .claim_task(&w.pi, t, None, Some(&agent(job)))
        .await
        .unwrap();
    let a = w.svc.record_attempt(&w.pi, &attempt(t, job)).await.unwrap();
    release(w, t, job, to).await;
    a.id
}

async fn release(w: &World, t: &str, job: &str, to: TaskState) {
    w.svc
        .release_task(
            &w.pi,
            t,
            Some(to),
            None,
            Some(&NewHandoff {
                body: "## Done\nwork".into(),
                code: None,
                agent: Some(agent(job)),
            }),
            false,
        )
        .await
        .unwrap();
}

fn review() -> NewReview {
    NewReview {
        usage_window: None,
        usage_omitted: None,
        verdict: Verdict::Accept,
        findings: vec![],
        claims: vec![ClaimCheck {
            claim: "work".into(),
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
        usage: None,
    }
}

async fn claim_lead(w: &World) {
    w.svc
        .claim_lead(
            &w.lead,
            "WEB",
            &NewLeadClaim {
                session: "s1".into(),
                client: Some("client-1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

/// Let the lead's lease lapse and sweep it: the lead's end is 30 minutes
/// after its claim.
async fn lead_lapses(w: &World) {
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_lead_leases().await.unwrap();
}

/// A lead session that starts now, holds the lease for 30 minutes and
/// lapses (swept), then `gap` of nothing, with a scan every 5 minutes of
/// it all.
async fn lead_session_scanning(w: &World, gap: i64) {
    client_alive(w).await;
    claim_lead(w).await;
    scans_over(w, 35 * MIN).await;
    w.svc.sweep_expired_lead_leases().await.unwrap();
    scans_over(w, gap).await;
}

/// Scans every 5 minutes for `span`, keeping client-1 alive.
async fn scans_over(w: &World, span: i64) {
    let mut t = 0;
    while t < span {
        w.clock.advance(5 * MIN);
        t += 5 * MIN;
        client_alive(w).await;
        w.svc.stuck_scan(&w.cfg).await.unwrap();
    }
}

async fn customer_id(w: &World, slug: &str) -> String {
    sqlx::query_scalar("SELECT id FROM customers WHERE slug = ?")
        .bind(slug)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

async fn leads_enabled(w: &World, on: bool) {
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(on),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
}

// ---- demand_unserved ------------------------------------------------------

#[tokio::test]
async fn demand_unserved_files_demand_no_lead_has_acted_on_for_two_hours() {
    let w = world().await;
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    w.clock.advance(119 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    w.clock.advance(MIN);
    client_alive(&w).await;
    let f = scan(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].since, T0);
    assert!(!f[0].quiet);
    assert!(f[0].text.contains(&format!("review {t}")), "{}", f[0].text);
    // A second scan keeps the one finding and files nothing new.
    w.clock.advance(MIN);
    client_alive(&w).await;
    let again = scan(&w, "demand_unserved").await;
    assert_eq!(again[0].id, f[0].id);
    assert!(again[0].seen_at > f[0].seen_at);
    let ev = found_events(&w).await;
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0]["action"], "filed");
    assert_eq!(ev[0]["findings"][0]["detector"], "demand_unserved");
    assert_eq!(ev[0]["findings"][0]["subject"], "WEB");
    // One push for the project, linking to the activity page.
    assert_eq!(pushes(&w).await, 1);
    let n = w.svc.notifications(10).await.unwrap();
    assert_eq!(n[0].payload.url, "/activity");

    // No capable client alive: kept open, not cleared.
    w.clock.advance(10 * MIN);
    assert_eq!(scan(&w, "demand_unserved").await[0].id, f[0].id);

    // The review done: the shape is gone and the finding clears.
    set_state(&w, &t, TaskState::Done).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    let ev = stuck_events(&w).await;
    assert_eq!(ev.last().unwrap().0, "stuck_cleared");
    assert_eq!(ev.last().unwrap().1["findings"][0]["reason"], "resolved");
    let r = w.svc.stuck_report(&w.alice, None, true).await.unwrap();
    assert_eq!(r.cleared.len(), 1);
    assert_eq!(r.cleared[0].cleared_reason.as_deref(), Some("resolved"));
}

#[tokio::test]
async fn demand_unserved_is_quiet_while_a_lead_runs_or_no_client_is_alive() {
    let w = world().await;
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    // No capable client alive: the no-lead alert files that, not the scan.
    w.clock.advance(3 * HOUR);
    assert!(scan(&w, "demand_unserved").await.is_empty());
    // A lead holds the lease.
    client_alive(&w).await;
    claim_lead(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    // The lead's lease lapses: two hours from its end, not from the reason.
    lead_lapses(&w).await;
    w.clock.advance(118 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    w.clock.advance(MIN);
    client_alive(&w).await;
    assert_eq!(scan(&w, "demand_unserved").await.len(), 1);
}

#[tokio::test]
async fn a_lead_detector_does_not_run_with_leads_off() {
    let w = world().await;
    // Only old ready work, and no demand: ready_undemanded would file it.
    task(&w, "ready").await;
    leads_enabled(&w, false).await;
    w.clock.advance(7 * HOUR);
    assert_no_demand(&w).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    w.clock.advance(3 * HOUR);
    client_alive(&w).await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert!(open(&w, "demand_unserved").await.is_empty());
    // Back on: both file. Off again: both clear as lead_disabled.
    leads_enabled(&w, true).await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(open(&w, "demand_unserved").await.len(), 1);
    leads_enabled(&w, false).await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    let r = w.svc.stuck_report(&w.alice, None, true).await.unwrap();
    assert!(r.open.is_empty(), "{:?}", r.open);
    assert!(
        r.cleared
            .iter()
            .all(|f| f.cleared_reason.as_deref() == Some("lead_disabled"))
    );
}

// ---- ready_undemanded -----------------------------------------------------

#[tokio::test]
async fn ready_undemanded_files_ready_work_no_demand_reports() {
    let w = world().await;
    let t = task(&w, "ready, named nowhere").await;
    w.clock.advance(359 * MIN);
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    w.clock.advance(MIN);
    assert_no_demand(&w).await;
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(f[0].since, T0);
    assert!(!f[0].text.contains("ready_aged"), "{}", f[0].text);
    let ev = found_events(&w).await;
    assert_eq!(ev[0]["findings"][0]["detector"], "ready_undemanded");
    assert_eq!(ev[0]["findings"][0]["subject"], t.as_str());

    // Moving it to backlog resolves it.
    set_state(&w, &t, TaskState::Backlog).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
}

#[tokio::test]
async fn ready_undemanded_two_lead_cycles_push_once() {
    let w = world().await;
    for n in 0..10 {
        task(&w, &format!("old {n}")).await;
    }
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 10);
    assert_eq!(pushes(&w).await, 1);
    let ids: Vec<String> = open(&w, "ready_undemanded")
        .await
        .into_iter()
        .map(|f| f.id)
        .collect();
    for _ in 0..2 {
        // A lead runs: the findings stay open, nothing new is filed.
        client_alive(&w).await;
        claim_lead(&w).await;
        let during: Vec<String> = scan(&w, "ready_undemanded")
            .await
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(during, ids);
        // It ends leaving them as they were.
        lead_lapses(&w).await;
        let after: Vec<String> = scan(&w, "ready_undemanded")
            .await
            .into_iter()
            .map(|f| f.id)
            .collect();
        assert_eq!(after, ids);
    }
    assert_eq!(pushes(&w).await, 1);
    let ev = stuck_events(&w).await;
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0].1["count"], 10);
}

#[tokio::test]
async fn ready_undemanded_is_not_filed_while_other_demand_or_a_lead_runs() {
    let w = world().await;
    let t = task(&w, "named").await;
    let other = task(&w, "other").await;
    // Named in Next dispatches: demand reports it, so no ready_undemanded
    // is filed, for it or for the other task.
    w.svc
        .write_doc(
            &w.lead,
            &DocScope {
                customer: None,
                project: Some("WEB".into()),
            },
            "handoffs/lead-2026-12-25",
            "Lead handoff",
            &format!("## Next dispatches\n1. {t}\n"),
            "",
            None,
        )
        .await
        .unwrap();
    w.clock.advance(7 * HOUR);
    assert!(scan(&w, "ready_undemanded").await.is_empty(), "{other}");
    // The named task goes to backlog: no demand, but a lead holds the
    // lease, so still nothing is filed.
    set_state(&w, &t, TaskState::Backlog).await;
    client_alive(&w).await;
    claim_lead(&w).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    // The lead ends: the other task is filed.
    lead_lapses(&w).await;
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].task.as_deref(), Some(other.as_str()));
}

#[tokio::test]
async fn ready_undemanded_leaves_out_what_is_not_waiting_ready_work() {
    let w = world().await;
    let proposed = task(&w, "proposed").await;
    sql(
        &w,
        &format!(
            "UPDATE tasks SET proposed = 1 WHERE id = '{}'",
            task_id(&w, &proposed).await
        ),
    )
    .await;
    let held = task(&w, "held").await;
    sql(
        &w,
        &format!(
            "UPDATE tasks SET lease_actor_id = '{}', lease_expires_at = {} WHERE id = '{}'",
            w.pi.id,
            T0 + 100 * HOUR,
            task_id(&w, &held).await
        ),
    )
    .await;
    task_with(&w, "owner's", TaskState::Ready, vec!["needs-owner".into()]).await;
    task_with(&w, "backlog", TaskState::Backlog, vec![]).await;
    let grouped = task(&w, "grouped").await;
    create_group(&w, &grouped, "g19a2b3c4-100-9-0a1b2c3d", 1).await;
    // A group that ended recently dates the task from its end.
    let regrouped = task(&w, "regrouped").await;
    create_group(&w, &regrouped, "g19a2b3c4-100-8-0a1b2c3d", 1).await;
    w.clock.advance(5 * HOUR);
    w.svc
        .abandon_group(&w.lead, "g19a2b3c4-100-8-0a1b2c3d", "redo")
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "UPDATE tasks SET updated_at = {T0} WHERE id = '{}'",
            task_id(&w, &regrouped).await
        ),
    )
    .await;
    w.clock.advance(2 * HOUR);
    assert_no_demand(&w).await;
    assert!(
        scan(&w, "ready_undemanded").await.is_empty(),
        "{:?}",
        open(&w, "ready_undemanded").await
    );
    w.clock.advance(4 * HOUR);
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].task.as_deref(), Some(regrouped.as_str()));
}

// ---- attempt_untouched ----------------------------------------------------

#[tokio::test]
async fn attempt_untouched_files_a_finished_job_nobody_reviewed() {
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    // An event with no actor after the release is not a touch.
    let acme: String = sqlx::query_scalar("SELECT id FROM customers WHERE slug = 'acme'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "INSERT INTO events (at, actor_id, customer_id, task_id, kind, data) \
             VALUES ({T0}, NULL, '{acme}', '{}', 'lease_expired', '{{}}')",
            task_id(&w, &t).await
        ),
    )
    .await;
    w.clock.advance(719 * MIN);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    w.clock.advance(MIN);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].task.as_deref(), Some(t.as_str()));

    // A new job claims the task: the finding clears, with no event on the
    // held task (stuck_events checks).
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-2")))
        .await
        .unwrap();
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    let ev = stuck_events(&w).await;
    let cleared: Vec<_> = ev.iter().filter(|e| e.0 == "stuck_cleared").collect();
    assert_eq!(cleared.len(), 1, "{ev:?}");
    assert_eq!(cleared[0].1["findings"][0]["detector"], "attempt_untouched");
}

#[tokio::test]
async fn attempt_untouched_waits_for_the_lead_and_counts_from_its_end() {
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(11 * HOUR);
    client_alive(&w).await;
    claim_lead(&w).await;
    // Past the threshold, but the lead holds the lease: not filed.
    for m in [25, 25, 11] {
        w.clock.advance(m * MIN);
        w.svc.renew_lead(&w.lead, "WEB", None, "s1").await.unwrap();
    }
    client_alive(&w).await;
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    // The lead ends: filed once no lead has run for 12 hours.
    lead_lapses(&w).await;
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    w.clock.advance(11 * HOUR);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    w.clock.advance(HOUR);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1);
    // The next lead: the open finding stays, and is not filed again.
    client_alive(&w).await;
    claim_lead(&w).await;
    assert_eq!(scan(&w, "attempt_untouched").await[0].id, f[0].id);
    assert_eq!(found_events(&w).await.len(), 1);
}

#[tokio::test]
async fn attempt_untouched_is_quiet_once_reviewed_or_touched() {
    let w = world().await;
    // Sent back by the lead without a review: another actor touched it.
    let touched = task(&w, "touched").await;
    job_run(&w, &touched, "job-2", TaskState::Review).await;
    set_state(&w, &touched, TaskState::Ready).await;
    // Sent back by a lead that shares the job's token, after the release.
    let shared = task(&w, "shared").await;
    job_run(&w, &shared, "job-4", TaskState::Review).await;
    set_state_as(&w, &w.pi, &shared, TaskState::Ready).await;
    // A job whose lease ran out, sent back by another actor.
    let lapsed = task(&w, "lapsed").await;
    w.svc
        .claim_task(&w.pi, &lapsed, None, Some(&agent("job-8")))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&lapsed, "job-8"))
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    set_state(&w, &lapsed, TaskState::Review).await;
    // Blocked on purpose; canceled.
    let blocked = task(&w, "blocked").await;
    job_run(&w, &blocked, "job-3", TaskState::Blocked).await;
    let canceled = task(&w, "canceled").await;
    job_run(&w, &canceled, "job-5", TaskState::Canceled).await;
    // Completed by the job itself.
    let done = task(&w, "done").await;
    w.svc
        .claim_task(&w.pi, &done, None, Some(&agent("job-6")))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&done, "job-6"))
        .await
        .unwrap();
    w.svc
        .complete_task(&w.pi, &done, "done", None, Some(&agent("job-6")))
        .await
        .unwrap();
    // Reviewed, with no other event (the review row alone).
    let reviewed = task(&w, "reviewed").await;
    let a = job_run(&w, &reviewed, "job-7", TaskState::Review).await;
    sql(
        &w,
        &format!(
            "INSERT INTO reviews (id, attempt_id, actor_id, verdict, findings, claims, \
             created_at) VALUES ('r1', '{a}', '{}', 'accept', '[]', '[]', {T0})",
            w.lead.id
        ),
    )
    .await;
    w.clock.advance(13 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    assert!(f.is_empty(), "{f:?}");
}

#[tokio::test]
async fn attempt_untouched_reads_the_newest_attempt_and_ignores_the_sweep() {
    let w = world().await;
    // The first attempt reviewed, the newest not.
    let t = task(&w, "twice").await;
    let a = job_run(&w, &t, "job-1", TaskState::Review).await;
    w.svc
        .review_attempt(&w.lead, &t, &a, &review())
        .await
        .unwrap();
    w.clock.advance(MIN);
    job_run(&w, &t, "job-2", TaskState::Review).await;
    // A job whose lease ran out after its attempt: the sweep's event (no
    // actor) is not a touch, nor are the job's own events before it.
    let lapsed = task(&w, "lapsed").await;
    w.svc
        .claim_task(&w.pi, &lapsed, None, Some(&agent("job-3")))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&lapsed, "job-3"))
        .await
        .unwrap();
    w.svc
        .log_progress(&w.pi, &lapsed, "wrapping up")
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    w.clock.advance(12 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    let tasks: Vec<_> = f.iter().filter_map(|f| f.task.clone()).collect();
    assert_eq!(tasks, [t.clone(), lapsed.clone()], "{f:?}");
}

#[tokio::test]
async fn attempt_untouched_is_quiet_while_its_group_runs() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    let g = "g19a2b3c4-100-3-0a1b2c3d";
    create_group(&w, &t, g, 2).await;
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent("19a2b3c4-100-3-0a1b2c3d")),
            Some(&GroupClaim {
                group: g.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    let mut a = attempt(&t, "19a2b3c4-100-3-0a1b2c3d");
    a.job_id = Some("19a2b3c4-100-3-0a1b2c3d".into());
    w.svc.record_attempt(&w.pi, &a).await.unwrap();
    release(&w, &t, "19a2b3c4-100-3-0a1b2c3d", TaskState::Ready).await;
    w.clock.advance(13 * HOUR);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    assert_eq!(open(&w, "group_idle").await.len(), 1);
}

// ---- group_idle -----------------------------------------------------------

async fn create_group(w: &World, t: &str, g: &str, slots: usize) {
    w.svc
        .create_group(
            &w.lead,
            &NewGroup {
                task: t.into(),
                group: g.into(),
                repo: REPO.into(),
                base_commit: BASE.into(),
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["pi".into(); slots],
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn group_idle_files_an_open_group_with_no_job_and_no_activity() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    create_group(&w, &t, "g19a2b3c4-100-1-0a1b2c3d", 1).await;
    w.clock.advance(29 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(MIN);
    let f = scan(&w, "group_idle").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].group.as_deref(), Some("g19a2b3c4-100-1-0a1b2c3d"));
    w.clock.advance(MIN);
    assert_eq!(scan(&w, "group_idle").await.len(), 1);
    // Abandoning, with no slot claimed, is still idle; finished is not.
    sql(
        &w,
        "UPDATE attempt_groups SET state = 'abandoning' WHERE id = 'g19a2b3c4-100-1-0a1b2c3d'",
    )
    .await;
    assert_eq!(scan(&w, "group_idle").await.len(), 1);
    sql(
        &w,
        "UPDATE attempt_groups SET state = 'finished' WHERE id = 'g19a2b3c4-100-1-0a1b2c3d'",
    )
    .await;
    assert!(scan(&w, "group_idle").await.is_empty());
}

#[tokio::test]
async fn group_idle_is_quiet_while_a_slot_is_claimed() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    let g = "g19a2b3c4-100-2-0a1b2c3d";
    create_group(&w, &t, g, 1).await;
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent("19a2b3c4-100-2-0a1b2c3d")),
            Some(&GroupClaim {
                group: g.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    // The task's lease has lapsed unswept, so the task is unheld; the slot
    // is still claimed.
    w.clock.advance(40 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
}

#[tokio::test]
async fn group_idle_is_quiet_while_its_task_is_held_or_moving() {
    let w = world().await;
    // Held outside the group.
    let held = task(&w, "held").await;
    create_group(&w, &held, "g19a2b3c4-100-4-0a1b2c3d", 1).await;
    sql(
        &w,
        &format!(
            "UPDATE tasks SET lease_actor_id = '{}', lease_expires_at = {} WHERE id = '{}'",
            w.pi.id,
            T0 + 100 * HOUR,
            task_id(&w, &held).await
        ),
    )
    .await;
    // An event on the task, 20 minutes in.
    let moving = task(&w, "moving").await;
    create_group(&w, &moving, "g19a2b3c4-100-5-0a1b2c3d", 1).await;
    // A slot claimed 20 minutes in, ended since without an event.
    let slot = task(&w, "slot").await;
    create_group(&w, &slot, "g19a2b3c4-100-6-0a1b2c3d", 1).await;
    w.clock.advance(20 * MIN);
    w.svc
        .update_task(
            &w.alice,
            &moving,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "UPDATE group_jobs SET claimed_at = {} WHERE group_id = 'g19a2b3c4-100-6-0a1b2c3d'",
            T0 + 20 * MIN
        ),
    )
    .await;
    w.clock.advance(20 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(10 * MIN);
    let f = scan(&w, "group_idle").await;
    let groups: Vec<_> = f.iter().filter_map(|f| f.group.clone()).collect();
    assert_eq!(
        groups,
        ["g19a2b3c4-100-5-0a1b2c3d", "g19a2b3c4-100-6-0a1b2c3d"]
    );
}

// ---- pushes, failures, silencing, the report ------------------------------

#[tokio::test]
async fn the_first_scan_files_quietly_in_one_event() {
    let w = cold_world().await;
    for n in 0..30 {
        task(&w, &format!("old {n}")).await;
    }
    w.clock.advance(7 * HOUR);
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 30);
    assert!(f.iter().all(|f| f.quiet));
    assert_eq!(pushes(&w).await, 0);
    let ev = found_events(&w).await;
    assert_eq!(ev.len(), 1);
    assert_eq!(ev[0]["count"], 30);
    assert!(
        ev[0]["text"].as_str().unwrap().ends_with("and 20 more"),
        "{}",
        ev[0]["text"]
    );
    // The project brief's recent events are not all the scan's.
    let brief = w.svc.project_brief(&w.alice, "WEB").await.unwrap();
    let stuck = brief
        .recent_events
        .iter()
        .filter(|e| e.kind.starts_with("stuck"))
        .count();
    assert_eq!(stuck, 1);
    assert!(
        format_report(&w.svc.stuck_report_admin(None, false).await.unwrap()).contains("not pushed")
    );
    // A later finding is pushed.
    let t = task(&w, "new").await;
    w.clock.advance(7 * HOUR);
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(pushes(&w).await, 1);
    let n = w.svc.notifications(10).await.unwrap();
    assert!(n[0].payload.alert.as_deref().unwrap().contains(&t), "{n:?}");
}

#[tokio::test]
async fn the_same_shape_seen_again_is_not_pushed_again() {
    let w = world().await;
    task(&w, "parked").await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    assert_eq!(pushes(&w).await, 1);
    // Silenced and lifted: cleared, then filed again with the same since.
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", true, Some("a while"))
        .await
        .unwrap();
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", false, None)
        .await
        .unwrap();
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert!(f[0].quiet);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn a_shape_the_first_scan_filed_quietly_stays_quiet_when_seen_again() {
    let w = cold_world().await;
    task(&w, "old").await;
    w.clock.advance(7 * HOUR);
    assert!(scan(&w, "ready_undemanded").await[0].quiet);
    silence_and_lift(&w, "ready_undemanded").await;
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert!(f[0].quiet);
    assert_eq!(pushes(&w).await, 0);
}

/// What another writer commits between a scan's reads and its write
/// transaction is seen by the scan. A second connection holds the write
/// lock with `change` uncommitted: the scan reads the state before it, then
/// waits for the lock. Returns the WEB findings of `detector` after it.
async fn scan_overtaken_by(detector: &str, change: &str) -> Vec<StuckFinding> {
    let dir = tempfile::tempdir().unwrap();
    let w = cold_world_at(&format!("sqlite://{}", dir.path().join("ab.db").display())).await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    // WEB is the only project scanned, so the first lock the scan waits for
    // is the one after WEB's reads.
    sql(
        &w,
        "UPDATE projects SET status = 'paused' WHERE key = 'OPS'",
    )
    .await;
    stuck_shape(&w, detector).await;
    w.clock.advance(13 * HOUR);
    let mut tx = w.svc.pool().begin_with("BEGIN IMMEDIATE").await.unwrap();
    sqlx::query(sqlx::AssertSqlSafe(
        change
            .replace("{web}", "(SELECT id FROM projects WHERE key = 'WEB')")
            .replace("{actor}", &w.alice.id)
            .replace("{until}", &(T0 + 100 * HOUR).to_string()),
    ))
    .execute(&mut *tx)
    .await
    .unwrap();
    let release = async {
        // Long enough for the scan's reads. If a slow machine needs more,
        // the scan reads the change at first and this tests less.
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        tx.commit().await.unwrap();
    };
    let (s, ()) = tokio::join!(w.svc.stuck_scan(&w.cfg), release);
    assert_eq!(s.unwrap().failed, 0);
    open(&w, detector).await
}

#[tokio::test]
async fn a_silence_a_lead_or_a_claim_during_the_scan_is_honored() {
    for d in ["ready_undemanded", "attempt_untouched"] {
        // The control: the scan waits for the lock, then files.
        let f = scan_overtaken_by(d, "UPDATE tasks SET title = 'renamed'").await;
        assert_eq!(f.len(), 1, "{d}");
        for change in [
            format!(
                "INSERT INTO stuck_silences (project_id, detector, actor_id, reason, \
                 created_at) VALUES ({{web}}, '{d}', '{{actor}}', 'parked', {T0})"
            ),
            format!(
                "INSERT INTO lead_leases (project_id, scope, actor_id, session_id, \
                 since, expires_at) VALUES ({{web}}, '', '{{actor}}', 's1', {T0}, {{until}})"
            ),
            "UPDATE tasks SET lease_actor_id = '{actor}', lease_expires_at = {until}".to_string(),
        ] {
            let f = scan_overtaken_by(d, &change).await;
            assert!(f.is_empty(), "{d}, {change}: {f:?}");
        }
    }
}

#[tokio::test]
async fn a_failing_project_is_counted_and_the_scan_goes_on() {
    let w = world().await;
    // OPS is scanned first; its filing fails.
    w.svc
        .create_task(
            &w.bob,
            NewTask {
                project: "OPS".into(),
                title: "ops ready".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    task(&w, "web ready").await;
    let ops: String = sqlx::query_scalar("SELECT id FROM projects WHERE key = 'OPS'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "CREATE TRIGGER boom BEFORE INSERT ON stuck_findings \
             WHEN NEW.project_id = '{ops}' BEGIN SELECT RAISE(ABORT, 'boom'); END"
        ),
    )
    .await;
    w.clock.advance(7 * HOUR);
    let s = w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!((s.projects, s.failed, s.raised), (2, 1, 1));
    assert_eq!(open(&w, "ready_undemanded").await.len(), 1);
    let r = w.svc.stuck_report_admin(None, false).await.unwrap();
    assert_eq!(r.last_scan.as_ref().unwrap().failed, Some(1));
    assert!(format_report(&r).contains("1 project(s) failed"));
}

#[tokio::test]
async fn a_lost_push_is_sent_by_the_next_scan() {
    let w = world().await;
    task(&w, "ready").await;
    sql(
        &w,
        "CREATE TRIGGER nopush BEFORE INSERT ON notifications \
         BEGIN SELECT RAISE(ABORT, 'down'); END",
    )
    .await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    assert_eq!(pushes(&w).await, 0);
    sql(&w, "DROP TRIGGER nopush").await;
    w.clock.advance(5 * MIN);
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(pushes(&w).await, 1);
    w.clock.advance(5 * MIN);
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn a_merged_project_s_finding_is_not_pushed_again() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "APP", "App", "", None)
        .await
        .unwrap();
    // demand_unserved silenced in WEB: the silence follows the tasks.
    w.svc
        .stuck_silence(&w.alice, "WEB", "demand_unserved", true, Some("parked"))
        .await
        .unwrap();
    task(&w, "moves").await;
    let worked = task(&w, "worked").await;
    job_run(&w, &worked, "job-1", TaskState::Ready).await;
    w.clock.advance(12 * HOUR);
    let s = w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(s.raised, 3, "{s:?}");
    assert_eq!(open(&w, "attempt_untouched").await.len(), 1);
    assert_eq!(pushes(&w).await, 1);
    w.svc
        .merge_project("WEB", "APP", &Default::default())
        .await
        .unwrap();
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    let r = w
        .svc
        .stuck_report(&w.alice, Some("APP"), false)
        .await
        .unwrap();
    assert_eq!(r.open.len(), 3, "{r:?}");
    assert!(r.open.iter().all(|f| f.quiet), "{r:?}");
    assert_eq!(
        r.silenced
            .iter()
            .map(|s| s.detector.as_str())
            .collect::<Vec<_>>(),
        ["demand_unserved"]
    );
    assert_eq!(pushes(&w).await, 1);
}

/// A world with a second project APP, scanned once, where only
/// demand_unserved runs in both.
async fn two_projects() -> World {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "APP", "App", "", None)
        .await
        .unwrap();
    for p in ["WEB", "APP"] {
        silence_others_in(&w, p, "demand_unserved").await;
    }
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    w
}

async fn merge(w: &World, source: &str, dest: &str) {
    w.svc
        .merge_project(source, dest, &Default::default())
        .await
        .unwrap();
}

#[tokio::test]
async fn a_merge_keeps_the_destination_s_own_silence() {
    let w = world().await;
    w.svc
        .create_project(&w.alice, "acme", "APP", "App", "", None)
        .await
        .unwrap();
    for (p, d) in [
        ("WEB", "ready_undemanded"),
        ("WEB", "group_idle"),
        ("APP", "group_idle"),
    ] {
        w.svc
            .stuck_silence(&w.alice, p, d, true, Some(&format!("by {p}")))
            .await
            .unwrap();
    }
    merge(&w, "WEB", "APP").await;
    let r = w
        .svc
        .stuck_report(&w.alice, Some("APP"), false)
        .await
        .unwrap();
    let got: Vec<_> = r
        .silenced
        .iter()
        .map(|s| (s.detector.as_str(), s.reason.as_str()))
        .collect();
    assert_eq!(
        got,
        [("group_idle", "by APP"), ("ready_undemanded", "by WEB")]
    );
    // The source's silence covers the destination's own tasks too.
    task_in(&w, "APP", "app ready", TaskState::Ready, vec![]).await;
    w.clock.advance(7 * HOUR);
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert!(open_in(&w, "APP", "ready_undemanded").await.is_empty());
}

#[tokio::test]
async fn merged_demand_is_not_pushed_again() {
    // The oldest reason unchanged, and the oldest served just before the
    // merge.
    for served in [false, true] {
        let w = two_projects().await;
        let t1 = in_review(&w, "WEB", "first").await;
        w.clock.advance(HOUR);
        in_review(&w, "WEB", "second").await;
        scans_over(&w, HOUR).await;
        let f = open(&w, "demand_unserved").await;
        assert_eq!(f.len(), 1);
        assert_eq!(pushes(&w).await, 1);
        if served {
            set_state(&w, &t1, TaskState::Done).await;
        }
        merge(&w, "WEB", "APP").await;
        scans_over(&w, 3 * HOUR).await;
        let g = open_in(&w, "APP", "demand_unserved").await;
        assert_eq!(g.len(), 1, "{served}");
        assert!(g[0].quiet, "{served}");
        assert_eq!(pushes(&w).await, 1, "{served}");
    }
}

#[tokio::test]
async fn merged_demand_is_not_pushed_again_down_a_chain_of_merges() {
    let w = two_projects().await;
    w.svc
        .create_project(&w.alice, "acme", "TOP", "Top", "", None)
        .await
        .unwrap();
    silence_others_in(&w, "TOP", "demand_unserved").await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    in_review(&w, "WEB", "review").await;
    scans_over(&w, 2 * HOUR).await;
    assert_eq!(pushes(&w).await, 1);
    // No scan between the two merges, so APP never has the finding.
    merge(&w, "WEB", "APP").await;
    merge(&w, "APP", "TOP").await;
    scans_over(&w, HOUR).await;
    assert!(open_in(&w, "TOP", "demand_unserved").await[0].quiet);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn a_merge_while_both_projects_have_open_demand_pushes_nothing() {
    // The source's demand older than the destination's, then younger.
    for (first, second) in [("WEB", "APP"), ("APP", "WEB")] {
        let w = two_projects().await;
        in_review(&w, first, "early").await;
        scans_over(&w, 2 * HOUR + 5 * MIN).await;
        in_review(&w, second, "late").await;
        scans_over(&w, 2 * HOUR + 5 * MIN).await;
        assert_eq!(pushes(&w).await, 2, "{first}");
        merge(&w, "WEB", "APP").await;
        scans_over(&w, 15 * MIN).await;
        assert_eq!(open_in(&w, "APP", "demand_unserved").await.len(), 1);
        // Served oldest first: what is left was pushed for its project.
        for title in ["early", "late"] {
            assert_eq!(open_in(&w, "APP", "demand_unserved").await.len(), 1);
            sql(
                &w,
                &format!("UPDATE tasks SET state = 'done' WHERE title = '{title}'"),
            )
            .await;
            scans_over(&w, 15 * MIN).await;
            assert_eq!(pushes(&w).await, 2, "{first}, {title} served");
        }
        assert!(open_in(&w, "APP", "demand_unserved").await.is_empty());
    }
}

#[tokio::test]
async fn a_merge_after_the_demand_restarted_pushes_only_what_is_new() {
    let w = two_projects().await;
    let t1 = in_review(&w, "WEB", "first").await;
    scans_over(&w, 2 * HOUR + 5 * MIN).await;
    in_review(&w, "WEB", "second").await;
    scans_over(&w, 2 * HOUR).await;
    assert_eq!(pushes(&w).await, 1);
    // The demand restarts: a second finding, a second push.
    set_state(&w, &t1, TaskState::Done).await;
    scans_over(&w, 5 * MIN).await;
    assert_eq!(pushes(&w).await, 2);
    // A third review begins after that filing, then the merge.
    w.clock.advance(MIN);
    in_review(&w, "WEB", "third").await;
    merge(&w, "WEB", "APP").await;
    scans_over(&w, 3 * HOUR).await;
    assert!(open_in(&w, "APP", "demand_unserved").await[0].quiet);
    assert_eq!(pushes(&w).await, 2);
    // The second served: the third was never told of, and is pushed once.
    sql(&w, "UPDATE tasks SET state = 'done' WHERE title = 'second'").await;
    scans_over(&w, 3 * HOUR).await;
    assert_eq!(pushes(&w).await, 3);
}

#[tokio::test]
async fn a_silenced_detector_is_honored_per_project() {
    let w = world().await;
    let t = task(&w, "parked").await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    // Silencing needs a reason with no control characters, and clears the
    // open finding at once.
    for bad in [None, Some(""), Some("ok\nWEB group_idle since forged")] {
        assert!(
            matches!(
                w.svc
                    .stuck_silence(&w.alice, "WEB", "ready_undemanded", true, bad)
                    .await,
                Err(Error::Invalid(_))
            ),
            "{bad:?}"
        );
    }
    assert!(matches!(
        w.svc
            .stuck_silence(&w.alice, "WEB", "nope", true, Some("x"))
            .await,
        Err(Error::Invalid(_))
    ));
    let s = w
        .svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", true, Some("parked"))
        .await
        .unwrap();
    assert_eq!(s.len(), 1);
    assert_eq!(s[0].reason, "parked");
    assert!(open(&w, "ready_undemanded").await.is_empty());
    // Later scans file nothing for it.
    w.clock.advance(HOUR);
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    let cleared = w
        .svc
        .stuck_report(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(
        cleared.cleared[0].cleared_reason.as_deref(),
        Some("silenced")
    );
    assert_eq!(cleared.silenced.len(), 1);
    // Other detectors still run in WEB.
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(12 * HOUR);
    assert_eq!(scan(&w, "attempt_untouched").await.len(), 1);
    // Lifting the silence brings it back.
    set_state(&w, &t, TaskState::Ready).await;
    let other = task(&w, "another").await;
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", false, None)
        .await
        .unwrap();
    w.clock.advance(7 * HOUR);
    let f = scan(&w, "ready_undemanded").await;
    assert!(
        f.iter().any(|f| f.task.as_deref() == Some(other.as_str())),
        "{f:?}"
    );
    let kinds: Vec<String> = stuck_events(&w).await.into_iter().map(|e| e.0).collect();
    assert!(kinds.contains(&"stuck_silenced".to_string()));
    assert!(kinds.contains(&"stuck_unsilenced".to_string()));
}

#[tokio::test]
async fn a_silence_the_scan_finds_clears_as_silenced() {
    let w = world().await;
    task(&w, "parked").await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    // A silence written outside stuck_silence, which clears at once: the
    // next scan clears the finding as silenced.
    let web: String = sqlx::query_scalar("SELECT id FROM projects WHERE key = 'WEB'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "INSERT INTO stuck_silences (project_id, detector, actor_id, reason, created_at) \
             VALUES ('{web}', 'ready_undemanded', '{}', 'parked', {T0})",
            w.alice.id
        ),
    )
    .await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    let r = w
        .svc
        .stuck_report(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(r.cleared[0].cleared_reason.as_deref(), Some("silenced"));
}

#[tokio::test]
async fn a_held_actor_or_a_job_worker_cannot_silence() {
    let w = world().await;
    let (held, _) = w
        .svc
        .create_token_with(
            "alice",
            Some("papers"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        w.svc
            .stuck_silence(&held, "WEB", "group_idle", true, Some("x"))
            .await,
        Err(Error::Forbidden(_))
    ));
    let (_, token) = w
        .svc
        .create_role_token("alice", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();
    let integrator = w.svc.authenticate(&token).await.unwrap();
    let t = task(&w, "job").await;
    let tokens = w
        .svc
        .mint_job_token(&integrator, &t, "19a2b3c4-100-7-0a1b2c3d")
        .await
        .unwrap();
    let worker = w
        .svc
        .authenticate(tokens.worker_token.as_ref().unwrap())
        .await
        .unwrap();
    match w
        .svc
        .stuck_silence(&worker, "WEB", "group_idle", true, Some("x"))
        .await
    {
        Err(Error::Forbidden(m)) => assert!(
            m.contains("a job's worker cannot call stuck_silence"),
            "{m}"
        ),
        other => panic!("expected forbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn the_report_shows_the_last_scan_to_those_who_see_the_project() {
    let w = world().await;
    let cold = cold_world().await;
    let r = cold
        .svc
        .stuck_report(&cold.alice, None, false)
        .await
        .unwrap();
    assert!(r.last_scan.is_none());
    assert!(format_report(&r).contains("no stuck scan has run"));
    task(&w, "ready").await;
    w.clock.advance(7 * HOUR);
    let s = w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!((s.projects, s.raised, s.open, s.failed), (2, 1, 1, 0));
    let r = w.svc.stuck_report(&w.alice, None, false).await.unwrap();
    let last = r.last_scan.as_ref().unwrap();
    // A member sees the open count over what it can see, and no counts over
    // every project.
    assert_eq!(last.open, 1);
    assert_eq!(
        (last.projects, last.raised, last.cleared),
        (None, None, None)
    );
    assert_eq!(r.open.len(), 1);
    let text = format_report(&r);
    assert!(text.contains("WEB ready_undemanded"), "{text}");
    // bob sees the scan's times but nothing of WEB, and cannot name WEB.
    w.svc
        .stuck_silence(&w.alice, "WEB", "group_idle", true, Some("parked"))
        .await
        .unwrap();
    let r = w.svc.stuck_report(&w.bob, None, false).await.unwrap();
    let last = r.last_scan.as_ref().unwrap();
    assert_eq!((last.open, last.raised), (0, None));
    assert!(r.open.is_empty());
    assert!(r.silenced.is_empty(), "{:?}", r.silenced);
    let r = w.svc.stuck_report(&w.alice, None, false).await.unwrap();
    assert_eq!(r.silenced.len(), 1);
    assert!(
        w.svc
            .stuck_report(&w.bob, Some("WEB"), false)
            .await
            .is_err()
    );
    // The admin report sees all.
    let r = w.svc.stuck_report_admin(None, false).await.unwrap();
    assert_eq!(r.open.len(), 1);
    let last = r.last_scan.as_ref().unwrap();
    assert_eq!((last.projects, last.raised), (Some(2), Some(1)));
}

#[tokio::test]
async fn a_paused_project_has_its_findings_cleared() {
    let w = world().await;
    task(&w, "ready").await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            Some(autobahn_server::model::ProjectStatus::Paused),
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    let r = w
        .svc
        .stuck_report(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(
        r.cleared[0].cleared_reason.as_deref(),
        Some("project_inactive")
    );
    assert_eq!(stuck_events(&w).await.last().unwrap().0, "stuck_cleared");
}

// ---- one push per stuck shape (round 4) -----------------------------------

/// Silence every detector in WEB but `keep`, so pushes count `keep` alone.
async fn silence_others(w: &World, keep: &str) {
    silence_others_in(w, "WEB", keep).await;
}

async fn silence_others_in(w: &World, project: &str, keep: &str) {
    for d in STUCK_DETECTORS {
        if d != keep {
            w.svc
                .stuck_silence(&w.alice, project, d, true, Some("one detector at a time"))
                .await
                .unwrap();
        }
    }
}

/// Build the stuck shape `d` is for, at the current time.
async fn stuck_shape(w: &World, d: &str) {
    match d {
        "demand_unserved" => {
            let t = task(w, "to review").await;
            set_state(w, &t, TaskState::Review).await;
        }
        "ready_undemanded" => {
            task(w, "ready").await;
        }
        "attempt_untouched" => {
            let t = task(w, "worked").await;
            job_run(w, &t, "job-1", TaskState::Review).await;
        }
        "group_idle" => {
            let t = task(w, "grouped").await;
            create_group(w, &t, "g19a2b3c4-200-1-0a1b2c3d", 1).await;
        }
        _ => unreachable!("{d}"),
    }
}

#[tokio::test]
async fn each_detector_pushes_once_across_three_lead_sessions() {
    for d in STUCK_DETECTORS {
        let w = world().await;
        silence_others(&w, d).await;
        stuck_shape(&w, d).await;
        let thr = i64::from(w.cfg.minutes(d)) * MIN;
        scans_over(&w, thr + 10 * MIN).await;
        let f = open(&w, d).await;
        assert_eq!(f.len(), 1, "{d}: {f:?}");
        assert_eq!(pushes(&w).await, 1, "{d}");
        // Three lead sessions that leave the shape as it is, each followed
        // by more than the threshold of nothing.
        for _ in 0..3 {
            lead_session_scanning(&w, thr + 10 * MIN).await;
        }
        let after = open(&w, d).await;
        assert_eq!(after.len(), 1, "{d}: {after:?}");
        assert_eq!(after[0].id, f[0].id, "{d}");
        assert_eq!(pushes(&w).await, 1, "{d}");
        assert_eq!(found_events(&w).await.len(), 1, "{d}");
    }
}

#[tokio::test]
async fn attempt_untouched_is_pushed_once_across_lead_sessions() {
    let w = world().await;
    silence_others(&w, "attempt_untouched").await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(12 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].since, T0);
    for _ in 0..2 {
        lead_session_scanning(&w, 12 * HOUR + 10 * MIN).await;
    }
    assert_eq!(open(&w, "attempt_untouched").await[0].id, f[0].id);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn attempt_untouched_waits_for_leads_three_thresholds_at_most() {
    let w = world().await;
    silence_others(&w, "attempt_untouched").await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    // Leads come and go every 10.5 hours, never touching it: it waits
    // until it has matched for 36 hours.
    for _ in 0..3 {
        lead_session_scanning(&w, 10 * HOUR).await;
    }
    assert!(open(&w, "attempt_untouched").await.is_empty());
    lead_session_scanning(&w, 10 * HOUR).await;
    let f = open(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1);
    assert!(
        (T0 + 36 * HOUR..T0 + 36 * HOUR + 5 * MIN).contains(&f[0].found_at),
        "{}",
        f[0].found_at - T0
    );
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn demand_unserved_is_pushed_once_across_lead_sessions_and_refiled_when_it_restarts() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    let t1 = task(&w, "first review").await;
    set_state(&w, &t1, TaskState::Review).await;
    w.clock.advance(HOUR);
    let t2 = task(&w, "second review").await;
    set_state(&w, &t2, TaskState::Review).await;
    scans_over(&w, HOUR + 5 * MIN).await;
    let f = open(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].since, T0);
    // Leads run and end, the demand stays: one finding, one push.
    for _ in 0..2 {
        lead_session_scanning(&w, 2 * HOUR + 10 * MIN).await;
        assert_eq!(open(&w, "demand_unserved").await[0].id, f[0].id);
    }
    assert_eq!(pushes(&w).await, 1);
    // The oldest reason goes. The next one began before the filing, so the
    // owner was told of it: the finding stays, quiet.
    set_state(&w, &t1, TaskState::Done).await;
    let t3 = in_review(&w, "WEB", "third review").await;
    let t3_at = w.clock.now();
    scans_over(&w, 3 * HOUR).await;
    assert_eq!(open(&w, "demand_unserved").await[0].id, f[0].id);
    assert_eq!(pushes(&w).await, 1);
    // That goes too, and the one left began after the filing: the old
    // finding clears and a new one is filed.
    set_state(&w, &t2, TaskState::Done).await;
    client_alive(&w).await;
    let g = scan(&w, "demand_unserved").await;
    assert_eq!(g.len(), 1);
    assert_ne!(g[0].id, f[0].id);
    assert_eq!(g[0].since, t3_at);
    assert_eq!(pushes(&w).await, 2);
    let r = w
        .svc
        .stuck_report(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert!(
        r.cleared
            .iter()
            .any(|c| c.id == f[0].id && c.cleared_reason.as_deref() == Some("resolved"))
    );
    // Demand that began after that filing and is still young when it is
    // the oldest: cleared now, filed at its own threshold.
    w.clock.advance(5 * MIN);
    in_review(&w, "WEB", "fourth review").await;
    set_state(&w, &t3, TaskState::Done).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    scans_over(&w, 2 * HOUR).await;
    assert_eq!(open(&w, "demand_unserved").await.len(), 1);
    assert_eq!(pushes(&w).await, 3);
}

#[tokio::test]
async fn a_backlog_finished_one_by_one_is_pushed_once() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    // Six reviews begin 20 minutes apart, so the later ones are younger
    // than the threshold when the first is filed and when they become the
    // oldest.
    let mut tasks = Vec::new();
    for n in 0..6 {
        tasks.push(in_review(&w, "WEB", &format!("review {n}")).await);
        scans_over(&w, 20 * MIN).await;
    }
    let f = open(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1);
    assert_eq!(pushes(&w).await, 1);
    for (n, t) in tasks.iter().enumerate() {
        assert_eq!(open(&w, "demand_unserved").await[0].id, f[0].id, "{n}");
        set_state(&w, t, TaskState::Done).await;
        scans_over(&w, 5 * MIN).await;
        assert_eq!(pushes(&w).await, 1, "{n} finished");
    }
    assert!(open(&w, "demand_unserved").await.is_empty());
    assert_eq!(found_events(&w).await.len(), 1);
}

/// Write WEB's lead handoff doc naming `t`, as version `n + 1`.
async fn lead_doc(w: &World, n: i64, t: &str) {
    w.svc
        .write_doc(
            &w.lead,
            &DocScope {
                customer: None,
                project: Some("WEB".into()),
            },
            "handoffs/lead-2026-12-25",
            "Lead handoff",
            &format!("## Next dispatches\n1. {t} (session {n})\n"),
            "",
            (n > 0).then_some(n),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn demand_unserved_is_pushed_once_while_each_lead_rewrites_its_handoff() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    let t = task(&w, "gated").await;
    for n in 0..4 {
        client_alive(&w).await;
        claim_lead(&w).await;
        scans_over(&w, 20 * MIN).await;
        lead_doc(&w, n, &t).await;
        // lead_demand's own answer is dated from the doc, as clients read it.
        let d = w
            .svc
            .lead_demand(&w.alice, "WEB", &LeadDemandQuery::default())
            .await
            .unwrap();
        assert_eq!(d.oldest_since, Some(w.clock.now()));
        scans_over(&w, 15 * MIN).await;
        w.svc.sweep_expired_lead_leases().await.unwrap();
        scans_over(&w, 2 * HOUR + 10 * MIN).await;
        let f = open(&w, "demand_unserved").await;
        assert_eq!(f.len(), 1, "session {n}");
        assert_eq!(f[0].since, T0, "session {n}");
        assert_eq!(pushes(&w).await, 1, "session {n}");
    }
    assert_eq!(found_events(&w).await.len(), 1);
}

#[tokio::test]
async fn a_handoff_naming_an_old_task_is_filed_two_hours_after_it_was_written() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    let t = task(&w, "old").await;
    w.clock.advance(10 * HOUR);
    // Written with no lead lease, as an attended session may.
    lead_doc(&w, 0, &t).await;
    scans_over(&w, 2 * HOUR - 5 * MIN).await;
    assert!(open(&w, "demand_unserved").await.is_empty());
    scans_over(&w, 5 * MIN).await;
    let f = open(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].since, T0);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn demand_after_all_of_it_was_served_is_pushed_whatever_its_task_s_age() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    // Ready since T0, and named by no one yet: not demand.
    let old = task(&w, "old").await;
    w.clock.advance(HOUR);
    let t = in_review(&w, "WEB", "review").await;
    scans_over(&w, 2 * HOUR).await;
    assert_eq!(pushes(&w).await, 1);
    set_state(&w, &t, TaskState::Done).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    // The demand was over. A handoff names the old task: new demand, though
    // the task is older than the filing.
    lead_doc(&w, 0, &old).await;
    scans_over(&w, 2 * HOUR).await;
    let f = open(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1);
    assert!(!f[0].quiet);
    assert_eq!(pushes(&w).await, 2);
}

#[tokio::test]
async fn demand_unserved_waits_for_leads_without_a_cap() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    in_review(&w, "WEB", "review").await;
    // A lead every 1 h 50 min, past three thresholds.
    for _ in 0..5 {
        lead_session_scanning(&w, 75 * MIN).await;
    }
    assert!(w.clock.now() > T0 + 9 * HOUR);
    assert!(open(&w, "demand_unserved").await.is_empty());
    assert_eq!(pushes(&w).await, 0);
}

/// Silence and lift `detector` in WEB.
async fn silence_and_lift(w: &World, detector: &str) {
    for on in [true, false] {
        w.svc
            .stuck_silence(&w.alice, "WEB", detector, on, on.then_some("a while"))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn demand_seen_again_after_a_silence_is_quiet_up_to_its_filing() {
    let w = world().await;
    silence_others(&w, "demand_unserved").await;
    let t1 = in_review(&w, "WEB", "first").await;
    w.clock.advance(HOUR);
    let t2 = in_review(&w, "WEB", "second").await;
    scans_over(&w, HOUR).await;
    let f = open(&w, "demand_unserved").await;
    assert_eq!(pushes(&w).await, 1);
    // The reason it was filed for goes, and one that began before the
    // filing is left when the silence is lifted: told of already.
    set_state(&w, &t1, TaskState::Done).await;
    w.clock.advance(HOUR);
    let t3 = in_review(&w, "WEB", "third").await;
    w.clock.advance(HOUR);
    silence_and_lift(&w, "demand_unserved").await;
    client_alive(&w).await;
    let g = scan(&w, "demand_unserved").await;
    assert_eq!(g.len(), 1);
    assert!(g[0].quiet);
    assert_ne!(g[0].id, f[0].id);
    assert_eq!(g[0].found_at, f[0].found_at);
    assert_eq!(pushes(&w).await, 1);
    // The third began after the filing and before the quiet one: pushed
    // once it is the oldest.
    set_state(&w, &t2, TaskState::Done).await;
    scans_over(&w, HOUR).await;
    assert_eq!(pushes(&w).await, 2);
    assert!(!open(&w, "demand_unserved").await[0].quiet);
    set_state(&w, &t3, TaskState::Done).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
}

#[tokio::test]
async fn demand_after_a_silence_or_leads_off_is_pushed_once_the_old_was_served() {
    for how in ["silence", "leads off"] {
        let w = world().await;
        silence_others(&w, "demand_unserved").await;
        // Ready since T0, and named by no one yet: not demand.
        let old = task(&w, "old").await;
        w.clock.advance(HOUR);
        let t = in_review(&w, "WEB", "review").await;
        scans_over(&w, 2 * HOUR).await;
        assert_eq!(pushes(&w).await, 1, "{how}");
        if how == "silence" {
            silence_and_lift(&w, "demand_unserved").await;
        } else {
            leads_enabled(&w, false).await;
            scans_over(&w, 30 * MIN).await;
            leads_enabled(&w, true).await;
        }
        // What the owner was told of is still there: quiet.
        scans_over(&w, 5 * MIN).await;
        assert!(open(&w, "demand_unserved").await[0].quiet, "{how}");
        set_state(&w, &t, TaskState::Done).await;
        scans_over(&w, 5 * MIN).await;
        assert!(open(&w, "demand_unserved").await.is_empty(), "{how}");
        // All of it was served, so an old task named now is new demand.
        lead_doc(&w, 0, &old).await;
        scans_over(&w, 2 * HOUR).await;
        let f = open(&w, "demand_unserved").await;
        assert_eq!(f.len(), 1, "{how}");
        assert!(!f[0].quiet, "{how}");
        assert_eq!(pushes(&w).await, 2, "{how}");
    }
}

#[tokio::test]
async fn a_lease_expired_but_not_swept_counts_as_the_lead_s_end() {
    // attempt_untouched: a lead claims a day after the attempt and dies.
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(24 * HOUR);
    client_alive(&w).await;
    claim_lead(&w).await;
    w.clock.advance(40 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    // demand_unserved: the same, three hours after the review began.
    let w = world().await;
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    w.clock.advance(3 * HOUR);
    client_alive(&w).await;
    claim_lead(&w).await;
    w.clock.advance(40 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
}

#[tokio::test]
async fn attempt_untouched_reads_either_order_of_release_and_record() {
    let w = world().await;
    // Recorded before the release, and untouched: found.
    let first = task(&w, "recorded first").await;
    job_run_recorded_first(&w, &first, "job-1", TaskState::Review).await;
    // Recorded first, then sent back by the shared token: touched.
    let shared = task(&w, "shared").await;
    job_run_recorded_first(&w, &shared, "job-2", TaskState::Review).await;
    set_state_as(&w, &w.pi, &shared, TaskState::Ready).await;
    // Released first (as a supervisor does), then changed by another
    // actor with update_task: touched.
    let updated = task(&w, "updated").await;
    job_run(&w, &updated, "job-3", TaskState::Review).await;
    w.svc
        .update_task(
            &w.alice,
            &updated,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.clock.advance(13 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    let tasks: Vec<_> = f.iter().filter_map(|f| f.task.clone()).collect();
    assert_eq!(tasks, [first], "{f:?}");
}

#[tokio::test]
async fn a_failed_mark_does_not_push_again() {
    let w = world().await;
    task(&w, "ready").await;
    sql(
        &w,
        "CREATE TRIGGER nomark BEFORE UPDATE OF notification_id ON stuck_findings \
         BEGIN SELECT RAISE(ABORT, 'mark'); END",
    )
    .await;
    w.clock.advance(7 * HOUR);
    for _ in 0..3 {
        assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
        w.clock.advance(5 * MIN);
    }
    assert_eq!(pushes(&w).await, 0);
    sql(&w, "DROP TRIGGER nomark").await;
    for _ in 0..3 {
        w.svc.stuck_scan(&w.cfg).await.unwrap();
        w.clock.advance(5 * MIN);
    }
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn a_project_s_first_successful_scan_files_quietly() {
    let w = cold_world().await;
    w.svc
        .create_task(
            &w.bob,
            NewTask {
                project: "OPS".into(),
                title: "ops ready".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    task(&w, "web ready").await;
    let ops: String = sqlx::query_scalar("SELECT id FROM projects WHERE key = 'OPS'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "CREATE TRIGGER boom BEFORE INSERT ON stuck_findings \
             WHEN NEW.project_id = '{ops}' BEGIN SELECT RAISE(ABORT, 'boom'); END"
        ),
    )
    .await;
    w.clock.advance(7 * HOUR);
    // A lead holds WEB's lease: ready_undemanded may not be filed now, but
    // the first scan files it quietly anyway.
    client_alive(&w).await;
    claim_lead(&w).await;
    let s = w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(s.failed, 1);
    let f = open(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert!(f[0].quiet);
    // OPS's first successful scan is the next one: quiet too.
    sql(&w, "DROP TRIGGER boom").await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    let r = w
        .svc
        .stuck_report(&w.bob, Some("OPS"), false)
        .await
        .unwrap();
    assert_eq!(r.open.len(), 1, "{r:?}");
    assert!(r.open[0].quiet);
    assert_eq!(pushes(&w).await, 0);
}

#[tokio::test]
async fn group_idle_waits_for_a_running_lead() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    create_group(&w, &t, "g19a2b3c4-200-2-0a1b2c3d", 1).await;
    client_alive(&w).await;
    claim_lead(&w).await;
    w.clock.advance(25 * MIN);
    w.svc.renew_lead(&w.lead, "WEB", None, "s1").await.unwrap();
    w.clock.advance(10 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    // The lease ends at 55 minutes; filed 30 minutes later.
    lead_lapses(&w).await;
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(18 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(MIN);
    assert_eq!(scan(&w, "group_idle").await.len(), 1);
}

#[tokio::test]
async fn group_idle_finds_a_claimed_slot_whose_task_is_unheld_12_hours() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    let g = "g19a2b3c4-200-3-0a1b2c3d";
    create_group(&w, &t, g, 1).await;
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent("19a2b3c4-200-3-0a1b2c3d")),
            Some(&GroupClaim {
                group: g.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    // The task's lease ran out 30 minutes in, and the slot was never ended.
    w.clock.advance(12 * HOUR + 29 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(2 * MIN);
    let f = scan(&w, "group_idle").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].group.as_deref(), Some(g));
}

#[tokio::test]
async fn a_push_that_was_never_queued_does_not_make_a_refiling_quiet() {
    let w = world().await;
    task(&w, "ready").await;
    sql(
        &w,
        "CREATE TRIGGER nopush BEFORE INSERT ON notifications \
         BEGIN SELECT RAISE(ABORT, 'down'); END",
    )
    .await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    // Cleared before any push was queued, then filed again.
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", true, Some("a while"))
        .await
        .unwrap();
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", false, None)
        .await
        .unwrap();
    sql(&w, "DROP TRIGGER nopush").await;
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert!(!f[0].quiet);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn a_cleared_finding_is_not_pushed() {
    let w = world().await;
    let t = task(&w, "ready").await;
    sql(
        &w,
        "CREATE TRIGGER nopush BEFORE INSERT ON notifications \
         BEGIN SELECT RAISE(ABORT, 'down'); END",
    )
    .await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    set_state(&w, &t, TaskState::Backlog).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    sql(&w, "DROP TRIGGER nopush").await;
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!(pushes(&w).await, 0);
}

#[tokio::test]
async fn claiming_and_releasing_a_ready_task_restarts_its_count() {
    let w = world().await;
    let t = task(&w, "ready").await;
    w.clock.advance(7 * HOUR);
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1);
    assert_eq!(pushes(&w).await, 1);
    w.svc.claim_task(&w.alice, &t, None, None).await.unwrap();
    w.svc
        .release_task(&w.alice, &t, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    w.clock.advance(6 * HOUR);
    let g = scan(&w, "ready_undemanded").await;
    assert_eq!(g.len(), 1);
    assert_eq!(g[0].since, T0 + 7 * HOUR);
    assert!(!g[0].quiet);
    assert_eq!(pushes(&w).await, 2);
}

#[tokio::test]
async fn the_same_since_under_another_detector_is_pushed() {
    let w = world().await;
    silence_others(&w, "ready_undemanded").await;
    w.svc
        .stuck_silence(&w.alice, "WEB", "attempt_untouched", false, None)
        .await
        .unwrap();
    let t = task(&w, "ready").await;
    w.clock.advance(7 * HOUR);
    assert_eq!(scan(&w, "ready_undemanded").await[0].since, T0);
    assert_eq!(pushes(&w).await, 1);
    // A job runs it to review; its attempt dated T0, as the ready task was.
    job_run(&w, &t, "job-1", TaskState::Review).await;
    sql(
        &w,
        &format!(
            "UPDATE attempts SET created_at = {T0} WHERE task_id = '{}'",
            task_id(&w, &t).await
        ),
    )
    .await;
    w.clock.advance(6 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].since, T0);
    assert!(!f[0].quiet);
    assert_eq!(pushes(&w).await, 2);
}

#[tokio::test]
async fn attempt_untouched_is_quiet_while_the_same_token_holds_a_second_job() {
    let w = world().await;
    let t = task(&w, "twice").await;
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-1")))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, "job-1"))
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    // The same token claims again for a second job, which runs long.
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-2")))
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "UPDATE tasks SET lease_expires_at = {} WHERE id = '{}'",
            T0 + 100 * HOUR,
            task_id(&w, &t).await
        ),
    )
    .await;
    w.clock.advance(13 * HOUR);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
}

#[tokio::test]
async fn only_the_job_s_own_release_ends_its_own_events() {
    let w = world().await;
    let t = task(&w, "worked").await;
    let tid = task_id(&w, &t).await;
    let acme = customer_id(&w, "acme").await;
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-1")))
        .await
        .unwrap();
    // Another actor's release while the job runs does not end the job's
    // own events; the job's progress after its attempt is still its own.
    sql(
        &w,
        &format!(
            "INSERT INTO events (at, actor_id, customer_id, task_id, kind, data) \
             VALUES ({T0}, '{}', '{acme}', '{tid}', 'task_released', '{{}}')",
            w.alice.id
        ),
    )
    .await;
    w.svc
        .record_attempt(&w.pi, &attempt(&t, "job-1"))
        .await
        .unwrap();
    sql(
        &w,
        &format!(
            "INSERT INTO events (at, actor_id, customer_id, task_id, kind, data) \
             VALUES ({T0}, '{}', '{acme}', '{tid}', 'progress_logged', '{{}}')",
            w.pi.id
        ),
    )
    .await;
    w.clock.advance(13 * HOUR);
    assert_eq!(scan(&w, "attempt_untouched").await.len(), 1);
}

/// An event of `actor` on `t` now, written as SQL.
async fn event(w: &World, t: &str, actor: &Actor, kind: &str) {
    let (tid, acme) = (task_id(w, t).await, customer_id(w, "acme").await);
    sql(
        w,
        &format!(
            "INSERT INTO events (at, actor_id, customer_id, task_id, kind, data) \
             VALUES ({}, '{}', '{acme}', '{tid}', '{kind}', '{{}}')",
            w.clock.now(),
            actor.id
        ),
    )
    .await;
}

#[tokio::test]
async fn an_earlier_job_s_release_does_not_end_the_next_job_s_events() {
    let w = world().await;
    let t = task(&w, "twice").await;
    // Job 1 by the token claims, records and releases.
    job_run_recorded_first(&w, &t, "job-1", TaskState::Ready).await;
    w.clock.advance(MIN);
    // Job 2, the same token, records its attempt, logs progress and lapses.
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-2")))
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.pi, &attempt(&t, "job-2"))
        .await
        .unwrap();
    w.svc.log_progress(&w.pi, &t, "wrapping up").await.unwrap();
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    w.clock.advance(12 * HOUR);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1, "job 2's progress is not a touch");
    assert_eq!(f[0].since, T0 + MIN);
}

#[tokio::test]
async fn only_the_job_s_own_claim_starts_its_own_events() {
    let w = world().await;
    let t = task(&w, "worked").await;
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-1")))
        .await
        .unwrap();
    release(&w, &t, "job-1", TaskState::Review).await;
    // Another actor's claim between the job's release and its record does
    // not move the job's start past that release.
    event(&w, &t, &w.alice, "task_claimed").await;
    w.svc
        .record_attempt(&w.pi, &attempt(&t, "job-1"))
        .await
        .unwrap();
    // So a send-back with the job's token is a touch.
    set_state_as(&w, &w.pi, &t, TaskState::Ready).await;
    w.clock.advance(13 * HOUR);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
}

#[tokio::test]
async fn a_claim_after_the_attempt_is_not_the_job_s() {
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    // A lead that shares the token claims the task, writes a handoff and
    // releases it: a touch, and its release ends nothing of the job's.
    w.clock.advance(MIN);
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("lead")))
        .await
        .unwrap();
    release(&w, &t, "lead", TaskState::Review).await;
    w.clock.advance(13 * HOUR);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
}

#[tokio::test]
async fn a_topic_lead_s_lease_holds_nothing_back() {
    let w = world().await;
    silence_others(&w, "attempt_untouched").await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(12 * HOUR - MIN);
    client_alive(&w).await;
    w.svc
        .claim_lead(
            &w.lead,
            "WEB",
            &NewLeadClaim {
                session: "s1".into(),
                client: Some("client-1".into()),
                scope: Some("memory".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.clock.advance(MIN);
    assert_eq!(scan(&w, "attempt_untouched").await.len(), 1);
    assert_eq!(pushes(&w).await, 1);
}

#[tokio::test]
async fn group_idle_waits_for_leads_three_thresholds_at_most() {
    let w = world().await;
    silence_others(&w, "group_idle").await;
    stuck_shape(&w, "group_idle").await;
    // A lead every 45 minutes, so none is ever 30 minutes gone.
    lead_session_scanning(&w, 10 * MIN).await;
    assert!(open(&w, "group_idle").await.is_empty());
    lead_session_scanning(&w, 10 * MIN).await;
    let f = open(&w, "group_idle").await;
    assert_eq!(f.len(), 1);
    assert_eq!(f[0].found_at, T0 + 90 * MIN);
}

#[tokio::test]
async fn an_attempt_with_no_event_is_placed_by_its_time() {
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    sql(&w, "DELETE FROM events WHERE kind = 'attempt_recorded'").await;
    w.clock.advance(13 * HOUR);
    assert_eq!(scan(&w, "attempt_untouched").await.len(), 1);
}

#[test]
fn thresholds_come_from_config() {
    let c = StuckConfig::with_overrides(&["attempt_untouched=10".into()]).unwrap();
    assert_eq!(c.minutes("attempt_untouched"), 10);
    assert_eq!(c.minutes("group_idle"), 30);
    assert_eq!(StuckConfig::default().minutes("demand_unserved"), 120);
    assert_eq!(StuckConfig::default().minutes("attempt_untouched"), 720);
}

#[tokio::test]
async fn a_configured_threshold_is_used() {
    let mut w = world().await;
    w.cfg = StuckConfig::with_overrides(&["ready_undemanded=30".into()]).unwrap();
    task(&w, "ready").await;
    w.clock.advance(30 * MIN);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
}

/// The MCP tools and the HTTP route, through a real server.
mod http {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientConfig};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use serde_json::{Value, json};

    use autobahn_server::api;
    use autobahn_server::service::Service;

    #[tokio::test]
    async fn stuck_over_mcp_and_http() {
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
        svc.create_project(&alice, "acme", "WEB", "Web", "", None)
            .await
            .unwrap();
        let (_, tok) = svc.create_token("alice", None, "").await.unwrap();
        svc.stuck_scan(&Default::default()).await.unwrap();

        let cfg = StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(tok.clone());
        let conn = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .unwrap();
        let call = |name: &'static str, args: Value| {
            let conn = &conn;
            async move {
                conn.call_tool(
                    CallToolRequestParams::new(name)
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await
                .unwrap()
            }
        };
        let r = call(
            "stuck_silence",
            json!({ "project": "WEB", "detector": "group_idle", "silenced": true,
                    "reason": "parked" }),
        )
        .await;
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        let r = call("stuck_findings", json!({ "project": "WEB" })).await;
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        let v = r.structured_content.unwrap();
        assert_eq!(v["last_scan"]["open"], 0);
        assert_eq!(v["last_scan"]["projects"], Value::Null);
        assert_eq!(v["silenced"][0]["detector"], "group_idle");

        let resp = reqwest::Client::new()
            .get(format!("{base}/api/stuck?project=WEB"))
            .bearer_auth(&tok)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Value = resp.json().await.unwrap();
        assert_eq!(body["silenced"][0]["reason"], "parked");
        assert!(body["open"].as_array().unwrap().is_empty());
    }
}
