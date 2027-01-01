//! Owner questions (AB-2529): ask, answer, apply and withdraw; validation;
//! the idempotent ask; the needs-owner label; who may answer; the
//! owner_answered reason in lead_demand; client-applied questions; and the
//! answer token, through the service and through a real server.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::lead_demand::{LeadDemand, LeadDemandQuery};
use autobahn_server::service::questions::{NewAnswer, NewQuestion, QuestionOption};
use autobahn_server::service::{NewTask, Service, TaskPatch};

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;

struct World {
    svc: Service,
    clock: Clock,
    /// A person, member of acme (project WEB).
    alice: Actor,
    /// alice's lead agent.
    lead: Actor,
    /// Another person in acme.
    carol: Actor,
    /// Member of globex only.
    bob: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "carol").await.unwrap();
    svc.add_member("globex", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        lead,
        carol,
        bob,
    }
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

fn opt(id: &str) -> QuestionOption {
    QuestionOption {
        id: id.into(),
        label: format!("Option {id}"),
        detail: None,
    }
}

fn question(text: &str) -> NewQuestion {
    NewQuestion {
        question: text.into(),
        context: Some("why".into()),
        options: vec![opt("a"), opt("b")],
        recommendation: "a".into(),
        ..Default::default()
    }
}

fn answer(a: &str, note: Option<&str>) -> NewAnswer {
    NewAnswer {
        answer: a.into(),
        note: note.map(Into::into),
    }
}

async fn labels(w: &World, t: &str) -> Vec<String> {
    w.svc.resolve_task(&w.alice, t).await.unwrap().labels
}

