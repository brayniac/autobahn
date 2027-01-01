//! The pipeline view of `/p/{KEY}` (AB-4045, docs/pipeline.md section 4)
//! through the real router: the stage view is the default, `?view=board`
//! keeps the board, `?state=` and `?proposed=` without a view still open
//! the board, `?stage=` and unknown values get notes, and the Waiting band
//! lists open questions (on closed tasks too) but not a task whose only
//! signal is the `needs-owner` label.

use autobahn_server::api;
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, NewAttempt, NewHandoff, NewReview, TaskState,
    Verdict,
};
use autobahn_server::service::questions::{NewQuestion, QuestionOption};
use autobahn_server::service::{NewTask, NewWorkstream, Service, TaskPatch};

const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";
const EXP: &str = "01a251ef-0000-7000-8000-000000000001";

struct World {
    base: String,
    svc: Service,
    alice: Actor,
    lead: Actor,
    pi: Actor,
}

async fn world() -> World {
    world_hiding(&[]).await
}

/// A world whose UI hides the projects in `hidden` (`--ui-exclude-project`).
async fn world_hiding(hidden: &[&str]) -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    svc.create_workstream(
        &alice,
        NewWorkstream {
            project: "WEB".into(),
            slug: "login".into(),
            name: "Login".into(),
            goal: "a working login".into(),
            done_condition: None,
            state: None,
        },
    )
    .await
    .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec!["autobahn.internal".into()],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: hidden.iter().map(|p| p.to_string()).collect(),
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World {
        base,
        svc,
        alice,
        lead,
        pi,
    }
}

/// The JSON in the page shell's data block.
async fn data(w: &World, path: &str) -> serde_json::Value {
    let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
    assert_eq!(resp.status().as_u16(), 200, "{path}");
    let body = resp.text().await.unwrap();
    let start = r#"<script type="application/json" id="autobahn-data">"#;
    let from = body.find(start).expect("data block") + start.len();
    let len = body[from..].find("</script>").expect("data block closed");
    serde_json::from_str(&body[from..from + len]).unwrap()
}

async fn task(w: &World, title: &str, state: TaskState, labels: &[&str]) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(state),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn patch(w: &World, r: &str, p: TaskPatch) {
    w.svc.update_task(&w.alice, r, p).await.unwrap();
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn agent(session: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(session.into()),
        machine: None,
    }
}

fn code(session: &str) -> CodeRef {
    CodeRef {
        repo: REPO.into(),
        branch: Some(format!("task/{session}")),
        commit: "abcdef1".into(),
    }
}

/// Job `n` claims `t` and releases it to `state` with a handoff of `body`.
async fn run_job(w: &World, t: &str, n: u32, state: TaskState, body: &str) {
    w.svc
        .claim_task(&w.pi, t, None, Some(&agent(&job(n))))
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(state),
            None,
            Some(&NewHandoff {
                body: body.into(),
                code: Some(code(&job(n))),
                agent: Some(agent(&job(n))),
            }),
            false,
            Some(&job(n)),
            None,
        )
        .await
        .unwrap();
}

