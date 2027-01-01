//! Seed a database for reviewing the web UI by eye (AB-3999).
//!
//! Writes a SQLite file with generic data at a realistic volume: one busy
//! project (NOVA, ~150 open tasks, a live lead, parked experiments, open
//! and answered owner questions, attempts, reviews and usage), one small
//! project that needs the owner (MILO), and one quiet project (ZEPH).
//! History is written through the public service calls under a manual
//! clock that starts 45 days in the past and ends at the real now, so
//! ages and heatmaps look as they would in production.
//!
//! ```text
//! cargo run -p autobahn-server --example seed_ui_fixture -- ui-fixture.db
//! cargo run -p autobahn-server -- --db ui-fixture.db serve
//! ```
//!
//! Then open http://127.0.0.1:7400/. Re-running refuses an existing file,
//! so a stale fixture is never half-overwritten: delete the file first.

use autobahn_server::clock::Clock;
use autobahn_server::model::{
    AgentInfo, AttemptOutcome, NewAttempt, NewHandoff, NewReview, TaskState,
};
use autobahn_server::service::clients::{LeadSettingsUpdate, NewClientRegistration};
use autobahn_server::service::leads::NewLeadClaim;
use autobahn_server::service::questions::{NewAnswer, NewQuestion, QuestionOption};
use autobahn_server::service::{
    ActorSettings, DocScope, NewTask, NewWorkstream, Service, TaskPatch,
};
use autobahn_types::lead::{LeadWindow, NewLeadUsage};
use autobahn_types::usage::Usage;

const DAY: i64 = 24 * 60 * 60 * 1000;
const HOUR: i64 = 60 * 60 * 1000;
const MINUTE: i64 = 60 * 1000;

/// Title stems for the busy project's backlog, cycled with a counter so
/// titles vary without any real data. All generic: this repository is
/// public.
const STEMS: [&str; 10] = [
    "Rotate the signing key for",
    "Speed up the nightly build of",
    "Add retries to",
    "Trim the logs of",
    "Document the failure modes of",
    "Migrate the config of",
    "Cache the lookups in",
    "Remove the dead flag from",
    "Measure the cold start of",
    "Tighten the timeouts in",
];
const AREAS: [&str; 8] = [
    "the checkout flow",
    "the payment worker",
    "the catalog sync",
    "the email sender",
    "the rate limiter",
    "the search index",
    "the session store",
    "the export job",
];

fn title(n: usize) -> String {
    format!("{} {}", STEMS[n % STEMS.len()], AREAS[n % AREAS.len()])
}

