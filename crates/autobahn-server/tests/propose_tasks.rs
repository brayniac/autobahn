//! `autobahn-admin propose-tasks` (AB-546; docs/design.md, "Research flags" ->
//! "Existing flags"): marks matching open tasks proposed in `backlog`, one
//! write transaction per project, skipping and reporting live-leased tasks.

use serde_json::json;

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{Actor, TaskState, ts};
use autobahn_server::service::{
    ActorSettings, MergeOptions, NewTask, ProposeProjectReport, Service, SkippedLeasedTask,
    TaskFilter,
};

const START_MS: i64 = 1_700_000_000_250;

struct World {
    svc: Service,
    clock: Clock,
    /// alice: trusted admin, files_flags = 0.
    lead: Actor,
    /// alice/papers: trusted (simulating flags filed before making the actor
    /// held), files_flags = 1.
    papers: Actor,
    /// alice/other_bot: trusted, files_flags = 0.
    other_bot: Actor,
}

async fn world_with_projects(projects: &[&str]) -> World {
    let clock = Clock::manual(START_MS);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let lead = svc.create_user("alice", "Alice", true).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for &key in projects {
        svc.create_project(&lead, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    let (_, _) = svc.create_token("alice", Some("papers"), "").await.unwrap();
    let (papers, on) = svc
        .set_actor_files_flags("alice", Some("papers"), true)
        .await
        .unwrap();
    assert!(on);
    let (other_bot, _) = svc
        .create_token("alice", Some("other-bot"), "")
        .await
        .unwrap();
    World {
        svc,
        clock,
        lead,
        papers,
        other_bot,
    }
}

async fn create(
    w: &World,
    actor: &Actor,
    project: &str,
    title: &str,
    state: TaskState,
    labels: &[&str],
) -> String {
    w.svc
        .create_task(
            actor,
            NewTask {
                project: project.into(),
                title: title.into(),
                state: Some(state),
                labels: labels.iter().map(|s| (*s).to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn event_count(svc: &Service) -> i64 {
    sqlx::query_scalar("SELECT COUNT(*) FROM events")
        .fetch_one(svc.pool())
        .await
        .unwrap()
}

/// Only open (`backlog` or `ready`) tasks carrying the given label, created by
/// an actor with `files_flags = 1`, with `proposed = 0`, no `task_accepted`
/// event, and neither `relevant` nor `not-relevant`, are proposed.
#[tokio::test]
async fn propose_tasks_selects_only_unanswered_open_flags_by_files_flags_actor() {
    let w = world_with_projects(&["RES"]).await;

    // Matching tasks: backlog and ready, created by papers (files_flags=1).
    let match_backlog = create(
        &w,
        &w.papers,
        "RES",
        "Backlog flag",
        TaskState::Backlog,
        &["research-flag", "research-caching"],
    )
    .await;
    let match_ready = create(
        &w,
        &w.papers,
        "RES",
        "Ready flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;

    // Excluded 1: wrong label.
    let wrong_label = create(
        &w,
        &w.papers,
        "RES",
        "Other label",
        TaskState::Ready,
        &["other-label"],
    )
    .await;

    // Excluded 2: creator has files_flags = 0.
    let non_flag_creator = create(
        &w,
        &w.other_bot,
        "RES",
        "Non-flag actor",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;

    // Excluded 3: every state other than backlog and ready.
    let in_progress = create(
        &w,
        &w.papers,
        "RES",
        "In progress flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    w.svc
        .claim_task(&w.lead, &in_progress, None, None)
        .await
        .unwrap();
    let review = create(
        &w,
        &w.papers,
        "RES",
        "Review flag",
        TaskState::Review,
        &["research-flag"],
    )
    .await;
    let blocked = create(
        &w,
        &w.papers,
        "RES",
        "Blocked flag",
        TaskState::Blocked,
        &["research-flag"],
    )
    .await;
    let done = create(
        &w,
        &w.papers,
        "RES",
        "Done flag",
        TaskState::Done,
        &["research-flag"],
    )
    .await;
    let canceled = create(
        &w,
        &w.papers,
        "RES",
        "Canceled flag",
        TaskState::Canceled,
        &["research-flag"],
    )
    .await;

    // Excluded 4: already carries `relevant` or `not-relevant`.
    let has_relevant = create(
        &w,
        &w.papers,
        "RES",
        "Already relevant",
        TaskState::Backlog,
        &["research-flag", "relevant"],
    )
    .await;
    let has_not_relevant = create(
        &w,
        &w.papers,
        "RES",
        "Already not-relevant",
        TaskState::Ready,
        &["research-flag", "not-relevant"],
    )
    .await;

    // Excluded 5: already proposed (`proposed = 1`) and excluded 6: accepted
    // (`task_accepted` event, now `proposed = 0` in `ready`).
    let held_papers = w
        .svc
        .set_actor_intake("alice", Some("papers"), "held")
        .await
        .unwrap();
    let already_proposed = create(
        &w,
        &held_papers,
        "RES",
        "Already proposed",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let accepted = create(
        &w,
        &held_papers,
        "RES",
        "Accepted flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let acc_task = w.svc.resolve_task(&w.lead, &accepted).await.unwrap();
    w.svc
        .accept_task(
            &w.lead,
            &accepted,
            &ts::fmt(acc_task.updated_at),
            Some(TaskState::Ready),
            None,
        )
        .await
        .unwrap();

    // Invalid labels are refused.
    assert!(matches!(
        w.svc.propose_tasks("", None, false).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.propose_tasks("bad label", None, false).await,
        Err(Error::Invalid(_))
    ));

    // Advance the clock so any unintended write changes `updated_at`.
    let already_proposed_before = w.svc.get_task(&w.lead, &already_proposed).await.unwrap();
    w.clock.advance(5_000);

    // Label input is trimmed and lower-cased.
    let report = w
        .svc
        .propose_tasks(" Research-Flag ", None, false)
        .await
        .unwrap();
    assert_eq!(report.label, "research-flag");
    assert!(!report.dry_run);
    assert_eq!(
        report.projects,
        vec![ProposeProjectReport {
            project: "RES".into(),
            proposed: vec![match_backlog.clone(), match_ready.clone()],
            skipped_leased: vec![],
        }]
    );

    // Matching tasks are now proposed in backlog.
    for r in [&match_backlog, &match_ready] {
        let t = w.svc.resolve_task(&w.lead, r).await.unwrap();
        assert!(t.proposed, "{r} should be proposed");
        assert_eq!(t.state, "backlog", "{r} should be in backlog");
    }

    // Every excluded `proposed = 0` task stays untouched.
    for (r, expected_state) in [
        (&wrong_label, "ready"),
        (&non_flag_creator, "ready"),
        (&in_progress, "in_progress"),
        (&review, "review"),
        (&blocked, "blocked"),
        (&done, "done"),
        (&canceled, "canceled"),
        (&has_relevant, "backlog"),
        (&has_not_relevant, "ready"),
        (&accepted, "ready"),
    ] {
        let d = w.svc.get_task(&w.lead, r).await.unwrap();
        assert!(!d.task.proposed, "{r} must stay proposed=false");
        assert_eq!(d.task.state, expected_state, "{r} state changed");
        assert!(
            !d.history
                .iter()
                .any(|e| e.kind == "task_updated" && e.data["reproposed"] == json!(true)),
            "{r} must not have a reproposed event: {:?}",
            d.history
        );
    }

    // The already-proposed task received no duplicate event or updated_at bump.
    let already_proposed_after = w.svc.get_task(&w.lead, &already_proposed).await.unwrap();
    assert_eq!(
        already_proposed_after.task.updated_at,
        already_proposed_before.task.updated_at
    );
    assert_eq!(
        already_proposed_after.history.len(),
        already_proposed_before.history.len()
    );
}

/// Each proposed task gets `proposed = 1`, `state = 'backlog'`, `updated_at`
/// bumped by the intake-gate rule (next whole second when `now` is not later,
/// or `now` when `now` is already past the next second), and a `task_updated`
/// event carrying `reproposed: true` (plus `state` when moving from `ready`).
#[tokio::test]
async fn propose_tasks_sets_proposed_backlog_updated_at_and_reproposed_event() {
    let w = world_with_projects(&["RES"]).await;

    let ready = create(
        &w,
        &w.papers,
        "RES",
        "Ready flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let backlog = create(
        &w,
        &w.papers,
        "RES",
        "Backlog flag",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    let ahead = create(
        &w,
        &w.papers,
        "RES",
        "Updated ahead of clock",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;

    // Move `ready` forward within the SAME second as the clock when propose runs.
    let ready_before = w.svc.resolve_task(&w.lead, &ready).await.unwrap();
    assert_eq!(ready_before.updated_at, START_MS);

    // Put `ahead`'s updated_at 5 seconds ahead of `now` (as prior writes within
    // one second can), and keep `backlog` back at `START_MS`.
    let ahead_task = w.svc.resolve_task(&w.lead, &ahead).await.unwrap();
    let ahead_old = START_MS + 5_000;
    sqlx::query("UPDATE tasks SET updated_at = ? WHERE id = ?")
        .bind(ahead_old)
        .bind(&ahead_task.id)
        .execute(w.svc.pool())
        .await
        .unwrap();

    // Still inside the same second as `START_MS` (START_MS = ...0_250, now = ...0_500).
    w.clock.advance(250);
    let now_same_sec = w.clock.now();
    assert_eq!(now_same_sec, 1_700_000_000_500);

    let report = w
        .svc
        .propose_tasks("research-flag", Some("RES"), false)
        .await
        .unwrap();
    assert_eq!(report.proposed_count(), 3);

    // 1. `ready` was in the same second as `now`: bumped to start of next second.
    let d_ready = w.svc.get_task(&w.lead, &ready).await.unwrap();
    assert!(d_ready.task.proposed);
    assert_eq!(d_ready.task.state, "backlog");
    assert_eq!(d_ready.task.updated_at, 1_700_000_001_000);
    let ev_ready = d_ready.history.last().unwrap();
    assert_eq!(ev_ready.kind, "task_updated");
    assert_eq!(ev_ready.actor, None);
    assert_eq!(ev_ready.at, now_same_sec);
    assert_eq!(
        ev_ready.data,
        json!({
            "reproposed": true,
            "state": { "from": "ready", "to": "backlog" },
        })
    );

    // `accept_task` refuses the pre-propose `updated_at` and accepts the bumped one.
    assert!(matches!(
        w.svc
            .accept_task(
                &w.lead,
                &ready,
                &ts::fmt(ready_before.updated_at),
                None,
                None
            )
            .await,
        Err(Error::Conflict(_))
    ));

    // 2. `backlog` was also in the same second as `now`: bumped to next second,
    // and its event omits `state` since state was already `backlog`.
    let d_backlog = w.svc.get_task(&w.lead, &backlog).await.unwrap();
    assert!(d_backlog.task.proposed);
    assert_eq!(d_backlog.task.state, "backlog");
    assert_eq!(d_backlog.task.updated_at, 1_700_000_001_000);
    let ev_backlog = d_backlog.history.last().unwrap();
    assert_eq!(ev_backlog.kind, "task_updated");
    assert_eq!(ev_backlog.actor, None);
    assert_eq!(ev_backlog.data, json!({ "reproposed": true }));

    // 3. `ahead` had `updated_at` ahead of the clock: moved forward to the next
    // second after `ahead_old`, never backwards.
    let d_ahead = w.svc.get_task(&w.lead, &ahead).await.unwrap();
    assert_eq!(
        d_ahead.task.updated_at,
        (ahead_old.div_euclid(1000) + 1) * 1000
    );

    // 4. When `now` is already well past the task's `updated_at`, `updated_at` becomes `now`.
    let older = create(
        &w,
        &w.papers,
        "RES",
        "Older flag",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    w.clock.advance(60_000);
    let later_now = w.clock.now();
    w.svc
        .propose_tasks("research-flag", Some("RES"), false)
        .await
        .unwrap();
    let d_older = w.svc.resolve_task(&w.lead, &older).await.unwrap();
    assert_eq!(d_older.updated_at, later_now);

    // 5. After proposing, the flags enter the inbox (out of open_tasks/counts
    // and out of `attention`, counted in `inbox.flags`).
    let brief = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    assert!(brief.open_tasks.is_empty(), "{:?}", brief.open_tasks);
    assert_eq!(brief.inbox.tasks, 4);
    assert_eq!(brief.inbox.flags, 4);
    let attn = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(
        !attn.iter().any(|i| i.kind == "proposed"),
        "proposed flags must stay out of attention: {attn:?}"
    );
    let found = w
        .svc
        .search_tasks(
            &w.lead,
            &TaskFilter {
                project: Some("RES".into()),
                proposed: Some(true),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(found.len(), 4);

    // Accepting with the bumped `updated_at` succeeds.
    let accepted = w
        .svc
        .accept_task(
            &w.lead,
            &ready,
            &ts::fmt(d_ready.task.updated_at),
            Some(TaskState::Ready),
            None,
        )
        .await
        .unwrap();
    assert!(!accepted.proposed);
    assert_eq!(accepted.state, "ready");
}

/// Matching tasks holding a live lease (`lease_expires_at > now`) are skipped
/// and reported; expired leases (`lease_expires_at <= now`) are not treated as
/// live, so those tasks are proposed and their stale lease columns cleared.
#[tokio::test]
async fn propose_tasks_skips_and_reports_live_leases_but_proposes_expired_leases() {
    let w = world_with_projects(&["RES"]).await;

    let live_leased = create(
        &w,
        &w.papers,
        "RES",
        "Live leased",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let expired_past = create(
        &w,
        &w.papers,
        "RES",
        "Expired lease (past)",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    let expired_exact = create(
        &w,
        &w.papers,
        "RES",
        "Expired lease (at now)",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;

    let now = w.clock.now();
    let live_exp = now + 60_000;
    for (reference, exp) in [
        (&live_leased, live_exp),
        (&expired_past, now - 1),
        (&expired_exact, now),
    ] {
        let task = w.svc.resolve_task(&w.lead, reference).await.unwrap();
        sqlx::query(
            "UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ?, lease_suppress_memories = 1 \
             WHERE id = ?",
        )
        .bind(&w.lead.id)
        .bind(exp)
        .bind(&task.id)
        .execute(w.svc.pool())
        .await
        .unwrap();
    }

    let report = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(
        report.projects,
        vec![ProposeProjectReport {
            project: "RES".into(),
            proposed: vec![expired_past.clone(), expired_exact.clone()],
            skipped_leased: vec![SkippedLeasedTask {
                reference: live_leased.clone(),
                lease_holder: Some("alice".into()),
                lease_expires_at: live_exp,
            }],
        }]
    );

    // Live-leased task stayed untouched.
    let live_after = w.svc.get_task(&w.lead, &live_leased).await.unwrap();
    assert!(!live_after.task.proposed);
    assert_eq!(live_after.task.state, "ready");
    assert_eq!(
        live_after.task.lease_actor_id.as_deref(),
        Some(w.lead.id.as_str())
    );
    assert_eq!(live_after.task.lease_expires_at, Some(live_exp));
    assert_eq!(live_after.history.len(), 1);

    // Both expired-lease tasks were proposed and their stale lease columns cleared.
    for r in [&expired_past, &expired_exact] {
        let t = w.svc.resolve_task(&w.lead, r).await.unwrap();
        assert!(t.proposed, "{r} should be proposed");
        assert_eq!(t.state, "backlog", "{r} should be backlog");
        assert_eq!(t.lease_actor_id, None, "{r} stale lease_actor_id cleared");
        assert_eq!(
            t.lease_expires_at, None,
            "{r} stale lease_expires_at cleared"
        );
        let suppressed: i64 =
            sqlx::query_scalar("SELECT lease_suppress_memories FROM tasks WHERE id = ?")
                .bind(&t.id)
                .fetch_one(w.svc.pool())
                .await
                .unwrap();
        assert_eq!(suppressed, 0, "{r} stale lease_suppress_memories cleared");
    }
}

/// `--dry-run` reports what would change and any skipped leased tasks without
/// modifying any rows or events in the database.
#[tokio::test]
async fn propose_tasks_dry_run_reports_changes_and_leased_skips_without_writing() {
    let w = world_with_projects(&["ALPHA", "BETA"]).await;

    let a_ready = create(
        &w,
        &w.papers,
        "ALPHA",
        "Alpha ready",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let a_leased = create(
        &w,
        &w.papers,
        "ALPHA",
        "Alpha leased",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    let b_backlog = create(
        &w,
        &w.papers,
        "BETA",
        "Beta backlog",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;

    let live_exp = w.clock.now() + 30_000;
    let a_leased_id = w.svc.resolve_task(&w.lead, &a_leased).await.unwrap().id;
    sqlx::query("UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ? WHERE id = ?")
        .bind(&w.lead.id)
        .bind(live_exp)
        .bind(&a_leased_id)
        .execute(w.svc.pool())
        .await
        .unwrap();

    let events_before = event_count(&w.svc).await;
    let a_ready_before = w.svc.resolve_task(&w.lead, &a_ready).await.unwrap();
    let b_backlog_before = w.svc.resolve_task(&w.lead, &b_backlog).await.unwrap();

    w.clock.advance(10_000);
    let dry = w
        .svc
        .propose_tasks("research-flag", None, true)
        .await
        .unwrap();
    assert!(dry.dry_run);
    assert_eq!(
        dry.projects,
        vec![
            ProposeProjectReport {
                project: "ALPHA".into(),
                proposed: vec![a_ready.clone()],
                skipped_leased: vec![SkippedLeasedTask {
                    reference: a_leased.clone(),
                    lease_holder: Some("alice".into()),
                    lease_expires_at: live_exp,
                }],
            },
            ProposeProjectReport {
                project: "BETA".into(),
                proposed: vec![b_backlog.clone()],
                skipped_leased: vec![],
            },
        ]
    );

    // Zero writes occurred.
    assert_eq!(event_count(&w.svc).await, events_before);
    let a_ready_after = w.svc.resolve_task(&w.lead, &a_ready).await.unwrap();
    assert!(!a_ready_after.proposed);
    assert_eq!(a_ready_after.state, "ready");
    assert_eq!(a_ready_after.updated_at, a_ready_before.updated_at);
    let b_backlog_after = w.svc.resolve_task(&w.lead, &b_backlog).await.unwrap();
    assert!(!b_backlog_after.proposed);
    assert_eq!(b_backlog_after.updated_at, b_backlog_before.updated_at);

    // A real run afterward performs the exact changes dry-run reported.
    let real = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert!(!real.dry_run);
    assert_eq!(real.projects, dry.projects);
    assert_eq!(event_count(&w.svc).await, events_before + 2);
}

/// A second run changes nothing, and a task accepted after the first run stays
/// excluded by its `task_accepted` event.
#[tokio::test]
async fn propose_tasks_is_idempotent_and_keeps_accepted_tasks_excluded() {
    let w = world_with_projects(&["RES"]).await;

    let t1 = create(
        &w,
        &w.papers,
        "RES",
        "Flag 1",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let t2 = create(
        &w,
        &w.papers,
        "RES",
        "Flag 2",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;

    let r1 = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(r1.proposed_count(), 2);

    let events_after_first = event_count(&w.svc).await;
    let t1_after_first = w.svc.resolve_task(&w.lead, &t1).await.unwrap();
    w.clock.advance(5_000);

    // Second run changes nothing.
    let r2 = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(r2.proposed_count(), 0);
    assert!(r2.projects.is_empty());
    assert_eq!(event_count(&w.svc).await, events_after_first);
    assert_eq!(
        w.svc.resolve_task(&w.lead, &t1).await.unwrap().updated_at,
        t1_after_first.updated_at
    );

    // Lead accepts t1 (sets proposed = 0 and records task_accepted).
    w.svc
        .accept_task(
            &w.lead,
            &t1,
            &ts::fmt(t1_after_first.updated_at),
            Some(TaskState::Ready),
            None,
        )
        .await
        .unwrap();
    let events_after_accept = event_count(&w.svc).await;

    // Third run still changes nothing: t1 is excluded by task_accepted, t2 by proposed = 1.
    w.clock.advance(5_000);
    let r3 = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(r3.proposed_count(), 0);
    assert!(r3.projects.is_empty());
    assert_eq!(event_count(&w.svc).await, events_after_accept);
    assert!(!w.svc.resolve_task(&w.lead, &t1).await.unwrap().proposed);
    assert!(w.svc.resolve_task(&w.lead, &t2).await.unwrap().proposed);
}

/// Supports `--project KEY` (including renamed/merged key aliases, refusing
/// unknown projects and `_MERGED` shells) and runs strictly one write
/// transaction per project.
#[tokio::test]
async fn propose_tasks_runs_one_transaction_per_project_and_supports_project_filter_and_aliases() {
    // Part A: `--project` filter, alias resolution, unknown and merged projects.
    let w = world_with_projects(&["AAA", "BBB", "OLD", "DST"]).await;
    let a1 = create(
        &w,
        &w.papers,
        "AAA",
        "AAA flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let b1 = create(
        &w,
        &w.papers,
        "BBB",
        "BBB flag",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let _old_task = create(
        &w,
        &w.papers,
        "OLD",
        "OLD flag",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;

    // Filter to lowercase `aaa`: only AAA changes.
    let r = w
        .svc
        .propose_tasks("research-flag", Some("aaa"), false)
        .await
        .unwrap();
    assert_eq!(r.projects.len(), 1);
    assert_eq!(r.projects[0].project, "AAA");
    assert_eq!(r.projects[0].proposed, vec![a1.clone()]);
    assert!(w.svc.resolve_task(&w.lead, &a1).await.unwrap().proposed);
    assert!(!w.svc.resolve_task(&w.lead, &b1).await.unwrap().proposed);

    // Rename BBB -> NEWB; `--project BBB` resolves via alias to NEWB.
    w.svc.rename_project("BBB", "NEWB", false).await.unwrap();
    let r = w
        .svc
        .propose_tasks("research-flag", Some("bbb"), false)
        .await
        .unwrap();
    assert_eq!(r.projects.len(), 1);
    assert_eq!(r.projects[0].project, "NEWB");
    assert_eq!(r.projects[0].proposed, vec!["NEWB-1"]);
    assert!(
        w.svc
            .resolve_task(&w.lead, "NEWB-1")
            .await
            .unwrap()
            .proposed
    );

    // Merge OLD -> DST; `--project OLD` resolves to DST, while `OLD_MERGED` is refused.
    w.svc
        .merge_project("OLD", "DST", &MergeOptions::default())
        .await
        .unwrap();
    assert!(matches!(
        w.svc
            .propose_tasks("research-flag", Some("OLD_MERGED"), false)
            .await,
        Err(Error::Conflict(_))
    ));
    let r = w
        .svc
        .propose_tasks("research-flag", Some("OLD"), false)
        .await
        .unwrap();
    assert_eq!(r.projects.len(), 1);
    assert_eq!(r.projects[0].project, "DST");
    assert_eq!(r.projects[0].proposed, vec!["DST-1"]);

    // Unknown project returns NotFound.
    assert!(matches!(
        w.svc
            .propose_tasks("research-flag", Some("NOPE"), false)
            .await,
        Err(Error::NotFound(_))
    ));

    // Part B: one transaction per project.
    // P1 (2 tasks) runs before P2 (2 tasks). Inject a DB abort on P2's second
    // task's event insert: P1 must stay committed (not one global tx), and
    // P2's first task must roll back (not per-task autocommit).
    let w2 = world_with_projects(&["P1", "P2"]).await;
    let p1_1 = create(
        &w2,
        &w2.papers,
        "P1",
        "P1 first",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let p1_2 = create(
        &w2,
        &w2.papers,
        "P1",
        "P1 second",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    let p2_1 = create(
        &w2,
        &w2.papers,
        "P2",
        "P2 first",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let p2_2 = create(
        &w2,
        &w2.papers,
        "P2",
        "P2 second",
        TaskState::Backlog,
        &["research-flag"],
    )
    .await;
    let p2_2_id = w2.svc.resolve_task(&w2.lead, &p2_2).await.unwrap().id;

    sqlx::query(sqlx::AssertSqlSafe(format!(
        "CREATE TRIGGER fail_p2_second BEFORE INSERT ON events \
         WHEN NEW.kind = 'task_updated' AND NEW.task_id = '{p2_2_id}' \
         BEGIN SELECT RAISE(ABORT, 'injected p2 failure'); END"
    )))
    .execute(w2.svc.pool())
    .await
    .unwrap();

    let err = w2
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("injected p2 failure"),
        "unexpected error: {err}"
    );

    // P1 committed independently of P2's failure.
    for r in [&p1_1, &p1_2] {
        let t = w2.svc.resolve_task(&w2.lead, r).await.unwrap();
        assert!(t.proposed, "{r} in P1 must be committed");
        assert_eq!(t.state, "backlog");
    }
    // P2 rolled back as a whole (including its first task, which had already executed).
    let d_p2_1 = w2.svc.get_task(&w2.lead, &p2_1).await.unwrap();
    assert!(!d_p2_1.task.proposed, "{p2_1} in P2 must have rolled back");
    assert_eq!(d_p2_1.task.state, "ready");
    assert_eq!(d_p2_1.history.len(), 1, "P2-1 event must have rolled back");
    let d_p2_2 = w2.svc.get_task(&w2.lead, &p2_2).await.unwrap();
    assert!(!d_p2_2.task.proposed, "{p2_2} in P2 must not be proposed");
    assert_eq!(d_p2_2.history.len(), 1);

    // Drop trigger and re-run: P1 is skipped (already proposed), P2 completes cleanly.
    sqlx::query("DROP TRIGGER fail_p2_second")
        .execute(w2.svc.pool())
        .await
        .unwrap();
    let recovery = w2
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(
        recovery.projects,
        vec![ProposeProjectReport {
            project: "P2".into(),
            proposed: vec![p2_1.clone(), p2_2.clone()],
            skipped_leased: vec![],
        }]
    );
    assert!(w2.svc.resolve_task(&w2.lead, &p2_1).await.unwrap().proposed);
    assert!(w2.svc.resolve_task(&w2.lead, &p2_2).await.unwrap().proposed);
}

/// A task created by a `files_flags` actor that already has a live lease is
/// reported identically in `--dry-run` and real runs, and once the lease
/// expires a later run proposes it.
#[tokio::test]
async fn propose_tasks_proposes_previously_leased_task_after_lease_expires() {
    let w = world_with_projects(&["RES"]).await;
    let flag = create(
        &w,
        &w.papers,
        "RES",
        "Temporarily leased",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let exp = w.clock.now() + 30_000;
    let flag_id = w.svc.resolve_task(&w.lead, &flag).await.unwrap().id;
    sqlx::query("UPDATE tasks SET lease_actor_id = ?, lease_expires_at = ? WHERE id = ?")
        .bind(&w.lead.id)
        .bind(exp)
        .bind(&flag_id)
        .execute(w.svc.pool())
        .await
        .unwrap();

    let first = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(first.proposed_count(), 0);
    assert_eq!(first.skipped_leased_count(), 1);
    assert!(!w.svc.resolve_task(&w.lead, &flag).await.unwrap().proposed);

    // Advance past lease expiry; the next run proposes it.
    w.clock.advance(30_000);
    let second = w
        .svc
        .propose_tasks("research-flag", None, false)
        .await
        .unwrap();
    assert_eq!(second.proposed_count(), 1);
    assert_eq!(second.skipped_leased_count(), 0);
    assert!(w.svc.resolve_task(&w.lead, &flag).await.unwrap().proposed);
}

/// A project with no matching tasks produces an empty project list and zero counts.
#[tokio::test]
async fn propose_tasks_handles_project_with_no_matching_tasks() {
    let w = world_with_projects(&["EMPTY"]).await;
    let _ = create(
        &w,
        &w.lead,
        "EMPTY",
        "Ordinary work",
        TaskState::Ready,
        &["bug"],
    )
    .await;
    // Also verify a held actor's task does not confuse an empty run.
    let (scout, _) = w
        .svc
        .create_token_with(
            "alice",
            Some("scout"),
            "",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await
        .unwrap();
    let _ = create(
        &w,
        &scout,
        "EMPTY",
        "Scout task",
        TaskState::Ready,
        &["research-flag"],
    )
    .await;
    let r = w
        .svc
        .propose_tasks("research-flag", Some("EMPTY"), false)
        .await
        .unwrap();
    assert_eq!(r.proposed_count(), 0);
    assert_eq!(r.skipped_leased_count(), 0);
    assert!(r.projects.is_empty());
}