/// A task in review whose attempt by job `n` is accepted, not merged.
async fn accepted(w: &World, title: &str, n: u32) -> String {
    let t = task(w, title, TaskState::Ready, &[]).await;
    run_job(w, &t, n, TaskState::Review, "## Done\nwork").await;
    let a = w
        .svc
        .record_attempt(
            &w.pi,
            &NewAttempt {
                task: t.clone(),
                agent: agent(&job(n)),
                worker: Some("pi-local".into()),
                outcome: AttemptOutcome::Succeeded,
                error: None,
                base_commit: BASE.into(),
                code: Some(code(&job(n))),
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
                job_id: Some(job(n)),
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
            &w.lead,
            &t,
            &a,
            &NewReview {
                findings: vec![],
                verdict: Verdict::Accept,
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                agent: Some(AgentInfo {
                    agent: "claude-code".into(),
                    model: Some("claude".into()),
                    session_id: None,
                    machine: None,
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
    t
}

/// A blocked experiment task parked on [`EXP`].
async fn parked(w: &World, title: &str, n: u32) -> String {
    let t = task(w, title, TaskState::Ready, &["experiment"]).await;
    run_job(
        w,
        &t,
        n,
        TaskState::Blocked,
        &format!("parked\nautobahn-park: systemslab {EXP}\n"),
    )
    .await;
    t
}

fn question(text: &str) -> NewQuestion {
    NewQuestion {
        question: text.into(),
        context: None,
        options: vec![
            QuestionOption {
                id: "a".into(),
                label: "Option a".into(),
                detail: None,
            },
            QuestionOption {
                id: "b".into(),
                label: "Option b".into(),
                detail: None,
            },
        ],
        recommendation: "a".into(),
        ..Default::default()
    }
}

/// The pipeline's stage group (strip or Waiting band) for `stage`.
fn stage<'a>(data: &'a serde_json::Value, stage: &str) -> &'a serde_json::Value {
    let p = &data["pipeline"];
    p["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .chain(p["strip"].as_array().unwrap())
        .find(|c| c["stage"] == stage)
        .unwrap_or_else(|| panic!("no stage {stage}: {data}"))
}

fn row<'a>(column: &'a serde_json::Value, reference: &str) -> Option<&'a serde_json::Value> {
    column["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["reference"] == reference)
}

fn stages(list: &serde_json::Value) -> Vec<String> {
    list.as_array()
        .unwrap()
        .iter()
        .map(|c| c["stage"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn the_pipeline_is_the_default_and_the_board_is_unchanged_under_view_board() {
    let w = world().await;
    let exp = parked(&w, "parked experiment", 1).await;
    let acc = accepted(&w, "accepted, unmerged", 2).await;
    let rdy = task(&w, "ready task", TaskState::Ready, &[]).await;

    for path in [
        "/p/WEB",
        "/p/WEB?view=pipeline",
        "/p/WEB?view=%20Pipeline%20",
    ] {
        let d = data(&w, path).await;
        assert_eq!(d["view"], "pipeline", "{path}");
        assert!(d["view_note"].is_null(), "{path}: {d}");
        assert!(d["columns"].as_array().unwrap().is_empty(), "{path}");
        assert_eq!(d["board_href"], "/p/WEB?view=board");
        assert_eq!(d["pipeline_href"], "/p/WEB");
        let p = &d["pipeline"];
        assert_eq!(
            stages(&p["strip"]),
            [
                "inbox",
                "backlog",
                "research",
                "ready",
                "development",
                "measuring",
                "review",
                "merge"
            ]
        );
        assert_eq!(stages(&p["waiting"]), ["needs-you", "blocked"]);
        assert_eq!(p["done"], 0);
        assert_eq!(p["done_days"], 30);
        // A parked experiment is measuring, with its experiment id.
        let m = row(stage(&d, "measuring"), &exp).unwrap_or_else(|| panic!("{d}"));
        assert!(m["detail"].as_str().unwrap().contains(EXP), "{path}: {m}");
        assert!(row(stage(&d, "blocked"), &exp).is_none(), "{d}");
        // An accepted, unmerged task is merge, with its branch.
        let g = row(stage(&d, "merge"), &acc).unwrap_or_else(|| panic!("{d}"));
        let detail = g["detail"].as_str().unwrap();
        assert!(
            detail.contains(&format!("branch task/{} unmerged", job(2))),
            "{detail}"
        );
        assert!(row(stage(&d, "ready"), &rdy).is_some(), "{d}");
        assert_eq!(stage(&d, "merge")["count"], 1);
        assert_eq!(stage(&d, "merge")["href"], "/p/WEB?stage=merge");
    }

    // The board, under ?view=board, keeps its columns and cards.
    let b = data(&w, "/p/WEB?view=board").await;
    assert_eq!(b["view"], "board");
    assert!(b["pipeline"].is_null(), "{b}");
    let titles: Vec<&str> = b["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["title"].as_str().unwrap())
        .collect();
    assert_eq!(
        titles,
        [
            "Inbox",
            "Backlog",
            "Ready",
            "In progress",
            "Review",
            "Blocked"
        ]
    );
    let col = |title: &str| {
        b["columns"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["title"] == title)
            .unwrap()
            .to_string()
    };
    assert!(col("Blocked").contains(&exp), "{b}");
    assert!(col("Review").contains(&acc), "{b}");
    assert!(col("Ready").contains(&rdy), "{b}");
    // The board's own links stay on the board.
    assert_eq!(b["period_links"][0]["href"], "/p/WEB?view=board&days=7");
    let ws = data(&w, "/p/WEB?view=board&ws=login").await;
    assert_eq!(ws["view"], "board");
    assert_eq!(ws["ws_clear_href"], "/p/WEB?view=board");
    assert_eq!(ws["board_href"], "/p/WEB?view=board&ws=login");
    assert_eq!(ws["pipeline_href"], "/p/WEB?ws=login");
}

#[tokio::test]
async fn state_and_proposed_without_a_view_open_the_board() {
    let w = world().await;
    let rdy = task(&w, "ready task", TaskState::Ready, &[]).await;
    // The overview's count links and the inbox's research-flag links.
    for path in [
        "/p/WEB?state=ready",
        "/p/WEB?state=in_progress",
        "/p/WEB?proposed=true",
        "/p/WEB?proposed=false",
        "/p/WEB?ws=login&state=ready",
    ] {
        let d = data(&w, path).await;
        assert_eq!(d["view"], "board", "{path}");
        assert!(d["pipeline"].is_null(), "{path}");
        assert!(d["view_note"].is_null(), "{path}");
        assert!(!d["columns"].as_array().unwrap().is_empty(), "{path}: {d}");
    }
    let d = data(&w, "/p/WEB?state=ready").await;
    assert!(d["columns"].to_string().contains(&rdy), "{d}");
    // Clearing the state keeps the board.
    assert_eq!(d["state_clear_href"], "/p/WEB?view=board");
    // An unknown state still opens the board, with its note.
    let d = data(&w, "/p/WEB?state=nope").await;
    assert_eq!(d["view"], "board");
    assert_eq!(d["state_note"], "no board column for state \"nope\"");
    // An explicit pipeline view wins, and says the board's filters do not
    // apply.
    let d = data(&w, "/p/WEB?view=pipeline&state=ready").await;
    assert_eq!(d["view"], "pipeline");
    assert!(d["columns"].as_array().unwrap().is_empty());
    assert_eq!(
        d["view_note"],
        "state and proposed filter the board, not the pipeline"
    );
    assert!(d["state_note"].is_null(), "{d}");
    assert!(row(stage(&d, "ready"), &rdy).is_some(), "{d}");
    // The pipeline's period links do not carry ?state=, which would open
    // the board.
    assert_eq!(d["period_links"][0]["href"], "/p/WEB?days=7");
}

#[tokio::test]
async fn unknown_views_and_stages_get_a_note() {
    let w = world().await;
    let rdy = task(&w, "ready task", TaskState::Ready, &[]).await;
    let d = data(&w, "/p/WEB?view=kanban").await;
    assert_eq!(d["view"], "kanban");
    assert!(d["pipeline"].is_null(), "{d}");
    assert!(d["columns"].as_array().unwrap().is_empty(), "{d}");
    assert_eq!(
        d["view_note"],
        "no project view \"kanban\": the views are pipeline and board"
    );
    // ?view=board wins over ?state= and ?proposed=, and does not read
    // ?stage=.
    let d = data(&w, "/p/WEB?view=board&stage=ready").await;
    assert_eq!(d["view"], "board");
    assert_eq!(d["view_note"], "stage filters the pipeline, not the board");

    // A stage the pipeline does not list, closed ones included.
    for (path, given) in [
        ("/p/WEB?stage=nope", "nope"),
        ("/p/WEB?stage=done", "done"),
        ("/p/WEB?stage=canceled", "canceled"),
    ] {
        let d = data(&w, path).await;
        let p = &d["pipeline"];
        assert_eq!(p["stage_filter"], given, "{path}");
        assert_eq!(
            p["stage_note"],
            format!("no pipeline stage {given:?}"),
            "{path}"
        );
        assert!(p["strip"].as_array().unwrap().is_empty(), "{path}");
        assert!(p["waiting"].as_array().unwrap().is_empty(), "{path}");
        assert!(p["done"].is_null(), "{path}");
        assert_eq!(p["stage_clear_href"], "/p/WEB");
    }

    // A known stage: that stage only, trimmed and lower-cased.
    let d = data(&w, "/p/WEB?stage=%20READY%20&days=7").await;
    let p = &d["pipeline"];
    assert_eq!(p["stage_filter"], "Ready");
    assert!(p["stage_note"].is_null(), "{d}");
    assert_eq!(stages(&p["strip"]), ["ready"]);
    assert!(p["waiting"].as_array().unwrap().is_empty());
    assert!(p["done"].is_null());
    assert!(row(stage(&d, "ready"), &rdy).is_some());
    assert_eq!(d["period_links"][0]["href"], "/p/WEB?stage=ready&days=7");
    let d = data(&w, "/p/WEB?stage=needs-you").await;
    assert_eq!(stages(&d["pipeline"]["waiting"]), ["needs-you"]);
    assert!(d["pipeline"]["strip"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn a_stage_shows_twenty_rows_and_links_to_the_rest() {
    let w = world().await;
    for n in 0..25 {
        task(&w, &format!("bulk {n}"), TaskState::Ready, &[]).await;
    }
    task(&w, "in login", TaskState::Ready, &[]).await;
    // Created last, so the read returns it last: the sort by priority puts
    // it first.
    let urgent = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "urgent".into(),
                state: Some(TaskState::Ready),
                priority: Some(0),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let d = data(&w, "/p/WEB").await;
    let r = stage(&d, "ready");
    assert_eq!(r["count"], 27);
    assert_eq!(r["rows"].as_array().unwrap().len(), 20);
    assert_eq!(r["rows"][0]["reference"], urgent, "{r}");
    assert_eq!(
        r["more"],
        serde_json::json!({ "count": 7, "href": "/p/WEB?stage=ready" })
    );
    let d = data(&w, "/p/WEB?stage=ready").await;
    let r = stage(&d, "ready");
    assert_eq!(r["count"], 27);
    assert_eq!(r["rows"].as_array().unwrap().len(), 27);
    assert_eq!(r["rows"][0]["reference"], urgent, "{r}");
    assert!(r["more"].is_null());
    assert!(d["pipeline"]["stage_note"].is_null(), "{d}");

    // ?ws= narrows the pipeline, and its links keep it.
    let t = task(&w, "login task", TaskState::Backlog, &[]).await;
    patch(
        &w,
        &t,
        TaskPatch {
            workstream: Some("login".into()),
            ..Default::default()
        },
    )
    .await;
    let d = data(&w, "/p/WEB?ws=login").await;
    assert_eq!(d["view"], "pipeline");
    assert_eq!(stage(&d, "ready")["count"], 0);
    assert_eq!(stage(&d, "backlog")["count"], 1);
    assert_eq!(
        stage(&d, "backlog")["href"],
        "/p/WEB?ws=login&stage=backlog"
    );
    assert_eq!(
        row(stage(&d, "backlog"), &t).unwrap()["ws"]["slug"],
        "login"
    );
    // Clearing ?ws= keeps the pipeline and a known ?stage=.
    assert_eq!(d["ws_clear_href"], "/p/WEB");
    let d = data(&w, "/p/WEB?ws=login&stage=ready").await;
    assert_eq!(d["ws_clear_href"], "/p/WEB?stage=ready");
    let d = data(&w, "/p/WEB?ws=nope").await;
    assert_eq!(d["ws_note"], "no workstream \"nope\" in this project");
    assert_eq!(stage(&d, "ready")["count"], 0);
    assert_eq!(d["ws_clear_href"], "/p/WEB");
}

#[tokio::test]
async fn the_waiting_band_lists_questions_and_needs_you_but_not_a_label_alone() {
    let w = world().await;
    // An open question on a task being worked: listed beside its own stage
    // (work in hand wins, row 6), with the question as its detail and a
    // link to the inbox.
    let asked = task(&w, "asked", TaskState::Ready, &[]).await;
    w.svc.claim_task(&w.pi, &asked, None, None).await.unwrap();
    w.svc
        .ask_owner(&w.lead, &asked, &question("which cache?"))
        .await
        .unwrap();
    // A second question on it: the row stays with the oldest.
    w.svc
        .ask_owner(&w.lead, &asked, &question("and which store?"))
        .await
        .unwrap();
    // An open question on a ready task: needs-you, its detail the question.
    let ready_q = task(&w, "asked, not worked", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &ready_q, &question("which queue?"))
        .await
        .unwrap();
    w.svc
        .ask_owner(&w.lead, &ready_q, &question("and which topic?"))
        .await
        .unwrap();
    // An open action on a canceled task: listed, so it can be withdrawn.
    let closed = task(&w, "closed with question", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(
            &w.lead,
            &closed,
            &NewQuestion {
                kind: Some("action".into()),
                options: vec![],
                recommendation: String::new(),
                ..question("Revoke the old deploy key")
            },
        )
        .await
        .unwrap();
    patch(
        &w,
        &closed,
        TaskPatch {
            state: Some(TaskState::Canceled),
            force: true,
            ..Default::default()
        },
    )
    .await;
    // Blocked on a person: needs-you.
    let person = task(&w, "waits on a person", TaskState::Ready, &[]).await;
    patch(
        &w,
        &person,
        TaskPatch {
            state: Some(TaskState::Blocked),
            blocked_on: Some("person".into()),
            force: true,
            ..Default::default()
        },
    )
    .await;
    // Blocked on a machine: the Blocked group.
    let external = task(&w, "waits on a machine", TaskState::Ready, &[]).await;
    patch(
        &w,
        &external,
        TaskPatch {
            state: Some(TaskState::Blocked),
            blocked_on: Some("external".into()),
            force: true,
            ..Default::default()
        },
    )
    .await;
    // Only the needs-owner label: the lead's to convert, not listed.
    let label = task(&w, "label only", TaskState::Ready, &["needs-owner"]).await;

    let d = data(&w, "/p/WEB").await;
    let you = stage(&d, "needs-you");
    assert_eq!(you["count"], 4, "{d}");
    assert_eq!(you["href"], "/p/WEB?stage=needs-you");
    let a = row(you, &asked).unwrap_or_else(|| panic!("{d}"));
    assert_eq!(a["stage"], "development");
    assert!(
        a["detail"]
            .as_str()
            .unwrap()
            .starts_with("question #q1 open"),
        "{a}"
    );
    assert!(
        a["detail"].as_str().unwrap().contains("which cache?"),
        "{a}"
    );
    assert_eq!(a["question"]["id"], format!("{asked}#q1"));
    assert_eq!(a["question"]["kind"], "decision");
    assert_eq!(a["question"]["href"], format!("/inbox#{asked}-q1"));
    let r = row(you, &ready_q).unwrap_or_else(|| panic!("{d}"));
    assert_eq!(r["stage"], "needs-you");
    assert!(
        r["detail"].as_str().unwrap().contains("which queue?"),
        "{r}"
    );
    assert_eq!(r["question"]["id"], format!("{ready_q}#q1"));
    let c = row(you, &closed).unwrap_or_else(|| panic!("{d}"));
    assert_eq!(c["stage"], "canceled");
    assert!(
        c["detail"]
            .as_str()
            .unwrap()
            .contains("Revoke the old deploy key"),
        "{c}"
    );
    assert_eq!(c["question"]["kind"], "action");
    let p = row(you, &person).unwrap_or_else(|| panic!("{d}"));
    assert_eq!(p["stage"], "needs-you");
    assert!(p["question"].is_null());
    assert!(
        p["detail"]
            .as_str()
            .unwrap()
            .contains("blocked on a person"),
        "{p}"
    );
    // The asked task stays in its own stage on the strip too, with that
    // stage's detail.
    let dev = row(stage(&d, "development"), &asked).unwrap_or_else(|| panic!("{d}"));
    assert!(
        dev["detail"].as_str().unwrap().contains("holds the lease"),
        "{dev}"
    );
    let b = stage(&d, "blocked");
    assert_eq!(b["count"], 1);
    assert!(row(b, &external).is_some(), "{d}");
    // The label-only task: not in the band, counted as needing conversion,
    // and still on the strip in its own stage.
    assert!(row(you, &label).is_none(), "{d}");
    assert!(row(b, &label).is_none(), "{d}");
    assert_eq!(d["pipeline"]["needs_conversion"], 1);
    assert!(row(stage(&d, "ready"), &label).is_some(), "{d}");

    // ?stage=needs-you lists exactly what the group counts, and shows no
    // conversion count: the strip is not shown.
    let d = data(&w, "/p/WEB?stage=needs-you").await;
    let you = stage(&d, "needs-you");
    assert_eq!(you["count"], 4);
    assert_eq!(you["rows"].as_array().unwrap().len(), 4);
    assert!(row(you, &label).is_none(), "{d}");
    assert_eq!(d["pipeline"]["needs_conversion"], 0, "{d}");

    // ?ws= applies to the closed task with a question as to the open ones:
    // it has no workstream, so it shows under ?ws=- and not ?ws=login.
    let d = data(&w, "/p/WEB?ws=login").await;
    assert_eq!(stage(&d, "needs-you")["count"], 0, "{d}");
    assert!(row(stage(&d, "needs-you"), &closed).is_none(), "{d}");
    let d = data(&w, "/p/WEB?ws=-").await;
    assert_eq!(stage(&d, "needs-you")["count"], 4, "{d}");
    assert!(row(stage(&d, "needs-you"), &closed).is_some(), "{d}");
}

#[tokio::test]
async fn the_waiting_band_lists_only_this_projects_questions() {
    let w = world_hiding(&["SEC"]).await;
    for key in ["API", "SEC"] {
        w.svc
            .create_project(&w.alice, "acme", key, key, "", None)
            .await
            .unwrap();
        let t = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: key.into(),
                    title: format!("{key} asks"),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;
        w.svc
            .ask_owner(&w.lead, &t, &question("elsewhere?"))
            .await
            .unwrap();
        // A closed one too: closed tasks are read by reference.
        let c = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: key.into(),
                    title: format!("{key} closed"),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;
        w.svc
            .ask_owner(&w.lead, &c, &question("closed elsewhere?"))
            .await
            .unwrap();
        patch(
            &w,
            &c,
            TaskPatch {
                state: Some(TaskState::Canceled),
                force: true,
                ..Default::default()
            },
        )
        .await;
    }
    let mine = task(&w, "mine", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &mine, &question("here?"))
        .await
        .unwrap();
    let d = data(&w, "/p/WEB").await;
    let you = stage(&d, "needs-you");
    assert_eq!(you["count"], 1, "{d}");
    assert_eq!(you["rows"][0]["reference"], mine, "{d}");
    let d = data(&w, "/p/API").await;
    assert_eq!(stage(&d, "needs-you")["count"], 2, "{d}");
}

#[tokio::test]
async fn done_counts_the_tasks_done_in_the_period() {
    let w = world().await;
    let recent = task(&w, "done lately", TaskState::Done, &[]).await;
    let old = task(&w, "done long ago", TaskState::Done, &[]).await;
    task(&w, "still open", TaskState::Ready, &[]).await;
    let _ = recent;
    let t = w.svc.resolve_task(&w.alice, &old).await.unwrap();
    let forty_days_ago = chrono_now_ms() - 40 * 86_400_000;
    sqlx::query("UPDATE tasks SET updated_at = ? WHERE id = ?")
        .bind(forty_days_ago)
        .bind(&t.id)
        .execute(w.svc.pool())
        .await
        .unwrap();
    let d = data(&w, "/p/WEB?days=30").await;
    assert_eq!(d["pipeline"]["done"], 1, "{d}");
    assert_eq!(d["pipeline"]["done_days"], 30, "{d}");
    let d = data(&w, "/p/WEB?days=90").await;
    assert_eq!(d["pipeline"]["done"], 2, "{d}");
    // Not a list: no stage of the pipeline is `done`.
    let d = data(&w, "/p/WEB?stage=ready").await;
    assert!(d["pipeline"]["done"].is_null(), "{d}");
}

fn chrono_now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

#[tokio::test]
async fn more_than_500_tasks_in_a_stage_are_all_counted() {
    let w = world().await;
    for n in 0..505 {
        task(&w, &format!("bulk {n}"), TaskState::Ready, &[]).await;
    }
    let d = data(&w, "/p/WEB").await;
    let r = stage(&d, "ready");
    assert_eq!(r["count"], 505, "{r}");
    assert_eq!(r["more"]["count"], 485);
    let d = data(&w, "/p/WEB?stage=ready").await;
    let r = stage(&d, "ready");
    assert_eq!(r["count"], 505);
    assert_eq!(r["rows"].as_array().unwrap().len(), 500);
    assert_eq!(
        d["pipeline"]["stage_note"],
        "Only the first 500 of 505 tasks are shown: that is the most the \
         pipeline lists."
    );
}

// ---- /pipeline (AB-4046) ---------------------------------------------------

async fn project(w: &World, key: &str) {
    w.svc
        .create_project(&w.alice, "acme", key, key, "", None)
        .await
        .unwrap();
}

async fn task_in(w: &World, key: &str, title: &str, state: TaskState, labels: &[&str]) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: key.into(),
                title: title.into(),
                state: Some(state),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

/// The `/pipeline` row of `key`.
fn fleet_row<'a>(data: &'a serde_json::Value, key: &str) -> &'a serde_json::Value {
    data["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap_or_else(|| panic!("no project {key}: {data}"))
}

/// `(stage, count)` of each count of a `/pipeline` row.
fn fleet_counts(row: &serde_json::Value) -> Vec<(String, i64)> {
    row["counts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            (
                c["stage"].as_str().unwrap().to_string(),
                c["count"].as_i64().unwrap(),
            )
        })
        .collect()
}

/// `(stage, count)` of each stage of `/p/KEY`'s pipeline, the Waiting band
/// first, then the strip: the order of `/pipeline`'s columns.
fn project_counts(data: &serde_json::Value) -> Vec<(String, i64)> {
    let p = &data["pipeline"];
    p["waiting"]
        .as_array()
        .unwrap()
        .iter()
        .chain(p["strip"].as_array().unwrap())
        .map(|c| {
            (
                c["stage"].as_str().unwrap().to_string(),
                c["count"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn fleet_group<'a>(row: &'a serde_json::Value, stage: &str) -> Option<&'a serde_json::Value> {
    row["attention"]
        .as_array()
        .unwrap()
        .iter()
        .find(|g| g["stage"] == stage)
}

#[tokio::test]
async fn the_fleet_pipeline_counts_match_the_project_pipelines() {
    let w = world().await;
    project(&w, "API").await;
    // WEB: a task in every kind of stage, and the cases "Needs you" counts
    // beside their own stage.
    let exp = parked(&w, "parked experiment", 1).await;
    let acc = accepted(&w, "accepted, unmerged", 2).await;
    task(&w, "ready task", TaskState::Ready, &[]).await;
    task(&w, "backlog task", TaskState::Backlog, &[]).await;
    let dev = task(&w, "under development", TaskState::Ready, &[]).await;
    w.svc.claim_task(&w.lead, &dev, None, None).await.unwrap();
    let asked = task(&w, "asks the owner", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &asked, &question("which?"))
        .await
        .unwrap();
    let closed = task(&w, "closed but asking", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &closed, &question("still?"))
        .await
        .unwrap();
    patch(
        &w,
        &closed,
        TaskPatch {
            state: Some(TaskState::Canceled),
            force: true,
            ..Default::default()
        },
    )
    .await;
    task(&w, "label only", TaskState::Ready, &["needs-owner"]).await;
    let person = task(&w, "waits on a person", TaskState::Blocked, &[]).await;
    patch(
        &w,
        &person,
        TaskPatch {
            blocked_on: Some("person".into()),
            ..Default::default()
        },
    )
    .await;
    // Blocked with `blocked_on` unset is `needs-you` (row 7 of
    // docs/pipeline.md section 2); `external` is `blocked` (row 9).
    let machine = task(&w, "blocked on a machine", TaskState::Blocked, &[]).await;
    patch(
        &w,
        &machine,
        TaskPatch {
            blocked_on: Some("external".into()),
            ..Default::default()
        },
    )
    .await;
    task(&w, "done one", TaskState::Done, &[]).await;
    // API: a few, in other stages.
    task_in(&w, "API", "api ready", TaskState::Ready, &[]).await;
    task_in(&w, "API", "api review", TaskState::Review, &[]).await;
    for n in 0..22 {
        task_in(&w, "API", &format!("api bulk {n}"), TaskState::Ready, &[]).await;
    }

    let fleet = data(&w, "/pipeline").await;
    let json: serde_json::Value = reqwest::get(format!("{}/pipeline.json", w.base))
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(json, fleet, "/pipeline.json is the page's data");
    let columns: Vec<&str> = fleet["stages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["stage"].as_str().unwrap())
        .collect();
    assert_eq!(
        columns,
        [
            "needs-you",
            "blocked",
            "inbox",
            "backlog",
            "research",
            "ready",
            "development",
            "measuring",
            "review",
            "merge"
        ]
    );
    for key in ["WEB", "API"] {
        let row = fleet_row(&fleet, key);
        let project = data(&w, &format!("/p/{key}")).await;
        assert_eq!(fleet_counts(row), project_counts(&project), "{key}");
        assert_eq!(row["done"], project["pipeline"]["done"], "{key}");
        assert_eq!(
            row["needs_conversion"], project["pipeline"]["needs_conversion"],
            "{key}"
        );
        // Each count links to the project pipeline at that stage.
        for c in row["counts"].as_array().unwrap() {
            let stage = c["stage"].as_str().unwrap();
            assert_eq!(c["href"], format!("/p/{key}?stage={stage}"));
        }
    }
    let web = fleet_row(&fleet, "WEB");
    let counts: std::collections::HashMap<String, i64> = fleet_counts(web).into_iter().collect();
    assert_eq!(counts["needs-you"], 3, "{web}");
    assert_eq!(counts["blocked"], 1, "{web}");
    assert_eq!(counts["measuring"], 1, "{web}");
    assert_eq!(counts["merge"], 1, "{web}");
    assert_eq!(counts["development"], 1, "{web}");
    // "ready task" and "label only"; the task with a question is
    // `needs-you` (row 7).
    assert_eq!(counts["ready"], 2, "{web}");
    assert_eq!(web["needs_conversion"], 1, "{web}");
    assert_eq!(web["done"], 1, "{web}");

    // The attention stages, in their order, each with its tasks.
    assert_eq!(
        stages(&web["attention"]),
        ["needs-you", "measuring", "merge", "development"],
        "review is empty on WEB, so it is left out: {web}"
    );
    let measuring = fleet_group(web, "measuring").unwrap();
    let r = row(measuring, &exp).expect("parked task under measuring");
    assert!(
        r["detail"].as_str().unwrap().contains(&EXP[..8]),
        "the experiment id: {r}"
    );
    let merge = fleet_group(web, "merge").unwrap();
    let r = row(merge, &acc).expect("accepted task under merge");
    assert!(
        r["detail"].as_str().unwrap().contains("task/"),
        "the branch: {r}"
    );
    let you = fleet_group(web, "needs-you").unwrap();
    assert_eq!(you["href"], "/p/WEB?stage=needs-you");
    let r = row(you, &closed).expect("closed task with a question");
    assert_eq!(r["stage"], "canceled");
    assert!(
        r["question"]["href"]
            .as_str()
            .unwrap()
            .starts_with("/inbox#")
    );
    assert!(row(you, &asked).is_some(), "{you}");
    assert!(row(you, &person).is_some(), "{you}");
    assert!(row(fleet_group(web, "development").unwrap(), &dev).is_some());
    // Ready and backlog are counted, not listed.
    assert!(fleet_group(web, "ready").is_none());

    // API: 24 ready, one in review; review is listed.
    let api = fleet_row(&fleet, "API");
    assert_eq!(stages(&api["attention"]), ["review"], "{api}");

    // Over 20 tasks, a stage links to the rest.
    for n in 0..21 {
        let t = task_in(
            &w,
            "API",
            &format!("api review {n}"),
            TaskState::Review,
            &[],
        )
        .await;
        let _ = t;
    }
    let fleet = data(&w, "/pipeline").await;
    let review = fleet_group(fleet_row(&fleet, "API"), "review").unwrap();
    assert_eq!(review["count"], 22);
    assert_eq!(review["rows"].as_array().unwrap().len(), 20);
    assert_eq!(review["more"]["count"], 2);
    assert_eq!(review["more"]["href"], "/p/API?stage=review");
    let project = data(&w, "/p/API").await;
    assert_eq!(
        fleet_counts(fleet_row(&fleet, "API")),
        project_counts(&project)
    );
}

#[tokio::test]
async fn the_fleet_pipeline_leaves_out_hidden_projects() {
    let w = world_hiding(&["SEC"]).await;
    project(&w, "SEC").await;
    let t = task_in(&w, "SEC", "secret-ready", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &t, &question("secret-question?"))
        .await
        .unwrap();
    let c = task_in(&w, "SEC", "secret-closed", TaskState::Ready, &[]).await;
    w.svc
        .ask_owner(&w.lead, &c, &question("secret-closed-question?"))
        .await
        .unwrap();
    patch(
        &w,
        &c,
        TaskPatch {
            state: Some(TaskState::Done),
            force: true,
            ..Default::default()
        },
    )
    .await;
    task_in(&w, "SEC", "secret-review", TaskState::Review, &[]).await;
    task(&w, "visible review", TaskState::Review, &[]).await;
    for path in ["/pipeline", "/pipeline.json", "/pipeline?days=7"] {
        let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
        assert_eq!(resp.status().as_u16(), 200, "{path}");
        let body = resp.text().await.unwrap();
        for s in ["SEC", "secret"] {
            assert!(!body.contains(s), "{path} shows {s}: {body}");
        }
        assert!(body.contains("visible review"), "{path}: {body}");
    }
    let d = data(&w, "/pipeline").await;
    let keys: Vec<&str> = d["projects"]
        .as_array()
        .unwrap()
        .iter()
        .map(|r| r["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["WEB"]);
}

#[tokio::test]
async fn the_fleet_pipeline_reads_days_leniently_and_is_in_the_nav() {
    let w = world().await;
    let d = data(&w, "/pipeline").await;
    assert_eq!(d["done_days"], 30, "{d}");
    let d = data(&w, "/pipeline?days=7").await;
    assert_eq!(d["done_days"], 7, "{d}");
    assert!(
        d["period_links"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["current"] == true && p["href"] == "/pipeline?days=7"),
        "{d}"
    );
    let d = data(&w, "/pipeline?days=soon").await;
    assert_eq!(d["done_days"], 30, "{d}");
    // A project with no tasks still has its row, all zeros.
    let row = fleet_row(&d, "WEB");
    assert!(fleet_counts(row).iter().all(|(_, n)| *n == 0), "{row}");
    assert_eq!(row["attention"].as_array().unwrap().len(), 0);
    // The askama pages link it from their nav too.
    let resp = reqwest::get(format!("{}/p/NOPE", w.base)).await.unwrap();
    let body = resp.text().await.unwrap();
    assert!(
        body.contains(r#"<a href="/pipeline">Pipeline</a>"#),
        "{body}"
    );
}
