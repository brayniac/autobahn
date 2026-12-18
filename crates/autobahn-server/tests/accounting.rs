//! Token accounting (AB-146): per-turn breakdowns stored at ingest, review
//! usage, and the task, project and /metrics rollups.

use autobahn_server::dataset;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, NewAttempt, NewHandoff, NewReview, TaskState,
    Verdict,
};
use autobahn_server::service::{NewTask, Service};
use autobahn_types::usage::Usage;

struct World {
    svc: Service,
    alice: Actor,
    worker: Actor,
    reviewer: Actor,
    carol: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    let (reviewer, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    World {
        svc,
        alice,
        worker,
        reviewer,
        carol,
    }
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

fn fixture(name: &str) -> String {
    let p = format!(
        "{}/../autobahn-types/tests/fixtures/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{p}: {e}"))
}

/// One pi assistant turn with the given usage.
fn pi_turn(input: i64, output: i64, cost: f64) -> String {
    format!(
        r#"{{"type":"message","id":"x","message":{{"role":"assistant","content":[],"usage":{{"input":{input},"output":{output},"cacheRead":0,"cacheWrite":0,"cost":{{"total":{cost}}}}}}}}}"#
    )
}

async fn attempt(w: &World, t: &str, trajectory: String, format: &str, model: &str) -> String {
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
            model: Some(model.into()),
            ..Default::default()
        },
        worker: Some("pi-local".into()),
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: Some(h.id),
        duration_ms: Some(1000),
        prompt: format!("p {}", trajectory.len()),
        prompt_sources: vec![],
        trajectory: Some(trajectory),
        trajectory_format: Some(format.into()),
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

fn review(verdict: Verdict, usage: Option<Usage>) -> NewReview {
    let findings = if verdict == Verdict::Reject {
        vec!["wrong".into()]
    } else {
        vec![]
    };
    NewReview {
        usage_window: None,
        usage_omitted: None,
        verdict,
        findings,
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
        usage,
    }
}

fn review_usage(output: i64, cost: f64) -> Usage {
    Usage {
        input_tokens: Some(10),
        output_tokens: Some(output),
        cache_read_tokens: Some(1000),
        cache_write_tokens: Some(100),
        turns: Some(5),
        api_ms: None,
        cost_usd: Some(cost),
    }
}

/// The breakdown is stored at ingest for a project that is not opted in
/// (its trajectory is not kept), and names the large Read as the top
/// context adder.
#[tokio::test]
async fn attempt_usage_summarises_the_stored_breakdown() {
    let w = world().await;
    let t = task(&w).await;
    let id = attempt(
        &w,
        &t,
        fixture("claude-large-tool-result.jsonl"),
        dataset::CLAUDE_STREAM,
        "m",
    )
    .await;
    let stored: Option<String> = sqlx::query_scalar("SELECT trajectory FROM attempts WHERE id = ?")
        .bind(&id)
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(stored, None, "not opted in: trajectory not kept");

    let u = w.svc.attempt_usage(&w.alice, &id, false).await.unwrap();
    let s = u.summary.unwrap();
    assert_eq!(s.turns, 23);
    let top = &s.top_context_adders[0];
    assert_eq!((top.tool.as_str(), top.result_bytes), ("Read", 36828));
    assert!(s.first_context.unwrap() < s.last_context.unwrap());
    assert!(s.cost_split.is_some());
    assert!(u.turns.is_none());
    assert!(u.note.contains("notional"));
    let with_turns = w.svc.attempt_usage(&w.alice, &id, true).await.unwrap();
    assert_eq!(with_turns.turns.unwrap().len(), 23);

    // Another customer's member cannot see it.
    assert!(w.svc.attempt_usage(&w.carol, &id, false).await.is_err());
}

/// An attempt recorded before AB-146 has no breakdown and, for a Claude run
/// with several result lines, usage from the last line only. The backfill
/// recomputes both from the stored trajectory.
#[tokio::test]
async fn backfill_recomputes_usage_and_fills_the_breakdown() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let t = task(&w).await;
    let id = attempt(
        &w,
        &t,
        fixture("claude-subagent-multi-result.jsonl"),
        dataset::CLAUDE_STREAM,
        "m",
    )
    .await;
    // As the old extraction stored it: the last result line's usage.
    sqlx::query("UPDATE attempts SET cache_read_tokens = 427296 WHERE id = ?")
        .bind(&id)
        .execute(w.svc.pool())
        .await
        .unwrap();
    sqlx::query("DELETE FROM attempt_turns")
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert!(
        w.svc
            .attempt_usage(&w.alice, &id, false)
            .await
            .unwrap()
            .summary
            .is_none()
    );
    assert_eq!(w.svc.backfill_usage().await.unwrap(), (1, 1));
    let u = w.svc.attempt_usage(&w.alice, &id, false).await.unwrap();
    assert_eq!(u.usage.unwrap().cache_read_tokens, Some(4_777_311));
    assert!(u.summary.unwrap().subagent_turns > 0);
    assert_eq!(w.svc.backfill_usage().await.unwrap(), (0, 0));
}

