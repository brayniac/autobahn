//! The model scorecard (AB-543): each column from fixture attempts and
//! reviews.

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, NewAttempt, NewReview, TaskState, Verdict,
};
use autobahn_server::service::scorecard::{KindSource, Scorecard, ScorecardRow};
use autobahn_server::service::{NewTask, NewWorkstream, Service};
use autobahn_server::usage::Usage;

const DAY: i64 = 24 * 60 * 60 * 1000;
/// 2026-12-01T12:00:00Z.
const START: i64 = 1_796_126_400_000;

struct World {
    svc: Service,
    clock: Clock,
    alice: Actor,
    worker: Actor,
    reviewer: Actor,
}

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
    for key in ["WEB", "OPS"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    svc.create_workstream(
        &alice,
        NewWorkstream {
            project: "WEB".into(),
            slug: "web-ui".into(),
            name: "Web UI".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    World {
        svc,
        clock,
        alice,
        worker,
        reviewer,
    }
}

async fn task(w: &World, project: &str, labels: &[&str], workstream: Option<&str>) -> String {
    let t = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: project.into(),
                title: "t".into(),
                state: Some(TaskState::Ready),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                workstream: workstream.map(str::to_string),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    // Only an actor that has claimed a task may record an attempt at it.
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    w.svc
        .release_task(&w.worker, &t, None, None, None, false)
        .await
        .unwrap();
    t
}

/// What an attempt's run cost: minutes, and tokens and dollars when recorded.
struct Run {
    minutes: u64,
    usage: Option<(i64, f64)>,
    failed: bool,
}

/// The same run, recorded as a failed attempt.
fn failed(r: Run) -> Run {
    Run { failed: true, ..r }
}

fn run(minutes: u64, tokens: i64, cost: f64) -> Run {
    Run {
        minutes,
        usage: Some((tokens, cost)),
        failed: false,
    }
}

/// An attempt on `task` by `model` through worker `pi`, then each review in
/// `verdicts`. A second is added to the clock so attempts keep their order.
async fn attempt(w: &World, task: &str, model: &str, r: Run, verdicts: &[Verdict]) {
    w.clock.advance(1000);
    let a = w
        .svc
        .record_attempt(
            &w.worker,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: task.into(),
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some(model.into()),
                    ..Default::default()
                },
                worker: Some("pi".into()),
                outcome: if r.failed {
                    AttemptOutcome::Failed
                } else {
                    AttemptOutcome::Succeeded
                },
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(r.minutes * 60_000),
                prompt: "p".into(),
                prompt_sources: vec![],
                trajectory: None,
                trajectory_format: None,
                diff: None,
                prompt_template: None,
                prompt_template_version: None,
                // Split across two columns: the total is what counts.
                usage: r.usage.map(|(tokens, cost)| Usage {
                    input_tokens: Some(tokens - 1),
                    output_tokens: Some(1),
                    cost_usd: Some(cost),
                    ..Default::default()
                }),
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap();
    for v in verdicts {
        w.clock.advance(1000);
        review(w, task, &a.id, *v).await;
    }
}

/// A review of the attempt, at the clock's current time.
async fn review(w: &World, task: &str, attempt_id: &str, v: Verdict) {
    let findings = match v {
        Verdict::Reject => vec!["wrong".into()],
        Verdict::Accept => vec![],
    };
    w.svc
        .review_attempt(
            &w.reviewer,
            task,
            attempt_id,
            &NewReview {
                findings,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude-opus-5-5".into()),
                    ..Default::default()
                }),
                ..serde_json::from_value(serde_json::json!({ "verdict": v.as_str() })).unwrap()
            },
        )
        .await
        .unwrap();
}

use Verdict::{Accept, Reject};

fn row<'a>(s: &'a Scorecard, kind: &str, model: &str) -> &'a ScorecardRow {
    s.rows
        .iter()
        .find(|r| r.kind == kind && r.model.as_deref() == Some(model))
        .unwrap_or_else(|| panic!("no {kind}/{model} row: {:#?}", s.rows))
}

