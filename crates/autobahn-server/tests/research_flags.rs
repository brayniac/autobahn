//! Research flags (AB-545; docs/design.md, "Research flags"): open proposed
//! tasks are the inbox, out of the brief's lists, counts and activity, the
//! board's backlog and the overview's backlog; flags (proposed, labelled
//! `research-flag`, created by an actor with `files_flags` on, and with a
//! title, body, acceptance and labels no other actor has changed) also leave
//! `attention` and the "Needs you" badge. `search_tasks` gains `proposed`.

use std::borrow::Cow;

use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

use autobahn_server::api;
use autobahn_server::model::{Actor, TaskState, ts};
use autobahn_server::service::{
    ActorSettings, NewTask, NewWorkstream, Service, TaskFilter, TaskPatch,
};

type Conn = RunningService<rmcp::RoleClient, ClientConfig>;

struct World {
    svc: Service,
    base: String,
    /// alice's own actor: trusted, can accept.
    lead: Actor,
    lead_token: String,
    /// alice/papers: the research tool. Held, cannot claim, files flags.
    papers: Actor,
    /// alice/scout: another held actor (a triage worker), files no flags.
    scout: Actor,
}

/// Customer acme with RES and OTHER, both visible to alice.
async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for (key, name) in [("RES", "Research"), ("OTHER", "Other")] {
        svc.create_project(&alice, "acme", key, name, "", None)
            .await
            .unwrap();
        // `lead.enabled` defaults to true, which leaves `proposed` items out
        // of `attention` (AB-3790). These tests cover the person triaging
        // the inbox, so leads are off.
        svc.update_project(
            &alice,
            key,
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
    }
    let (lead, lead_token) = svc.create_token("alice", None, "").await.unwrap();
    let held = |can_claim| ActorSettings {
        held: true,
        can_accept: false,
        can_claim,
    };
    let (_, _) = svc
        .create_token_with("alice", Some("papers"), "", held(false))
        .await
        .unwrap();
    let (papers, on) = svc
        .set_actor_files_flags("alice", Some("papers"), true)
        .await
        .unwrap();
    assert!(on);
    let (scout, _) = svc
        .create_token_with("alice", Some("scout"), "", held(true))
        .await
        .unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    World {
        svc,
        base,
        lead,
        lead_token,
        papers,
        scout,
    }
}

