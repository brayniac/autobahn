//! `lead_demand` (AB-2511): whether a project needs a lead, the reasons
//! with their since, the signals that are not reasons, visibility, and the
//! lead lease and last release.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, NewAttempt, NewHandoff, TaskState,
};
use autobahn_server::service::clients::NewClientRegistration;
use autobahn_server::service::lead_demand::{
    DemandReason, FinishedExperiment, LeadDemand, LeadDemandQuery,
};
use autobahn_server::service::leads::{NewLeadClaim, NewLeadRelease};
use autobahn_server::service::{
    ActorSettings, DocScope, GroupClaim, NewGroup, NewTask, Service, TaskPatch,
};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;
const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";
const EXP_A: &str = "01a251ef-0000-7000-8000-000000000001";
const EXP_B: &str = "01a251f1-0000-7000-8000-000000000002";

struct World {
    svc: Service,
    clock: Clock,
    /// A person, member of acme (project WEB).
    alice: Actor,
    /// alice's lead agent.
    lead: Actor,
    /// alice's worker agent.
    pi: Actor,
    /// A held actor that files research flags.
    papers: Actor,
    /// Member of globex only (project OPS).
    bob: Actor,
}

/// Register `id` as `actor`'s client, leading WEB, so a claim naming it
/// passes the capability check (AB-2531).
async fn register(svc: &Service, actor: &Actor, id: &str) {
    svc.register_client(
        actor,
        id,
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
    svc.create_token_with(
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
    let (papers, _) = svc
        .set_actor_files_flags("alice", Some("papers"), true)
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
    register(&svc, &lead, "client-1").await;
    World {
        svc,
        clock,
        alice,
        lead,
        pi,
        papers,
        bob,
    }
}

async fn task_with(w: &World, title: &str, labels: &[&str]) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn task(w: &World, title: &str) -> String {
    task_with(w, title, &[]).await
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

async fn demand_with(w: &World, q: &LeadDemandQuery) -> LeadDemand {
    w.svc.lead_demand(&w.lead, "WEB", q).await.unwrap()
}

async fn demand(w: &World) -> LeadDemand {
    demand_with(w, &LeadDemandQuery::default()).await
}

/// The reasons of `kind`, as (task, since).
fn of(d: &LeadDemand, kind: &str) -> Vec<(String, i64)> {
    d.reasons
        .iter()
        .filter(|r| r.kind == kind)
        .map(|r| (r.task.clone(), r.since))
        .collect()
}

fn agent(session: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(session.into()),
        machine: None,
    }
}

fn handoff(session: &str, body: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/{session}")),
            commit: "abcdef1".into(),
        }),
        agent: Some(agent(session)),
    }
}

async fn write_doc(w: &World, path: &str, body: &str) {
    w.svc
        .write_doc(
            &w.lead,
            &DocScope {
                customer: None,
                project: Some("WEB".into()),
            },
            path,
            "Lead handoff",
            body,
            "",
            None,
        )
        .await
        .unwrap();
}

// ---- nothing waiting, and the signals that are not demand -----------------

#[tokio::test]
async fn the_excluded_signals_do_not_set_needed() {
    let w = world().await;
    let d = demand(&w).await;
    assert_eq!(d.project, "WEB");
    assert!(!d.needed);
    assert!(d.reasons.is_empty());
    assert_eq!(d.oldest_since, None);
    assert!(d.lead_lease.is_none() && d.last_release.is_none());

    // A running job: the worker holds the task.
    let running = task(&w, "running").await;
    w.svc
        .claim_task(&w.pi, &running, None, Some(&agent("job-1")))
        .await
        .unwrap();
    // A blocked task that is not an experiment, and one labelled experiment
    // with no park lines.
    let blocked = task(&w, "blocked").await;
    set_state(&w, &blocked, TaskState::Blocked).await;
    let exp = task_with(&w, "experiment, not parked", &["experiment"]).await;
    set_state(&w, &exp, TaskState::Blocked).await;
    // An open owner question: a needs-owner task, and a handoff with open
    // questions.
    let owner = task_with(&w, "owner decides", &["needs-owner"]).await;
    w.svc.claim_task(&w.lead, &owner, None, None).await.unwrap();
    w.svc
        .release_task(
            &w.lead,
            &owner,
            None,
            None,
            Some(&handoff(
                "lead-1",
                "## Open questions\nWhich of (a) or (b)?",
            )),
            false,
        )
        .await
        .unwrap();
    // A ready task no lead handoff names.
    task(&w, "ready, not named").await;
    // A research flag, without research_inbox.
    flag(&w).await;
    // A running attempt group.
    let grouped = task(&w, "grouped").await;
    create_group(&w, &grouped, 1).await;

    let d = demand(&w).await;
    assert!(!d.needed, "{:?}", d.reasons);
    assert_eq!(d.oldest_since, None);
}

