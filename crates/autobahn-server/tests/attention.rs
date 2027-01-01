//! `attention` and `catch_up`, on a manual clock.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, NewAttempt, NewHandoff, TaskState,
};
use autobahn_server::service::clients::LeadSettingsUpdate;
use autobahn_server::service::{
    AttentionItem, CatchUpQuery, DocScope, LEAD_HANDLED_KINDS, NewTask, Service, TaskPatch,
};

const START: i64 = 1_700_000_000_000;
const MINUTE: i64 = 60_000;

struct W {
    clock: Clock,
    svc: Service,
    /// Member of acme (projects WEB and API).
    alice: Actor,
    /// Member of globex only (project OPS).
    carol: Actor,
}

async fn world() -> W {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    for key in ["web", "api"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    svc.create_project(&carol, "globex", "ops", "Ops", "", None)
        .await
        .unwrap();
    // `lead.enabled` defaults to true, which leaves the lead-handled kinds
    // out of `attention` (AB-3790). The per-kind tests cover the behavior
    // with no leads; the lead-enabled filter has its own tests below.
    set_leads(&svc, &alice, "web", false).await;
    set_leads(&svc, &alice, "api", false).await;
    set_leads(&svc, &carol, "ops", false).await;
    W {
        clock,
        svc,
        alice,
        carol,
    }
}

async fn set_leads(svc: &Service, who: &Actor, key: &str, enabled: bool) {
    svc.update_project(
        who,
        key,
        None,
        None,
        None,
        None,
        None,
        Some(&LeadSettingsUpdate {
            enabled: Some(enabled),
            ..Default::default()
        }),
    )
    .await
    .unwrap();
}

async fn task_in(w: &W, who: &Actor, project: &str, title: &str) -> String {
    w.svc
        .create_task(
            who,
            NewTask {
                project: project.into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn task(w: &W, title: &str) -> String {
    task_in(w, &w.alice, "WEB", title).await
}

async fn set_state(w: &W, who: &Actor, r: &str, state: TaskState) {
    w.svc
        .update_task(
            who,
            r,
            TaskPatch {
                state: Some(state),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn handoff(body: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: "git@github.com:acme/web.git".into(),
            branch: None,
            commit: "abc1234".into(),
        }),
        agent: None,
    }
}

fn failed_attempt(task: &str, outcome: AttemptOutcome, error: Option<&str>) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            ..Default::default()
        },
        worker: None,
        outcome,
        error: error.map(Into::into),
        base_commit: "abc1234".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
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
    }
}

async fn attention(w: &W, who: &Actor) -> Vec<AttentionItem> {
    w.svc.attention(who, None).await.unwrap()
}

fn of_kind<'a>(items: &'a [AttentionItem], kind: &str) -> Vec<&'a AttentionItem> {
    items.iter().filter(|i| i.kind == kind).collect()
}

#[tokio::test]
async fn review_tasks_are_listed_until_they_leave_review() {
    let w = world().await;
    let r = task(&w, "login").await;
    assert!(of_kind(&attention(&w, &w.alice).await, "review").is_empty());

    w.clock.advance(MINUTE);
    set_state(&w, &w.alice, &r, TaskState::Review).await;
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "review");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].task, r);
    assert_eq!(got[0].project, "WEB");
    assert_eq!(got[0].since, START + MINUTE);

    set_state(&w, &w.alice, &r, TaskState::Done).await;
    assert!(attention(&w, &w.alice).await.is_empty());
}

#[tokio::test]
async fn failed_attempt_waits_until_redispatched_or_closed() {
    let w = world().await;
    let r = task(&w, "login").await;
    // A succeeded attempt is not an item.
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    w.svc
        .record_attempt(
            &w.alice,
            &failed_attempt(&r, AttemptOutcome::Succeeded, None),
        )
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());

    // The client releases the task, then records the attempt.
    w.clock.advance(MINUTE);
    w.svc
        .release_task(&w.alice, &r, None, None, None, false)
        .await
        .unwrap();
    w.svc
        .record_attempt(
            &w.alice,
            &failed_attempt(&r, AttemptOutcome::Failed, Some("timed out after 30m")),
        )
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "failed_attempt");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].task, r);
    assert_eq!(got[0].since, START + MINUTE);
    assert_eq!(got[0].detail.as_deref(), Some("timed out after 30m"));

    // Claiming again is a redispatch: the failure no longer waits on anyone,
    // during that lease or after it is released.
    w.clock.advance(MINUTE);
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());
    w.svc
        .release_task(&w.alice, &r, None, None, None, false)
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();

    // An attempt upload that lands after the next claim (the client retries
    // uploads) is hidden while that lease is live. Once it is released the
    // failure is listed: the events do not say which run it belongs to.
    w.svc
        .record_attempt(&w.alice, &failed_attempt(&r, AttemptOutcome::Failed, None))
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());
    w.svc
        .release_task(&w.alice, &r, None, None, None, false)
        .await
        .unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "failed_attempt").len(),
        1
    );

    // Closing the task ends it.
    set_state(&w, &w.alice, &r, TaskState::Canceled).await;
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());
}