/// A flag as the research tool files one: labels `research-flag` and
/// `research-<profile>`, priority 3, asked for `ready`.
async fn flag(w: &World, project: &str, paper: &str) -> String {
    w.svc
        .create_task(
            &w.papers,
            NewTask {
                project: project.into(),
                title: format!("research: paper {paper}"),
                body: format!(
                    "https://arxiv.org/abs/{paper}\n\nIs this paper relevant to {project}"
                ),
                priority: Some(3),
                state: Some(TaskState::Ready),
                labels: vec!["research-flag".into(), "research-caching".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn task_by(w: &World, who: &Actor, project: &str, title: &str, state: TaskState) -> String {
    w.svc
        .create_task(
            who,
            NewTask {
                project: project.into(),
                title: title.into(),
                state: Some(state),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn accept(w: &World, task: &str) {
    let t = w.svc.resolve_task(&w.lead, task).await.unwrap();
    w.svc
        .accept_task(&w.lead, task, &ts::fmt(t.updated_at), None, None)
        .await
        .unwrap();
}

async fn decline(w: &World, task: &str) {
    let t = w.svc.resolve_task(&w.lead, task).await.unwrap();
    let mut labels = t.labels.clone();
    labels.push("not-relevant".into());
    w.svc
        .update_task(
            &w.lead,
            task,
            TaskPatch {
                state: Some(TaskState::Canceled),
                labels: Some(labels),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn refs(tasks: &[autobahn_server::model::Task]) -> Vec<String> {
    let mut v: Vec<String> = tasks.iter().map(|t| t.reference.clone()).collect();
    v.sort();
    v
}

async fn search(w: &World, f: TaskFilter) -> Vec<String> {
    refs(&w.svc.search_tasks(&w.lead, &f).await.unwrap())
}

fn proposed_items(w: &[autobahn_server::service::AttentionItem]) -> Vec<String> {
    let mut v: Vec<String> = w
        .iter()
        .filter(|i| i.kind == "proposed")
        .map(|i| i.task.clone())
        .collect();
    v.sort();
    v
}

async fn connect(base: &str, token: &str) -> Conn {
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
    ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap()
}

async fn ok(c: &Conn, tool: &'static str, args: Value) -> Value {
    let params = CallToolRequestParams::new(Cow::Borrowed(tool))
        .with_arguments(args.as_object().unwrap().clone());
    let r = c.call_tool(params).await.unwrap();
    assert_ne!(r.is_error, Some(true), "{tool}: {:?}", r.content);
    r.structured_content.unwrap()
}

fn item_refs(v: &Value) -> Vec<String> {
    let mut out: Vec<String> = v["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["ref"].as_str().unwrap().to_string())
        .collect();
    out.sort();
    out
}

async fn web_json(w: &World, path: &str) -> Value {
    let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
    assert_eq!(resp.status(), 200, "{path}");
    resp.json().await.unwrap()
}

/// The data a Svelte page's shell carries (`/p/KEY` has no `.json`).
async fn page_data(w: &World, path: &str) -> Value {
    let resp = reqwest::get(format!("{}{path}", w.base)).await.unwrap();
    assert_eq!(resp.status(), 200, "{path}");
    let body = resp.text().await.unwrap();
    let start = r#"<script type="application/json" id="autobahn-data">"#;
    let from = body.find(start).expect("data block") + start.len();
    let len = body[from..].find("</script>").unwrap();
    serde_json::from_str(&body[from..from + len]).unwrap()
}

fn overview_row(data: &Value, key: &str) -> Value {
    data["projects"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["key"] == key)
        .unwrap_or_else(|| panic!("no row {key}: {data}"))
        .clone()
}

fn column<'a>(data: &'a Value, title: &str) -> Option<&'a Value> {
    data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["title"] == title)
}

fn column_titles(data: &Value) -> Vec<String> {
    data["columns"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["title"].as_str().unwrap().to_string())
        .collect()
}

fn card_refs(col: &Value) -> Vec<String> {
    let mut v: Vec<String> = col["cards"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["reference"].as_str().unwrap().to_string())
        .collect();
    v.sort();
    v
}

/// The acceptance criterion: a flag (held actor with files_flags on,
/// `research-flag` label) does not set "Needs you" and is not in
/// `attention`; a proposed task from another held actor still does. The
/// label alone, or the actor alone, does not make a flag.
#[tokio::test]
async fn a_flag_leaves_attention_and_needs_you_and_other_proposed_tasks_stay() {
    let w = world().await;
    let f = flag(&w, "RES", "2412.00001").await;
    assert!(w.svc.resolve_task(&w.lead, &f).await.unwrap().proposed);

    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).is_empty(), "{items:?}");
    let ov = web_json(&w, "/overview.json").await;
    let row = overview_row(&ov, "RES");
    assert_eq!(row["badge"]["label"], "Quiet", "{row}");
    assert_eq!(row["badge"]["reason"], "no open tasks, 1 research flag");
    assert_eq!(row["research_flags"], 1, "{row}");
    assert_eq!(row["proposed"], 0, "{row}");
    assert_eq!(row["backlog"], 0, "{row}");
    assert_eq!(row["attention"], 0, "{row}");

    // Another held actor's proposed task, one it labels research-flag (the
    // scout does not file flags), and a task the research tool files
    // without the label: each is an ordinary proposed task.
    let other = task_by(
        &w,
        &w.scout,
        "RES",
        "Triage: a GitHub issue",
        TaskState::Ready,
    )
    .await;
    let labelled = w
        .svc
        .create_task(
            &w.scout,
            NewTask {
                project: "RES".into(),
                title: "Labelled by the scout".into(),
                labels: vec!["research-flag".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let unlabelled = task_by(&w, &w.papers, "RES", "No label", TaskState::Ready).await;
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    let mut want = vec![other.clone(), labelled.clone(), unlabelled.clone()];
    want.sort();
    assert_eq!(proposed_items(&items), want);
    let ov = web_json(&w, "/overview.json").await;
    let row = overview_row(&ov, "RES");
    assert_eq!(row["badge"]["label"], "Needs you", "{row}");
    assert_eq!(row["badge"]["reason"], "3 proposed", "{row}");
    assert_eq!(row["proposed"], 3, "{row}");
    assert_eq!(row["research_flags"], 1, "{row}");

    // The inbox page lists the three one by one and the flag as a count.
    let inbox = web_json(&w, "/inbox.json").await;
    let mut listed: Vec<String> = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["reference"].as_str().unwrap().to_string())
        .collect();
    listed.sort();
    assert_eq!(listed, want);
    assert_eq!(inbox["flags"].as_array().unwrap().len(), 1, "{inbox}");
    assert_eq!(inbox["flags"][0]["project"], "RES");
    assert_eq!(inbox["flags"][0]["count"], 1);
    assert_eq!(inbox["flags"][0]["href"], "/p/RES?proposed=true");

    // Turning files_flags off returns the flag to attention.
    w.svc
        .set_actor_files_flags("alice", Some("papers"), false)
        .await
        .unwrap();
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).contains(&f), "{items:?}");
    let inbox = web_json(&w, "/inbox.json").await;
    assert_eq!(inbox["flags"], json!([]), "{inbox}");
}

/// A declined flag leaves the inbox and every count of open flags; an
/// accepted one is backlog work.
#[tokio::test]
async fn an_answered_flag_leaves_the_inbox() {
    let w = world().await;
    let yes = flag(&w, "RES", "2412.00002").await;
    let no = flag(&w, "RES", "2412.00003").await;
    accept(&w, &yes).await;
    decline(&w, &no).await;
    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    assert_eq!(b.inbox.tasks, 0);
    assert_eq!(b.inbox.flags, 0);
    assert_eq!(b.inbox.oldest_flag, None);
    assert_eq!(b.counts.get("backlog"), Some(&1));
    assert_eq!(b.counts.get("canceled"), Some(&1));
    assert_eq!(refs(&b.open_tasks), std::slice::from_ref(&yes));
    let inbox = web_json(&w, "/inbox.json").await;
    assert_eq!(inbox["flags"], json!([]));
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).is_empty());
}

/// A text edit by an actor other than the flag's creator makes it an
/// ordinary proposed task, back in `attention`: a held triage worker that
/// rewrites an open flag, or edits an accepted one (which re-proposes it),
/// cannot move it out of "Needs you". The creator's own edit, a trusted
/// accept and a priority change by another actor keep it a flag.
#[tokio::test]
async fn a_flag_edited_by_another_actor_returns_to_attention() {
    let w = world().await;
    let edit = |task: String, who: Actor, patch: TaskPatch| {
        let svc = w.svc.clone();
        async move { svc.update_task(&who, &task, patch).await.unwrap() }
    };
    let body = |b: &str| TaskPatch {
        body: Some(b.into()),
        ..Default::default()
    };

    // Rewritten while open.
    let open = flag(&w, "RES", "2412.00010").await;
    edit(
        open.clone(),
        w.papers.clone(),
        body("the creator's own edit"),
    )
    .await;
    edit(
        open.clone(),
        w.scout.clone(),
        TaskPatch {
            priority: Some(2),
            ..Default::default()
        },
    )
    .await;
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).is_empty(), "{items:?}");
    edit(
        open.clone(),
        w.scout.clone(),
        body("rewritten by the scout"),
    )
    .await;
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert_eq!(proposed_items(&items), vec![open.clone()]);

    // Accepted, then edited by the scout, which re-proposes it.
    let accepted = flag(&w, "RES", "2412.00011").await;
    accept(&w, &accepted).await;
    assert!(
        !w.svc
            .resolve_task(&w.lead, &accepted)
            .await
            .unwrap()
            .proposed
    );
    edit(
        accepted.clone(),
        w.scout.clone(),
        body("edited after accept"),
    )
    .await;
    assert!(
        w.svc
            .resolve_task(&w.lead, &accepted)
            .await
            .unwrap()
            .proposed
    );
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    let mut want = vec![open.clone(), accepted.clone()];
    want.sort();
    assert_eq!(proposed_items(&items), want);

    // A relabel by the scout counts too.
    let relabelled = flag(&w, "RES", "2412.00012").await;
    edit(
        relabelled.clone(),
        w.scout.clone(),
        TaskPatch {
            labels: Some(vec!["research-flag".into(), "urgent".into()]),
            ..Default::default()
        },
    )
    .await;
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).contains(&relabelled), "{items:?}");

    // None of the three counts as a flag anywhere else either.
    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    assert_eq!(b.inbox.tasks, 3);
    assert_eq!(b.inbox.flags, 0);
}