fn usage(n: usize) -> Usage {
    Usage {
        input_tokens: Some(40_000 + (n as i64 % 7) * 9_000),
        output_tokens: Some(6_000 + (n as i64 % 5) * 2_500),
        cache_read_tokens: Some(900_000 + (n as i64 % 11) * 120_000),
        cache_write_tokens: Some(30_000),
        turns: Some(25 + (n as i64 % 9) * 8),
        api_ms: None,
        cost_usd: Some(1.10 + (n as f64 % 6.0) * 0.85),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let path = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "ui-fixture.db".into());
    if std::path::Path::new(&path).exists() {
        anyhow::bail!("{path} exists; delete it first");
    }
    let now = chrono::Utc::now().timestamp_millis();
    let clock = Clock::manual(now - 45 * DAY);
    let svc = Service::open_with_clock(&format!("sqlite:{path}?mode=rwc"), clock.clone()).await?;

    // People and agents. "dana" is the owner; workers and the lead are her
    // tokens, as dispatch mints them; "scout" is a held finder that files
    // research flags.
    let dana = svc.create_user("dana", "Dana", true).await?;
    svc.create_customer(None, "acme", "Acme").await?;
    svc.add_member("acme", "dana").await?;
    let (worker, _) = svc.create_token("dana", Some("pi"), "w1").await?;
    let (lead, _) = svc
        .create_token("dana", Some("claude-code"), "lead")
        .await?;
    let (scout, _) = svc
        .create_token_with(
            "dana",
            Some("scout"),
            "scout",
            ActorSettings {
                held: true,
                can_accept: false,
                can_claim: false,
            },
        )
        .await?;
    svc.set_actor_files_flags("dana", Some("scout"), true)
        .await?;

    for (key, name, summary, repo) in [
        (
            "NOVA",
            "Checkout service",
            "The **checkout service**: cart, payment and receipts.\n\n\
             Runs as one binary; deploys from `main` nightly.",
            Some("example/checkout"),
        ),
        ("MILO", "Mobile app", "", Some("example/mobile")),
        ("ZEPH", "Data pipeline", "", None),
    ] {
        svc.create_project(&dana, "acme", key, name, summary, repo)
            .await?;
    }
    // NOVA runs under an automatic lead; MILO and ZEPH do not.
    for (key, enabled) in [("NOVA", true), ("MILO", false), ("ZEPH", false)] {
        svc.update_project(
            &dana,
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
        .await?;
    }

    // Workstreams on NOVA.
    for (slug, name, goal) in [
        ("payments", "Payments", "every charge settles exactly once"),
        ("perf", "Performance", "p99 checkout under 400 ms"),
        ("obs", "Observability", "every failure names its cause"),
        (
            "intl",
            "Internationalization",
            "launch in three more locales",
        ),
    ] {
        svc.create_workstream(
            &dana,
            NewWorkstream {
                project: "NOVA".into(),
                slug: slug.into(),
                name: name.into(),
                goal: goal.into(),
                done_condition: None,
                state: None,
            },
        )
        .await?;
    }

    let ws = |n: usize| -> Option<String> {
        match n % 5 {
            0 => Some("payments".into()),
            1 => Some("perf".into()),
            2 => Some("obs".into()),
            3 => Some("intl".into()),
            _ => None,
        }
    };
    let labels = |n: usize| -> Vec<String> {
        match n % 6 {
            0 => vec!["bug".into()],
            1 => vec!["infra".into(), "ci".into()],
            2 => vec!["cleanup".into()],
            _ => vec![],
        }
    };

    // --- 45 to 10 days ago: ZEPH's history and NOVA's done tasks. -------
    for n in 0..60 {
        clock.advance(10 * HOUR);
        let t = svc
            .create_task(
                &dana,
                NewTask {
                    project: "NOVA".into(),
                    title: title(n),
                    body: format!("Done earlier: {}.", title(n).to_lowercase()),
                    acceptance: "It works and the change is deployed.".into(),
                    priority: Some(2),
                    state: Some(TaskState::Ready),
                    workstream: ws(n),
                    labels: labels(n),
                },
            )
            .await?;
        svc.claim_task(&worker, &t.reference, None, None).await?;
        clock.advance(2 * HOUR);
        let a = svc
            .record_attempt(&worker, &attempt(&t.reference, n, true))
            .await?;
        svc.review_attempt(&lead, &t.reference, &a.id, &review("accept", &[]))
            .await?;
        svc.complete_task(&worker, &t.reference, "Merged.", None, None)
            .await?;
    }
    for n in 0..8 {
        clock.advance(6 * HOUR);
        let t = svc
            .create_task(
                &dana,
                NewTask {
                    project: "ZEPH".into(),
                    title: title(n + 3),
                    body: "Pipeline housekeeping.".into(),
                    acceptance: "The daily run is green.".into(),
                    priority: Some(2),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await?;
        svc.claim_task(&worker, &t.reference, None, None).await?;
        svc.complete_task(&worker, &t.reference, "Done.", None, None)
            .await?;
    }

    // --- 10 to 2 days ago: NOVA's open backlog fills up. ----------------
    clock.set(now - 10 * DAY);
    for n in 0..70 {
        clock.advance(90 * MINUTE);
        svc.create_task(
            &dana,
            NewTask {
                project: "NOVA".into(),
                title: title(n + 7),
                body: format!(
                    "{} It fails about once a week; see the runbook.",
                    "The current behaviour is wrong in a slow path."
                ),
                acceptance: "A test pins the fix.".into(),
                priority: Some(if n % 9 == 0 { 1 } else { 2 }),
                state: None,
                workstream: ws(n),
                labels: labels(n),
            },
        )
        .await?;
    }
    for n in 0..25 {
        clock.advance(70 * MINUTE);
        svc.create_task(
            &dana,
            NewTask {
                project: "NOVA".into(),
                title: title(n + 2),
                body: "Groomed and ready to pick up.".into(),
                acceptance: "CI is green; the journal names the change.".into(),
                priority: Some(if n % 7 == 0 { 1 } else { 2 }),
                state: Some(TaskState::Ready),
                workstream: ws(n + 1),
                labels: labels(n + 2),
            },
        )
        .await?;
    }

    // Blocked tasks: three parked experiments (park lines in the newest
    // handoff, blocked_on external), four waiting on a person, three on
    // something external with no experiment.
    for n in 0..10 {
        clock.advance(3 * HOUR);
        let experiment = n < 3;
        let t = svc
            .create_task(
                &dana,
                NewTask {
                    project: "NOVA".into(),
                    title: if experiment {
                        format!("Measure allocator {n} against the baseline")
                    } else {
                        title(n + 5)
                    },
                    body: "Needs a decision or an external result.".into(),
                    acceptance: "The blocking condition is gone.".into(),
                    priority: Some(2),
                    state: Some(TaskState::Ready),
                    workstream: ws(n),
                    labels: if experiment {
                        vec!["experiment".into()]
                    } else {
                        vec![]
                    },
                },
            )
            .await?;
        svc.claim_task(&worker, &t.reference, None, None).await?;
        let handoff = if experiment {
            format!(
                "# Goal\n\nMeasure allocator {n}.\n\n## Done\n\n- launched the run\n\n\
                 ## Left to do\n\n- read the result\n\n\
                 autobahn-park: systemslab 7f2c{:04x}-0000-4000-8000-000000000000\n",
                n
            )
        } else {
            "# Goal\n\nShip it.\n\n## Left to do\n\n- waiting\n".to_string()
        };
        svc.release_task(
            &worker,
            &t.reference,
            Some(TaskState::Blocked),
            Some("parked"),
            Some(&NewHandoff {
                body: handoff,
                code: None,
                agent: None,
            }),
            false,
        )
        .await?;
        let blocked_on = if experiment || n >= 7 {
            "external"
        } else {
            "person"
        };
        svc.update_task(
            &dana,
            &t.reference,
            TaskPatch {
                blocked_on: Some(blocked_on.into()),
                ..Default::default()
            },
        )
        .await?;
    }

    // Review: twelve tasks with an attempt each; four rejected (rework
    // pending), the rest unreviewed or accepted-but-unmerged.
    let mut review_refs = Vec::new();
    for n in 0..12 {
        clock.advance(2 * HOUR);
        let t = svc
            .create_task(
                &dana,
                NewTask {
                    project: "NOVA".into(),
                    title: title(n + 4),
                    body: "In review.".into(),
                    acceptance: "Reviewer accepts.".into(),
                    priority: Some(2),
                    state: Some(TaskState::Ready),
                    workstream: ws(n + 2),
                    labels: labels(n),
                },
            )
            .await?;
        svc.claim_task(&worker, &t.reference, None, None).await?;
        clock.advance(HOUR);
        svc.write_handoff(
            &worker,
            &t.reference,
            &NewHandoff {
                body: "# Goal\n\nThe fix.\n\n## Done\n\n- the change, with a test\n\n\
                       ## Left to do\n\n- nothing\n"
                    .into(),
                code: None,
                agent: None,
            },
        )
        .await?;
        let a = svc
            .record_attempt(&worker, &attempt(&t.reference, n, n % 5 != 4))
            .await?;
        svc.release_task(
            &worker,
            &t.reference,
            Some(TaskState::Review),
            None,
            None,
            false,
        )
        .await?;
        if n % 3 == 0 {
            svc.review_attempt(
                &lead,
                &t.reference,
                &a.id,
                &review(
                    "reject",
                    &[
                        "the retry loop never backs off",
                        "no test for the empty cart",
                    ],
                ),
            )
            .await?;
        } else if n % 3 == 1 {
            svc.review_attempt(&lead, &t.reference, &a.id, &review("accept", &[]))
                .await?;
        }
        review_refs.push(t.reference);
    }

    // --- The last two days: live work, questions, proposals, flags. -----
    clock.set(now - 2 * DAY);

    // Owner questions: answered history first, open ones last. ask_owner
    // refuses a done task, so the answered ones sit on review tasks.
    for (i, r) in review_refs.iter().skip(4).take(4).enumerate() {
        let q = svc
            .ask_owner(
                &lead,
                r,
                &NewQuestion {
                    question: format!(
                        "Keep the old {} endpoint alive while the new one bakes?",
                        AREAS[i % AREAS.len()]
                    ),
                    context: Some("Two internal callers still hit it weekly.".into()),
                    options: vec![
                        opt("keep", "Keep it for a release"),
                        opt("drop", "Drop it now"),
                    ],
                    recommendation: "keep".into(),
                    ..Default::default()
                },
            )
            .await?;
        clock.advance(3 * HOUR);
        svc.answer_question(
            &dana,
            &q.question.id,
            &NewAnswer {
                answer: if i % 2 == 0 { "keep" } else { "drop" }.into(),
                note: (i == 0).then(|| "One release, then drop it.".into()),
            },
        )
        .await?;
    }
    clock.advance(4 * HOUR);
    let open_questions: Vec<(&str, &str, &str, &str)> = vec![
        (
            "Raise the checkout timeout from 2 s to 5 s?",
            "p99 is 1.9 s; the payment provider answers in 4 s under load.",
            "raise",
            "hold",
        ),
        (
            "Ship the locale fallback before the translations land?",
            "Three locales are 80% translated.",
            "ship",
            "wait",
        ),
        (
            "Delete the legacy export job?",
            "No run since 60 days; the dashboard it fed is gone.",
            "delete",
            "keep",
        ),
    ];
    for (i, (q, ctx, a, b)) in open_questions.iter().enumerate() {
        svc.ask_owner(
            &lead,
            &review_refs[i],
            &NewQuestion {
                question: (*q).into(),
                context: Some((*ctx).into()),
                options: vec![opt(a, a), opt(b, b)],
                recommendation: (*a).into(),
                ..Default::default()
            },
        )
        .await?;
        clock.advance(2 * HOUR);
    }
    // One open question on MILO, which has no lead client at all.
    let milo_task = svc
        .create_task(
            &dana,
            NewTask {
                project: "MILO".into(),
                title: "Pick the crash reporter".into(),
                body: "Two candidates, both fine.".into(),
                acceptance: "One is wired in.".into(),
                priority: Some(2),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await?;
    svc.ask_owner(
        &lead,
        &milo_task.reference,
        &NewQuestion {
            question: "Crash reporter A or B?".into(),
            context: None,
            options: vec![opt("a", "Reporter A"), opt("b", "Reporter B")],
            recommendation: "a".into(),
            ..Default::default()
        },
    )
    .await?;

    // A needs-owner task with the question in its body and no owner
    // question: the inbox counts it as "needs conversion" (AB-3986) and the
    // pipeline's Waiting band does not list it (AB-4045).
    svc.create_task(
        &dana,
        NewTask {
            project: "NOVA".into(),
            title: "Decide the receipt retention period".into(),
            body: "Legal wants a number. 90 days or 7 years?".into(),
            acceptance: "The number is in the config.".into(),
            priority: Some(2),
            state: None,
            workstream: None,
            labels: vec!["needs-owner".into()],
        },
    )
    .await?;

    // Proposed tasks and research flags from the held scout.
    for n in 0..18 {
        clock.advance(40 * MINUTE);
        svc.create_task(
            &scout,
            NewTask {
                project: "NOVA".into(),
                title: format!("{} (proposal)", title(n + 1)),
                body: "Spotted while reading the code; cheap to do now.".into(),
                ..Default::default()
            },
        )
        .await?;
    }
    for n in 0..7 {
        clock.advance(25 * MINUTE);
        svc.create_task(
            &scout,
            NewTask {
                project: "NOVA".into(),
                title: format!("Read: a paper on {}", AREAS[n % AREAS.len()]),
                body: "Abstract looks relevant to the retry design.".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await?;
    }
    for n in 0..2 {
        svc.create_task(
            &scout,
            NewTask {
                project: "MILO".into(),
                title: format!("{} (proposal)", title(n + 6)),
                body: "From the crash logs.".into(),
                ..Default::default()
            },
        )
        .await?;
    }

    // Docs.
    for (project, path, dtitle, body) in [
        (
            "NOVA",
            "runbooks/deploy",
            "Deploying the checkout service",
            "Run `make deploy`. Roll back with `make rollback`.\n\n\
             The deploy takes four minutes; the health check gates it.",
        ),
        (
            "NOVA",
            "design/retries",
            "Retry design",
            "Every outbound call retries three times with jitter.",
        ),
        (
            "NOVA",
            "runbooks/oncall",
            "On-call playbook",
            "Page the owner only when checkout errors exceed 1%.",
        ),
        (
            "MILO",
            "design/releases",
            "Release trains",
            "One train a week; cut on Mondays.",
        ),
    ] {
        svc.write_doc(
            &dana,
            &DocScope {
                customer: None,
                project: Some(project.into()),
            },
            path,
            dtitle,
            body,
            "",
            None,
        )
        .await?;
    }

    // --- The last hours: a live lead, live claims, fresh activity. ------
    clock.set(now - 5 * HOUR);
    svc.register_client(
        &lead,
        "mac-studio-1",
        &NewClientRegistration {
            display: "mac-studio".into(),
            version: "0.1.36".into(),
            tags: vec!["os:macos".into(), "worker:claude".into(), "lead".into()],
            facts: None,
            lead_projects: vec!["NOVA".into()],
            budget: None,
        },
    )
    .await?;
    svc.claim_lead(
        &lead,
        "NOVA",
        &NewLeadClaim {
            session: "lead-session-01".into(),
            client: Some("mac-studio-1".into()),
            ..Default::default()
        },
    )
    .await?;
    // Lead windows over the last days for the usage pages.
    let windows: Vec<LeadWindow> = (0..6)
        .map(|i| LeadWindow {
            started_at: now - (i + 1) * 7 * HOUR,
            ended_at: now - (i + 1) * 7 * HOUR + 40 * MINUTE,
            model: Some("opus-4".into()),
            usage: usage(i as usize),
        })
        .collect();
    svc.record_lead_usage(
        &lead,
        "NOVA",
        &NewLeadUsage {
            session_id: "lead-session-01".into(),
            agent_id: None,
            windows,
        },
    )
    .await?;

    // Eight tasks in progress right now with live leases (claimed in the
    // last 40 minutes), and one claimed earlier on a 30-minute lease that
    // has run out. The database holds it as in progress with an expired
    // lease, but `serve` sweeps expired leases at startup, so the served
    // pages show it as ready with a `lease_expired` event in its history.
    let stale = svc
        .create_task(
            &dana,
            NewTask {
                project: "NOVA".into(),
                title: "Chase the flaky login test".into(),
                body: "Claimed this morning; the worker died.".into(),
                acceptance: "The test is deflaked.".into(),
                priority: Some(2),
                state: Some(TaskState::Ready),
                workstream: None,
                labels: vec![],
            },
        )
        .await?;
    svc.claim_task(&worker, &stale.reference, Some(30), None)
        .await?;
    clock.set(now - 40 * MINUTE);
    for n in 0..8 {
        clock.advance(4 * MINUTE);
        let t = svc
            .create_task(
                &dana,
                NewTask {
                    project: "NOVA".into(),
                    title: title(n + 8),
                    body: "Being worked on.".into(),
                    acceptance: "Tests pass.".into(),
                    priority: Some(2),
                    state: Some(TaskState::Ready),
                    workstream: ws(n),
                    labels: vec![],
                },
            )
            .await?;
        svc.claim_task(&worker, &t.reference, Some(120), None)
            .await?;
    }

    // Turn MILO's automatic lead on and run the alert check 90 minutes
    // ago, before any client has registered. MILO has no lead demand, so
    // the alert raised is NOVA's ("no client can lead NOVA"), with its push
    // notification. `serve` runs the check again at startup and clears it,
    // because the lead lease seeded below is held; the served inbox shows
    // no alert row, and the alert stays in `lead_alerts` as cleared.
    clock.set(now - 90 * MINUTE);
    svc.update_project(
        &dana,
        "MILO",
        None,
        None,
        None,
        None,
        None,
        Some(&LeadSettingsUpdate {
            enabled: Some(true),
            ..Default::default()
        }),
    )
    .await?;
    svc.check_lead_alerts(30).await?;

    // Fail the first due push notification (on this fixture, an owner
    // question's) so the inbox's failed table has a row; the rest stay
    // pending, as they are on a server with no --notify-url.
    if let Some(n) = svc.due_notifications(1).await?.into_iter().next() {
        for _ in 0..6 {
            svc.record_notification_attempt(&n.id, &[], Some("connect timeout (10 s)"))
                .await
                .ok();
        }
    }

    // The lead claimed this morning and its lease ran out; a fresh session
    // holds the lease now, so the project page shows a live lead.
    clock.set(now - 8 * MINUTE);
    svc.register_client(
        &lead,
        "mac-studio-1",
        &NewClientRegistration {
            display: "mac-studio".into(),
            version: "0.1.36".into(),
            tags: vec!["os:macos".into(), "worker:claude".into(), "lead".into()],
            facts: None,
            lead_projects: vec!["NOVA".into()],
            // The Accounts page (AB-5349): one paced subscription, one at
            // a share of 1.
            budget: Some(fixture_budget(now - 8 * MINUTE)),
        },
    )
    .await?;
    svc.claim_lead(
        &lead,
        "NOVA",
        &NewLeadClaim {
            session: "lead-session-02".into(),
            client: Some("mac-studio-1".into()),
            ..Default::default()
        },
    )
    .await?;

    clock.set(now - 3 * MINUTE);
    svc.write_handoff(
        &worker,
        &review_refs[0],
        &NewHandoff {
            body: "# Goal\n\nRework after review.\n\n## Done\n\n- backoff added\n\n\
                   ## Left to do\n\n- re-run the slow suite\n"
                .into(),
            code: None,
            agent: None,
        },
    )
    .await?;

    // A second machine, seen a minute ago, with every state the Accounts
    // page draws: running, paused, a share of 0, unlimited, unknown, and
    // a reading past its age.
    clock.set(now - MINUTE);
    svc.register_client(
        &lead,
        "build-box-1",
        &NewClientRegistration {
            display: "build-box".into(),
            version: "0.1.36".into(),
            tags: vec!["os:linux".into(), "worker:claude".into(), "lead".into()],
            facts: None,
            lead_projects: vec!["NOVA".into()],
            budget: Some(fixture_budget_states(now - MINUTE)),
        },
    )
    .await?;

    println!("Seeded {path}.");
    println!("Serve it: cargo run -p autobahn-server -- --db {path} serve");
    Ok(())
}

/// A review by claude-code on opus-4 with the given verdict and findings.
/// `NewReview` has required fields without a `Default`, so it is built
/// from JSON, as a client would send it.
fn review(verdict: &str, findings: &[&str]) -> NewReview {
    serde_json::from_value(serde_json::json!({
        "verdict": verdict,
        "findings": findings,
        "agent": {"agent": "claude-code", "model": "opus-4"},
    }))
    .expect("a literal NewReview parses")
}

fn opt(id: &str, label: &str) -> QuestionOption {
    QuestionOption {
        id: id.into(),
        label: label.into(),
        detail: None,
    }
}

fn agent(name: &str, model: &str) -> AgentInfo {
    AgentInfo {
        agent: name.into(),
        model: Some(model.into()),
        ..Default::default()
    }
}

fn attempt(task: &str, n: usize, ok: bool) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: agent("pi", "sonnet-4"),
        worker: Some("mac-studio".into()),
        outcome: if ok {
            AttemptOutcome::Succeeded
        } else {
            AttemptOutcome::Failed
        },
        error: (!ok).then(|| "the slow suite timed out".into()),
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: Some((20 * MINUTE + (n as i64 % 7) * 3 * MINUTE) as u64),
        prompt: "p".into(),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: None,
        prompt_template: None,
        prompt_template_version: None,
        usage: Some(usage(n)),
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

/// A budget summary for `/accounts`, read at `at`, with invented names.
fn fixture_budget(at: i64) -> autobahn_types::budget::BudgetReport {
    let t = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .expect("a time in range")
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let resets = t(at + 3 * 24 * 60 * MINUTE);
    serde_json::from_value(serde_json::json!({
        "at": t(at),
        "subscriptions": [
            {
                "name": "team-max", "vendor": "claude", "automatic_share": 0.5,
                "pacing": "linear", "burn_window_hours": 12.0, "burn_share": 1.0,
                "state": "under", "phase": "paced", "used_percent": 21.4,
                "allowed_percent": 28.6, "resets_at": resets, "read_at": t(at),
                "workers": ["claude"], "leads": true, "lead_projects": ["NOVA"],
            },
            {
                "name": "spare-pro", "vendor": "claude", "automatic_share": 1.0,
                "pacing": "none", "burn_window_hours": 0.0, "burn_share": 1.0,
                "state": "over_limit", "used_percent": 100.0,
                "allowed_percent": 100.0, "resets_at": resets, "read_at": t(at),
                "workers": [], "leads": true, "lead_projects": ["NOVA"],
            },
        ],
    }))
    .expect("the fixture budget is valid")
}

/// A budget summary with every badge and a stale reading, read at `at`,
/// with invented names.
fn fixture_budget_states(at: i64) -> autobahn_types::budget::BudgetReport {
    let t = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .expect("a time in range")
            .to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
    };
    let resets = t(at + 2 * 24 * 60 * MINUTE);
    let sub = |name: &str, share: f64, state: &str, used: Option<f64>, allowed: Option<f64>| {
        serde_json::json!({
            "name": name, "vendor": "claude", "automatic_share": share,
            "pacing": "linear", "burn_window_hours": 12.0, "burn_share": 1.0,
            "state": state, "phase": used.map(|_| "paced"),
            "used_percent": used, "allowed_percent": allowed,
            "resets_at": used.map(|_| resets.clone()),
            "read_at": used.map(|_| t(at)),
            "workers": ["claude"], "leads": false,
        })
    };
    let mut stale = sub("night-shift", 0.5, "under", Some(12.5), Some(35.7));
    stale["read_at"] = t(at - 40 * MINUTE).into();
    stale["unread"] = "expired".into();
    let mut unknown = sub("fresh-login", 0.5, "unknown", None, None);
    unknown["unread"] = "not_signed_in".into();
    let mut unlimited = sub("overflow", 1.0, "unlimited", Some(3.0), Some(100.0));
    unlimited["pacing"] = "none".into();
    unlimited["phase"] = serde_json::Value::Null;
    serde_json::from_value(serde_json::json!({
        "at": t(at),
        "subscriptions": [
            sub("day-shift", 0.5, "over_paced", Some(41.0), Some(35.7)),
            unknown,
            stale,
            unlimited,
            sub("reserve", 0.0, "over_spent", Some(8.0), Some(0.0)),
        ],
        "left_out": {"subscriptions": 0, "routes": 1},
    }))
    .expect("the fixture budget is valid")
}