#[tokio::test]
async fn a_late_success_does_not_hide_a_later_failure() {
    let w = world().await;
    let r = task(&w, "login").await;
    // Run 1 succeeds and releases to review; its upload is delayed.
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.alice, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    set_state(&w, &w.alice, &r, TaskState::Ready).await;
    // Run 2 fails and is recorded.
    w.clock.advance(MINUTE);
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.alice, &r, None, None, None, false)
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.alice, &failed_attempt(&r, AttemptOutcome::Failed, None))
        .await
        .unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "failed_attempt").len(),
        1
    );
    // Run 1's success arrives afterwards.
    w.clock.advance(MINUTE);
    w.svc
        .record_attempt(
            &w.alice,
            &failed_attempt(&r, AttemptOutcome::Succeeded, None),
        )
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    assert_eq!(of_kind(&items, "failed_attempt").len(), 1, "{items:?}");
}

#[tokio::test]
async fn two_failures_with_no_claim_between_are_one_item() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.alice, &r, None, None, None, false)
        .await
        .unwrap();
    for e in ["first", "second"] {
        w.svc
            .record_attempt(
                &w.alice,
                &failed_attempt(&r, AttemptOutcome::Failed, Some(e)),
            )
            .await
            .unwrap();
    }
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "failed_attempt");
    assert_eq!(got.len(), 1, "{items:?}");
    assert_eq!(got[0].detail.as_deref(), Some("second"));

    // The newest is the one recorded last, even if the clock stepped back.
    w.clock.advance(10 * MINUTE);
    for (e, at) in [
        ("third", START + 10 * MINUTE),
        ("fourth", START + 5 * MINUTE),
    ] {
        w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
        w.clock.set(at);
        w.svc
            .release_task(&w.alice, &r, None, None, None, false)
            .await
            .unwrap();
        w.svc
            .record_attempt(
                &w.alice,
                &failed_attempt(&r, AttemptOutcome::Failed, Some(e)),
            )
            .await
            .unwrap();
    }
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "failed_attempt");
    assert_eq!(got.len(), 1, "{items:?}");
    assert_eq!(got[0].detail.as_deref(), Some("fourth"));
}

#[tokio::test]
async fn failed_attempt_whose_release_failed_is_listed_once_the_lease_is_gone() {
    let w = world().await;
    // The run's release never happened: claim, then the failed attempt.
    let r = task(&w, "login").await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    w.svc
        .record_attempt(&w.alice, &failed_attempt(&r, AttemptOutcome::Failed, None))
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "failed_attempt").is_empty());
    w.clock.advance(11 * MINUTE);
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "failed_attempt").len(),
        1
    );
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "failed_attempt").len(),
        1
    );
    // A release by hand after that is not a redispatch.
    w.svc
        .release_task(&w.alice, &r, None, None, None, true)
        .await
        .unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "failed_attempt").len(),
        1
    );

    // The lease was swept during the run, so the release was refused.
    let s = task(&w, "signup").await;
    w.svc
        .claim_task(&w.alice, &s, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    w.svc
        .record_attempt(&w.alice, &failed_attempt(&s, AttemptOutcome::Failed, None))
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    assert!(
        of_kind(&items, "failed_attempt")
            .iter()
            .any(|i| i.task == s),
        "{items:?}"
    );
}

#[tokio::test]
async fn open_questions_come_from_the_latest_handoff_only() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();

    // No section, and an empty "None" section: nothing waits.
    w.svc
        .write_handoff(&w.alice, &r, &handoff("## Goal\nx\n## How to verify\nrun"))
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "open_questions").is_empty());
    w.clock.advance(MINUTE);
    w.svc
        .write_handoff(
            &w.alice,
            &r,
            &handoff("## Open questions\nNone.\n## Left to do\nx"),
        )
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "open_questions").is_empty());

    w.clock.advance(MINUTE);
    w.svc
        .write_handoff(
            &w.alice,
            &r,
            &handoff("## Goal\nx\n## Open questions\n- Keep the old API?\n## Left to do\ny"),
        )
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "open_questions");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].since, START + 2 * MINUTE);
    assert_eq!(got[0].detail.as_deref(), Some("- Keep the old API?"));

    // A later handoff that answers them clears the item.
    w.clock.advance(MINUTE);
    w.svc
        .write_handoff(
            &w.alice,
            &r,
            &handoff("## Open questions\n\n## Left to do\nz"),
        )
        .await
        .unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "open_questions").is_empty());

    // A closed task's open questions wait on no one.
    w.svc
        .write_handoff(&w.alice, &r, &handoff("## Open questions\n- Ship it?"))
        .await
        .unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "open_questions").len(),
        1
    );
    set_state(&w, &w.alice, &r, TaskState::Done).await;
    assert!(of_kind(&attention(&w, &w.alice).await, "open_questions").is_empty());
}