/// Accepting a flag is not a text edit: one the lead accepts and the creator
/// then edits, which re-proposes it, is still a flag.
#[tokio::test]
async fn an_accepted_flag_its_creator_edits_is_still_a_flag() {
    let w = world().await;
    let task = flag(&w, "RES", "2412.00013").await;
    accept(&w, &task).await;
    creator_edits_and_it_is_a_flag(&w, &task).await;
}

/// Declining by state alone is not a text edit either: a declined flag the
/// lead reopens with `accept_task` and the creator then edits is still a flag.
#[tokio::test]
async fn a_declined_and_reopened_flag_its_creator_edits_is_still_a_flag() {
    let w = world().await;
    let task = flag(&w, "RES", "2412.00014").await;
    w.svc
        .update_task(
            &w.lead,
            &task,
            TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    accept(&w, &task).await;
    creator_edits_and_it_is_a_flag(&w, &task).await;
}

async fn creator_edits_and_it_is_a_flag(w: &World, task: &str) {
    w.svc
        .update_task(
            &w.papers,
            task,
            TaskPatch {
                body: Some("the creator's later edit".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(w.svc.resolve_task(&w.lead, task).await.unwrap().proposed);
    let items = w.svc.attention(&w.lead, Some("RES")).await.unwrap();
    assert!(proposed_items(&items).is_empty(), "{items:?}");
    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    assert_eq!(b.inbox.flags, 1);
}

/// `search_tasks` and `GET /api/tasks` take `proposed`: true for proposed
/// tasks (open or declined), false for the rest, omitted for both.
#[tokio::test]
async fn search_tasks_filters_on_proposed() {
    let w = world().await;
    let work = task_by(&w, &w.lead, "RES", "Work", TaskState::Backlog).await;
    let open = flag(&w, "RES", "2412.00004").await;
    let declined = flag(&w, "RES", "2412.00005").await;
    decline(&w, &declined).await;
    let base = TaskFilter {
        project: Some("RES".into()),
        ..Default::default()
    };
    let all = TaskFilter {
        open_only: false,
        ..base.clone()
    };
    assert_eq!(
        search(
            &w,
            TaskFilter {
                proposed: Some(true),
                ..all.clone()
            }
        )
        .await,
        [open.clone(), declined.clone()]
    );
    assert_eq!(
        search(
            &w,
            TaskFilter {
                proposed: Some(false),
                ..all.clone()
            }
        )
        .await,
        std::slice::from_ref(&work)
    );
    assert_eq!(
        search(&w, all.clone()).await,
        [work.clone(), open.clone(), declined.clone()]
    );
    let open_only = TaskFilter {
        open_only: true,
        ..base
    };
    assert_eq!(
        search(
            &w,
            TaskFilter {
                proposed: Some(true),
                ..open_only.clone()
            }
        )
        .await,
        std::slice::from_ref(&open)
    );

    let get = |q: &'static str| {
        let w = &w;
        async move {
            let resp = reqwest::Client::new()
                .get(format!("{}/api/tasks?project=RES&all=true{q}", w.base))
                .bearer_auth(&w.lead_token)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), 200, "{q}");
            let v: Value = resp.json().await.unwrap();
            let mut r: Vec<String> = v
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["ref"].as_str().unwrap().to_string())
                .collect();
            r.sort();
            r
        }
    };
    assert_eq!(
        get("&proposed=true").await,
        [open.clone(), declined.clone()]
    );
    assert_eq!(get("&proposed=false").await, std::slice::from_ref(&work));
    assert_eq!(get("").await, [work, open, declined]);
}