/// Two attempts and two reviews: the task rollup sums all four and reports
/// two rounds.
#[tokio::test]
async fn task_rollup_sums_attempts_and_reviews() {
    let w = world().await;
    let t = task(&w).await;
    let a1 = attempt(&w, &t, pi_turn(100, 10, 0.5), dataset::PI_SESSION, "m").await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t,
            &a1,
            &review(Verdict::Reject, Some(review_usage(20, 1.0))),
        )
        .await
        .unwrap();
    let a2 = attempt(&w, &t, pi_turn(200, 30, 0.25), dataset::PI_SESSION, "m").await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t,
            &a2,
            &review(Verdict::Accept, Some(review_usage(40, 2.0))),
        )
        .await
        .unwrap();

    let u = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(u.rounds, 2);
    assert!(u.accepted);
    assert_eq!(u.attempt_totals.input_tokens, 300);
    assert_eq!(u.attempt_totals.output_tokens, 40);
    assert_eq!(u.review_totals.output_tokens, 60);
    assert_eq!(u.review_totals.input_tokens, 20);
    assert_eq!(u.total.input_tokens, 320);
    assert_eq!(u.total.output_tokens, 100);
    assert_eq!(u.total.cache_read_tokens, 2000);
    assert_eq!(
        (u.total.records, u.total.with_usage, u.total.with_cost),
        (4, 4, 4)
    );
    assert!((u.total.cost_usd.unwrap() - 3.75).abs() < 1e-9);

    // Per worker and model: one accepted task cost every attempt and review.
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.workers.len(), 1);
    let wk = &p.workers[0];
    assert_eq!((wk.attempts, wk.reviewed, wk.accepted), (2, 2, 1));
    assert_eq!(wk.attempts_with_cost, 2);
    assert_eq!(wk.acceptance_rate, Some(0.5));
    assert_eq!(wk.tasks_accepted, 1);
    assert!((wk.cost_per_accepted_task_usd.unwrap() - 3.75).abs() < 1e-9);
}