async fn scorecard(w: &World, projects: Option<&[&str]>, from: Option<&str>) -> Scorecard {
    let keys: Option<Vec<String>> = projects.map(|p| p.iter().map(|k| k.to_string()).collect());
    w.svc
        .model_scorecard(&w.alice, keys.as_deref(), from)
        .await
        .unwrap()
}

#[tokio::test]
async fn each_column_counts_tasks_by_model_and_kind() {
    let w = world().await;
    // Rejected twice, accepted on the third attempt.
    let retried = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &retried, "m1", run(10, 100, 1.0), &[Reject]).await;
    attempt(&w, &retried, "m1", run(20, 200, 2.0), &[Reject]).await;
    attempt(&w, &retried, "m1", run(30, 300, 3.0), &[Accept]).await;
    // Accepted on the first attempt, in another project.
    w.clock.advance(3 * DAY);
    let first = task(&w, "OPS", &["bug"], None).await;
    attempt(&w, &first, "m1", run(40, 400, 4.0), &[Accept]).await;
    // Never accepted, and one attempt nobody reviewed.
    let never = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &never, "m1", run(50, 500, 5.0), &[Reject]).await;
    attempt(&w, &never, "m1", run(999, 9999, 99.0), &[]).await;

    let s = scorecard(&w, None, None).await;
    assert_eq!(s.rows.len(), 1, "{:#?}", s.rows);
    let r = row(&s, "bug", "m1");
    assert_eq!(r.kind_source, KindSource::Label);
    assert_eq!(r.worker.as_deref(), Some("pi"));
    assert_eq!((r.tasks, r.attempts, r.unreviewed), (3, 5, 1));
    assert_eq!((s.reviewed_attempts, s.unreviewed_attempts), (5, 1));
    assert!(r.small_sample);
    assert_eq!(r.first_accepted, 1);
    assert_eq!(r.first_acceptance_rate, Some(1.0 / 3.0));
    assert_eq!(r.ever_accepted, 2);
    assert_eq!(r.ever_acceptance_rate, Some(2.0 / 3.0));
    // 3 attempts on the retried task, 1 on the other.
    assert_eq!(r.mean_attempts_to_accept, Some(2.0));
    assert_eq!(r.timed_attempts, 5);
    assert_eq!(r.median_ms, Some(30 * 60_000));
    assert_eq!(r.p90_ms, Some(50 * 60_000));
    assert_eq!((r.attempts_with_tokens, r.attempts_with_cost), (6, 6));
    assert_eq!(r.failed, 0);
    // All six attempts, the unreviewed one included.
    assert_eq!(r.tokens_per_accepted_task, Some(11499.0 / 2.0));
    assert_eq!(r.cost_per_accepted_task_usd, Some(114.0 / 2.0));
    assert_eq!(r.first_seen, "2026-12-01");
    assert_eq!(r.last_seen, "2026-12-04");
}

#[tokio::test]
async fn a_task_rejected_twice_then_accepted_is_three_attempts() {
    let w = world().await;
    let t = task(&w, "WEB", &["feature"], None).await;
    attempt(&w, &t, "m1", run(1, 1, 0.1), &[Reject]).await;
    attempt(&w, &t, "m1", run(1, 1, 0.1), &[Reject]).await;
    attempt(&w, &t, "m1", run(1, 1, 0.1), &[Accept]).await;
    let s = scorecard(&w, None, None).await;
    let r = row(&s, "feature", "m1");
    assert_eq!((r.tasks, r.first_accepted, r.ever_accepted), (1, 0, 1));
    assert_eq!(r.first_acceptance_rate, Some(0.0));
    assert_eq!(r.ever_acceptance_rate, Some(1.0));
    assert_eq!(r.mean_attempts_to_accept, Some(3.0));
}