/// The research tool's two `search_tasks` calls (design, "What a flag is")
/// pass no `proposed`, so they return what they returned before: the
/// recovery search by paper id finds the flag whether it is proposed, open,
/// declined, accepted or filed before the actor was held, and the
/// readability check with `limit: 1` returns a task in a project whose only
/// tasks are flags.
#[tokio::test]
async fn the_research_tools_two_searches_return_what_they_did() {
    let w = world().await;
    // A flag filed while the actor was trusted, then the actor made held.
    w.svc
        .set_actor_intake("alice", Some("papers"), "trusted")
        .await
        .unwrap();
    let w = World {
        papers: w
            .svc
            .set_actor_files_flags("alice", Some("papers"), true)
            .await
            .unwrap()
            .0,
        ..w
    };
    let trusted = flag(&w, "RES", "2412.10000").await;
    assert!(
        !w.svc
            .resolve_task(&w.lead, &trusted)
            .await
            .unwrap()
            .proposed
    );
    let papers = w
        .svc
        .set_actor_intake("alice", Some("papers"), "held")
        .await
        .unwrap();
    let w = World { papers, ..w };
    let open = flag(&w, "RES", "2412.10001").await;
    let accepted = flag(&w, "RES", "2412.10002").await;
    let declined = flag(&w, "RES", "2412.10003").await;
    accept(&w, &accepted).await;
    decline(&w, &declined).await;
    let only_flags = flag(&w, "OTHER", "2412.10004").await;

    let lead = connect(&w.base, &w.lead_token).await;
    for (paper, task) in [
        ("2412.10000", &trusted),
        ("2412.10001", &open),
        ("2412.10002", &accepted),
        ("2412.10003", &declined),
    ] {
        // `find` in the research tool's src/post.rs.
        let args = json!({
            "project": "RES",
            "query": paper,
            "open_only": false,
            "detail": "full",
            "limit": 500,
        });
        let got = ok(&lead, "search_tasks", args.clone()).await;
        assert_eq!(
            item_refs(&got),
            std::slice::from_ref(task),
            "{paper}: {got}"
        );
        // The same as both halves of the filter together.
        let mut union = item_refs(
            &ok(&lead, "search_tasks", {
                let mut a = args.clone();
                a["proposed"] = json!(true);
                a
            })
            .await,
        );
        union.extend(item_refs(
            &ok(&lead, "search_tasks", {
                let mut a = args.clone();
                a["proposed"] = json!(false);
                a
            })
            .await,
        ));
        union.sort();
        assert_eq!(union, item_refs(&got), "{paper}");
    }
    // The readability check.
    let got = ok(
        &lead,
        "search_tasks",
        json!({ "project": "OTHER", "limit": 1 }),
    )
    .await;
    assert_eq!(item_refs(&got), [only_flags], "{got}");
}