#[tokio::test]
async fn expired_lease_on_an_in_progress_task_is_listed_swept_or_not() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(9 * MINUTE);
    assert!(of_kind(&attention(&w, &w.alice).await, "lease_expired").is_empty());

    // Expired, not yet swept.
    w.clock.advance(2 * MINUTE);
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "lease_expired");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].since, START + 10 * MINUTE);
    assert!(got[0].why.contains("alice"), "{}", got[0].why);

    // Swept back to ready: still listed, since the sweep time.
    w.svc.sweep_expired_leases().await.unwrap();
    let items = attention(&w, &w.alice).await;
    let got = of_kind(&items, "lease_expired");
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].since, START + 11 * MINUTE);

    // Claimed again: gone.
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert!(of_kind(&attention(&w, &w.alice).await, "lease_expired").is_empty());
}

#[tokio::test]
async fn an_expired_lease_on_a_task_in_review_is_not_a_stalled_task() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    set_state(&w, &w.alice, &r, TaskState::Review).await;
    w.clock.advance(20 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");
    assert_eq!(of_kind(&items, "review").len(), 1);
}

#[tokio::test]
async fn blocked_tasks_are_listed() {
    let w = world().await;
    let r = task(&w, "login").await;
    assert!(of_kind(&attention(&w, &w.alice).await, "blocked").is_empty());
    set_state(&w, &w.alice, &r, TaskState::Blocked).await;
    let items = attention(&w, &w.alice).await;
    assert_eq!(of_kind(&items, "blocked").len(), 1);
}

#[tokio::test]
async fn order_is_kind_then_oldest_first() {
    let w = world().await;
    let a = task(&w, "a").await;
    let b = task_in(&w, &w.alice, "API", "b").await;
    let c = task(&w, "c").await;
    set_state(&w, &w.alice, &c, TaskState::Blocked).await;
    w.clock.advance(MINUTE);
    set_state(&w, &w.alice, &b, TaskState::Review).await;
    w.clock.advance(MINUTE);
    set_state(&w, &w.alice, &a, TaskState::Review).await;

    let items = attention(&w, &w.alice).await;
    let order: Vec<(&str, &str)> = items
        .iter()
        .map(|i| (i.kind.as_str(), i.task.as_str()))
        .collect();
    // b entered review before a; blocked sorts after review.
    assert_eq!(
        order,
        vec![
            ("review", b.as_str()),
            ("review", a.as_str()),
            ("blocked", c.as_str())
        ]
    );

    // One project only.
    let only = w.svc.attention(&w.alice, Some("api")).await.unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].task, b);
}

#[tokio::test]
async fn attention_respects_project_visibility() {
    let w = world().await;
    let secret = task_in(&w, &w.carol, "OPS", "ops review").await;
    set_state(&w, &w.carol, &secret, TaskState::Review).await;
    let mine = task(&w, "web review").await;
    set_state(&w, &w.alice, &mine, TaskState::Review).await;

    let alice = attention(&w, &w.alice).await;
    assert_eq!(alice.len(), 1);
    assert_eq!(alice[0].task, mine);
    let carol = attention(&w, &w.carol).await;
    assert_eq!(carol.len(), 1);
    assert_eq!(carol[0].task, secret);

    // Naming a project the caller cannot see fails the way a missing one does.
    assert!(matches!(
        w.svc.attention(&w.alice, Some("OPS")).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        w.svc
            .catch_up(
                &w.alice,
                &CatchUpQuery {
                    projects: vec!["OPS".into()],
                    ..Default::default()
                }
            )
            .await,
        Err(Error::NotFound(_))
    ));
}

fn since(ms: i64) -> CatchUpQuery {
    CatchUpQuery {
        since: Some(ms),
        ..Default::default()
    }
}

#[tokio::test]
async fn catch_up_windows_events_and_reports_holders() {
    let w = world().await;
    let old = task(&w, "before the window").await;
    w.clock.advance(10 * MINUTE);
    let window_start = w.clock.now();
    w.clock.advance(MINUTE);
    let r = task(&w, "in the window").await;
    w.svc
        .claim_task(&w.alice, &r, Some(60), None)
        .await
        .unwrap();
    w.svc
        .write_handoff(
            &w.alice,
            &r,
            &handoff("## Goal\nAdd login\n## Left to do\n- wire the form\n## Open questions\nNone"),
        )
        .await
        .unwrap();
    w.svc
        .record_attempt(
            &w.alice,
            &failed_attempt(&r, AttemptOutcome::Failed, Some("boom")),
        )
        .await
        .unwrap();
    w.clock.advance(MINUTE);

    let c = w
        .svc
        .catch_up(&w.alice, &since(window_start))
        .await
        .unwrap();
    assert_eq!(c.since_source, "explicit");
    assert!(c.events.iter().all(|e| e.at > window_start));
    assert!(
        c.events
            .iter()
            .all(|e| e.task.as_deref() != Some(old.as_str()))
    );
    let kinds: Vec<&str> = c.events.iter().map(|e| e.kind.as_str()).collect();
    assert_eq!(
        kinds,
        [
            "task_created",
            "task_claimed",
            "handoff_written",
            "attempt_recorded"
        ]
    );
    assert!(
        c.events.windows(2).all(|p| p[0].id < p[1].id),
        "oldest first"
    );
    let h = c.events[2].handoff.as_ref().unwrap();
    assert_eq!(h.title, "Add login");
    assert_eq!(h.left_to_do.as_deref(), Some("- wire the form"));
    assert_eq!(c.events[3].data["outcome"], "failed");
    assert_eq!(c.events[0].task_title.as_deref(), Some("in the window"));
    assert_eq!(c.holding.len(), 1);
    assert_eq!(c.holding[0].task, r);
    assert_eq!(c.holding[0].holder, "alice");

    // A window that starts after everything is empty.
    let none = w
        .svc
        .catch_up(&w.alice, &since(w.clock.now()))
        .await
        .unwrap();
    assert!(none.events.is_empty());
    // The window includes everything from the start of time.
    let all = w.svc.catch_up(&w.alice, &since(0)).await.unwrap();
    assert!(all.events.len() > c.events.len());
}