#[tokio::test]
async fn each_model_counts_its_own_attempts_on_a_shared_task() {
    let w = world().await;
    let t = task(&w, "WEB", &["docs"], None).await;
    attempt(&w, &t, "m1", run(1, 10, 0.1), &[Reject]).await;
    attempt(&w, &t, "m2", run(2, 20, 0.2), &[Accept]).await;
    let s = scorecard(&w, None, None).await;
    let m1 = row(&s, "docs", "m1");
    assert_eq!((m1.tasks, m1.ever_accepted), (1, 0));
    assert_eq!(m1.mean_attempts_to_accept, None);
    assert_eq!(m1.tokens_per_accepted_task, None);
    assert_eq!(m1.cost_per_accepted_task_usd, None);
    // m2's first attempt is the task's second.
    let m2 = row(&s, "docs", "m2");
    assert_eq!((m2.tasks, m2.first_accepted), (1, 1));
}

#[tokio::test]
async fn the_latest_review_is_the_attempts_verdict() {
    let w = world().await;
    let a = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &a, "then-rejected", run(1, 1, 0.1), &[Accept, Reject]).await;
    let b = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &b, "then-accepted", run(1, 1, 0.1), &[Reject, Accept]).await;
    let s = scorecard(&w, None, None).await;
    assert_eq!(row(&s, "bug", "then-rejected").ever_accepted, 0);
    assert_eq!(row(&s, "bug", "then-accepted").ever_accepted, 1);
}

#[tokio::test]
async fn of_two_reviews_at_the_same_time_the_greater_id_is_the_verdict() {
    let w = world().await;
    // In each case the review with the greater id is the one made first, so
    // neither insertion order nor verdict decides the result.
    for (model, winner) in [("accept-wins", Accept), ("reject-wins", Reject)] {
        let t = task(&w, "WEB", &["bug"], None).await;
        attempt(&w, &t, model, run(1, 1, 0.1), &[]).await;
        let attempt_id: String = sqlx::query_scalar("SELECT id FROM attempts WHERE model = ?")
            .bind(model)
            .fetch_one(w.svc.pool())
            .await
            .unwrap();
        let loser = match winner {
            Accept => Reject,
            Reject => Accept,
        };
        for (id, verdict) in [("b", winner), ("a", loser)] {
            review(&w, &t, &attempt_id, verdict).await;
            sqlx::query("UPDATE reviews SET id = ? WHERE attempt_id = ? AND verdict = ?")
                .bind(format!("{model}-{id}"))
                .bind(&attempt_id)
                .bind(verdict.as_str())
                .execute(w.svc.pool())
                .await
                .unwrap();
        }
        let times: i64 = sqlx::query_scalar(
            "SELECT COUNT(DISTINCT created_at) FROM reviews WHERE attempt_id = ?",
        )
        .bind(&attempt_id)
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
        assert_eq!(times, 1);
    }
    let s = scorecard(&w, None, None).await;
    assert_eq!(row(&s, "bug", "accept-wins").ever_accepted, 1);
    assert_eq!(row(&s, "bug", "reject-wins").ever_accepted, 0);
}

#[tokio::test]
async fn failed_attempts_are_counted_and_their_cost_is_the_tasks() {
    let w = world().await;
    let t = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &t, "m1", failed(run(1, 10, 1.0)), &[]).await;
    attempt(&w, &t, "m1", failed(run(2, 20, 2.0)), &[]).await;
    attempt(&w, &t, "m1", run(3, 30, 3.0), &[Accept]).await;
    let s = scorecard(&w, None, None).await;
    let r = row(&s, "bug", "m1");
    assert_eq!((r.failed, r.unreviewed, r.attempts), (2, 2, 1));
    // Not rejections: the accepted attempt is the first reviewed one.
    assert_eq!((r.tasks, r.first_accepted), (1, 1));
    assert_eq!(r.mean_attempts_to_accept, Some(1.0));
    assert_eq!(r.median_ms, Some(3 * 60_000));
    assert_eq!(r.tokens_per_accepted_task, Some(60.0));
    assert_eq!(r.cost_per_accepted_task_usd, Some(6.0));

    // A reviewed failure counts too, and a task with only a failed attempt
    // adds its cost and no task.
    let u = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &u, "m1", failed(run(4, 40, 4.0)), &[Reject]).await;
    let v = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &v, "m1", failed(run(5, 50, 5.0)), &[]).await;
    let s = scorecard(&w, None, None).await;
    let r = row(&s, "bug", "m1");
    assert_eq!((r.failed, r.unreviewed, r.attempts), (4, 3, 2));
    assert_eq!((r.tasks, r.ever_accepted), (2, 1));
    assert_eq!(r.tokens_per_accepted_task, Some(150.0));
    assert_eq!(r.cost_per_accepted_task_usd, Some(15.0));
}