/// A review with usage reaches the task rollup and the review series; one
/// without is accepted as before and counted in neither.
#[tokio::test]
async fn review_usage_reaches_the_rollup_and_metrics() {
    let w = world().await;
    let t = task(&w).await;
    let a = attempt(&w, &t, pi_turn(1, 1, 0.0), dataset::PI_SESSION, "m").await;
    let plain = w
        .svc
        .review_attempt(&w.reviewer, &t, &a, &review(Verdict::Reject, None))
        .await
        .unwrap();
    assert!(plain.usage.is_none());
    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    assert!(!m.contains("autobahn_reviews_with_usage_total{"), "{m}");

    let with = w
        .svc
        .review_attempt(
            &w.reviewer,
            &t,
            &a,
            &review(Verdict::Accept, Some(review_usage(700, 0.5))),
        )
        .await
        .unwrap();
    assert_eq!(with.usage.as_ref().unwrap().output_tokens, Some(700));
    let listed = w.svc.list_attempts(&w.alice, &t).await.unwrap();
    assert_eq!(
        listed[0].reviews[1]
            .usage
            .as_ref()
            .and_then(|u| u.output_tokens),
        Some(700)
    );

    let u = w.svc.task_usage(&w.alice, &t).await.unwrap();
    assert_eq!(
        (u.review_totals.records, u.review_totals.with_usage),
        (2, 1)
    );
    assert_eq!(u.review_totals.output_tokens, 700);

    let m = autobahn_server::metrics::render(&w.svc, &[]).await.unwrap();
    let l = r#"model="m",agent="pi",project="WEB",reviewer_model="claude-opus-5-5""#;
    for expect in [
        format!(r#"autobahn_reviews_with_usage_total{{{l}}} 1"#),
        format!(r#"autobahn_review_tokens_total{{{l},kind="output"}} 700"#),
        format!(r#"autobahn_review_tokens_total{{{l},kind="cache_read"}} 1000"#),
        format!(r#"autobahn_review_turns_total{{{l}}} 5"#),
        format!(r#"autobahn_review_cost_usd_total{{{l}}} 0.5"#),
    ] {
        assert!(m.contains(&expect), "missing {expect}\n{m}");
    }
    // An excluded project contributes no review series.
    let m = autobahn_server::metrics::render(&w.svc, &["WEB".into()])
        .await
        .unwrap();
    assert!(!m.contains("autobahn_review_tokens_total{"), "{m}");
}

/// Out-of-range review usage is dropped field by field, not rejected.
#[tokio::test]
async fn review_usage_is_bounded() {
    let w = world().await;
    let t = task(&w).await;
    let a = attempt(&w, &t, pi_turn(1, 1, 0.0), dataset::PI_SESSION, "m").await;
    let bad = Usage {
        output_tokens: Some(-1),
        cost_usd: Some(f64::INFINITY),
        input_tokens: Some(3),
        ..Default::default()
    };
    let r = w
        .svc
        .review_attempt(&w.reviewer, &t, &a, &review(Verdict::Accept, Some(bad)))
        .await
        .unwrap();
    let u = r.usage.unwrap();
    assert_eq!(
        (u.input_tokens, u.output_tokens, u.cost_usd),
        (Some(3), None, None)
    );
}

/// Reviews are rolled up by prompt_template, so review tiers
/// (`cs:review/t1`, `cs:review/t2`, AB-149) compare by cost and verdict,
/// and each review line of a task names its template.
#[tokio::test]
async fn project_rollup_groups_reviews_by_template() {
    let w = world().await;
    let t = task(&w).await;
    let a1 = attempt(&w, &t, pi_turn(1, 1, 0.0), dataset::PI_SESSION, "m").await;
    let a2 = attempt(&w, &t, pi_turn(1, 1, 0.0), dataset::PI_SESSION, "m").await;
    let with = |v, tmpl: Option<&str>, out, cost| NewReview {
        prompt_template: tmpl.map(str::to_string),
        ..review(v, Some(review_usage(out, cost)))
    };
    for (a, r) in [
        (&a1, with(Verdict::Reject, Some("cs:review/t2"), 300, 3.0)),
        (&a2, with(Verdict::Accept, Some("cs:review/t1"), 50, 0.5)),
        (&a2, with(Verdict::Accept, Some("cs:review/t2"), 200, 2.0)),
        (&a2, with(Verdict::Accept, None, 10, 0.1)),
    ] {
        w.svc.review_attempt(&w.reviewer, &t, a, &r).await.unwrap();
    }
    let p = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    let got: Vec<_> = p
        .review_templates
        .iter()
        .map(|x| {
            (
                x.prompt_template.as_deref(),
                x.reviews,
                x.accepted,
                x.rejected,
                x.totals.output_tokens,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            (None, 1, 1, 0, 10),
            (Some("cs:review/t1"), 1, 1, 0, 50),
            (Some("cs:review/t2"), 2, 1, 1, 500),
        ]
    );
    let u = w.svc.task_usage(&w.alice, &t).await.unwrap();
    let tmpl: Vec<_> = u
        .reviews
        .iter()
        .map(|r| r.prompt_template.as_deref())
        .collect();
    assert_eq!(
        tmpl,
        vec![
            Some("cs:review/t2"),
            Some("cs:review/t1"),
            Some("cs:review/t2"),
            None
        ]
    );
}

/// Uncosted, partially costed and fully costed groups in `project_usage`,
/// `task_usage`, `usage_by_day` and `usage_in_period`: uncosted work never
/// shows as $0.00 (`cost_usd` and `cost_per_accepted_task_usd` are `None`),
/// and partially costed groups keep the summed cost alongside `with_cost` /
/// `attempts_with_cost`.
#[tokio::test]
async fn uncosted_and_partially_costed_groups_never_show_as_free() {
    let w = world().await;

    let record_usage_attempt = |task_ref: String, worker_name: &str, model: &str, usage: Usage| {
        let svc = w.svc.clone();
        let actor = w.worker.clone();
        let worker_name = worker_name.to_string();
        let model = model.to_string();
        async move {
            svc.claim_task(&actor, &task_ref, None, None).await.unwrap();
            svc.release_task(&actor, &task_ref, None, None, None, false)
                .await
                .unwrap();
            let a = NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: task_ref,
                agent: AgentInfo {
                    agent: "antigravity".into(),
                    model: Some(model),
                    ..Default::default()
                },
                worker: Some(worker_name),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: "93d4dfc".into(),
                code: None,
                handoff_id: None,
                duration_ms: Some(1000),
                prompt: "p".into(),
                prompt_sources: vec![],
                trajectory: None,
                trajectory_format: None,
                diff: None,
                prompt_template: None,
                prompt_template_version: None,
                usage: Some(usage),
                sibling_refs: None,
                default_branch_commit: None,
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                idempotency_key: None,
            };
            svc.record_attempt(&actor, &a).await.unwrap().id
        }
    };

    // 1. None costed: accepted attempt with tokens and no cost (even with a
    //    costed review, cost_per_accepted_task_usd stays None because no
    //    attempt in the group has a cost).
    let t_none = task(&w).await;
    let a_none = record_usage_attempt(
        t_none.clone(),
        "agy",
        "gemini-uncosted",
        Usage {
            input_tokens: Some(1000),
            output_tokens: Some(200),
            turns: Some(2),
            cost_usd: None,
            ..Default::default()
        },
    )
    .await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t_none,
            &a_none,
            &review(Verdict::Accept, Some(review_usage(50, 0.50))),
        )
        .await
        .unwrap();

    // 2. Some costed: one $4.00 attempt and one uncosted attempt on two
    //    accepted tasks for the same (worker, model).
    let t_some1 = task(&w).await;
    let a_some1 = record_usage_attempt(
        t_some1.clone(),
        "mixed",
        "mixed-model",
        Usage {
            input_tokens: Some(500),
            output_tokens: Some(100),
            turns: Some(1),
            cost_usd: Some(4.0),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t_some1,
            &a_some1,
            &review(Verdict::Accept, None),
        )
        .await
        .unwrap();

    let t_some2 = task(&w).await;
    let a_some2 = record_usage_attempt(
        t_some2.clone(),
        "mixed",
        "mixed-model",
        Usage {
            input_tokens: Some(600),
            output_tokens: Some(150),
            turns: Some(2),
            cost_usd: None,
            ..Default::default()
        },
    )
    .await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t_some2,
            &a_some2,
            &review(Verdict::Accept, None),
        )
        .await
        .unwrap();

    // 3. All costed: two $3.00 attempts on two accepted tasks.
    let t_all1 = task(&w).await;
    let a_all1 = record_usage_attempt(
        t_all1.clone(),
        "priced",
        "priced-model",
        Usage {
            input_tokens: Some(200),
            output_tokens: Some(50),
            turns: Some(1),
            cost_usd: Some(3.0),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t_all1,
            &a_all1,
            &review(Verdict::Accept, None),
        )
        .await
        .unwrap();

    let t_all2 = task(&w).await;
    let a_all2 = record_usage_attempt(
        t_all2.clone(),
        "priced",
        "priced-model",
        Usage {
            input_tokens: Some(200),
            output_tokens: Some(50),
            turns: Some(1),
            cost_usd: Some(3.0),
            ..Default::default()
        },
    )
    .await;
    w.svc
        .review_attempt(
            &w.reviewer,
            &t_all2,
            &a_all2,
            &review(Verdict::Accept, None),
        )
        .await
        .unwrap();

    let pu = w.svc.project_usage(&w.alice, "WEB").await.unwrap();
    let by_model = |m: &str| {
        pu.workers
            .iter()
            .find(|x| x.model.as_deref() == Some(m))
            .unwrap()
    };

    let none_w = by_model("gemini-uncosted");
    assert_eq!(none_w.attempts, 1);
    assert_eq!(none_w.tasks_accepted, 1);
    assert_eq!(none_w.attempts_with_cost, 0);
    assert_eq!(none_w.attempt_totals.with_cost, 0);
    assert_eq!(none_w.attempt_totals.cost_usd, None);
    assert_eq!(none_w.attempt_totals.tokens(), 1200);
    assert_eq!(none_w.cost_per_accepted_task_usd, None);

    let some_w = by_model("mixed-model");
    assert_eq!(some_w.attempts, 2);
    assert_eq!(some_w.tasks_accepted, 2);
    assert_eq!(some_w.attempts_with_cost, 1);
    assert_eq!(some_w.attempt_totals.with_cost, 1);
    assert_eq!(some_w.attempt_totals.cost_usd, Some(4.0));
    assert_eq!(some_w.cost_per_accepted_task_usd, Some(2.0));

    let all_w = by_model("priced-model");
    assert_eq!(all_w.attempts, 2);
    assert_eq!(all_w.tasks_accepted, 2);
    assert_eq!(all_w.attempts_with_cost, 2);
    assert_eq!(all_w.attempt_totals.with_cost, 2);
    assert_eq!(all_w.attempt_totals.cost_usd, Some(6.0));
    assert_eq!(all_w.cost_per_accepted_task_usd, Some(3.0));

    // task_usage on uncosted attempt + costed review: attempt_totals is None,
    // total has 1 of 2 costed ($0.50).
    let tu = w.svc.task_usage(&w.alice, &t_none).await.unwrap();
    assert_eq!(tu.attempt_totals.cost_usd, None);
    assert_eq!(tu.attempt_totals.with_cost, 0);
    assert_eq!(tu.review_totals.cost_usd, Some(0.50));
    assert_eq!(tu.review_totals.with_cost, 1);
    assert_eq!(tu.total.cost_usd, Some(0.50));
    assert_eq!((tu.total.records, tu.total.with_cost), (2, 1));

    // task_usage on uncosted attempt + uncosted review: total is None.
    let tu_uncosted = w.svc.task_usage(&w.alice, &t_some2).await.unwrap();
    assert_eq!(tu_uncosted.total.cost_usd, None);
    assert_eq!(
        (tu_uncosted.total.records, tu_uncosted.total.with_cost),
        (2, 0)
    );

    // usage_in_period & usage_by_day preserve with_cost and None vs Some.
    let period = w.svc.usage_in_period(&w.alice, "WEB", None).await.unwrap();
    assert_eq!(period.attempts.records, 5);
    assert_eq!(period.attempts.with_cost, 3);
    assert_eq!(period.attempts.cost_usd, Some(10.0));
    let uncosted_row = period
        .by_model
        .iter()
        .find(|m| m.model.as_deref() == Some("gemini-uncosted"))
        .unwrap();
    assert_eq!(uncosted_row.totals.cost_usd, None);
    assert_eq!(uncosted_row.totals.with_cost, 0);

    let daily = w
        .svc
        .usage_by_day(&w.alice, "WEB", None, None)
        .await
        .unwrap();
    assert_eq!(daily.days.len(), 1);
    assert_eq!(daily.days[0].attempts.records, 5);
    assert_eq!(daily.days[0].attempts.with_cost, 3);
    assert_eq!(daily.days[0].attempts.cost_usd, Some(10.0));
}