fn task_events(c: &autobahn_server::service::CatchUp) -> usize {
    c.events.iter().filter(|e| e.task.is_some()).count()
}

#[tokio::test]
async fn catch_up_scopes_to_projects_and_visibility() {
    let w = world().await;
    let web = task(&w, "w").await;
    let api = task_in(&w, &w.alice, "API", "a").await;
    task_in(&w, &w.carol, "OPS", "o").await;

    let all = w.svc.catch_up(&w.alice, &since(0)).await.unwrap();
    assert_eq!(
        task_events(&all),
        2,
        "carol's project is not visible: {all:?}"
    );
    assert!(
        all.events
            .iter()
            .all(|e| e.project.as_deref() != Some("OPS"))
    );
    let one = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(0),
                projects: vec!["web".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(task_events(&one), 1);
    assert!(
        one.events
            .iter()
            .all(|e| e.project.as_deref() == Some("WEB"))
    );
    assert_eq!(
        one.events.last().unwrap().task.as_deref(),
        Some(web.as_str())
    );
    let two = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(0),
                projects: vec!["web".into(), "api".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let tasks: Vec<_> = two.events.iter().filter_map(|e| e.task.clone()).collect();
    assert_eq!(tasks, [web, api]);
    let carol = w.svc.catch_up(&w.carol, &since(0)).await.unwrap();
    assert_eq!(task_events(&carol), 1);
    assert!(
        carol
            .events
            .iter()
            .all(|e| e.project.as_deref() == Some("OPS"))
    );
}

#[tokio::test]
async fn catch_up_without_since_starts_at_the_previous_catch_up() {
    let w = world().await;
    task(&w, "one").await;
    w.clock.advance(MINUTE);

    let first = w
        .svc
        .catch_up(&w.alice, &CatchUpQuery::default())
        .await
        .unwrap();
    assert_eq!(first.since_source, "default_window");
    assert_eq!(task_events(&first), 1);

    w.clock.advance(MINUTE);
    task(&w, "two").await;
    w.clock.advance(MINUTE);
    let second = w
        .svc
        .catch_up(&w.alice, &CatchUpQuery::default())
        .await
        .unwrap();
    assert_eq!(second.since_source, "last_catch_up");
    assert_eq!(second.since, None);
    assert_eq!(first.through_event, second.events[0].id - 1);
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].task_title.as_deref(), Some("two"));

    // An explicit start does not move the mark; another actor has its own.
    w.svc.catch_up(&w.alice, &since(0)).await.unwrap();
    let third = w
        .svc
        .catch_up(&w.alice, &CatchUpQuery::default())
        .await
        .unwrap();
    assert_eq!(third.through_event, second.through_event);
    assert!(third.events.is_empty());
}

#[tokio::test]
async fn truncated_catch_up_does_not_skip_events() {
    let w = world().await;
    w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    for i in 0..3 {
        task(&w, &format!("t{i}")).await;
        w.clock.advance(MINUTE);
    }
    let q = CatchUpQuery {
        limit: Some(2),
        ..Default::default()
    };
    let first = w.svc.catch_up(&w.alice, &q).await.unwrap();
    assert!(first.truncated);
    assert_eq!(first.events.len(), 2);
    let second = w.svc.catch_up(&w.alice, &q).await.unwrap();
    assert!(!second.truncated);
    let titles: Vec<_> = first
        .events
        .iter()
        .chain(&second.events)
        .filter_map(|e| e.task_title.clone())
        .collect();
    assert!(titles.contains(&"t2".to_string()), "{titles:?}");
}

fn all(limit: Option<i64>) -> CatchUpQuery {
    CatchUpQuery {
        limit,
        ..Default::default()
    }
}