// ---- review ---------------------------------------------------------------

#[tokio::test]
async fn review_counts_a_task_no_one_holds() {
    let w = world().await;
    let t = task(&w, "to review").await;
    w.clock.advance(3 * MIN);
    set_state(&w, &t, TaskState::Review).await;
    w.clock.advance(MIN);
    let d = demand(&w).await;
    assert!(d.needed);
    assert_eq!(of(&d, "review"), [(t.clone(), T0 + 3 * MIN)]);
    assert_eq!(d.oldest_since, Some(T0 + 3 * MIN));
    let r = &d.reasons[0];
    assert!(r.group.is_none());

    // A task in review under a live lease. Every claim moves a review task
    // to in_progress, so the API never leaves one; set the lease directly
    // to check the condition.
    let held = task(&w, "held in review").await;
    set_state(&w, &held, TaskState::Review).await;
    sqlx::query(
        "UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ? \
         WHERE number = ? AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .bind(&w.lead.id)
    .bind(w.clock.now() + MIN)
    .bind(held.trim_start_matches("WEB-").parse::<i64>().unwrap())
    .execute(w.svc.pool())
    .await
    .unwrap();
    assert_eq!(of(&demand(&w).await, "review"), [(t.clone(), T0 + 3 * MIN)]);
    w.clock.advance(MIN);
    assert_eq!(of(&demand(&w).await, "review").len(), 2);
    set_state(&w, &held, TaskState::Done).await;

    // A reviewer's claim takes it off; the lapsed claim puts it back.
    w.svc.claim_task(&w.lead, &t, None, None).await.unwrap();
    assert!(!demand(&w).await.needed);
    w.clock.advance(31 * MIN);
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(of(&demand(&w).await, "review").len(), 1);
}

// ---- group_decision -------------------------------------------------------

fn gid(n: u32) -> String {
    format!("g19a2b3c4-100-{n}-0a1b2c3d")
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

async fn create_group(w: &World, t: &str, n: u32) {
    w.svc
        .create_group(
            &w.lead,
            &NewGroup {
                task: t.into(),
                group: gid(n),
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

/// Group `n` of `t` with one slot, run to the end: returns the attempt id.
async fn finished_group(w: &World, t: &str, n: u32) -> String {
    create_group(w, t, n).await;
    w.svc
        .claim_task_in(
            &w.pi,
            t,
            None,
            Some(&agent(&job(n))),
            Some(&GroupClaim {
                group: gid(n),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    let a = w
        .svc
        .record_attempt(&w.pi, &attempt(t, &job(n)))
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(n), "## Done\nwork")),
            false,
            Some(&job(n)),
            None,
        )
        .await
        .unwrap();
    a.id
}

/// select_attempt's row, inserted directly as groups.rs's tests do.
async fn select(w: &World, n: u32, chosen: Option<&str>) {
    sqlx::query(
        "INSERT INTO group_selections (id, group_id, actor_id, chosen_attempt_id, ranking, \
         reason, created_at) VALUES (?, ?, ?, ?, '[]', 'why', ?)",
    )
    .bind(format!("sel-{n}-{}", w.clock.now()))
    .bind(gid(n))
    .bind(&w.lead.id)
    .bind(chosen)
    .bind(w.clock.now())
    .execute(w.svc.pool())
    .await
    .unwrap();
}

fn groups(d: &LeadDemand) -> Vec<(String, Option<String>, i64)> {
    d.reasons
        .iter()
        .filter(|r| r.kind == "group_decision")
        .map(|r| (r.task.clone(), r.group.clone(), r.since))
        .collect()
}

#[tokio::test]
async fn group_decision_waits_for_a_selection_and_its_merge() {
    let w = world().await;
    let t = task(&w, "grouped").await;
    create_group(&w, &t, 1).await;
    // While the slot is planned the group runs: no decision yet.
    assert!(groups(&demand(&w).await).is_empty());
    w.clock.advance(MIN);
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent(&job(1))),
            Some(&GroupClaim {
                group: gid(1),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    assert!(groups(&demand(&w).await).is_empty());
    w.clock.advance(MIN);
    let a = w
        .svc
        .record_attempt(&w.pi, &attempt(&t, &job(1)))
        .await
        .unwrap();
    // Every slot ended, but the job still holds the task.
    assert!(groups(&demand(&w).await).is_empty());
    w.clock.advance(MIN);
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            Some(&handoff(&job(1), "## Done\nwork")),
            false,
            Some(&job(1)),
            None,
        )
        .await
        .unwrap();
    // Finished with no selection: since the slot ended (the attempt).
    let d = demand(&w).await;
    assert_eq!(groups(&d), [(t.clone(), Some(gid(1)), T0 + 2 * MIN)]);
    // The task is in review too; review sorts first.
    assert_eq!(d.reasons[0].kind, "review");

    // A selection of an attempt: since the selection, until the task is done.
    w.clock.advance(5 * MIN);
    select(&w, 1, Some(&a.id)).await;
    assert_eq!(
        groups(&demand(&w).await),
        [(t.clone(), Some(gid(1)), T0 + 8 * MIN)]
    );
    set_state(&w, &t, TaskState::Done).await;
    assert!(!demand(&w).await.needed);
}

#[tokio::test]
async fn a_selection_of_none_or_a_newer_group_ends_the_decision() {
    let w = world().await;
    let t = task(&w, "none fit").await;
    finished_group(&w, &t, 1).await;
    assert_eq!(groups(&demand(&w).await).len(), 1);
    select(&w, 1, None).await;
    assert!(groups(&demand(&w).await).is_empty());

    // An older finished group with no selection does not count beside a
    // newer one.
    let t2 = task(&w, "rerun").await;
    finished_group(&w, &t2, 2).await;
    w.clock.advance(MIN);
    create_group(&w, &t2, 3).await;
    assert!(groups(&demand(&w).await).is_empty());
}

// ---- ready_dispatch -------------------------------------------------------

#[tokio::test]
async fn ready_dispatch_reads_the_newest_lead_handoff() {
    let w = world().await;
    let named = task(&w, "named").await; // WEB-1
    let in_review = task(&w, "in review").await; // WEB-2
    set_state(&w, &in_review, TaskState::Review).await;
    let unnamed = task(&w, "not named").await; // WEB-3
    // A proposed task: filed by a held actor, not yet accepted.
    let held_task = w
        .svc
        .create_task(
            &w.papers,
            NewTask {
                project: "WEB".into(),
                title: "held".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(held_task.proposed);
    let held = held_task.reference;
    let grouped = task(&w, "grouped").await;
    create_group(&w, &grouped, 1).await;

    // An older handoff names WEB-3; the newer one does not.
    w.clock.advance(MIN);
    write_doc(
        &w,
        "handoffs/lead-2026-12-24",
        &format!("# Lead handoff\n\n## Next dispatches, in order\n1. {unnamed} to pi\n"),
    )
    .await;
    w.clock.advance(MIN);
    let body = format!(
        "# Lead handoff 2026-12-25\n\n## Running jobs\n- {unnamed} is not a dispatch\n\n\
         ## Next dispatches, in order\n1. {named} to pi: next.\n2. {in_review}, {held}, \
         {grouped} and OPS-1.\n3. {named} again; WEB-99 does not exist.\n\n\
         ## How the lead works here\n- {unnamed}\n"
    );
    write_doc(&w, "handoffs/lead-2026-12-25", &body).await;
    // A topic lead's handoff is not the unscoped lead's.
    w.clock.advance(MIN);
    write_doc(
        &w,
        "handoffs/lead-2026-12-26-memory",
        &format!("## Next dispatches\n1. {unnamed}\n"),
    )
    .await;

    let d = demand(&w).await;
    assert_eq!(of(&d, "ready_dispatch"), [(named.clone(), T0 + 2 * MIN)]);
    assert!(d.needed);

    // since is the later of the doc and the task's last update.
    w.clock.advance(MIN);
    w.svc
        .update_task(
            &w.alice,
            &named,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        of(&demand(&w).await, "ready_dispatch"),
        [(named.clone(), T0 + 4 * MIN)]
    );
    // A dispatched job holds it: no longer demand. (WEB-2 in review is.)
    w.svc
        .claim_task(&w.pi, &named, None, Some(&agent("job-9")))
        .await
        .unwrap();
    let d = demand(&w).await;
    assert!(of(&d, "ready_dispatch").is_empty());
    assert_eq!(of(&d, "review").len(), 1);

    // A new version of the handoff naming WEB-3 counts from its write.
    w.clock.advance(MIN);
    write_doc(
        &w,
        "handoffs/lead-2026-12-25",
        &format!("## Next dispatches\n- {unnamed}\n"),
    )
    .await;
    let d = demand(&w).await;
    assert_eq!(of(&d, "ready_dispatch"), [(unnamed.clone(), T0 + 5 * MIN)]);
}

#[tokio::test]
async fn ready_dispatch_dates_from_the_end_of_an_abandoned_group() {
    // AB-4462: abandoning a group before any slot was claimed leaves the
    // task's updated_at alone. Dating a named task from the doc and that
    // alone gave a time before a lead's clean end, which the client
    // filters out, so no lead started for the task the group left ready.
    let w = world().await;
    let t = task(&w, "named, grouped then abandoned").await;
    write_doc(
        &w,
        "handoffs/lead-2026-12-25",
        &format!("## Next dispatches\n1. {t}\n"),
    )
    .await;
    create_group(&w, &t, 1).await;
    // In a running group: not demand.
    assert!(of(&demand(&w).await, "ready_dispatch").is_empty());
    w.clock.advance(30 * MIN);
    w.svc
        .abandon_group(&w.lead, &gid(1), "wrong base")
        .await
        .unwrap();
    assert_eq!(
        w.svc.get_task(&w.alice, &t).await.unwrap().task.updated_at,
        T0,
        "abandon_now leaves the task's updated_at"
    );
    assert_eq!(
        of(&demand(&w).await, "ready_dispatch"),
        [(t.clone(), T0 + 30 * MIN)]
    );
    // Of several groups, the newest end counts.
    create_group(&w, &t, 2).await;
    w.clock.advance(MIN);
    w.svc
        .abandon_group(&w.lead, &gid(2), "wrong base again")
        .await
        .unwrap();
    assert_eq!(
        of(&demand(&w).await, "ready_dispatch"),
        [(t.clone(), T0 + 31 * MIN)]
    );
    // A newer doc version dates it instead.
    w.clock.advance(MIN);
    write_doc(
        &w,
        "handoffs/lead-2026-12-25",
        &format!("## Next dispatches\n- {t}\n"),
    )
    .await;
    assert_eq!(
        of(&demand(&w).await, "ready_dispatch"),
        [(t, T0 + 32 * MIN)]
    );
}

// ---- ready_aged -----------------------------------------------------------

fn aged(m: u32) -> LeadDemandQuery {
    LeadDemandQuery {
        ready_aged_minutes: Some(m),
        ..Default::default()
    }
}

#[tokio::test]
async fn ready_aged_counts_a_ready_task_past_the_threshold() {
    let w = world().await;
    let t = task(&w, "filed outside a lead").await;
    // Younger than the threshold: not yet demand.
    w.clock.advance(44 * MIN);
    assert!(of(&demand_with(&w, &aged(45)).await, "ready_aged").is_empty());
    // At the threshold: demand, since the update plus the threshold.
    w.clock.advance(MIN);
    let d = demand_with(&w, &aged(45)).await;
    assert_eq!(of(&d, "ready_aged"), [(t.clone(), T0 + 45 * MIN)]);
    assert!(d.needed);
    assert_eq!(d.oldest_since, Some(T0 + 45 * MIN));
    // The threshold is the caller's.
    assert_eq!(
        of(&demand_with(&w, &aged(30)).await, "ready_aged"),
        [(t.clone(), T0 + 30 * MIN)]
    );
    assert!(of(&demand_with(&w, &aged(60)).await, "ready_aged").is_empty());
    // An update restarts the clock.
    w.svc
        .update_task(
            &w.alice,
            &t,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(of(&demand_with(&w, &aged(45)).await, "ready_aged").is_empty());
}

#[tokio::test]
async fn ready_aged_is_opt_in() {
    let w = world().await;
    task(&w, "old ready task").await;
    w.clock.advance(24 * 60 * MIN);
    // Without ready_aged_minutes a plain ready task is no demand.
    let d = demand(&w).await;
    assert!(!d.needed, "{:?}", d.reasons);
    assert!(d.reasons.is_empty());
    assert_eq!(of(&demand_with(&w, &aged(45)).await, "ready_aged").len(), 1);
    // Out of range is refused.
    for m in [0, 30 * 24 * 60 + 1] {
        let e = w
            .svc
            .lead_demand(&w.lead, "WEB", &aged(m))
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e:?}");
    }
}

#[tokio::test]
async fn ready_aged_skips_proposed_leased_grouped_and_other_states() {
    let w = world().await;
    // Proposed: a research flag, and a plain task from a held actor.
    let f = flag(&w).await;
    let proposed = w
        .svc
        .create_task(
            &w.papers,
            NewTask {
                project: "WEB".into(),
                title: "proposed".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(proposed.proposed);
    // A proposed task is created in backlog, and update_task refuses to
    // move it out; set both to ready directly so the proposed check, not
    // the state, is what leaves them out.
    sqlx::query(
        "UPDATE tasks SET state = 'ready' WHERE proposed = 1 \
         AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .execute(w.svc.pool())
    .await
    .unwrap();
    for r in [&f, &proposed.reference] {
        let t = w.svc.get_task(&w.alice, r).await.unwrap().task;
        assert!(t.proposed && t.state == "ready", "{r}");
    }
    // Held by a lease.
    let leased = task(&w, "leased").await;
    // In a running attempt group.
    let grouped = task(&w, "grouped").await;
    create_group(&w, &grouped, 1).await;
    // Not ready.
    let blocked = task(&w, "blocked").await;
    set_state(&w, &blocked, TaskState::Blocked).await;
    let backlog = task(&w, "backlog").await;
    set_state(&w, &backlog, TaskState::Backlog).await;
    // The one that counts.
    let plain = task(&w, "plain").await;
    w.clock.advance(60 * MIN);
    // A claim moves a task to in_progress, so set a live lease on the
    // ready task directly to check the condition.
    sqlx::query(
        "UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ? \
         WHERE number = ? AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .bind(&w.pi.id)
    .bind(w.clock.now() + MIN)
    .bind(leased.trim_start_matches("WEB-").parse::<i64>().unwrap())
    .execute(w.svc.pool())
    .await
    .unwrap();
    let d = demand_with(&w, &aged(45)).await;
    assert_eq!(
        of(&d, "ready_aged")
            .into_iter()
            .map(|(t, _)| t)
            .collect::<Vec<_>>(),
        [plain]
    );
    // The flag counts only through research_inbox.
    let both = LeadDemandQuery {
        research_inbox: true,
        ready_aged_minutes: Some(45),
        ..Default::default()
    };
    let d = demand_with(&w, &both).await;
    assert_eq!(of(&d, "research_flag").len(), 1);
    assert_eq!(of(&d, "research_flag")[0].0, f);
    assert_eq!(of(&d, "ready_aged").len(), 1);
    // The lease lapses: the leased task counts again.
    w.clock.advance(2 * MIN);
    assert_eq!(of(&demand_with(&w, &aged(45)).await, "ready_aged").len(), 2);
}

#[tokio::test]
async fn ready_aged_skips_a_task_labelled_needs_owner() {
    let w = world().await;
    task_with(&w, "waits on the owner", &["needs-owner"]).await;
    let plain = task(&w, "plain").await;
    w.clock.advance(60 * MIN);
    let d = demand_with(&w, &aged(45)).await;
    assert_eq!(of(&d, "ready_aged"), [(plain, T0 + 45 * MIN)]);
}

#[tokio::test]
async fn ready_aged_also_reports_a_ready_dispatch() {
    let w = world().await;
    let named = task(&w, "named").await;
    let other = task(&w, "other").await;
    write_doc(
        &w,
        "handoffs/lead-2026-12-25",
        &format!("## Next dispatches\n1. {named}\n"),
    )
    .await;
    w.clock.advance(60 * MIN);
    let d = demand_with(&w, &aged(45)).await;
    assert_eq!(of(&d, "ready_dispatch"), [(named.clone(), T0)]);
    // The client filters the two kinds against different times after a
    // clean end, so a named task is reported under both.
    assert_eq!(
        of(&d, "ready_aged"),
        [
            (named.clone(), T0 + 45 * MIN),
            (other.clone(), T0 + 45 * MIN)
        ]
    );
    // Kind order: ready_dispatch, then ready_aged.
    let kinds: Vec<&str> = d.reasons.iter().map(|r| r.kind.as_str()).collect();
    assert_eq!(kinds, ["ready_dispatch", "ready_aged", "ready_aged"]);
}

#[tokio::test]
async fn ready_aged_dates_from_the_end_of_an_abandoned_group() {
    // AB-4157: abandoning a group before any slot was claimed leaves the
    // task's updated_at alone, so dating from it alone gave the old
    // crossing, which the client filters out after a lead's clean end.
    let w = world().await;
    let t = task(&w, "grouped then abandoned").await;
    create_group(&w, &t, 1).await;
    w.clock.advance(180 * MIN);
    w.svc
        .abandon_group(&w.lead, &gid(1), "wrong base")
        .await
        .unwrap();
    assert_eq!(
        w.svc.get_task(&w.alice, &t).await.unwrap().task.updated_at,
        T0,
        "abandon_now leaves the task's updated_at"
    );
    // Not yet aged since the abandon.
    w.clock.advance(44 * MIN);
    assert!(of(&demand_with(&w, &aged(45)).await, "ready_aged").is_empty());
    w.clock.advance(MIN);
    assert_eq!(
        of(&demand_with(&w, &aged(45)).await, "ready_aged"),
        [(t, T0 + 225 * MIN)]
    );
}

#[tokio::test]
async fn ready_aged_dates_from_the_latest_of_several_groups_and_the_update() {
    let w = world().await;
    let t = task(&w, "grouped twice").await;
    for n in [1, 2] {
        create_group(&w, &t, n).await;
        w.clock.advance(10 * MIN);
        w.svc
            .abandon_group(&w.lead, &gid(n), "wrong base")
            .await
            .unwrap();
    }
    // The second group ended at T0+20: not the first group's end, T0+10.
    w.clock.advance(45 * MIN);
    assert_eq!(
        of(&demand_with(&w, &aged(45)).await, "ready_aged"),
        [(t.clone(), T0 + 65 * MIN)]
    );
    // An update after both groups' ends dates it instead.
    w.svc
        .update_task(
            &w.alice,
            &t,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(of(&demand_with(&w, &aged(45)).await, "ready_aged").is_empty());
    w.clock.advance(45 * MIN);
    assert_eq!(
        of(&demand_with(&w, &aged(45)).await, "ready_aged"),
        [(t, T0 + 110 * MIN)]
    );
}

#[tokio::test]
async fn ready_aged_skips_a_task_in_an_abandoning_group() {
    let w = world().await;
    let t = task(&w, "abandoning").await;
    create_group(&w, &t, 1).await;
    // A group waits in abandoning while the task's lease is held; set the
    // state directly so the group condition, not the lease, leaves it out.
    sqlx::query("UPDATE attempt_groups SET state = 'abandoning' WHERE id = ?")
        .bind(gid(1))
        .execute(w.svc.pool())
        .await
        .unwrap();
    let plain = task(&w, "plain").await;
    w.clock.advance(60 * MIN);
    let d = demand_with(&w, &aged(45)).await;
    assert_eq!(of(&d, "ready_aged"), [(plain, T0 + 45 * MIN)]);
}

// ---- research_flag --------------------------------------------------------

async fn flag(w: &World) -> String {
    w.svc
        .create_task(
            &w.papers,
            NewTask {
                project: "WEB".into(),
                title: "research: paper 2612.00001".into(),
                body: "https://arxiv.org/abs/2612.00001".into(),
                priority: Some(3),
                state: Some(TaskState::Ready),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

#[tokio::test]
async fn research_flags_count_only_when_asked() {
    let w = world().await;
    w.clock.advance(2 * MIN);
    let f = flag(&w).await;
    w.clock.advance(MIN);
    let inbox = LeadDemandQuery {
        research_inbox: true,
        ..Default::default()
    };
    assert!(!demand(&w).await.needed);
    let d = demand_with(&w, &inbox).await;
    assert_eq!(of(&d, "research_flag"), [(f.clone(), T0 + 2 * MIN)]);
    assert_eq!(d.oldest_since, Some(T0 + 2 * MIN));
    // Answered (declined): no longer demand.
    set_state(&w, &f, TaskState::Canceled).await;
    assert!(!demand_with(&w, &inbox).await.needed);
}

// ---- experiment_returned --------------------------------------------------

/// A task labelled `labels`, parked to blocked by a worker's handoff that
/// names `experiments`.
async fn parked(w: &World, labels: &[&str], experiments: &[&str]) -> String {
    let t = task_with(w, "measure it", labels).await;
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-x")))
        .await
        .unwrap();
    let body = experiments
        .iter()
        .map(|e| format!("autobahn-park: systemslab {e}\n"))
        .collect::<String>();
    w.svc
        .release_task(
            &w.pi,
            &t,
            Some(TaskState::Blocked),
            None,
            Some(&handoff("job-x", &format!("## Done\nsubmitted\n\n{body}"))),
            false,
        )
        .await
        .unwrap();
    t
}

fn finished(items: &[(&str, &str)]) -> LeadDemandQuery {
    LeadDemandQuery {
        finished_experiments: items
            .iter()
            .map(|(id, at)| FinishedExperiment {
                id: id.to_string(),
                finished_at: at.to_string(),
            })
            .collect(),
        ..Default::default()
    }
}

#[tokio::test]
async fn experiment_returned_when_every_parked_experiment_finished() {
    let w = world().await;
    let t = parked(&w, &["experiment"], &[EXP_A, EXP_B]).await;
    // A blocked task with the same park lines but no experiment label.
    parked(&w, &[], &[EXP_A]).await;
    assert!(!demand(&w).await.needed);
    // One of two finished: still waiting.
    let one = finished(&[(EXP_A, "2026-12-25T01:00:00Z")]);
    assert!(!demand_with(&w, &one).await.needed);
    // Both: since is the later finish. Ids match in any case.
    let both = finished(&[
        (EXP_A, "2026-12-25T01:00:00Z"),
        (&EXP_B.to_ascii_uppercase(), "2026-12-25T02:00:00Z"),
    ]);
    let d = demand_with(&w, &both).await;
    assert_eq!(of(&d, "experiment_returned"), [(t.clone(), T0 + 120 * MIN)]);
    assert!(d.needed);
    // A finish reported before the park counts from the park handoff.
    let early = finished(&[
        (EXP_A, "2026-12-24T01:00:00Z"),
        (EXP_B, "2026-12-24T02:00:00Z"),
    ]);
    assert_eq!(
        of(&demand_with(&w, &early).await, "experiment_returned"),
        [(t.clone(), T0)]
    );
    // The resumed worker holds it: no longer demand.
    w.svc
        .claim_task(&w.pi, &t, None, Some(&agent("job-y")))
        .await
        .unwrap();
    assert!(!demand_with(&w, &both).await.needed);

    // A malformed report is refused.
    for bad in [
        finished(&[("not-an-id", "2026-12-25T01:00:00Z")]),
        finished(&[(EXP_A, "tomorrow")]),
    ] {
        let e = w.svc.lead_demand(&w.lead, "WEB", &bad).await.unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e:?}");
    }
}

// ---- order, visibility, lease ---------------------------------------------

#[tokio::test]
async fn reasons_are_ordered_by_kind_then_since() {
    let w = world().await;
    let f = flag(&w).await;
    w.clock.advance(MIN);
    let late = task(&w, "late").await;
    let early = task(&w, "early").await;
    set_state(&w, &early, TaskState::Review).await;
    w.clock.advance(MIN);
    set_state(&w, &late, TaskState::Review).await;
    let d = demand_with(
        &w,
        &LeadDemandQuery {
            research_inbox: true,
            ..Default::default()
        },
    )
    .await;
    let got: Vec<(&str, &str)> = d
        .reasons
        .iter()
        .map(|r: &DemandReason| (r.kind.as_str(), r.task.as_str()))
        .collect();
    assert_eq!(
        got,
        [
            ("review", early.as_str()),
            ("review", late.as_str()),
            ("research_flag", f.as_str())
        ]
    );
    // oldest_since is over every kind: the flag's.
    assert_eq!(d.oldest_since, Some(T0));
}

#[tokio::test]
async fn only_a_project_the_caller_can_see() {
    let w = world().await;
    let t = task(&w, "to review").await;
    set_state(&w, &t, TaskState::Review).await;
    let e = w
        .svc
        .lead_demand(&w.bob, "WEB", &LeadDemandQuery::default())
        .await
        .unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    // bob's own project has nothing waiting; WEB's review is not in it.
    let d = w
        .svc
        .lead_demand(&w.bob, "OPS", &LeadDemandQuery::default())
        .await
        .unwrap();
    assert!(!d.needed);
    // A client id is checked for form.
    let e = w
        .svc
        .lead_demand(
            &w.lead,
            "WEB",
            &LeadDemandQuery {
                client: Some("not a client id".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

#[tokio::test]
async fn the_lead_lease_and_last_release_are_included() {
    let w = world().await;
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
    let d = demand(&w).await;
    let l = d.lead_lease.unwrap();
    assert_eq!(
        (l.session.as_str(), l.client.as_deref()),
        ("s1", Some("client-1"))
    );
    assert!(d.last_release.is_none());
    w.clock.advance(MIN);
    w.svc
        .release_lead(
            &w.lead,
            "WEB",
            &NewLeadRelease {
                session: "s1".into(),
                handoff_path: Some("handoffs/lead-2026-12-25".into()),
                handoff_version: Some(2),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let d = demand(&w).await;
    assert!(d.lead_lease.is_none());
    let r = d.last_release.unwrap();
    assert_eq!((r.session.as_str(), r.at), ("s1", T0 + MIN));
    assert_eq!(r.handoff_version, Some(2));
    // A topic lead's scoped lease is not the automatic lead's.
    w.svc
        .claim_lead(
            &w.lead,
            "WEB",
            &NewLeadClaim {
                session: "s2".into(),
                scope: Some("memory".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(demand(&w).await.lead_lease.is_none());
    // A person can see it too.
    let d = w
        .svc
        .lead_demand(&w.alice, "web", &LeadDemandQuery::default())
        .await
        .unwrap();
    assert_eq!(d.project, "WEB");
    assert_eq!(d.last_release.unwrap().session, "s1");
}

/// The MCP tool and the HTTP route, through a real server.
mod http {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientConfig};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use serde_json::{Value, json};

    use autobahn_server::api;
    use autobahn_server::model::TaskState;
    use autobahn_server::service::{NewTask, Service, TaskPatch};

    async fn get(base: &str, path: &str, token: &str) -> (u16, Value) {
        let resp = reqwest::Client::new()
            .get(format!("{base}{path}"))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    #[tokio::test]
    async fn lead_demand_over_mcp_and_http() {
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
        svc.create_user("bob", "Bob", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.create_project(&alice, "acme", "WEB", "Web", "", None)
            .await
            .unwrap();
        let (_, alice_tok) = svc.create_token("alice", None, "").await.unwrap();
        let (_, bob_tok) = svc.create_token("bob", None, "").await.unwrap();
        let t = svc
            .create_task(
                &alice,
                NewTask {
                    project: "WEB".into(),
                    title: "to review".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;
        svc.update_task(
            &alice,
            &t,
            TaskPatch {
                state: Some(TaskState::Review),
                ..Default::default()
            },
        )
        .await
        .unwrap();

        let cfg = StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(alice_tok.clone());
        let conn = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .unwrap();
        let args = json!({ "project": "WEB", "client": "c1", "research_inbox": true,
            "finished_experiments": [{ "id": "01a251ef-0000-7000-8000-000000000001",
                                       "finished_at": "2026-12-25T01:00:00Z" }] });
        let r = conn
            .call_tool(
                CallToolRequestParams::new("lead_demand")
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        let v = r.structured_content.unwrap();
        assert_eq!(v["needed"], true);
        assert_eq!(v["reasons"][0]["kind"], "review");
        assert_eq!(v["reasons"][0]["task"], t.as_str());
        assert!(v["reasons"][0].get("group").is_none(), "{v}");
        assert_eq!(v["oldest_since"], v["reasons"][0]["since"]);
        assert!(v["lead_lease"].is_null() && v["last_release"].is_null());

        let (status, body) = get(
            &base,
            "/api/lead_demand?project=WEB&client=c1&research_inbox=true\
             &finished=01a251ef-0000-7000-8000-000000000001@2026-12-25T01:00:00Z",
            &alice_tok,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["project"], "WEB");
        assert_eq!(body["reasons"][0]["task"], t.as_str());
        let (status, body) =
            get(&base, "/api/lead_demand?project=WEB&finished=x", &alice_tok).await;
        assert_eq!(status, 400, "{body}");
        let (status, body) = get(
            &base,
            "/api/lead_demand?project=WEB&ready_aged_minutes=45",
            &alice_tok,
        )
        .await;
        assert_eq!(status, 200, "{body}");
        let (status, body) = get(
            &base,
            "/api/lead_demand?project=WEB&ready_aged_minutes=0",
            &alice_tok,
        )
        .await;
        assert_eq!(status, 400, "{body}");
        let (status, body) = get(&base, "/api/lead_demand?project=WEB", &bob_tok).await;
        assert_eq!(status, 404, "{body}");
    }
}