#[tokio::test]
async fn kind_is_the_label_else_the_workstream_else_other() {
    let w = world().await;
    // (labels, workstream, model): a model per case keeps the rows apart.
    let cases: [(&[&str], Option<&str>, &str); 5] = [
        (&["design", "bug"], Some("web-ui"), "two-labels"),
        (&["experiment"], None, "experiment"),
        (&["perf"], Some("web-ui"), "other-label"),
        (&[], Some("web-ui"), "no-label"),
        (&["perf"], None, "nothing"),
    ];
    for (labels, ws, model) in cases {
        let t = task(&w, "WEB", labels, ws).await;
        attempt(&w, &t, model, run(1, 1, 0.1), &[Accept]).await;
    }
    let s = scorecard(&w, None, None).await;
    let got: Vec<(&str, KindSource, &str)> = s
        .rows
        .iter()
        .map(|r| (r.kind.as_str(), r.kind_source, r.model.as_deref().unwrap()))
        .collect();
    assert_eq!(
        got,
        [
            ("design", KindSource::Label, "two-labels"),
            ("experiment", KindSource::Label, "experiment"),
            ("web-ui", KindSource::Workstream, "no-label"),
            ("web-ui", KindSource::Workstream, "other-label"),
            ("other", KindSource::None, "nothing"),
        ]
    );
}

#[tokio::test]
async fn missing_usage_is_counted_and_not_shown_as_zero() {
    let w = world().await;
    let t = task(&w, "WEB", &["bug"], None).await;
    let none = Run {
        minutes: 1,
        usage: None,
        failed: false,
    };
    attempt(&w, &t, "local", none, &[Accept]).await;
    let u = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &u, "mixed", run(1, 10, 0.5), &[Accept]).await;
    let none = Run {
        minutes: 1,
        usage: None,
        failed: false,
    };
    attempt(&w, &u, "mixed", none, &[Accept]).await;
    let s = scorecard(&w, None, None).await;
    let local = row(&s, "bug", "local");
    assert_eq!(local.attempts_with_tokens, 0);
    assert_eq!(local.tokens_per_accepted_task, None);
    assert_eq!(local.cost_per_accepted_task_usd, None);
    let mixed = row(&s, "bug", "mixed");
    assert_eq!((mixed.attempts, mixed.attempts_with_cost), (2, 1));
    assert_eq!(mixed.tokens_per_accepted_task, Some(10.0));
}

#[tokio::test]
async fn a_model_with_only_unreviewed_attempts_has_a_row_without_rates() {
    let w = world().await;
    let t = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &t, "m1", run(1, 1, 0.1), &[]).await;
    let s = scorecard(&w, None, None).await;
    let r = row(&s, "bug", "m1");
    assert_eq!((r.tasks, r.attempts, r.unreviewed), (0, 0, 1));
    assert_eq!(r.first_acceptance_rate, None);
    assert_eq!(r.ever_acceptance_rate, None);
    assert_eq!(r.median_ms, None);
}

#[tokio::test]
async fn ten_tasks_is_not_a_small_sample() {
    let w = world().await;
    for n in 0..10 {
        let t = task(&w, "WEB", &["bug"], None).await;
        attempt(&w, &t, "ten", run(1, 1, 0.1), &[Accept]).await;
        if n < 9 {
            attempt(&w, &t, "nine", run(1, 1, 0.1), &[Accept]).await;
        }
    }
    let s = scorecard(&w, None, None).await;
    assert_eq!(s.min_tasks, 10);
    assert!(!row(&s, "bug", "ten").small_sample);
    assert!(row(&s, "bug", "nine").small_sample);
}