#[tokio::test]
async fn same_millisecond_events_beyond_the_limit_page_through_completely() {
    let w = world().await;
    // The clock does not move: every event has the same timestamp.
    let mut want = Vec::new();
    for i in 0..7 {
        want.push(task(&w, &format!("t{i}")).await);
    }
    // Drain the project_created events first.
    let mut got: Vec<String> = Vec::new();
    for _ in 0..10 {
        let page = w.svc.catch_up(&w.alice, &all(Some(3))).await.unwrap();
        got.extend(page.events.iter().filter_map(|e| e.task.clone()));
        if !page.truncated {
            break;
        }
    }
    assert_eq!(got, want);
    let again = w.svc.catch_up(&w.alice, &all(Some(3))).await.unwrap();
    assert!(again.events.is_empty() && !again.truncated);
}

#[tokio::test]
async fn an_event_in_the_same_millisecond_as_the_previous_call_is_returned() {
    let w = world().await;
    task(&w, "one").await;
    let first = w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    // Same millisecond as the previous call.
    let two = task(&w, "two").await;
    let second = w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    assert_eq!(second.events.len(), 1);
    assert_eq!(second.events[0].task.as_deref(), Some(two.as_str()));
    assert!(second.through_event > first.through_event);
}

#[tokio::test]
async fn a_project_scoped_catch_up_leaves_the_mark() {
    let w = world().await;
    w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    let api = task_in(&w, &w.alice, "API", "a").await;
    let narrow = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                projects: vec!["web".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(narrow.events.is_empty());
    let wide = w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    let tasks: Vec<_> = wide.events.iter().filter_map(|e| e.task.clone()).collect();
    assert_eq!(tasks, [api]);
}

#[tokio::test]
async fn catch_up_includes_doc_and_project_events() {
    let w = world().await;
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "notes",
            "Notes",
            "body",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .update_project(
            &w.alice,
            "API",
            None,
            Some("new summary"),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    let c = w.svc.catch_up(&w.alice, &since(0)).await.unwrap();
    let kinds: Vec<_> = c.events.iter().map(|e| e.kind.as_str()).collect();
    // The two early project_updated events are world() turning the
    // projects' lead placement off.
    assert_eq!(
        kinds,
        [
            "project_created",
            "project_created",
            "project_updated",
            "project_updated",
            "doc_written",
            "project_updated"
        ]
    );
    let projects: Vec<_> = c.events.iter().map(|e| e.project.as_deref()).collect();
    assert_eq!(
        projects,
        [
            Some("WEB"),
            Some("API"),
            Some("WEB"),
            Some("API"),
            Some("WEB"),
            Some("API")
        ]
    );
}

#[tokio::test]
async fn after_event_pages_an_explicit_window_without_touching_the_mark() {
    let w = world().await;
    // Every event has the same timestamp, more of them than the limit.
    let mut want = Vec::new();
    for i in 0..5 {
        want.push(task(&w, &format!("t{i}")).await);
    }
    let mut q = CatchUpQuery {
        since: Some(START - 1),
        projects: vec!["WEB".into()],
        limit: Some(2),
        ..Default::default()
    };
    let mut got: Vec<String> = Vec::new();
    for _ in 0..10 {
        let page = w.svc.catch_up(&w.alice, &q).await.unwrap();
        got.extend(page.events.iter().filter_map(|e| e.task.clone()));
        if !page.truncated {
            break;
        }
        q.after_event = Some(page.events.last().unwrap().id);
    }
    assert_eq!(got, want);

    // after_event alone: no time bound, mark neither read nor moved.
    let only = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                after_event: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(only.since_source, "after_event");
    assert_eq!(only.since, None);
    let first = w.svc.catch_up(&w.alice, &all(None)).await.unwrap();
    assert_eq!(first.since_source, "default_window");
}

/// A reviewer's claim on a task in review expires: listed as an expired lease
/// until swept, then as a review again. Moving it to ready afterwards does
/// not turn the old sweep into an expired-lease item, because that sweep sent
/// the task to review.
#[tokio::test]
async fn an_expired_review_claim_is_listed_once_and_not_after_moving_to_ready() {
    let w = world().await;
    let r = task(&w, "login").await;
    set_state(&w, &w.alice, &r, TaskState::Review).await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "review").is_empty(), "{items:?}");
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");

    w.clock.advance(11 * MINUTE);
    let items = attention(&w, &w.alice).await;
    assert_eq!(of_kind(&items, "lease_expired").len(), 1, "{items:?}");
    assert!(of_kind(&items, "review").is_empty(), "{items:?}");

    w.svc.sweep_expired_leases().await.unwrap();
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");
    assert_eq!(of_kind(&items, "review").len(), 1, "{items:?}");
    let last = w
        .svc
        .get_task(&w.alice, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(last.data["state"], "in_progress");
    assert_eq!(last.data["to"], "review");

    set_state(&w, &w.alice, &r, TaskState::Ready).await;
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");
}

/// A `lease_expired` event recorded before the sweeper wrote `to` counts as
/// a sweep to ready.
#[tokio::test]
async fn a_swept_lease_event_without_to_is_listed() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    sqlx::query("UPDATE events SET data = json_remove(data, '$.to') WHERE kind = 'lease_expired'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    assert_eq!(of_kind(&items, "lease_expired").len(), 1, "{items:?}");
}

#[tokio::test]
async fn swept_then_released_to_ready_is_not_an_expired_lease() {
    let w = world().await;
    let r = task(&w, "login").await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        of_kind(&attention(&w, &w.alice).await, "lease_expired").len(),
        1
    );
    w.clock.advance(MINUTE);
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.alice, &r, Some(TaskState::Ready), None, None, false)
        .await
        .unwrap();
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");
}