async fn demand(w: &World, client: Option<&str>) -> LeadDemand {
    w.svc
        .lead_demand(
            &w.lead,
            "WEB",
            &LeadDemandQuery {
                client: client.map(Into::into),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

fn owner_answered(d: &LeadDemand) -> Vec<(String, String, i64)> {
    d.reasons
        .iter()
        .filter(|r| r.kind == "owner_answered")
        .map(|r| (r.task.clone(), r.question.clone().unwrap(), r.since))
        .collect()
}

async fn event_kinds(w: &World, t: &str) -> Vec<String> {
    w.svc
        .get_task(&w.alice, t)
        .await
        .unwrap()
        .history
        .into_iter()
        .map(|e| e.kind)
        .filter(|k| k.starts_with("owner_"))
        .collect()
}

#[tokio::test]
async fn ask_answer_apply_with_the_label_and_the_demand() {
    let w = world().await;
    let t = task(&w, "pick a cache").await;
    assert!(labels(&w, &t).await.is_empty());

    let q1 = w
        .svc
        .ask_owner(&w.lead, &t, &question("Which?"))
        .await
        .unwrap();
    assert!(q1.created);
    assert_eq!(q1.question.id, format!("{t}#q1"));
    assert_eq!(q1.question.state, "open");
    assert_eq!(q1.question.asked_by, "alice/claude-code");
    assert_eq!(q1.question.context.as_deref(), Some("why"));
    assert!(q1.question.allow_other);
    assert_eq!(labels(&w, &t).await, ["needs-owner"]);
    // An open question is not demand.
    assert!(owner_answered(&demand(&w, None).await).is_empty());

    // The same text while it is open: the same question back.
    let again = w
        .svc
        .ask_owner(&w.lead, &t, &question("Which?"))
        .await
        .unwrap();
    assert!(!again.created);
    assert_eq!(again.question.id, q1.question.id);
    // Another question on the same task is q2.
    let q2 = w
        .svc
        .ask_owner(&w.lead, &t, &question("And?"))
        .await
        .unwrap();
    assert_eq!(q2.question.id, format!("{t}#q2"));

    // An agent cannot answer, its own question or another.
    let err = w
        .svc
        .answer_question(&w.lead, &q1.question.id, &answer("a", None))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    // A person with no access to the project cannot see it.
    let err = w
        .svc
        .answer_question(&w.bob, &q1.question.id, &answer("a", None))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");

    // Applying before an answer is refused.
    let err = w
        .svc
        .apply_answer(&w.lead, &q1.question.id, "did it", None)
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");

    w.clock.advance(MIN);
    let a1 = w
        .svc
        .answer_question(&w.alice, &q1.question.id, &answer("b", Some("go")))
        .await
        .unwrap();
    assert_eq!(a1.state, "answered");
    assert_eq!(a1.answer.as_deref(), Some("b"));
    assert_eq!(a1.answer_note.as_deref(), Some("go"));
    assert_eq!(a1.answered_by.as_deref(), Some("alice"));
    assert_eq!(a1.answered_at, Some(T0 + MIN));
    // q2 is still open, so the label stays.
    assert_eq!(labels(&w, &t).await, ["needs-owner"]);
    // The same answer again returns it; a different one is refused.
    w.svc
        .answer_question(&w.alice, &q1.question.id, &answer("b", Some("go")))
        .await
        .unwrap();
    let err = w
        .svc
        .answer_question(&w.carol, &q1.question.id, &answer("a", None))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");

    let d = demand(&w, None).await;
    assert!(d.needed);
    assert_eq!(
        owner_answered(&d),
        [(t.clone(), q1.question.id.clone(), T0 + MIN)]
    );

    // Answering the last open question removes the label.
    w.clock.advance(MIN);
    w.svc
        .answer_question(&w.carol, &q2.question.id, &answer("a", None))
        .await
        .unwrap();
    assert!(labels(&w, &t).await.is_empty());
    assert_eq!(owner_answered(&demand(&w, None).await).len(), 2);

    // Applied, it is no longer demand.
    w.clock.advance(MIN);
    let ap = w
        .svc
        .apply_answer(&w.lead, &q1.question.id, "switched to b", None)
        .await
        .unwrap();
    assert_eq!(ap.state, "applied");
    assert_eq!(ap.applied_note.as_deref(), Some("switched to b"));
    assert_eq!(ap.applied_at, Some(T0 + 3 * MIN));
    // Repeating the same apply returns it.
    w.svc
        .apply_answer(&w.lead, &q1.question.id, "switched to b", None)
        .await
        .unwrap();
    assert_eq!(
        owner_answered(&demand(&w, None).await),
        [(t.clone(), q2.question.id.clone(), T0 + 2 * MIN)]
    );
    // Applied cannot be answered or withdrawn.
    let err = w
        .svc
        .withdraw_question(&w.alice, &q1.question.id, "no")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");

    // get_task returns the questions, oldest first.
    let d = w.svc.get_task(&w.alice, &t).await.unwrap();
    let states: Vec<_> = d
        .questions
        .iter()
        .map(|q| (q.id.as_str(), q.state.as_str()))
        .collect();
    assert_eq!(
        states,
        [
            (q1.question.id.as_str(), "applied"),
            (q2.question.id.as_str(), "answered")
        ]
    );
    assert_eq!(
        event_kinds(&w, &t).await,
        [
            "owner_question_asked",
            "owner_question_asked",
            "owner_answered",
            "owner_answered",
            "owner_answer_applied"
        ]
    );
    // catch_up reports them.
    let c = w
        .svc
        .catch_up(
            &w.alice,
            &autobahn_server::service::CatchUpQuery {
                projects: vec!["WEB".into()],
                since: Some(T0 - MIN),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let kinds: Vec<&str> = c
        .events
        .iter()
        .map(|e| e.kind.as_str())
        .filter(|k| k.starts_with("owner_"))
        .collect();
    assert_eq!(kinds.len(), 5, "{kinds:?}");
    assert_eq!(
        w.svc
            .get_question(&w.lead, &q2.question.id)
            .await
            .unwrap()
            .answer
            .as_deref(),
        Some("a")
    );
}

#[tokio::test]
async fn other_needs_a_note_and_the_question_allowing_it() {
    let w = world().await;
    let t = task(&w, "t").await;
    let q = w.svc.ask_owner(&w.lead, &t, &question("Q?")).await.unwrap();
    let id = q.question.id;
    for bad in [
        answer("other", None),
        answer("other", Some("  ")),
        answer("c", None),
    ] {
        let err = w
            .svc
            .answer_question(&w.alice, &id, &bad)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err}");
    }
    let a = w
        .svc
        .answer_question(&w.alice, &id, &answer("other", Some("neither")))
        .await
        .unwrap();
    assert_eq!(a.answer.as_deref(), Some("other"));

    let mut strict = question("Strict?");
    strict.allow_other = Some(false);
    let q = w.svc.ask_owner(&w.lead, &t, &strict).await.unwrap();
    assert!(!q.question.allow_other);
    let err = w
        .svc
        .answer_question(&w.alice, &q.question.id, &answer("other", Some("x")))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
}

#[tokio::test]
async fn validation_errors() {
    let w = world().await;
    let t = task(&w, "t").await;
    let mut cases: Vec<(&str, NewQuestion)> = Vec::new();
    let mut q = question("Q?");
    q.options = vec![opt("a")];
    cases.push(("one option", q));
    let mut q = question("Q?");
    q.options = (0..9).map(|i| opt(&format!("o{i}"))).collect();
    q.recommendation = "o0".into();
    cases.push(("nine options", q));
    let mut q = question("Q?");
    q.options = vec![opt("a"), opt("a")];
    cases.push(("duplicate ids", q));
    let mut q = question("Q?");
    q.options = vec![opt("a"), opt("Bad_Id")];
    cases.push(("bad id", q));
    let mut q = question("Q?");
    q.options = vec![opt("a"), opt("abcdefghijklmnopq")];
    cases.push(("long id", q));
    let mut q = question("Q?");
    q.options = vec![opt("a"), opt("other")];
    cases.push(("reserved id", q));
    let mut q = question("Q?");
    q.recommendation = "z".into();
    cases.push(("recommendation not an option", q));
    let mut q = question("Q?");
    q.options[1].label = " ".into();
    cases.push(("empty label", q));
    cases.push(("empty question", question("   ")));
    let mut q = question("Q?");
    q.applied_by = Some("client".into());
    cases.push(("applied_by client without client", q));
    let mut q = question("Q?");
    q.applied_by = Some("lead".into());
    q.client = Some("c1".into());
    cases.push(("unknown applied_by", q));
    let mut q = question("Q?");
    q.client = Some("bad id!".into());
    cases.push(("malformed client", q));
    for (what, q) in cases {
        let err = w.svc.ask_owner(&w.lead, &t, &q).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{what}: {err}");
    }
    // Nothing was stored and no label added.
    assert!(
        w.svc
            .get_task(&w.alice, &t)
            .await
            .unwrap()
            .questions
            .is_empty()
    );
    assert!(labels(&w, &t).await.is_empty());
    // Eight options with 16-character ids are fine.
    let mut q = question("Q?");
    q.options = (0..8).map(|i| opt(&format!("option-{i:09}"))).collect();
    q.recommendation = "option-000000007".into();
    w.svc.ask_owner(&w.lead, &t, &q).await.unwrap();

    // A done task takes no question; a malformed id is invalid.
    let done = task(&w, "done").await;
    w.svc
        .update_task(
            &w.alice,
            &done,
            TaskPatch {
                state: Some(TaskState::Done),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let err = w
        .svc
        .ask_owner(&w.lead, &done, &question("Q?"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");
    let err = w.svc.get_question(&w.alice, "WEB-1").await.unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    let err = w
        .svc
        .get_question(&w.alice, &format!("{t}#q9"))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::NotFound(_)), "{err}");
}

#[tokio::test]
async fn withdraw_by_the_asker_or_a_person() {
    let w = world().await;
    let t = task(&w, "t").await;
    let q = w.svc.ask_owner(&w.lead, &t, &question("Q?")).await.unwrap();
    let (other_agent, _) = w
        .svc
        .create_token("alice", Some("codex"), "")
        .await
        .unwrap();
    let err = w
        .svc
        .withdraw_question(&other_agent, &q.question.id, "not mine")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    let err = w
        .svc
        .withdraw_question(&w.lead, &q.question.id, " ")
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Invalid(_)), "{err}");
    let wd = w
        .svc
        .withdraw_question(&w.lead, &q.question.id, "moot")
        .await
        .unwrap();
    assert_eq!(wd.state, "withdrawn");
    assert_eq!(wd.withdrawn_note.as_deref(), Some("moot"));
    assert!(labels(&w, &t).await.is_empty());
    // A withdrawn question cannot be answered; the same text may be asked
    // again, as a new question.
    let err = w
        .svc
        .answer_question(&w.alice, &q.question.id, &answer("a", None))
        .await
        .unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err}");
    let again = w.svc.ask_owner(&w.lead, &t, &question("Q?")).await.unwrap();
    assert!(again.created);
    assert_eq!(again.question.id, format!("{t}#q2"));
    // A person withdraws an answered question: no longer demand.
    w.svc
        .answer_question(&w.alice, &again.question.id, &answer("a", None))
        .await
        .unwrap();
    assert_eq!(owner_answered(&demand(&w, None).await).len(), 1);
    w.svc
        .withdraw_question(&w.carol, &again.question.id, "overtaken")
        .await
        .unwrap();
    assert!(owner_answered(&demand(&w, None).await).is_empty());
    assert_eq!(
        event_kinds(&w, &t).await,
        [
            "owner_question_asked",
            "owner_question_withdrawn",
            "owner_question_asked",
            "owner_answered",
            "owner_question_withdrawn"
        ]
    );
}

#[tokio::test]
async fn a_question_follows_a_project_rename() {
    let w = world().await;
    let t = task(&w, "t").await;
    let q = w.svc.ask_owner(&w.lead, &t, &question("Q?")).await.unwrap();
    w.svc.rename_project("WEB", "SITE", false).await.unwrap();
    let n = t.rsplit_once('-').unwrap().1;
    let now = w.svc.get_question(&w.alice, &q.question.id).await.unwrap();
    assert_eq!(now.id, format!("SITE-{n}#q1"));
    assert_eq!(now.task, format!("SITE-{n}"));
}

#[tokio::test]
async fn client_applied_questions() {
    let w = world().await;
    let t = task(&w, "automatic lead for WEB keeps dying").await;
    let mut q = question("Reset?");
    q.applied_by = Some("client".into());
    q.client = Some("client-1".into());
    let q = w.svc.ask_owner(&w.lead, &t, &q).await.unwrap();
    let id = q.question.id.clone();
    assert_eq!(q.question.applied_by.as_deref(), Some("client"));
    assert_eq!(q.question.client.as_deref(), Some("client-1"));

    // Open: in client_questions for that client only, never a reason.
    let d = demand(&w, Some("client-1")).await;
    assert_eq!(d.client_questions.len(), 1);
    assert_eq!(d.client_questions[0].state, "open");
    assert!(
        demand(&w, Some("client-2"))
            .await
            .client_questions
            .is_empty()
    );
    assert!(demand(&w, None).await.client_questions.is_empty());

    w.svc
        .answer_question(&w.alice, &id, &answer("a", None))
        .await
        .unwrap();
    // Answered: still no owner_answered reason; the answer is in
    // client_questions, for client-1 only.
    for c in [None, Some("client-1"), Some("client-2")] {
        let d = demand(&w, c).await;
        assert!(owner_answered(&d).is_empty(), "{c:?}");
        assert!(!d.needed, "{c:?}");
    }
    let d = demand(&w, Some("client-1")).await;
    assert_eq!(d.client_questions.len(), 1);
    assert_eq!(d.client_questions[0].answer.as_deref(), Some("a"));
    assert!(
        demand(&w, Some("client-2"))
            .await
            .client_questions
            .is_empty()
    );

    // apply_answer needs that client id, from any actor, even the asker.
    for c in [None, Some("client-2")] {
        let err = w
            .svc
            .apply_answer(&w.lead, &id, "reset", c)
            .await
            .unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{c:?}: {err}");
    }
    let ap = w
        .svc
        .apply_answer(&w.lead, &id, "reset", Some("client-1"))
        .await
        .unwrap();
    assert_eq!(ap.state, "applied");
    assert!(
        demand(&w, Some("client-1"))
            .await
            .client_questions
            .is_empty()
    );

    // A lead-applied question asked with a client id is applied without
    // one, and is owner_answered demand.
    let mut q = question("Merge?");
    q.client = Some("client-1".into());
    let q = w.svc.ask_owner(&w.lead, &t, &q).await.unwrap();
    w.svc
        .answer_question(&w.alice, &q.question.id, &answer("b", None))
        .await
        .unwrap();
    assert_eq!(owner_answered(&demand(&w, None).await).len(), 1);
    assert!(
        demand(&w, Some("client-1"))
            .await
            .client_questions
            .is_empty()
    );
    w.svc
        .apply_answer(&w.lead, &q.question.id, "merged", None)
        .await
        .unwrap();
}

/// The MCP tools and HTTP routes through a real server, and the answer
/// token.
mod http {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientConfig};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use serde_json::{Value, json};

    use autobahn_server::api;
    use autobahn_server::model::TaskState;
    use autobahn_server::service::{NewTask, Service};

    async fn send(
        base: &str,
        method: reqwest::Method,
        path: &str,
        token: &str,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = reqwest::Client::new()
            .request(method, format!("{base}{path}"))
            .bearer_auth(token);
        if let Some(b) = body {
            r = r.json(&b);
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    async fn call(base: &str, token: &str, tool: &str, args: Value) -> rmcp::model::CallToolResult {
        let cfg = StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(token.to_string());
        let conn = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .unwrap();
        conn.call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(args.as_object().unwrap().clone()),
        )
        .await
        .unwrap()
    }

    fn text(r: &rmcp::model::CallToolResult) -> String {
        format!("{:?}", r.content)
    }

    #[tokio::test]
    async fn tools_routes_and_the_answer_token() {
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
        let (_, lead_tok) = svc
            .create_token("alice", Some("claude-code"), "")
            .await
            .unwrap();
        let (answer_actor, answer_tok) = svc.create_answer_token("alice", "browser").await.unwrap();
        assert!(answer_actor.answer_only);
        assert_eq!(answer_actor.display, "alice");
        let t = svc
            .create_task(
                &alice,
                NewTask {
                    project: "WEB".into(),
                    title: "t".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;

        // ask_owner over MCP.
        let args = json!({ "task": t, "question": "Which?",
            "options": [{ "id": "a", "label": "A" }, { "id": "b", "label": "B",
                          "detail": "more" }],
            "recommendation": "a" });
        let r = call(&base, &lead_tok, "ask_owner", args.clone()).await;
        assert_ne!(r.is_error, Some(true), "{}", text(&r));
        let v = r.structured_content.unwrap();
        assert_eq!(v["id"], format!("{t}#q1"));
        assert_eq!(v["created"], true);
        assert_eq!(v["options"][1]["detail"], "more");
        // The answer token may not ask, nor call another tool.
        for (tool, args) in [
            ("ask_owner", args),
            ("update_task", json!({ "task": t, "title": "x" })),
            ("get_task", json!({ "task": t })),
        ] {
            let r = call(&base, &answer_tok, tool, args).await;
            assert_eq!(r.is_error, Some(true), "{tool}");
            assert!(text(&r).contains("answer token"), "{tool}: {}", text(&r));
        }
        // An agent's answer is refused.
        let r = call(
            &base,
            &lead_tok,
            "answer_question",
            json!({ "id": format!("{t}#q1"), "answer": "a" }),
        )
        .await;
        assert_eq!(r.is_error, Some(true));
        assert!(text(&r).contains("only a person"), "{}", text(&r));
        // whoami and get_question work with the answer token.
        let r = call(&base, &answer_tok, "whoami", json!({})).await;
        assert_ne!(r.is_error, Some(true), "{}", text(&r));
        assert_eq!(r.structured_content.unwrap()["actor"]["answer_only"], true);
        let r = call(
            &base,
            &answer_tok,
            "get_question",
            json!({ "id": format!("{t}#q1") }),
        )
        .await;
        assert_ne!(r.is_error, Some(true), "{}", text(&r));

        // HTTP: the answer token reads and answers, and nothing else.
        let qpath = format!("/api/questions/{t}%23q1");
        let (s, b) = send(&base, reqwest::Method::GET, &qpath, &answer_tok, None).await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["state"], "open");
        let (s, b) = send(&base, reqwest::Method::GET, "/api/me", &answer_tok, None).await;
        assert_eq!(s, 200, "{b}");
        for (method, path, body) in [
            (reqwest::Method::GET, format!("/api/tasks/{t}"), None),
            (reqwest::Method::GET, "/api/projects".to_string(), None),
            (
                reqwest::Method::POST,
                format!("{qpath}/apply"),
                Some(json!({ "note": "x" })),
            ),
            (
                reqwest::Method::POST,
                format!("{qpath}/withdraw"),
                Some(json!({ "reason": "x" })),
            ),
            (
                reqwest::Method::POST,
                format!("/api/tasks/{t}/questions"),
                Some(json!({ "question": "Q", "options": [], "recommendation": "a" })),
            ),
        ] {
            let (s, b) = send(&base, method.clone(), &path, &answer_tok, body).await;
            assert_eq!(s, 403, "{method} {path}: {b}");
        }
        let (s, b) = send(
            &base,
            reqwest::Method::POST,
            &format!("{qpath}/answer"),
            &answer_tok,
            Some(json!({ "answer": "b", "note": "from the inbox" })),
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["state"], "answered");
        assert_eq!(b["answered_by"], "alice");
        // An agent token on the answer route is refused.
        let (s, b) = send(
            &base,
            reqwest::Method::POST,
            &format!("{qpath}/answer"),
            &lead_tok,
            Some(json!({ "answer": "a" })),
        )
        .await;
        assert_eq!(s, 403, "{b}");

        // The lead's demand, then apply over HTTP.
        let (s, b) = send(
            &base,
            reqwest::Method::GET,
            "/api/lead_demand?project=WEB",
            &lead_tok,
            None,
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["reasons"][0]["kind"], "owner_answered");
        assert_eq!(b["reasons"][0]["question"], format!("{t}#q1"));
        assert_eq!(b["client_questions"], json!([]));
        let (s, b) = send(
            &base,
            reqwest::Method::POST,
            &format!("{qpath}/apply"),
            &lead_tok,
            Some(json!({ "note": "did b" })),
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["state"], "applied");
        // get_task over HTTP carries the questions.
        let (s, b) = send(
            &base,
            reqwest::Method::GET,
            &format!("/api/tasks/{t}"),
            &lead_tok,
            None,
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["questions"][0]["state"], "applied");

        // ask over HTTP, then withdraw.
        let (s, b) = send(
            &base,
            reqwest::Method::POST,
            &format!("/api/tasks/{t}/questions"),
            &lead_tok,
            Some(
                json!({ "question": "Again?", "options": [{ "id": "y", "label": "Y" },
                         { "id": "n", "label": "N" }], "recommendation": "n" }),
            ),
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["id"], format!("{t}#q2"));
        let (s, b) = send(
            &base,
            reqwest::Method::POST,
            &format!("/api/questions/{t}%23q2/withdraw"),
            &lead_tok,
            Some(json!({ "reason": "moot" })),
        )
        .await;
        assert_eq!(s, 200, "{b}");
        assert_eq!(b["state"], "withdrawn");

        // A revoked answer token is refused like any other.
        svc.revoke_token(&answer_tok).await.unwrap();
        let (s, _) = send(&base, reqwest::Method::GET, &qpath, &answer_tok, None).await;
        assert_eq!(s, 401);
    }
}

fn action(line: &str) -> NewQuestion {
    NewQuestion {
        kind: Some("action".into()),
        question: line.into(),
        context: Some("steps".into()),
        ..Default::default()
    }
}

/// An owner action (AB-3986): one plain line of at most 200 characters,
/// options defaulting to done/wont recommending done, and an unknown kind
/// refused.
#[tokio::test]
async fn an_action_is_one_line_with_the_default_answers() {
    let w = world().await;
    let t = task(&w, "t").await;
    let mut cases: Vec<(&str, NewQuestion)> = vec![
        ("201 characters", action(&"x".repeat(201))),
        ("a newline", action("Rotate the key.\nThen restart.")),
        ("empty", action("  ")),
    ];
    let mut q = question("Q?");
    q.kind = Some("todo".into());
    cases.push(("unknown kind", q));
    for (what, q) in cases {
        let err = w.svc.ask_owner(&w.lead, &t, &q).await.unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{what}: {err}");
    }
    assert!(labels(&w, &t).await.is_empty());

    // 200 characters is the limit, not past it.
    let a = w
        .svc
        .ask_owner(&w.lead, &t, &action(&"y".repeat(200)))
        .await
        .unwrap();
    assert!(a.created);
    let a = a.question;
    assert_eq!(a.kind, "action");
    let opts: Vec<(&str, &str)> = a
        .options
        .iter()
        .map(|o| (o.id.as_str(), o.label.as_str()))
        .collect();
    assert_eq!(opts, [("done", "Done"), ("wont", "Not doing this")]);
    assert_eq!(a.recommendation, "done");
    assert_eq!(labels(&w, &t).await, ["needs-owner"]);

    // A decision is the default kind.
    let d = w
        .svc
        .ask_owner(&w.lead, &t, &question("Which?"))
        .await
        .unwrap()
        .question;
    assert_eq!(d.kind, "decision");

    // The same text open as the other kind is a different question.
    let line = "Pick a or b.";
    let as_action = w.svc.ask_owner(&w.lead, &t, &action(line)).await.unwrap();
    let as_decision = w.svc.ask_owner(&w.lead, &t, &question(line)).await.unwrap();
    assert!(as_action.created && as_decision.created);
    assert_ne!(as_action.question.id, as_decision.question.id);
    let again = w.svc.ask_owner(&w.lead, &t, &action(line)).await.unwrap();
    assert!(!again.created);
    assert_eq!(again.question.id, as_action.question.id);

    // The owner declines with a note; the note is kept with `wont`.
    let got = w
        .svc
        .answer_question(&w.alice, &a.id, &answer("wont", Some("not this week")))
        .await
        .unwrap();
    assert_eq!(got.answer.as_deref(), Some("wont"));
    assert_eq!(got.answer_note.as_deref(), Some("not this week"));
}