#[tokio::test]
async fn from_keeps_a_task_by_the_day_of_the_models_first_attempt() {
    let w = world().await;
    let early = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &early, "m1", run(1, 1, 0.1), &[Reject]).await;
    w.clock.advance(5 * DAY);
    // A retry inside the period does not bring the early task in.
    attempt(&w, &early, "m1", run(1, 1, 0.1), &[Accept]).await;
    let late = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &late, "m1", run(1, 1, 0.1), &[Accept]).await;

    let s = scorecard(&w, None, Some("2026-12-06")).await;
    assert_eq!(s.from.as_deref(), Some("2026-12-06"));
    let r = row(&s, "bug", "m1");
    assert_eq!((r.tasks, r.attempts, r.first_accepted), (1, 1, 1));
    let all = scorecard(&w, None, Some("2026-12-01")).await;
    let r = row(&all, "bug", "m1");
    assert_eq!((r.tasks, r.attempts, r.first_accepted), (2, 3, 1));
}

#[tokio::test]
async fn projects_narrow_the_report_and_stay_within_what_the_actor_sees() {
    let w = world().await;
    let a = task(&w, "WEB", &["bug"], None).await;
    attempt(&w, &a, "web-model", run(1, 1, 0.1), &[Accept]).await;
    let b = task(&w, "OPS", &["bug"], None).await;
    attempt(&w, &b, "ops-model", run(1, 1, 0.1), &[Accept]).await;
    let s = scorecard(&w, Some(&["web"]), None).await;
    assert_eq!(s.rows.len(), 1);
    row(&s, "bug", "web-model");

    let carol = w.svc.create_user("carol", "Carol", false).await.unwrap();
    let s = w.svc.model_scorecard(&carol, None, None).await.unwrap();
    assert!(s.rows.is_empty(), "{:#?}", s.rows);
    assert!(
        w.svc
            .model_scorecard(&carol, Some(&["WEB".into()]), None)
            .await
            .is_err()
    );
}

#[tokio::test]
async fn tokens_without_cost_are_shown_and_cost_stays_absent() {
    let w = world().await;
    let t = task(&w, "WEB", &["bug"], None).await;
    w.svc.claim_task(&w.worker, &t, None, None).await.unwrap();
    w.svc
        .release_task(&w.worker, &t, None, None, None, false)
        .await
        .unwrap();
    let id = w
        .svc
        .record_attempt(
            &w.worker,
            &NewAttempt {
                task: t.clone(),
                agent: AgentInfo {
                    agent: "antigravity".into(),
                    model: Some("gemini-synth".into()),
                    ..Default::default()
                },
                worker: Some("agy".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(60_000),
                prompt: "p".into(),
                prompt_sources: vec![],
                prompt_template: None,
                prompt_template_version: None,
                trajectory: None,
                trajectory_format: None,
                diff: None,
                usage: Some(Usage {
                    input_tokens: Some(400),
                    output_tokens: Some(100),
                    cache_read_tokens: Some(1500),
                    turns: Some(3),
                    cost_usd: None,
                    ..Default::default()
                }),
                job_id: None,
                served_models: None,
                agent_session_id: None,
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            },
        )
        .await
        .unwrap()
        .id;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t,
            &id,
            &NewReview {
                verdict: Accept,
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
                usage_window: None,
                usage_omitted: None,
            },
        )
        .await
        .unwrap();

    let s = scorecard(&w, None, None).await;
    let r = row(&s, "bug", "gemini-synth");
    assert_eq!(r.attempts_with_tokens, 1);
    assert_eq!(r.attempts_with_cost, 0);
    assert_eq!(r.tokens_per_accepted_task, Some(2000.0));
    assert_eq!(r.cost_per_accepted_task_usd, None);
}