#[tokio::test]
async fn holding_lists_only_visible_leases() {
    let w = world().await;
    let o = task_in(&w, &w.carol, "OPS", "o").await;
    w.svc.claim_task(&w.carol, &o, None, None).await.unwrap();
    let a = w.svc.catch_up(&w.alice, &since(0)).await.unwrap();
    assert!(a.holding.is_empty(), "{:?}", a.holding);
    let c = w.svc.catch_up(&w.carol, &since(0)).await.unwrap();
    assert_eq!(c.holding.len(), 1);
}

#[tokio::test]
async fn an_expired_lease_on_a_blocked_task_is_not_an_in_progress_expiry() {
    let w = world().await;
    let r = task(&w, "login").await;
    set_state(&w, &w.alice, &r, TaskState::Blocked).await;
    w.svc
        .claim_task(&w.alice, &r, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    set_state(&w, &w.alice, &r, TaskState::Ready).await;
    let items = attention(&w, &w.alice).await;
    assert!(of_kind(&items, "lease_expired").is_empty(), "{items:?}");
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

async fn blocked_on(w: &W, r: &str, v: &str) -> Result<(), Error> {
    w.svc
        .update_task(
            &w.alice,
            r,
            TaskPatch {
                blocked_on: Some(v.into()),
                ..Default::default()
            },
        )
        .await
        .map(|_| ())
}

#[tokio::test]
async fn blocked_on_external_is_left_out_of_attention() {
    let w = world().await;
    let unset = task(&w, "unset").await;
    let person = task(&w, "person").await;
    let ext = task(&w, "ext").await;
    for r in [&unset, &person, &ext] {
        set_state(&w, &w.alice, r, TaskState::Blocked).await;
    }
    blocked_on(&w, &person, "person").await.unwrap();
    blocked_on(&w, &ext, "external").await.unwrap();
    let items = attention(&w, &w.alice).await;
    let listed: Vec<_> = of_kind(&items, "blocked")
        .iter()
        .map(|i| i.task.clone())
        .collect();
    assert_eq!(listed.len(), 2, "{items:?}");
    assert!(listed.contains(&unset) && listed.contains(&person));
    // Still visible to get_task.
    let t = w.svc.get_task(&w.alice, &ext).await.unwrap();
    assert_eq!(t.task.blocked_on.as_deref(), Some("external"));
    // Leaving blocked clears the mark; blocking again lists it.
    set_state(&w, &w.alice, &ext, TaskState::Ready).await;
    assert_eq!(
        w.svc
            .get_task(&w.alice, &ext)
            .await
            .unwrap()
            .task
            .blocked_on,
        None
    );
    set_state(&w, &w.alice, &ext, TaskState::Blocked).await;
    assert_eq!(of_kind(&attention(&w, &w.alice).await, "blocked").len(), 3);
}

#[tokio::test]
async fn blocked_on_is_validated() {
    let w = world().await;
    let r = task(&w, "x").await;
    assert!(matches!(
        blocked_on(&w, &r, "external").await,
        Err(Error::Invalid(_))
    ));
    set_state(&w, &w.alice, &r, TaskState::Blocked).await;
    assert!(matches!(
        blocked_on(&w, &r, "robot").await,
        Err(Error::Invalid(_))
    ));
    blocked_on(&w, &r, "external").await.unwrap();
    blocked_on(&w, &r, "").await.unwrap();
    assert_eq!(of_kind(&attention(&w, &w.alice).await, "blocked").len(), 1);
}

#[tokio::test]
async fn a_held_actor_cannot_change_blocked_on() {
    let w = world().await;
    let r = task(&w, "x").await;
    set_state(&w, &w.alice, &r, TaskState::Blocked).await;
    let held = w.svc.set_actor_intake("alice", None, "held").await.unwrap();
    // `external` takes a task out of the owner's feed, so a held actor may
    // neither set it...
    let set = w
        .svc
        .update_task(
            &held,
            &r,
            TaskPatch {
                blocked_on: Some("external".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(set, Err(Error::Forbidden(_))), "{set:?}");
    assert_eq!(of_kind(&attention(&w, &w.alice).await, "blocked").len(), 1);
    // ...nor clear one a trusted actor set.
    blocked_on(&w, &r, "external").await.unwrap();
    let clear = w
        .svc
        .update_task(
            &held,
            &r,
            TaskPatch {
                blocked_on: Some(String::new()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(clear, Err(Error::Forbidden(_))), "{clear:?}");
    assert!(of_kind(&attention(&w, &w.alice).await, "blocked").is_empty());
}

#[tokio::test]
async fn parking_an_experiment_marks_the_wait_external_and_claiming_clears_it() {
    let w = world().await;
    let r = task(&w, "exp").await;
    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                labels: Some(vec!["experiment".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.svc
        .claim_task(&w.alice, &r, Default::default(), None)
        .await
        .unwrap();
    let h = NewHandoff {
        body: "## Done\n\nautobahn-park: systemslab 0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b\n".into(),
        code: None,
        agent: None,
    };
    w.svc
        .release_task(
            &w.alice,
            &r,
            Some(TaskState::Blocked),
            None,
            Some(&h),
            false,
        )
        .await
        .unwrap();
    let t = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.task.blocked_on.as_deref(), Some("external"));
    assert!(of_kind(&attention(&w, &w.alice).await, "blocked").is_empty());
    // The resumed dispatch claims the task (it stays blocked, still marked)
    // and its release to review clears the mark.
    w.svc
        .claim_task(&w.alice, &r, Default::default(), None)
        .await
        .unwrap();
    w.svc
        .release_task(&w.alice, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    assert_eq!(
        w.svc.get_task(&w.alice, &r).await.unwrap().task.blocked_on,
        None
    );
}

/// Fixtures in WEB, one task per task kind: review, failed_attempt,
/// open_questions, two lease_expired (one swept back to ready, one not yet
/// swept), proposed, and two blocked (`blocked_on` person and unset).
async fn every_task_kind_fixtures(w: &W) {
    let review = task(w, "review me").await;
    set_state(w, &w.alice, &review, TaskState::Review).await;

    let failed = task(w, "failed").await;
    w.svc
        .claim_task(&w.alice, &failed, None, None)
        .await
        .unwrap();
    w.svc
        .release_task(&w.alice, &failed, None, None, None, false)
        .await
        .unwrap();
    w.svc
        .record_attempt(
            &w.alice,
            &failed_attempt(&failed, AttemptOutcome::Failed, Some("boom")),
        )
        .await
        .unwrap();

    let questions = task(w, "questions").await;
    w.svc
        .claim_task(&w.alice, &questions, None, None)
        .await
        .unwrap();
    w.svc
        .write_handoff(
            &w.alice,
            &questions,
            &handoff("## Open questions\n- Ship it?"),
        )
        .await
        .unwrap();
    w.svc
        .release_task(&w.alice, &questions, None, None, None, false)
        .await
        .unwrap();

    // Swept: the sweep sends it back to ready.
    let swept = task(w, "expired, swept").await;
    w.svc
        .claim_task(&w.alice, &swept, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    let t = w.svc.get_task(&w.alice, &swept).await.unwrap();
    assert_eq!(t.task.state, "ready");
    // Not yet swept: still in progress with a lease past its expiry.
    let unswept = task(w, "expired, unswept").await;
    w.svc
        .claim_task(&w.alice, &unswept, Some(10), None)
        .await
        .unwrap();
    w.clock.advance(11 * MINUTE);

    let held = w.svc.set_actor_intake("alice", None, "held").await.unwrap();
    w.svc
        .create_task(
            &held,
            NewTask {
                project: "WEB".into(),
                title: "proposed".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Owner-actionable: blocked on a person, and blocked with it unset.
    let person = task(w, "blocked on person").await;
    let unset = task(w, "blocked unset").await;
    for r in [&person, &unset] {
        set_state(w, &w.alice, r, TaskState::Blocked).await;
    }
    blocked_on(w, &person, "person").await.unwrap();
}

/// How many items of each task kind `items` has, in `ATTENTION_KINDS` order
/// up to `proposed`.
fn task_kind_counts(items: &[AttentionItem]) -> Vec<(&'static str, usize)> {
    [
        "review",
        "failed_attempt",
        "open_questions",
        "lease_expired",
        "blocked",
        "proposed",
    ]
    .into_iter()
    .map(|k| (k, of_kind(items, k).len()))
    .collect()
}

#[tokio::test]
async fn lead_enabled_leaves_out_review_and_open_questions_only() {
    let w = world().await;
    set_leads(&w.svc, &w.alice, "web", true).await;
    every_task_kind_fixtures(&w).await;
    assert_eq!(LEAD_HANDLED_KINDS, ["review", "open_questions"]);

    // With leads enabled, review and open_questions are the lead's; the
    // failed attempt, both expired leases, both blocked tasks and the
    // proposal still page.
    let on = [
        ("review", 0),
        ("failed_attempt", 1),
        ("open_questions", 0),
        ("lease_expired", 2),
        ("blocked", 2),
        ("proposed", 1),
    ];
    let items = attention(&w, &w.alice).await;
    assert_eq!(task_kind_counts(&items), on, "{items:?}");

    // With leads disabled, every kind pages: the person is the only
    // reviewer and triager there.
    set_leads(&w.svc, &w.alice, "web", false).await;
    let items = attention(&w, &w.alice).await;
    assert_eq!(
        task_kind_counts(&items),
        [
            ("review", 1),
            ("failed_attempt", 1),
            ("open_questions", 1),
            ("lease_expired", 2),
            ("blocked", 2),
            ("proposed", 1),
        ],
        "{items:?}"
    );

    // And back on: left out again.
    set_leads(&w.svc, &w.alice, "web", true).await;
    let items = attention(&w, &w.alice).await;
    assert_eq!(task_kind_counts(&items), on, "{items:?}");
}

#[tokio::test]
async fn lead_enabled_filters_per_project() {
    let w = world().await;
    // Leads run in WEB; API is the person's own.
    set_leads(&w.svc, &w.alice, "web", true).await;
    let web = task(&w, "web review").await;
    set_state(&w, &w.alice, &web, TaskState::Review).await;
    let api = task_in(&w, &w.alice, "API", "api review").await;
    set_state(&w, &w.alice, &api, TaskState::Review).await;

    let items = attention(&w, &w.alice).await;
    let review: Vec<_> = of_kind(&items, "review")
        .iter()
        .map(|i| i.task.clone())
        .collect();
    assert_eq!(review, std::slice::from_ref(&api), "{items:?}");
    // Scoped to the lead-enabled project, its review does not page.
    assert!(
        w.svc
            .attention(&w.alice, Some("WEB"))
            .await
            .unwrap()
            .is_empty()
    );
    let only = w.svc.attention(&w.alice, Some("API")).await.unwrap();
    assert_eq!(only.len(), 1);
    assert_eq!(only[0].task, api);
}

#[tokio::test]
async fn open_questions_lists_an_owner_question_with_leads_enabled() {
    use autobahn_server::service::questions::{NewQuestion, QuestionOption};

    let w = world().await;
    set_leads(&w.svc, &w.alice, "web", true).await;
    let r = task(&w, "needs the owner").await;
    w.svc
        .ask_owner(
            &w.alice,
            &r,
            &NewQuestion {
                question: "Ship it?".into(),
                context: None,
                options: vec![
                    QuestionOption {
                        id: "yes".into(),
                        label: "Yes".into(),
                        detail: None,
                    },
                    QuestionOption {
                        id: "no".into(),
                        label: "No".into(),
                        detail: None,
                    },
                ],
                recommendation: "yes".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // An owner question is not an attention kind; it reaches the owner
    // through `open_questions` (the web Inbox), which lead.enabled does not
    // filter: the lead asked, so the owner must answer. tests/web.rs checks
    // the Inbox itself.
    let qs = w.svc.open_questions(&w.alice).await.unwrap();
    assert_eq!(qs.len(), 1);
    assert_eq!(qs[0].task, r);
}

/// The `blocked_on` of each `task_released` event of `r`, oldest first.
async fn released_blocked_on(w: &W, r: &str) -> Vec<serde_json::Value> {
    w.svc
        .get_task(&w.alice, r)
        .await
        .unwrap()
        .history
        .iter()
        .filter(|e| e.kind == "task_released")
        .map(|e| {
            e.data
                .get("blocked_on")
                .cloned()
                .expect("task_released carries blocked_on")
        })
        .collect()
}

/// `task_released` records the `blocked_on` the release leaves (AB-4043;
/// docs/pipeline.md section 3.2), so the stage at a past time need not
/// replay the release rule: `external` for a parked experiment, null for a
/// release to blocked that does not park, and null when it leaves blocked.
#[tokio::test]
async fn task_released_records_blocked_on() {
    let w = world().await;
    let r = task(&w, "exp").await;
    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                labels: Some(vec!["experiment".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let parks = NewHandoff {
        body: "## Done\n\nautobahn-park: systemslab 0198a1b2-c3d4-7e5f-8a9b-0c1d2e3f4a5b\n".into(),
        code: None,
        agent: None,
    };
    let release = |state: TaskState, h: Option<NewHandoff>| {
        let w = &w;
        let r = r.clone();
        async move {
            w.svc
                .claim_task(&w.alice, &r, Default::default(), None)
                .await
                .unwrap();
            w.svc
                .release_task(&w.alice, &r, Some(state), None, h.as_ref(), false)
                .await
                .unwrap();
        }
    };
    // Parked on an experiment: external.
    release(TaskState::Blocked, Some(parks.clone())).await;
    // Resumed and released to review: cleared.
    release(TaskState::Review, None).await;
    // Released to blocked without park lines: unset.
    release(TaskState::Blocked, Some(handoff("## Done\nwaiting"))).await;
    assert_eq!(
        released_blocked_on(&w, &r).await,
        [
            serde_json::json!("external"),
            serde_json::Value::Null,
            serde_json::Value::Null,
        ]
    );
    // The event agrees with the column the release left.
    assert_eq!(
        w.svc.get_task(&w.alice, &r).await.unwrap().task.blocked_on,
        None
    );
}