/// `project_brief`: `open_tasks`, `by_workstream`, `counts`, the project's
/// and `list_projects`' `open_tasks` and the workstream counts leave out
/// open proposed tasks; `inbox` counts them and their flags; full and brief
/// forms both carry it.
#[tokio::test]
async fn the_brief_counts_the_inbox_apart_from_the_work() {
    let w = world().await;
    w.svc
        .create_workstream(
            &w.lead,
            NewWorkstream {
                project: "RES".into(),
                slug: "cache".into(),
                name: "Cache".into(),
                goal: "g".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let ready = task_by(&w, &w.lead, "RES", "Ready work", TaskState::Ready).await;
    let backlog = task_by(&w, &w.lead, "RES", "Backlog work", TaskState::Backlog).await;
    w.svc
        .update_task(
            &w.lead,
            &backlog,
            TaskPatch {
                workstream: Some("cache".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let first = flag(&w, "RES", "2412.20001").await;
    let second = flag(&w, "RES", "2412.20002").await;
    // A held actor may set a task's workstream; the flag stays proposed.
    w.svc
        .update_task(
            &w.papers,
            &second,
            TaskPatch {
                workstream: Some("cache".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let triage = task_by(&w, &w.scout, "RES", "Triage", TaskState::Ready).await;
    let declined = flag(&w, "RES", "2412.20003").await;
    decline(&w, &declined).await;

    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    assert_eq!(refs(&b.open_tasks), [ready.clone(), backlog.clone()]);
    let grouped: Vec<String> = b
        .by_workstream
        .iter()
        .flat_map(|g| g.tasks.clone())
        .collect();
    assert!(!grouped.contains(&second), "{grouped:?}");
    assert!(!grouped.contains(&first), "{grouped:?}");
    let want: std::collections::BTreeMap<String, i64> = [
        ("backlog".to_string(), 1),
        ("ready".to_string(), 1),
        ("canceled".to_string(), 1),
    ]
    .into();
    assert_eq!(b.counts, want);
    assert_eq!(b.project.open_tasks, 2);
    let created = |r: &str| {
        let r = r.to_string();
        let svc = w.svc.clone();
        let lead = w.lead.clone();
        async move { svc.resolve_task(&lead, &r).await.unwrap().created_at }
    };
    assert_eq!(b.inbox.tasks, 3);
    assert_eq!(b.inbox.flags, 2);
    assert_eq!(b.inbox.oldest_flag, Some(created(&first).await));
    let oldest_task = [
        created(&first).await,
        created(&second).await,
        created(&triage).await,
    ]
    .into_iter()
    .min();
    assert_eq!(b.inbox.oldest_task, oldest_task);

    let listed = w.svc.list_projects(&w.lead, None, false).await.unwrap();
    let res = listed.iter().find(|p| p.key == "RES").unwrap();
    assert_eq!(res.open_tasks, 2);
    let ws = w.svc.list_workstreams(&w.lead, "RES", None).await.unwrap();
    assert_eq!(ws[0].open_tasks, 1, "{ws:?}");
    let counts = w
        .svc
        .workstream_state_counts(&w.lead, "RES", "cache")
        .await
        .unwrap();
    assert_eq!(counts.get("backlog"), Some(&1), "{counts:?}");

    let lead = connect(&w.base, &w.lead_token).await;
    for detail in ["brief", "full"] {
        let v = ok(
            &lead,
            "project_brief",
            json!({ "project": "RES", "detail": detail }),
        )
        .await;
        assert_eq!(v["inbox"]["tasks"], 3, "{detail}: {v}");
        assert_eq!(v["inbox"]["flags"], 2, "{detail}: {v}");
        assert_eq!(
            v["inbox"]["oldest_flag"],
            ts::fmt(created(&first).await),
            "{detail}: {v}"
        );
        assert_eq!(v["counts"]["backlog"], 1, "{detail}: {v}");
    }
}

/// The brief's `recent_events` leave out events of proposed tasks, open or
/// declined, and keep those of an accepted flag and events with no task.
#[tokio::test]
async fn the_brief_hides_events_of_proposed_tasks() {
    let w = world().await;
    let work = task_by(&w, &w.lead, "RES", "Work", TaskState::Ready).await;
    let open = flag(&w, "RES", "2412.30001").await;
    let declined = flag(&w, "RES", "2412.30002").await;
    let accepted = flag(&w, "RES", "2412.30003").await;
    decline(&w, &declined).await;
    accept(&w, &accepted).await;
    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    let tasks: Vec<Option<String>> = b.recent_events.iter().map(|e| e.task.clone()).collect();
    assert!(!tasks.contains(&Some(open.clone())), "{tasks:?}");
    assert!(!tasks.contains(&Some(declined.clone())), "{tasks:?}");
    assert!(tasks.contains(&Some(work.clone())), "{tasks:?}");
    assert!(
        b.recent_events
            .iter()
            .any(|e| e.kind == "task_accepted" && e.task.as_deref() == Some(accepted.as_str())),
        "{tasks:?}"
    );
    assert!(
        b.recent_events.iter().any(|e| e.kind == "project_created"),
        "{tasks:?}"
    );
    // GET /api/activity keeps every event.
    let all = w
        .svc
        .recent_activity(&w.lead, None, Some("RES"), 100, false)
        .await
        .unwrap();
    assert!(all.iter().any(|e| e.task.as_deref() == Some(open.as_str())));

    // The /activity page applies the same rule.
    let feed = web_json(&w, "/activity.json").await;
    let feed_tasks: Vec<&str> = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|i| i["task"].as_str())
        .collect();
    assert!(feed_tasks.contains(&work.as_str()), "{feed}");
    assert!(feed_tasks.contains(&accepted.as_str()), "{feed}");
    assert!(!feed_tasks.contains(&open.as_str()), "{feed}");
    assert!(!feed_tasks.contains(&declined.as_str()), "{feed}");
}

/// A research run's thousands of hidden events do not crowd the brief: the
/// filter runs before the limit, so the brief still gets 20 work events.
#[tokio::test]
async fn the_brief_gets_twenty_events_past_thousands_of_hidden_ones() {
    let w = world().await;
    let mut work = Vec::new();
    for i in 0..25 {
        work.push(task_by(&w, &w.lead, "RES", &format!("Work {i}"), TaskState::Ready).await);
    }
    for i in 0..3000 {
        flag(&w, "RES", &format!("2412.{i:05}")).await;
    }
    let started = std::time::Instant::now();
    let b = w.svc.project_brief(&w.lead, "RES").await.unwrap();
    let took = started.elapsed();
    eprintln!("project_brief past 3000 hidden events: {took:?}");
    assert_eq!(b.recent_events.len(), 20);
    for e in &b.recent_events {
        let t = e.task.as_deref().expect("a work task's event");
        assert!(work.iter().any(|r| r == t), "{t}");
    }
    assert_eq!(b.inbox.flags, 3000);
    assert_eq!(b.open_tasks.len(), 25);
}

/// The board: an Inbox column first, the backlog column without proposed
/// tasks, `?proposed=true` for the inbox alone, `?proposed=false` without
/// it, an unknown value empty with a note, and no Inbox column under `?ws=`
/// or `?state=`.
#[tokio::test]
async fn the_board_shows_the_inbox_apart() {
    let w = world().await;
    let backlog = task_by(&w, &w.lead, "RES", "Backlog work", TaskState::Backlog).await;
    let mut flags = Vec::new();
    for i in 0..22 {
        flags.push(flag(&w, "RES", &format!("2412.4{i:04}")).await);
    }
    let triage = task_by(&w, &w.scout, "RES", "Triage", TaskState::Ready).await;

    let data = page_data(&w, "/p/RES").await;
    assert_eq!(
        column_titles(&data),
        [
            "Inbox",
            "Backlog",
            "Ready",
            "In progress",
            "Review",
            "Blocked"
        ]
    );
    let inbox = column(&data, "Inbox").unwrap();
    assert_eq!(inbox["count"], 23, "{inbox}");
    assert_eq!(inbox["cards"].as_array().unwrap().len(), 20);
    assert_eq!(inbox["more"]["count"], 3);
    assert_eq!(inbox["more"]["href"], "/p/RES?proposed=true");
    // Priority first: the triage task (priority 2) leads the flags (3).
    assert_eq!(inbox["cards"][0]["reference"], triage.as_str());
    assert!(inbox["cards"][0]["proposed"].as_bool().unwrap());
    let back = column(&data, "Backlog").unwrap();
    assert_eq!(back["count"], 1);
    assert_eq!(card_refs(back), std::slice::from_ref(&backlog));
    assert!(data["proposed_filter"].is_null());

    let data = page_data(&w, "/p/RES?proposed=true").await;
    assert_eq!(column_titles(&data), ["Inbox"]);
    let inbox = column(&data, "Inbox").unwrap();
    assert_eq!(inbox["cards"].as_array().unwrap().len(), 23);
    assert!(inbox["more"].is_null());
    assert_eq!(data["proposed_filter"], "Inbox only");
    assert_eq!(data["proposed_clear_href"], "/p/RES");
    assert!(data["proposed_note"].is_null());

    let data = page_data(&w, "/p/RES?proposed=false").await;
    assert_eq!(
        column_titles(&data),
        ["Backlog", "Ready", "In progress", "Review", "Blocked"]
    );

    // Clearing ?ws= or ?state= keeps ?proposed=, and the other way round.
    let data = page_data(&w, "/p/RES?ws=-&state=backlog&proposed=false").await;
    assert_eq!(data["ws_clear_href"], "/p/RES?state=backlog&proposed=false");
    assert_eq!(data["state_clear_href"], "/p/RES?ws=-&proposed=false");
    assert_eq!(data["proposed_clear_href"], "/p/RES?ws=-&state=backlog");

    let data = page_data(&w, "/p/RES?proposed=maybe").await;
    assert_eq!(data["proposed_note"], "no board filter proposed=\"maybe\"");
    assert!(column(&data, "Inbox").is_none());
    assert_eq!(column(&data, "Backlog").unwrap()["count"], 0);

    for q in ["?state=backlog", "?ws=-"] {
        let data = page_data(&w, &format!("/p/RES{q}")).await;
        assert!(column(&data, "Inbox").is_none(), "{q}: {data}");
        let back = column(&data, "Backlog").unwrap();
        assert_eq!(back["count"], 1, "{q}: {back}");
        assert_eq!(card_refs(back), std::slice::from_ref(&backlog), "{q}");
    }

    // A work column's "+N more" link keeps ?proposed=false.
    for i in 0..21 {
        task_by(&w, &w.lead, "RES", &format!("Ready {i}"), TaskState::Ready).await;
    }
    let data = page_data(&w, "/p/RES?proposed=false").await;
    let ready = column(&data, "Ready").unwrap();
    assert_eq!(ready["more"]["count"], 1, "{ready}");
    assert_eq!(ready["more"]["href"], "/p/RES?state=ready&proposed=false");
}

/// Past 500 open proposed tasks, `?proposed=true` says it shows the first
/// 500.
#[tokio::test]
async fn the_inbox_board_says_when_it_stops_at_five_hundred() {
    let w = world().await;
    for i in 0..501 {
        flag(&w, "RES", &format!("2412.5{i:04}")).await;
    }
    let data = page_data(&w, "/p/RES?proposed=true").await;
    assert_eq!(
        data["proposed_note"],
        "Only the first 500 of 501 tasks are shown: that is the most the board lists."
    );
}
