//! The stuck-state scan (AB-4879): each detector sees the stuck shape it is
//! built for and stays quiet on the healthy shape next to it; findings clear
//! when the shape goes; a silenced detector is honored; every filing records
//! an event naming its detector, and none is written to a held task.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, NewAttempt, NewHandoff, NewReview,
    TaskState, Verdict,
};
use autobahn_server::service::clients::NewClientRegistration;
use autobahn_server::service::leads::NewLeadClaim;
use autobahn_server::service::stuck::{StuckConfig, StuckFinding, format_report};
use autobahn_server::service::{ActorSettings, DocScope, NewGroup, NewTask, Service, TaskPatch};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;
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

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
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

/// Register (or re-register) client-1, leading WEB: alive for 5 minutes.
async fn client_alive(w: &World) {
    w.svc
        .register_client(
            &w.lead,
            "client-1",
            &NewClientRegistration {
                display: "mac".into(),
                version: "0.1.36".into(),
                lead_projects: vec!["WEB".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

async fn task(w: &World, title: &str) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn set_state(w: &World, r: &str, state: TaskState) {
    w.svc
        .update_task(
            &w.alice,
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

/// Run a scan and return the open findings of `detector` in WEB.
async fn scan(w: &World, detector: &str) -> Vec<StuckFinding> {
    w.svc.stuck_scan(&w.cfg).await.unwrap();
    open(w, detector).await
}

async fn open(w: &World, detector: &str) -> Vec<StuckFinding> {
    w.svc
        .stuck_report(&w.alice, Some("WEB"), false)
        .await
        .unwrap()
        .open
        .into_iter()
        .filter(|f| f.detector == detector)
        .collect()
}

/// The (kind, task id or none, data) of every stuck_* event, oldest first.
async fn stuck_events(w: &World) -> Vec<(String, Option<String>, serde_json::Value)> {
    let rows: Vec<(String, Option<String>, String)> = sqlx::query_as(
        "SELECT kind, task_id, data FROM events WHERE kind LIKE 'stuck%' ORDER BY id",
    )
    .fetch_all(w.svc.pool())
    .await
    .unwrap();
    rows.into_iter()
        .map(|(k, t, d)| (k, t, serde_json::from_str(&d).unwrap()))
        .collect()
}

async fn task_id(w: &World, r: &str) -> String {
    let n: i64 = r.rsplit_once('-').unwrap().1.parse().unwrap();
    sqlx::query_scalar("SELECT id FROM tasks WHERE number = ?")
        .bind(n)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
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

/// A job's run of `t`: claim, attempt, release to `to`. Returns the
/// attempt id.
async fn job_run(w: &World, t: &str, job: &str, to: TaskState) -> String {
    w.svc
        .claim_task(&w.pi, t, None, Some(&agent(job)))
        .await
        .unwrap();
    let a = w.svc.record_attempt(&w.pi, &attempt(t, job)).await.unwrap();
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
    a.id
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

// ---- demand_unserved ------------------------------------------------------

#[tokio::test]
async fn demand_unserved_files_demand_no_lead_has_acted_on_for_an_hour() {
    let w = world().await;
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    w.clock.advance(59 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    w.clock.advance(MIN);
    client_alive(&w).await;
    let f = scan(&w, "demand_unserved").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].since, T0);
    assert!(f[0].text.contains(&format!("review {t}")), "{}", f[0].text);
    // A second scan keeps the one finding and files nothing new.
    w.clock.advance(MIN);
    client_alive(&w).await;
    assert_eq!(scan(&w, "demand_unserved").await[0].id, f[0].id);
    let ev = stuck_events(&w).await;
    assert_eq!(ev.len(), 1, "{ev:?}");
    assert_eq!(ev[0].0, "stuck_found");
    assert_eq!(ev[0].2["detector"], "demand_unserved");
    assert_eq!(ev[0].2["action"], "filed");
    // One notification for the project.
    let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM notifications WHERE kind = 'lead_alert'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 1);

    // The review done: the shape is gone and the finding clears.
    set_state(&w, &t, TaskState::Done).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    let ev = stuck_events(&w).await;
    assert_eq!(ev.last().unwrap().0, "stuck_cleared");
    assert_eq!(ev.last().unwrap().2["reason"], "resolved");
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
    w.clock.advance(2 * 60 * MIN);
    assert!(scan(&w, "demand_unserved").await.is_empty());
    // A lead holds the lease.
    client_alive(&w).await;
    claim_lead(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    // The lead's lease lapses: an hour from its end, not from the reason.
    w.clock.advance(30 * MIN);
    w.svc.sweep_expired_lead_leases().await.unwrap();
    w.clock.advance(59 * MIN);
    client_alive(&w).await;
    assert!(scan(&w, "demand_unserved").await.is_empty());
    w.clock.advance(60 * MIN);
    client_alive(&w).await;
    assert_eq!(scan(&w, "demand_unserved").await.len(), 1);
}

// ---- ready_undemanded -----------------------------------------------------

#[tokio::test]
async fn ready_undemanded_files_ready_work_no_demand_reports() {
    let w = world().await;
    let t = task(&w, "ready, named nowhere").await;
    w.clock.advance(359 * MIN);
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    w.clock.advance(MIN);
    let f = scan(&w, "ready_undemanded").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].task.as_deref(), Some(t.as_str()));
    assert_eq!(f[0].since, T0);
    // The event is on the task: no one holds it.
    let ev = stuck_events(&w).await;
    assert_eq!(ev[0].1.as_deref(), Some(task_id(&w, &t).await.as_str()));
    assert_eq!(ev[0].2["detector"], "ready_undemanded");

    // Moving it to backlog resolves it.
    set_state(&w, &t, TaskState::Backlog).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty());
}

#[tokio::test]
async fn ready_undemanded_is_quiet_with_demand_a_lead_or_leads_off() {
    let w = world().await;
    let t = task(&w, "named").await;
    // Named in Next dispatches: demand reports it.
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
    w.clock.advance(7 * 60 * MIN);
    assert!(scan(&w, "ready_undemanded").await.is_empty());
    // A task under a live lease is not ready work waiting.
    let other = task(&w, "other").await;
    w.clock.advance(7 * 60 * MIN);
    client_alive(&w).await;
    claim_lead(&w).await;
    assert!(scan(&w, "ready_undemanded").await.is_empty(), "{other}");
    // Leads off for the project: no lead detector runs there.
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&autobahn_server::service::clients::LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    assert!(scan(&w, "ready_undemanded").await.is_empty());
}

// ---- attempt_untouched ----------------------------------------------------

#[tokio::test]
async fn attempt_untouched_files_a_finished_job_nobody_reviewed() {
    let w = world().await;
    let t = task(&w, "worked").await;
    job_run(&w, &t, "job-1", TaskState::Review).await;
    w.clock.advance(179 * MIN);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    w.clock.advance(MIN);
    let f = scan(&w, "attempt_untouched").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].task.as_deref(), Some(t.as_str()));

    // A new job claims the task: the finding clears, and the clearing event
    // is not written to the held task.
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-2")))
        .await
        .unwrap();
    assert!(scan(&w, "attempt_untouched").await.is_empty());
    let ev = stuck_events(&w).await;
    let cleared: Vec<_> = ev
        .iter()
        .filter(|e| e.0 == "stuck_cleared" && e.2["detector"] == "attempt_untouched")
        .collect();
    assert_eq!(cleared.len(), 1, "{ev:?}");
    assert_eq!(cleared[0].1, None);
}

#[tokio::test]
async fn attempt_untouched_is_quiet_once_reviewed_or_touched() {
    let w = world().await;
    let reviewed = task(&w, "reviewed").await;
    let a = job_run(&w, &reviewed, "job-1", TaskState::Review).await;
    w.svc
        .review_attempt(
            &w.lead,
            &reviewed,
            &a,
            &NewReview {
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
            },
        )
        .await
        .unwrap();
    // Sent back by the lead without a review: another actor touched it.
    let touched = task(&w, "touched").await;
    job_run(&w, &touched, "job-2", TaskState::Review).await;
    set_state(&w, &touched, TaskState::Ready).await;
    // Blocked on purpose.
    let blocked = task(&w, "blocked").await;
    job_run(&w, &blocked, "job-3", TaskState::Blocked).await;
    w.clock.advance(10 * 60 * MIN);
    assert!(scan(&w, "attempt_untouched").await.is_empty());
}

// ---- group_idle -----------------------------------------------------------

async fn create_group(w: &World, t: &str, g: &str) {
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
                workers: vec!["pi".into()],
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn group_idle_files_an_open_group_with_no_job_and_no_activity() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    create_group(&w, &t, "g19a2b3c4-100-1-0a1b2c3d").await;
    w.clock.advance(29 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
    w.clock.advance(MIN);
    let f = scan(&w, "group_idle").await;
    assert_eq!(f.len(), 1, "{f:?}");
    assert_eq!(f[0].group.as_deref(), Some("g19a2b3c4-100-1-0a1b2c3d"));
    // The scan's own event on the task does not count as activity.
    w.clock.advance(MIN);
    assert_eq!(scan(&w, "group_idle").await.len(), 1);
}

#[tokio::test]
async fn group_idle_is_quiet_while_a_slot_runs() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    let g = "g19a2b3c4-100-2-0a1b2c3d";
    create_group(&w, &t, g).await;
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent("19a2b3c4-100-2-0a1b2c3d")),
            Some(&autobahn_server::service::GroupClaim {
                group: g.into(),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    w.clock.advance(20 * MIN);
    w.svc.log_progress(&w.pi, &t, "working").await.unwrap();
    w.clock.advance(20 * MIN);
    assert!(scan(&w, "group_idle").await.is_empty());
}

// ---- silencing, the report, visibility ------------------------------------

#[tokio::test]
async fn a_silenced_detector_is_honored_per_project() {
    let w = world().await;
    let t = task(&w, "parked").await;
    w.clock.advance(7 * 60 * MIN);
    assert_eq!(scan(&w, "ready_undemanded").await.len(), 1);
    // Silencing needs a reason, and clears the open finding at once.
    assert!(matches!(
        w.svc
            .stuck_silence(&w.alice, "WEB", "ready_undemanded", true, None)
            .await,
        Err(Error::Invalid(_))
    ));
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
    w.clock.advance(60 * MIN);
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
    w.clock.advance(3 * 60 * MIN);
    assert_eq!(scan(&w, "attempt_untouched").await.len(), 1);
    // Lifting the silence brings it back.
    set_state(&w, &t, TaskState::Ready).await;
    let other = task(&w, "another").await;
    w.svc
        .stuck_silence(&w.alice, "WEB", "ready_undemanded", false, None)
        .await
        .unwrap();
    w.clock.advance(7 * 60 * MIN);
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
async fn a_held_actor_cannot_silence() {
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
}

#[tokio::test]
async fn the_report_shows_the_last_scan_to_those_who_see_the_project() {
    let w = world().await;
    let r = w.svc.stuck_report(&w.alice, None, false).await.unwrap();
    assert!(r.last_scan.is_none());
    assert!(format_report(&r).contains("no stuck scan has run"));
    task(&w, "ready").await;
    w.clock.advance(7 * 60 * MIN);
    let s = w.svc.stuck_scan(&w.cfg).await.unwrap();
    assert_eq!((s.projects, s.raised, s.open), (2, 1, 1));
    let r = w.svc.stuck_report(&w.alice, None, false).await.unwrap();
    let last = r.last_scan.as_ref().unwrap();
    assert_eq!((last.projects, last.raised, last.open), (2, 1, 1));
    assert_eq!(r.open.len(), 1);
    let text = format_report(&r);
    assert!(text.contains("WEB ready_undemanded"), "{text}");
    // bob sees the scan but not WEB's findings, and cannot name WEB.
    let r = w.svc.stuck_report(&w.bob, None, false).await.unwrap();
    assert!(r.last_scan.is_some() && r.open.is_empty());
    assert!(
        w.svc
            .stuck_report(&w.bob, Some("WEB"), false)
            .await
            .is_err()
    );
    // The admin report sees all.
    assert_eq!(
        w.svc
            .stuck_report_admin(None, false)
            .await
            .unwrap()
            .open
            .len(),
        1
    );
}

#[tokio::test]
async fn a_paused_project_has_its_findings_cleared() {
    let w = world().await;
    task(&w, "ready").await;
    w.clock.advance(7 * 60 * MIN);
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
}

#[test]
fn thresholds_come_from_config() {
    let c = StuckConfig::with_overrides(&["attempt_untouched=10".into()]).unwrap();
    assert_eq!(c.minutes("attempt_untouched"), 10);
    assert_eq!(c.minutes("group_idle"), 30);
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
        assert_eq!(v["last_scan"]["projects"], 1);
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
