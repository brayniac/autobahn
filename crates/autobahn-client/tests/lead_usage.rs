//! End to end: a real autobahn-server and a Claude Code profile with one
//! lead-session transcript. record_lead_usage sends the session's usage,
//! and a second call after the transcript grows sends only the new messages.

use std::io::Write;

use autobahn_client::Client;
use autobahn_client::lead_usage::PiSessions;
use autobahn_client::tracker::Tracker;
use autobahn_server::api;
use autobahn_server::service::Service;

fn msg(id: &str, ts: &str, input: i64) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","content":[{{"type":"text","text":"not sent"}}],"usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    ) + "\n"
}

#[tokio::test]
async fn recording_twice_sends_only_new_messages() {
    // In memory is safe in the tests of this file that do not run the client
    // binary as a subprocess (see `serve_with`): no request is dropped while
    // the server is running one, so the pool's single connection survives.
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
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let client = Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    };

    let profile = tmp.path().join("profile");
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("lead-1.jsonl");
    std::fs::write(
        &path,
        msg("m1", "2026-12-09T23:00:00Z", 1) + &msg("m2", "2026-12-10T01:00:00Z", 2),
    )
    .unwrap();

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!((r.recorded, r.skipped, r.windows.len()), (2, 0, 2));
    assert_eq!(r.since, None);

    let again = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!((again.recorded, again.windows.len()), (0, 0));
    assert_eq!(again.mark, r.mark);
    // With nothing new, the result names the latest message's time, so a
    // lead whose session has been active since can tell its id is stale.
    assert_eq!(again.last_message_at, r.mark);
    assert!(
        again.note
            == "nothing new since the last recording; latest message at 2026-12-10T01:00:00Z",
        "{}",
        again.note
    );

    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(msg("m3", "2026-12-10T02:00:00Z", 4).as_bytes())
        .unwrap();
    let third = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!((third.recorded, third.windows.len()), (1, 1));
    assert_eq!(third.since, r.mark);

    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 7);
    assert_eq!(p.lead.totals.turns, 3);
    let days = svc.usage_by_day(&alice, "WEB", None, None).await.unwrap();
    let lead: Vec<(String, i64)> = days
        .days
        .iter()
        .map(|d| (d.day.clone(), d.lead.input_tokens))
        .collect();
    assert_eq!(
        lead,
        [("2026-12-09".to_string(), 1), ("2026-12-10".to_string(), 6)]
    );
}

/// A pi session line, as pi writes it: `"type":"message"` with the usage
/// under `message.usage` and pi's own names, below the session header.
fn pi_msg(id: &str, ts: &str, input: i64) -> String {
    format!(
        r##"{{"type":"message","id":"{id}","timestamp":"{ts}","message":{{"role":"assistant","content":[{{"type":"text","text":"the text is not sent"}}],"model":"qwen-test","usage":{{"input":{input},"output":1,"cacheRead":7,"cacheWrite":2,"cost":{{"total":0.5}}}}}}}}"##
    ) + "\n"
}

fn pi_header(id: &str) -> String {
    format!(r#"{{"type":"session","version":3,"id":"{id}","cwd":"/work"}}"#) + "\n"
}

/// A lead session running under pi (AB-2226): its transcript is
/// `<agent dir>/sessions/<cwd slug>/<time>_<session id>.jsonl`, and
/// `record_lead_usage` finds it by session id although the Claude profile
/// holds nothing (and may not exist), records it with pi's usage names
/// mapped onto the recorded counts and the cost pi reports, and a second
/// call sends only the new messages - a pi line is never counted twice.
#[tokio::test]
async fn a_pi_lead_session_is_recorded_and_never_counted_twice() {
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
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let client = Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    };

    // No Claude profile at all: a pi lead's machine may have none.
    let profile = tmp.path().join("no-claude-profile");
    let sessions = tmp.path().join("agent/sessions");
    let slug = sessions.join("--work-repo--");
    std::fs::create_dir_all(&slug).unwrap();
    let path = slug.join("2026-12-09T22-00-00-000Z_pi-1.jsonl");
    std::fs::write(
        &path,
        pi_header("pi-1")
            + &pi_msg("a1", "2026-12-09T23:00:00Z", 1)
            + &pi_msg("a2", "2026-12-10T01:00:00Z", 2),
    )
    .unwrap();
    let pi = PiSessions {
        dir: sessions.clone(),
        custom: false,
    };

    let r = client
        .record_lead_usage_at(&profile, "WEB", "pi-1", Some(&pi))
        .await
        .unwrap();
    assert_eq!((r.recorded, r.skipped, r.windows.len()), (2, 0, 2), "{r:?}");
    assert!(
        r.transcript
            .ends_with("2026-12-09T22-00-00-000Z_pi-1.jsonl"),
        "{}",
        r.transcript
    );
    assert_eq!(r.windows[0].model.as_deref(), Some("qwen-test"));
    assert_eq!(r.windows[0].usage.input_tokens, Some(1));
    assert_eq!(r.windows[0].usage.cache_read_tokens, Some(7));
    assert_eq!(
        r.windows[0].usage.cost_usd,
        Some(0.5),
        "the cost pi reports"
    );

    let again = client
        .record_lead_usage_at(&profile, "WEB", "pi-1", Some(&pi))
        .await
        .unwrap();
    assert_eq!((again.recorded, again.windows.len()), (0, 0));
    assert_eq!(again.last_message_at, r.mark);

    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(pi_msg("a3", "2026-12-10T02:00:00Z", 4).as_bytes())
        .unwrap();
    let third = client
        .record_lead_usage_at(&profile, "WEB", "pi-1", Some(&pi))
        .await
        .unwrap();
    assert_eq!((third.recorded, third.windows.len()), (1, 1));
    assert_eq!(third.since, r.mark);

    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.turns, 3);
    assert_eq!(p.lead.totals.input_tokens, 7);
    let days = svc.usage_by_day(&alice, "WEB", None, None).await.unwrap();
    let lead: Vec<(String, i64)> = days
        .days
        .iter()
        .map(|d| (d.day.clone(), d.lead.input_tokens))
        .collect();
    assert_eq!(
        lead,
        [("2026-12-09".to_string(), 1), ("2026-12-10".to_string(), 6)]
    );

    // A session id with no file in either layout fails naming both places.
    let e = format!(
        "{}",
        client
            .record_lead_usage_at(&profile, "WEB", "nope", Some(&pi))
            .await
            .unwrap_err()
    );
    assert!(e.contains("no transcript nope.jsonl"), "{e}");
    assert!(e.contains("no pi session transcript *_nope.jsonl"), "{e}");
}

/// A recording that commits between a call's mark and its send (the
/// background timer, or a second call) moves the session's mark, so the
/// call's window straddles it and the server refuses it. The client reads
/// again from the new mark and sends once more, so the call still records
/// its messages, and none twice.
#[tokio::test]
async fn a_call_that_races_another_recording_reads_again_from_the_new_mark() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use autobahn_server::service::accounting::NewLeadUsage;
    use autobahn_types::lead::LeadWindow;
    use autobahn_types::usage::Usage;
    use axum::extract::Request;
    use axum::middleware::Next;

    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (lead, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let m1 = chrono::DateTime::parse_from_rfc3339("2026-12-10T01:00:00Z")
        .unwrap()
        .timestamp_millis();

    // Before the client's first record_lead_usage reaches the server, record
    // m1 the way the timer would have.
    let raced = Arc::new(AtomicBool::new(false));
    let (svc2, raced2) = (svc.clone(), raced.clone());
    let race = axum::middleware::from_fn(move |req: Request, next: Next| {
        let (svc, raced, lead) = (svc2.clone(), raced2.clone(), lead.clone());
        async move {
            let (parts, body) = req.into_parts();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            if std::str::from_utf8(&bytes)
                .unwrap_or("")
                .contains("\"record_lead_usage\"")
                && !raced.swap(true, Ordering::SeqCst)
            {
                svc.record_lead_usage(
                    &lead,
                    "WEB",
                    &NewLeadUsage {
                        agent_id: None,
                        session_id: "lead-1".into(),
                        windows: vec![LeadWindow {
                            started_at: m1,
                            ended_at: m1,
                            model: Some("claude-opus-5-5".into()),
                            usage: Usage {
                                input_tokens: Some(1),
                                output_tokens: Some(1),
                                turns: Some(1),
                                ..Default::default()
                            },
                        }],
                    },
                )
                .await
                .unwrap();
            }
            next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                .await
        }
    });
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
    )
    .layer(race);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let tmp = tempfile::tempdir().unwrap();
    let client = Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    };
    let profile = tmp.path().join("profile");
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::create_dir_all(&dir).unwrap();
    // One window, 01:00 to 02:00, which straddles the raced mark at 01:00.
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m1", "2026-12-10T01:00:00Z", 1) + &msg("m2", "2026-12-10T02:00:00Z", 2),
    )
    .unwrap();

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert!(raced.load(Ordering::SeqCst));
    assert_eq!(r.since, Some(m1), "read again from the raced mark");
    assert_eq!((r.recorded, r.windows.len()), (1, 1));
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 3, "m1 and m2, each once");
    assert_eq!(p.lead.totals.records, 2);
}

/// A server, alice's lead token, and a profile with session `lead-1`'s
/// empty transcript, with `layer` in front of the server.
async fn serve_with(
    layer: impl FnOnce(axum::Router, autobahn_server::model::Actor, Service) -> axum::Router,
) -> (
    Service,
    autobahn_server::model::Actor,
    Client,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    // A file database: `mcp_stdio_calls` runs the client binary as a
    // subprocess over HTTP against this in-process server, and a subprocess
    // that exits with a request in flight closes its connection. The server
    // drops the query, and with `sqlite::memory:` that can close the pool's
    // one connection and the database with it ("no such table: actors").
    // Same reason as in `dispatch.rs`.
    let tmp = tempfile::tempdir().unwrap();
    let svc = Service::open(&format!(
        "sqlite://{}",
        tmp.path().join("db.sqlite").display()
    ))
    .await
    .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (lead, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let app = layer(
        api::router(
            svc.clone(),
            api::Config {
                allowed_hosts: vec![],
                metrics_exclude_projects: vec![],
                ui_exclude_projects: vec![],
                researcher_url: None,
                researcher_token: None,
                web_auth: None,
            },
        ),
        lead,
        svc.clone(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    };
    let profile = tmp.path().join("profile");
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::create_dir_all(dir.join("lead-1/subagents")).unwrap();
    std::fs::write(dir.join("lead-1.jsonl"), "").unwrap();
    (svc, alice, client, profile, tmp)
}

/// One subagent assistant message, as Claude Code writes it.
fn sub_msg(id: &str, ts: &str, input: i64) -> String {
    format!(
        r#"{{"type":"assistant","isSidechain":true,"timestamp":"{ts}","message":{{"id":"{id}","model":"claude-opus-5-5","content":[{{"type":"text","text":"not sent"}}],"usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    ) + "\n"
}

/// The race of the test above, for a subagent's transcript (AB-181): the
/// server's refusal names the agent, and the client still reads again from
/// the agent's new mark, once.
#[tokio::test]
async fn a_subagent_recording_that_races_another_reads_again_from_the_new_mark() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use autobahn_server::service::accounting::NewLeadUsage;
    use autobahn_types::lead::LeadWindow;
    use autobahn_types::usage::Usage;
    use axum::extract::Request;
    use axum::middleware::Next;

    let m1 = chrono::DateTime::parse_from_rfc3339("2026-12-10T01:00:00Z")
        .unwrap()
        .timestamp_millis();
    let raced = Arc::new(AtomicBool::new(false));
    let raced2 = raced.clone();
    let (svc, alice, client, profile, _tmp) = serve_with(move |app, lead, svc| {
        app.layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let (svc, raced, lead) = (svc.clone(), raced2.clone(), lead.clone());
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    let text = std::str::from_utf8(&bytes).unwrap_or("");
                    if text.contains("\"record_lead_usage\"")
                        && text.contains("\"agent_id\"")
                        && !raced.swap(true, Ordering::SeqCst)
                    {
                        svc.record_lead_usage(
                            &lead,
                            "WEB",
                            &NewLeadUsage {
                                agent_id: Some("watch".into()),
                                session_id: "lead-1".into(),
                                windows: vec![LeadWindow {
                                    started_at: m1,
                                    ended_at: m1,
                                    model: Some("claude-opus-5-5".into()),
                                    usage: Usage {
                                        input_tokens: Some(1),
                                        output_tokens: Some(1),
                                        turns: Some(1),
                                        ..Default::default()
                                    },
                                }],
                            },
                        )
                        .await
                        .unwrap();
                    }
                    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                        .await
                }
            },
        ))
    })
    .await;
    // One window, 01:00 to 02:00, which straddles the raced mark at 01:00.
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1/subagents/agent-watch.jsonl"),
        sub_msg("w1", "2026-12-10T01:00:00Z", 1) + &sub_msg("w2", "2026-12-10T02:00:00Z", 2),
    )
    .unwrap();

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert!(raced.load(Ordering::SeqCst));
    assert!(r.subagent_errors.is_empty(), "{:?}", r.subagent_errors);
    let s: Vec<_> = r
        .subagents
        .iter()
        .map(|s| (s.agent_id.as_str(), s.since, s.recorded))
        .collect();
    assert_eq!(
        s,
        [("watch", Some(m1), 1)],
        "read again from the raced mark"
    );
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 3, "w1 and w2, each once");
    assert_eq!(p.lead.totals.records, 2);
}

/// A server older than migration 0016 ignores `agent_id` in
/// lead_usage_mark and returns the session's own mark, without `agent_id`.
/// The client refuses that subagent, naming the upgrade, rather than store
/// its windows as the session's. Emulated by removing `agent_id` from the
/// request, so the server answers as an old one would.
#[tokio::test]
async fn a_server_without_subagent_marks_is_refused_per_subagent() {
    use axum::extract::Request;
    use axum::middleware::Next;
    use serde_json::Value;

    let (svc, alice, client, profile, _tmp) = serve_with(|app, _, _| {
        app.layer(axum::middleware::from_fn(
            |req: Request, next: Next| async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let mut bytes = bytes.to_vec();
                if let Ok(mut v) = serde_json::from_slice::<Value>(&bytes)
                    && v["params"]["name"] == "lead_usage_mark"
                    && let Some(args) = v["params"]["arguments"].as_object_mut()
                {
                    args.remove("agent_id");
                    bytes = serde_json::to_vec(&v).unwrap();
                }
                next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                    .await
            },
        ))
    })
    .await;
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1.jsonl"),
        msg("m1", "2026-12-10T01:00:00Z", 5),
    )
    .unwrap();
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1/subagents/agent-watch.jsonl"),
        sub_msg("w1", "2026-12-10T01:01:00Z", 100),
    )
    .unwrap();
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1/subagents/agent-xray.jsonl"),
        sub_msg("x1", "2026-12-10T01:02:00Z", 100),
    )
    .unwrap();

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!(r.recorded, 1, "the session's own transcript is recorded");
    assert!(r.subagents.is_empty(), "{:?}", r.subagents);
    // The server answered, so one subagent's refusal does not stop the next.
    assert_eq!(r.subagent_errors.len(), 2, "{:?}", r.subagent_errors);
    for (e, agent) in r.subagent_errors.iter().zip(["agent watch", "agent xray"]) {
        assert!(
            e.contains(agent) && e.contains("Upgrade autobahn-server"),
            "{:?}",
            r.subagent_errors
        );
    }
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 5, "no subagent window stored");
}

/// `review_attempt` with `reviewer_agent_id` refuses a server that returns
/// no mark for the agent (older than migration 0016), naming the upgrade.
/// Emulated as above: `agent_id` is removed from the `lead_usage_mark`
/// request.
#[tokio::test]
async fn review_attempt_refuses_a_server_without_subagent_marks() {
    use autobahn_client::review_usage::ReviewArgs;
    use axum::extract::Request;
    use axum::middleware::Next;
    use serde_json::Value;

    let (_svc, _alice, client, profile, _tmp) = serve_with(|app, _, _| {
        app.layer(axum::middleware::from_fn(
            |req: Request, next: Next| async move {
                let (parts, body) = req.into_parts();
                let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let mut bytes = bytes.to_vec();
                if let Ok(mut v) = serde_json::from_slice::<Value>(&bytes)
                    && v["params"]["name"] == "lead_usage_mark"
                    && let Some(args) = v["params"]["arguments"].as_object_mut()
                {
                    args.remove("agent_id");
                    bytes = serde_json::to_vec(&v).unwrap();
                }
                next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                    .await
            },
        ))
    })
    .await;
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1/subagents/agent-r1.jsonl"),
        sub_msg("r1", "2026-12-10T01:00:00Z", 10),
    )
    .unwrap();

    let e = client
        .review_attempt(
            &profile,
            ReviewArgs {
                task: "WEB-1".into(),
                attempt: "a1".into(),
                verdict: autobahn_types::Verdict::Accept,
                findings: vec![],
                claims: vec![],
                corrected_handoff: None,
                corrected_by: None,
                agent: None,
                prompt_template: None,
                tier: None,
                prompt_template_version: None,
                reviewer_agent_id: Some("r1".into()),
                reviewer_session_id: None,
                usage: None,
                no_usage_reason: None,
            },
        )
        .await
        .unwrap_err();
    let e = format!("{e:#}");
    assert!(
        e.contains("agent r1") && e.contains("Upgrade autobahn-server"),
        "{e}"
    );
}
/// An assistant line holding a `tool_use` of record_lead_usage with id
/// `id`, as Claude Code writes it before sending the call (the shape of
/// `fixtures/claude-code-mcp-tool-call.json`).
fn tool_use(id: &str, ts: &str, input: i64) -> String {
    format!(
        r#"{{"type":"assistant","timestamp":"{ts}","message":{{"id":"msg-{id}","model":"claude-opus-5-5","content":[{{"type":"tool_use","id":"{id}","name":"mcp__autobahn-client__record_lead_usage","input":{{"project":"WEB"}}}}],"usage":{{"input_tokens":{input},"output_tokens":1}}}}}}"#
    ) + "\n"
}

/// AB-179: after `/clear` Claude Code writes a new transcript while
/// `CLAUDE_CODE_SESSION_ID` still names the old one. Another session open in
/// the same directory is newer still. The call records the caller's
/// session, found by the tool-use id, and never the concurrent one.
#[tokio::test]
async fn a_default_call_records_the_transcript_holding_it_not_a_concurrent_one() {
    let (svc, alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(dir.join("lead-1.jsonl"), "").unwrap();
    // The caller, after /clear.
    std::fs::write(
        dir.join("lead-2.jsonl"),
        msg("m1", "2026-12-10T01:00:00Z", 3) + &tool_use("toolu_A", "2026-12-10T01:00:01Z", 4),
    )
    .unwrap();
    // A concurrent session in the same directory, with a later message and
    // its own record_lead_usage call.
    std::fs::write(
        dir.join("other.jsonl"),
        msg("o1", "2026-12-10T05:00:00Z", 100) + &tool_use("toolu_B", "2026-12-10T05:00:01Z", 100),
    )
    .unwrap();

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-2", "{}", r.note);
    assert_eq!(r.switched_from.as_deref(), Some("lead-1"));
    let d = r.default_session.as_ref().unwrap();
    assert_eq!((d.recorded, d.error.as_deref()), (0, None));
    assert!(r.transcript.ends_with("lead-2.jsonl"), "{}", r.transcript);
    assert!(
        r.note
            .starts_with("lead-1, the session this server started with, is not the one")
            && r.note.contains("recorded lead-2"),
        "{}",
        r.note
    );
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 7, "only lead-2's messages");
}

/// The first call after `/clear`: the default still has messages not yet
/// recorded. Both sessions are recorded, the default's first.
#[tokio::test]
async fn a_default_with_new_messages_is_recorded_before_the_switch() {
    let (svc, alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("old", "2026-12-09T01:00:00Z", 5),
    )
    .unwrap();
    std::fs::write(
        dir.join("lead-2.jsonl"),
        tool_use("toolu_A", "2026-12-10T01:00:00Z", 6),
    )
    .unwrap();

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-2", "{}", r.note);
    assert_eq!(r.recorded, 1);
    let d = r.default_session.as_ref().unwrap();
    assert_eq!(d.session_id, "lead-1");
    assert_eq!(d.recorded, 1, "the default's tail");
    assert!(
        r.note.contains("recorded first (1 window(s))"),
        "{}",
        r.note
    );
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 11, "both sessions");

    // The next call from the same session finds nothing new in either.
    let again = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(again.session_id, "lead-2");
    assert_eq!(again.recorded + again.default_session.unwrap().recorded, 0);
}

/// An empty default and an unrelated transcript beside it, of any age: with
/// no transcript holding the call, the default is recorded and the note
/// says why. With no tool-use id at all, likewise.
#[tokio::test]
async fn a_default_is_kept_when_no_transcript_holds_the_call() {
    let (svc, alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(dir.join("lead-1.jsonl"), "").unwrap();
    std::fs::write(
        dir.join("unrelated.jsonl"),
        msg("u1", "2026-12-01T01:00:00Z", 9) + &tool_use("toolu_B", "2026-12-01T01:00:01Z", 9),
    )
    .unwrap();

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-1", "{}", r.note);
    assert_eq!(r.switched_from, None);
    assert!(r.default_session.is_none());
    assert!(
        r.note.contains("no session transcript under") && r.note.contains("toolu_A"),
        "{}",
        r.note
    );

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", None)
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-1");
    assert!(
        r.note.contains("carried no Claude Code tool-use id"),
        "{}",
        r.note
    );
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 0, "nothing of unrelated");
}

/// Two transcripts holding the same tool-use id (a copied transcript): no
/// switch, since neither can be shown to be the caller's.
#[tokio::test]
async fn a_call_held_by_two_transcripts_switches_to_neither() {
    let (_svc, _alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    let line = tool_use("toolu_A", "2026-12-10T01:00:00Z", 1);
    std::fs::write(dir.join("lead-2.jsonl"), &line).unwrap();
    std::fs::write(dir.join("lead-3.jsonl"), &line).unwrap();
    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-1");
    assert_eq!(r.switched_from, None);
    assert!(
        r.note.contains("2 session transcripts hold this call"),
        "{}",
        r.note
    );
}

/// A line the caller's transcript wrote after the call's `tool_use` line:
/// a sibling tool's result written at `ts`, here `size` bytes of one.
fn sibling_result(ts: &str, size: usize) -> String {
    let mut s = format!(
        r#"{{"type":"user","timestamp":"{ts}","message":{{"content":[{{"type":"tool_result","tool_use_id":"toolu_other","content":""#
    );
    s.push_str(&"a".repeat(size));
    s.push_str("\"}]}}\n");
    s
}

/// AB-190: a tool result written after the call's `tool_use` line pushes the
/// line back. Here it is 400 lines of 1 KiB in one transcript and one line of
/// 1 MiB in another; both are found, so both switch. With the fixed 256 KiB
/// tail this recorded the default. The lines are timed now, since the search
/// does not read lines older than its recency window.
#[tokio::test]
async fn a_call_more_than_a_tail_back_is_still_found() {
    let (_svc, _alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");

    let now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
    // Many small lines after the call: 400 KiB of them.
    let mut many = tool_use("toolu_many", &now, 1);
    for _ in 0..400 {
        many.push_str(&sibling_result(&now, 1024));
    }
    assert!(many.len() > 256 * 1024);
    std::fs::write(dir.join("lead-2.jsonl"), &many).unwrap();

    // One huge line after the call: 1 MiB of it.
    let mut one = tool_use("toolu_big", &now, 1);
    one.push_str(&sibling_result(&now, 1024 * 1024));
    std::fs::write(dir.join("lead-3.jsonl"), &one).unwrap();

    for (id, session) in [("toolu_many", "lead-2"), ("toolu_big", "lead-3")] {
        let r = client
            .record_lead_usage_default(&profile, "WEB", "lead-1", Some(id))
            .await
            .unwrap();
        assert_eq!(r.session_id, session, "{id}: {}", r.note);
        assert_eq!(r.switched_from.as_deref(), Some("lead-1"), "{id}");
        assert!(r.transcript.ends_with(&format!("{session}.jsonl")), "{id}");
    }
}

/// AB-190: a call a Claude Code subagent made holds its `tool_use` in
/// `<session id>/subagents/agent-<agent id>.jsonl`, not in the session's own
/// transcript. The parent session is recorded, since it is the one whose
/// usage the subagent's messages are stored with.
#[tokio::test]
async fn a_call_held_by_a_subagent_switches_to_its_parent_session() {
    let (svc, alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    let sub = dir.join("lead-2").join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        dir.join("lead-2.jsonl"),
        msg("m0", "2026-12-10T00:59:59Z", 1),
    )
    .unwrap();
    std::fs::write(
        sub.join("agent-a.jsonl"),
        sub_msg("s1", "2026-12-10T01:00:00Z", 5) + &tool_use("toolu_A", "2026-12-10T01:00:01Z", 5),
    )
    .unwrap();

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-2", "{}", r.note);
    assert_eq!(r.switched_from.as_deref(), Some("lead-1"));
    // The note names the file that held the call, and the session recorded is
    // the parent, whose recording reads the subagent directory too.
    assert!(r.note.contains("agent-a.jsonl"), "{}", r.note);
    assert_eq!(
        r.transcript,
        profile
            .join("projects/-Users-x-repo/lead-2.jsonl")
            .display()
            .to_string()
    );

    // The subagent's messages are stored with the parent session, which is
    // what the call recorded.
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 11, "{}", r.note);
}

/// AB-190: a subagent that runs longer than the recency window while its
/// parent writes nothing is still searched: the session counts as modified
/// when its newest subagent transcript was.
#[tokio::test]
async fn a_subagent_of_a_quiet_parent_is_still_searched() {
    let (_svc, _alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    let sub = dir.join("lead-2").join("subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let parent = dir.join("lead-2.jsonl");
    std::fs::write(&parent, msg("m0", "2026-12-10T00:59:59Z", 1)).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&parent)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    std::fs::write(
        sub.join("agent-a.jsonl"),
        tool_use("toolu_A", "2026-12-10T01:00:01Z", 5),
    )
    .unwrap();

    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-2", "{}", r.note);
    assert_eq!(r.switched_from.as_deref(), Some("lead-1"));
}

/// The default is the caller: recorded as given, nothing switched. A
/// default whose transcript is gone does not stop the caller's being
/// recorded.
#[tokio::test]
async fn the_default_holding_the_call_is_recorded_and_a_missing_default_is_not_fatal() {
    let (_svc, _alice, client, profile, _tmp) = serve_with(|app, _, _| app).await;
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(
        dir.join("lead-1.jsonl"),
        tool_use("toolu_A", "2026-12-10T01:00:00Z", 2),
    )
    .unwrap();
    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-1");
    assert_eq!(r.switched_from, None);
    assert_eq!(r.recorded, 1);
    assert!(!r.note.contains("tool"), "{}", r.note);

    let r = client
        .record_lead_usage_default(&profile, "WEB", "gone", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-1", "{}", r.note);
    assert_eq!(r.switched_from.as_deref(), Some("gone"));
    let d = r.default_session.unwrap();
    assert!(d.error.unwrap().contains("no transcript gone.jsonl"));
}

/// The MCP tool, as Claude Code calls it: the tool-use id in `_meta` finds
/// the caller's transcript, and a call that names a session records that
/// session whatever `_meta` says (AB-179).
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_tool_records_the_calling_session_unless_one_is_named() {
    let (svc, alice, client, profile, tmp) = serve_with(|app, _, _| app).await;
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m0", "2026-12-09T01:00:00Z", 2),
    )
    .unwrap();
    std::fs::write(
        dir.join("lead-2.jsonl"),
        tool_use("toolu_A", "2026-12-10T01:00:00Z", 3),
    )
    .unwrap();
    let meta = serde_json::json!({"claudecode/toolUseId": "toolu_A", "progressToken": 1});

    let results = mcp_stdio_calls(
        client.tracker.base(),
        &tok,
        tmp.path(),
        &[
            ("CLAUDE_CONFIG_DIR", profile.to_str().unwrap()),
            ("CLAUDE_CODE_SESSION_ID", "lead-1"),
        ],
        &[
            (
                "record_lead_usage",
                serde_json::json!({"project": "WEB", "session_id": "lead-1"}),
                Some(meta.clone()),
            ),
            (
                "record_lead_usage",
                serde_json::json!({"project": "WEB"}),
                Some(meta),
            ),
        ],
    );
    let named = &results[0];
    assert_ne!(named["isError"], true, "{named}");
    assert_eq!(named["structuredContent"]["session_id"], "lead-1");
    assert_eq!(named["structuredContent"]["recorded"], 1);
    assert!(
        named["structuredContent"].get("switched_from").is_none(),
        "{named}"
    );
    let r = &results[1];
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["session_id"], "lead-2");
    assert_eq!(r["structuredContent"]["switched_from"], "lead-1");
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 5);
}

/// With `PI_SESSION_ID` set and no `session_id`, the call fails and says how
/// to get the id, although that session's transcript exists: pi does not set
/// the variable for its MCP servers, so it names another session (AB-2241).
/// With `CLAUDE_CODE_SESSION_ID` set too, that is still the default.
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_tool_does_not_default_to_an_inherited_pi_session_id() {
    let (svc, alice, client, profile, tmp) = serve_with(|app, _, _| app).await;
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1.jsonl"),
        msg("m0", "2026-12-09T01:00:00Z", 2),
    )
    .unwrap();
    let slug = tmp.path().join(".pi/agent/sessions/--work--");
    std::fs::create_dir_all(&slug).unwrap();
    std::fs::write(
        slug.join("2026-12-09T22-00-00-000Z_pi-1.jsonl"),
        pi_header("pi-1") + &pi_msg("a1", "2026-12-09T23:00:00Z", 5),
    )
    .unwrap();
    let call = |env: &[(&str, &str)], meta: Option<serde_json::Value>| {
        let mut all = vec![
            ("HOME", tmp.path().to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", profile.to_str().unwrap()),
            ("PI_SESSION_ID", "pi-1"),
        ];
        all.extend_from_slice(env);
        mcp_stdio_calls(
            client.tracker.base(),
            &tok,
            tmp.path(),
            &all,
            &[(
                "record_lead_usage",
                serde_json::json!({"project": "WEB"}),
                meta,
            )],
        )
        .remove(0)
    };

    let r = call(&[], None);
    assert_eq!(r["isError"], true, "{r}");
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("echo $PI_SESSION_ID"), "{text}");
    assert!(text.contains("session_id"), "{text}");

    // Under pi an inherited CLAUDE_CODE_SESSION_ID is not the default
    // either: pi was started from that Claude Code session's shell.
    let r = call(
        &[
            ("CLAUDE_CODE_SESSION_ID", "lead-1"),
            ("PI_CODING_AGENT", "true"),
        ],
        None,
    );
    assert_eq!(r["isError"], true, "{r}");
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("echo $PI_SESSION_ID"), "{text}");

    // Nor for a client registered for pi, without PI_CODING_AGENT.
    let r = mcp_stdio_calls_as(
        "pi",
        client.tracker.base(),
        &tok,
        tmp.path(),
        &[
            ("HOME", tmp.path().to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", profile.to_str().unwrap()),
            ("CLAUDE_CODE_SESSION_ID", "lead-1"),
        ],
        &[(
            "record_lead_usage",
            serde_json::json!({"project": "WEB"}),
            None,
        )],
    )
    .remove(0);
    assert_eq!(r["isError"], true, "{r}");

    // A Claude Code started from pi's shell inherits PI_CODING_AGENT; its
    // calls carry a tool-use id, and its own session is the default.
    let r = call(
        &[
            ("CLAUDE_CODE_SESSION_ID", "lead-1"),
            ("PI_CODING_AGENT", "true"),
        ],
        Some(serde_json::json!({"claudecode/toolUseId": "toolu_1"})),
    );
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["session_id"], "lead-1");

    let r = call(&[("CLAUDE_CODE_SESSION_ID", "lead-1")], None);
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["session_id"], "lead-1");
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 2);
}

/// A lead under pi that passes its `session_id`, over stdio with the
/// environment pi gives an MCP server (AB-2241): the transcript is found
/// directly in `PI_CODING_AGENT_SESSION_DIR`, one level down in it, and,
/// with only `HOME` set, in `~/.pi/agent/sessions/<cwd>/`.
#[tokio::test(flavor = "multi_thread")]
async fn the_mcp_tool_finds_a_named_pi_session_where_pi_stores_it() {
    let (svc, alice, client, profile, tmp) = serve_with(|app, _, _| app).await;
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-1.jsonl"),
        msg("m0", "2026-12-09T01:00:00Z", 100),
    )
    .unwrap();
    let home = tmp.path().join("home");
    let custom = tmp.path().join("pi-sessions");
    let custom_env = ("PI_CODING_AGENT_SESSION_DIR", custom.to_str().unwrap());
    let cases = [
        ("pi-1", custom.clone(), Some(custom_env)),
        ("pi-2", custom.join("--work--"), Some(custom_env)),
        ("pi-3", home.join(".pi/agent/sessions/--work--"), None),
    ];
    for (id, dir, env) in cases {
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(format!("2026-12-09T22-00-00-000Z_{id}.jsonl"));
        std::fs::write(
            &path,
            pi_header(id) + &pi_msg(&format!("a-{id}"), "2026-12-09T23:00:00Z", 2),
        )
        .unwrap();
        // The Claude Code session pi was started from is not recorded in
        // place of the one named.
        let mut all = vec![
            ("HOME", home.to_str().unwrap()),
            ("CLAUDE_CONFIG_DIR", profile.to_str().unwrap()),
            ("CLAUDE_CODE_SESSION_ID", "lead-1"),
            ("PI_CODING_AGENT", "true"),
        ];
        all.extend(env);
        let r = mcp_stdio_calls(
            client.tracker.base(),
            &tok,
            tmp.path(),
            &all,
            &[(
                "record_lead_usage",
                serde_json::json!({"project": "WEB", "session_id": id}),
                None,
            )],
        )
        .remove(0);
        assert_ne!(r["isError"], true, "{id}: {r}");
        let got = &r["structuredContent"];
        assert_eq!(got["session_id"], id);
        assert_eq!(got["recorded"], 1);
        assert_eq!(got["transcript"], path.display().to_string());
    }
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 6);

    // PI_SESSION_FILE is not read, although it names a matching file.
    let file = tmp.path().join("2026-12-09T22-00-00-000Z_pi-4.jsonl");
    std::fs::write(
        &file,
        pi_header("pi-4") + &pi_msg("a-pi-4", "2026-12-09T23:00:00Z", 2),
    )
    .unwrap();
    let r = mcp_stdio_calls(
        client.tracker.base(),
        &tok,
        tmp.path(),
        &[
            ("HOME", home.to_str().unwrap()),
            ("PI_SESSION_FILE", file.to_str().unwrap()),
        ],
        &[(
            "record_lead_usage",
            serde_json::json!({"project": "WEB", "session_id": "pi-4"}),
            None,
        )],
    )
    .remove(0);
    assert_eq!(r["isError"], true, "{r}");
    let text = r["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("PI_CODING_AGENT_SESSION_DIR"), "{text}");
}

/// Run the client binary as an MCP server over stdio with `env` set for it,
/// call each tool in `calls`, and return each response's `result`.
fn mcp_stdio_calls(
    base: &str,
    tok: &str,
    dir: &std::path::Path,
    env: &[(&str, &str)],
    calls: &[(&str, serde_json::Value, Option<serde_json::Value>)],
) -> Vec<serde_json::Value> {
    mcp_stdio_calls_as("claude-code", base, tok, dir, env, calls)
}

/// As [`mcp_stdio_calls`], with the client registered as `--agent <agent>`.
fn mcp_stdio_calls_as(
    agent: &str,
    base: &str,
    tok: &str,
    dir: &std::path::Path,
    env: &[(&str, &str)],
    calls: &[(&str, serde_json::Value, Option<serde_json::Value>)],
) -> Vec<serde_json::Value> {
    use std::process::Stdio;

    let state = tempfile::tempdir().unwrap();
    let config = state.path().join("client.toml");
    std::fs::write(&config, "").unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"))
        .args([
            "--agent",
            agent,
            "--token",
            tok,
            "--server",
            base,
            "--config",
            config.to_str().unwrap(),
            "--state-dir",
            state.path().join("state").to_str().unwrap(),
            "--repo",
            dir.to_str().unwrap(),
        ])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut out = Vec::new();
    {
        use std::io::{BufRead, Write};
        let mut stdin = child.stdin.take().unwrap();
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut send = |v: serde_json::Value| writeln!(stdin, "{v}").unwrap();
        let mut recv = |id: u64| loop {
            let mut line = String::new();
            assert!(stdout.read_line(&mut line).unwrap() > 0, "client exited");
            let v: serde_json::Value = serde_json::from_str(&line).unwrap();
            if v["id"] == id {
                return v["result"].clone();
            }
        };
        send(
            serde_json::json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"claude-code","version":"0.1.0"}}}),
        );
        recv(0);
        send(serde_json::json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
        for (i, (tool, args, meta)) in calls.iter().enumerate() {
            let id = i as u64 + 1;
            let mut params = serde_json::json!({"name": tool, "arguments": args});
            if let Some(m) = meta {
                params["_meta"] = m.clone();
            }
            send(
                serde_json::json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params}),
            );
            out.push(recv(id));
        }
    }
    drop(child.stdin.take());
    let _ = child.kill();
    let _ = child.wait();
    out
}

/// 2026-12-10T03:00:00Z, the server's manual clock at the start of the
/// lease tests: after their transcript's messages, so none is in the
/// future.
const LEASE_T0: i64 = 1_796_871_600_000;
const MINUTE: i64 = 60_000;

/// A server on a manual clock, alice's client, and a profile whose session
/// `lead-1` has one message, at 02:50, ten minutes before the clock's
/// start, already recorded, so every later recording of it has nothing
/// new.
async fn lease_world() -> (
    Service,
    autobahn_server::clock::Clock,
    autobahn_server::model::Actor,
    std::sync::Arc<Client>,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    lease_world_with(|app| app).await
}

/// [`lease_world`], with `layer` in front of the server.
async fn lease_world_with(
    layer: impl FnOnce(axum::Router) -> axum::Router,
) -> (
    Service,
    autobahn_server::clock::Clock,
    autobahn_server::model::Actor,
    std::sync::Arc<Client>,
    std::path::PathBuf,
    tempfile::TempDir,
) {
    let clock = autobahn_server::clock::Clock::manual(LEASE_T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let app = layer(api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    let (_, tok) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let client = std::sync::Arc::new(Client {
        tracker: Tracker::new(&base, &tok),
        agent: "claude-code".into(),
        default_dir: tmp.path().to_path_buf(),
        machine: None,
        state_dir: None,
    });
    let profile = tmp.path().join("profile");
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m1", "2026-12-10T02:50:00Z", 1),
    )
    .unwrap();
    svc.claim_lead(
        &alice,
        "WEB",
        &autobahn_server::service::leads::NewLeadClaim {
            session: "lead-1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!(r.recorded, 1);
    assert!(r.lease_renewed);
    (svc, clock, alice, client, profile, tmp)
}

/// One background recording: the number of windows sent and whether it
/// renewed the lease.
type Tick = (usize, bool);

type Ticks = tokio::sync::mpsc::UnboundedReceiver<Result<Tick, String>>;

/// Start the background recorder of `lead-1` on a short interval, with the
/// server's clock as its own; each recording is sent on the returned
/// channel.
fn start_recorder(
    client: &std::sync::Arc<Client>,
    clock: &autobahn_server::clock::Clock,
    profile: &std::path::Path,
) -> (
    std::sync::Arc<autobahn_client::lead_usage::LeadCadence>,
    Ticks,
    tokio::task::JoinHandle<()>,
) {
    let cadence = std::sync::Arc::new(autobahn_client::lead_usage::LeadCadence::default());
    let generation = cadence.set("lead-1", "WEB").unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (c, client, profile) = (cadence.clone(), client.clone(), profile.to_path_buf());
    let clock = clock.clone();
    let task = tokio::spawn(async move {
        autobahn_client::lead_usage::record_on_cadence(
            &c,
            "lead-1",
            generation,
            std::time::Duration::from_millis(20),
            move || clock.now(),
            &profile,
            || client.clone(),
            |_, r| {
                let _ = tx.send(
                    r.map(|r| (r.windows.len(), r.lease_renewed))
                        .map_err(|e| format!("{e:#}")),
                );
            },
        )
        .await
    });
    (cadence, rx, task)
}

async fn next_result(rx: &mut Ticks) -> Result<Tick, String> {
    tokio::time::timeout(std::time::Duration::from_secs(10), rx.recv())
        .await
        .expect("the recorder records within 10 s")
        .unwrap()
}

async fn next_tick(rx: &mut Ticks) -> Tick {
    next_result(rx).await.unwrap()
}

async fn within_10s(f: impl std::future::Future<Output = ()>) {
    tokio::time::timeout(std::time::Duration::from_secs(10), f)
        .await
        .expect("within 10 s")
}

/// Append `line` to the file at `path`.
fn append(path: &std::path::Path, line: &str) {
    use std::io::Write;
    std::fs::File::options()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(line.as_bytes())
        .unwrap();
}

/// `ms` (Unix ms) as a transcript's timestamp.
fn stamp(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .unwrap()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Advance `clock` by `by` and wait for a recording that renews `lead-1`'s
/// lease to 30 minutes after the new time. Recordings that read the clock
/// before the advance may say anything.
async fn advance_and_renew(
    svc: &Service,
    alice: &autobahn_server::model::Actor,
    clock: &autobahn_server::clock::Clock,
    rx: &mut Ticks,
    by: i64,
) {
    clock.advance(by);
    let want = Some(("lead-1".to_string(), clock.now() + 30 * MINUTE));
    within_10s(async {
        while lease(svc, alice).await != want {
            next_tick(rx).await;
        }
    })
    .await;
}

/// Wait for a recording that does not renew, then check that the next three
/// do not either and that the lease does not move; returns its expiry. The
/// recorder is one loop, so no renewal is in flight after the first.
async fn stop_renewing(
    svc: &Service,
    alice: &autobahn_server::model::Actor,
    rx: &mut Ticks,
) -> Option<i64> {
    within_10s(async { while next_tick(rx).await != (0, false) {} }).await;
    let held = lease(svc, alice).await;
    for _ in 0..3 {
        assert_eq!(next_tick(rx).await, (0, false));
    }
    assert_eq!(lease(svc, alice).await, held);
    held.map(|l| l.1)
}

async fn lease(svc: &Service, alice: &autobahn_server::model::Actor) -> Option<(String, i64)> {
    svc.lead_lease(alice, "WEB", None)
        .await
        .unwrap()
        .lease
        .map(|l| (l.session, l.expires_at))
}

/// The recorder's interval is well inside the lease, so a renewal comes
/// before the lease expires even when one recording fails (AB-4294).
#[test]
fn the_recorder_runs_well_inside_the_lease() {
    let lease = autobahn_server::service::leads::LEAD_LEASE_MINUTES as u64 * 60;
    let interval = autobahn_client::lead_usage::LEAD_USAGE_INTERVAL.as_secs();
    assert!(
        interval * 2 < lease,
        "{interval} s is not well inside {lease} s"
    );
}

/// A lead waiting for a background agent makes no call and writes no
/// message; the background recorder still renews its lease, so the lease
/// outlives its own 30 minutes (AB-4294).
#[tokio::test]
async fn the_recorder_renews_a_quiet_sessions_lease_before_it_expires() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    assert_eq!(
        lease(&svc, &alice).await,
        Some(("lead-1".into(), LEASE_T0 + 30 * MINUTE))
    );
    let (cadence, mut rx, task) = start_recorder(&client, &clock, &profile);
    // One interval at a time, for an hour: twice the lease.
    for _ in 0..6 {
        advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
    }
    assert_eq!(clock.now(), LEASE_T0 + 60 * MINUTE);
    // Nothing was stored: every renewal sent no window.
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 1);
    cadence.remove("lead-1");
    tokio::time::timeout(std::time::Duration::from_secs(10), task)
        .await
        .expect("a stopped timer exits")
        .unwrap();
}

/// Once another session takes the lease over, or the session releases it,
/// the recorder renews nothing: the new holder's expiry does not move, and
/// a released lease stays released.
#[tokio::test]
async fn the_recorder_renews_nothing_after_a_take_over_or_a_release() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    assert_eq!(next_tick(&mut rx).await, (0, true));

    clock.advance(5 * MINUTE);
    svc.claim_lead(
        &alice,
        "WEB",
        &autobahn_server::service::leads::NewLeadClaim {
            session: "lead-2".into(),
            force: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let held = Some(("lead-2".to_string(), LEASE_T0 + 35 * MINUTE));
    assert_eq!(lease(&svc, &alice).await, held);
    // Drain a recording that may have started before the take-over.
    next_tick(&mut rx).await;
    clock.advance(10 * MINUTE);
    for _ in 0..3 {
        assert_eq!(next_tick(&mut rx).await, (0, false));
    }
    assert_eq!(lease(&svc, &alice).await, held);

    // lead-1 takes the lease back, so the recorder renews it again, then
    // releases it as lead-suspend does.
    svc.claim_lead(
        &alice,
        "WEB",
        &autobahn_server::service::leads::NewLeadClaim {
            session: "lead-1".into(),
            force: true,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    next_tick(&mut rx).await;
    assert_eq!(next_tick(&mut rx).await, (0, true));
    svc.release_lead(
        &alice,
        "WEB",
        &autobahn_server::service::leads::NewLeadRelease {
            session: "lead-1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    next_tick(&mut rx).await;
    clock.advance(10 * MINUTE);
    for _ in 0..3 {
        assert_eq!(next_tick(&mut rx).await, (0, false));
    }
    assert_eq!(lease(&svc, &alice).await, None);
}

/// A lead waiting on a reviewer writes nothing to its own transcript, but
/// the reviewer writes messages to its own. They keep the lease renewed
/// past the quiet bound of the lead's own last message (AB-4294).
#[tokio::test]
async fn a_subagents_messages_keep_the_lease_past_the_quiet_bound() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let sub = profile.join("projects/-Users-x-repo/lead-1/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    let agent = sub.join("agent-r1.jsonl");
    std::fs::write(&agent, "").unwrap();
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    // Two and a half hours, ten minutes at a time, with a reviewer message
    // every other step. A recording with the reviewer's new message sends
    // its window, which renews the lease by itself; the steps between
    // renew only by the reviewer's latest message, already recorded.
    for i in 0..15 {
        if i % 2 == 0 {
            append(&agent, &sub_msg(&format!("r{i}"), &stamp(clock.now()), 1));
        }
        advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
    }
    assert_eq!(clock.now(), LEASE_T0 + 150 * MINUTE);
}

/// A session whose latest message, its own or a subagent's, is more than
/// the quiet bound old (a terminal left open) is not renewed, even when its
/// transcript's modification time is fresh, as an idle Claude Code session
/// refreshes it; the bound is 2 hours. A new message starts the renewals
/// again while the lease is held, and the loop does not end in between.
#[tokio::test]
async fn a_session_quiet_past_the_bound_is_not_renewed_until_a_new_message() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let path = profile.join("projects/-Users-x-repo/lead-1.jsonl");
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    // Renewed up to 2 hours after m1, at 02:50.
    for _ in 0..11 {
        advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
    }
    assert_eq!(clock.now(), LEASE_T0 + 110 * MINUTE);

    // A minute later, with the transcript's mtime just refreshed.
    std::fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(std::time::SystemTime::now())
        .unwrap();
    clock.advance(MINUTE);
    // A recording that decided at 110 minutes may have renewed after the
    // advance.
    let held = stop_renewing(&svc, &alice, &mut rx).await.unwrap();
    assert!(
        (140..=141).contains(&((held - LEASE_T0) / MINUTE)),
        "{held}"
    );

    append(&path, &msg("m2", &stamp(clock.now()), 1));
    within_10s(async { while next_tick(&mut rx).await != (1, true) {} }).await;
    advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;

    clock.advance(2 * 60 * MINUTE);
    assert_eq!(
        stop_renewing(&svc, &alice, &mut rx).await,
        None,
        "the lease expired"
    );
}

/// A message stamped after now does not count as one from the last 2
/// hours, so a wrong timestamp cannot hold the lease until its date.
#[tokio::test]
async fn a_message_in_the_future_does_not_renew() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let path = profile.join("projects/-Users-x-repo/lead-1.jsonl");
    // Within the server's skew, so it is recorded. The earlier message is
    // removed: it is recent, so it would renew.
    std::fs::write(&path, msg("m2", &stamp(LEASE_T0 + 15 * MINUTE), 1)).unwrap();
    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!(r.recorded, 1);
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    clock.advance(10 * MINUTE);
    assert_eq!(
        stop_renewing(&svc, &alice, &mut rx).await,
        Some(LEASE_T0 + 30 * MINUTE)
    );
    // Once that time has come, the message counts.
    advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
}

/// A message stamped ahead of the clock does not hide the recent ones: the
/// latest message at or before now is the one that counts.
#[tokio::test]
async fn a_message_ahead_of_the_clock_does_not_hide_a_recent_one() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let path = profile.join("projects/-Users-x-repo/lead-1.jsonl");
    append(&path, &msg("m2", &stamp(LEASE_T0 + 50 * MINUTE), 1));
    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!(r.recorded, 1);
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    // The message of 02:50 is 20 minutes old.
    advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
}

/// A lead's own call renews its lease with no new message, however old its
/// latest message is, whether it names the session or not (AB-4294).
#[tokio::test]
async fn a_leads_own_call_renews_with_no_new_message() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    // Messages from 3 hours ago, before the mark, so none is new; one holds
    // the call below.
    let path = profile.join("projects/-Users-x-repo/lead-1.jsonl");
    std::fs::write(
        &path,
        msg("m0", "2026-12-10T00:00:00Z", 1) + &tool_use("toolu_L", "2026-12-10T00:01:00Z", 1),
    )
    .unwrap();
    for call in 0..3 {
        clock.advance(5 * MINUTE);
        let r = match call {
            0 => client.record_lead_usage(&profile, "WEB", "lead-1").await,
            1 => {
                client
                    .record_lead_usage_default(&profile, "WEB", "lead-1", None)
                    .await
            }
            _ => {
                client
                    .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_L"))
                    .await
            }
        }
        .unwrap();
        assert_eq!((r.session_id.as_str(), r.recorded), ("lead-1", 0));
        assert!(r.lease_renewed, "call {call}: {}", r.note);
        assert_eq!(
            lease(&svc, &alice).await,
            Some(("lead-1".to_string(), clock.now() + 30 * MINUTE))
        );
    }
}

/// A call that switches from the default session to the one holding it
/// (after `/clear`) records the default with nothing new without renewing
/// its lease: that session is no longer in use. This holds only for the
/// call with no window: a default with a message not yet recorded is sent,
/// and that renews its lease once.
#[tokio::test]
async fn a_switching_call_does_not_renew_the_default_sessions_lease() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    std::fs::write(
        profile.join("projects/-Users-x-repo/lead-2.jsonl"),
        tool_use("toolu_A", "2026-12-10T02:00:00Z", 2),
    )
    .unwrap();
    clock.advance(10 * MINUTE);
    let r = client
        .record_lead_usage_default(&profile, "WEB", "lead-1", Some("toolu_A"))
        .await
        .unwrap();
    assert_eq!(r.session_id, "lead-2", "{}", r.note);
    assert!(!r.lease_renewed, "lead-2 holds no lease");
    assert_eq!(
        lease(&svc, &alice).await,
        Some(("lead-1".to_string(), LEASE_T0 + 30 * MINUTE))
    );
}

/// A recording that fails does not end the background recorder: the next
/// one renews the lease.
#[tokio::test]
async fn a_failed_recording_does_not_end_the_recorder() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let path = profile.join("projects/-Users-x-repo/lead-1.jsonl");
    let moved = profile.join("lead-1.jsonl.away");
    std::fs::rename(&path, &moved).unwrap();
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    assert!(next_result(&mut rx).await.is_err(), "no transcript");
    std::fs::rename(&moved, &path).unwrap();
    clock.advance(10 * MINUTE);
    let want = Some(("lead-1".to_string(), LEASE_T0 + 40 * MINUTE));
    within_10s(async {
        while next_result(&mut rx).await != Ok((0, true)) || lease(&svc, &alice).await != want {}
    })
    .await;
}

/// A recording with several subagents against a server that does not
/// answer costs two retry budgets at most, not one per subagent: the first
/// subagent's, which stops the others, and the session's own stream's.
/// (A server that accepts and never answers ends it the same way, after
/// the tracker's 30-second connect timeout.)
#[tokio::test]
async fn an_unanswering_server_costs_two_retry_budgets_for_all_subagents() {
    use autobahn_client::tracker::RetryPolicy;
    use std::time::{Duration, Instant};

    let budget = Duration::from_secs(2);
    let policy = RetryPolicy {
        first_delay: Duration::from_millis(100),
        max_delay: Duration::from_millis(500),
        budget,
    };
    let tmp = tempfile::tempdir().unwrap();
    let profile = tmp.path().join("profile");
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::create_dir_all(dir.join("lead-1/subagents")).unwrap();
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m1", "2026-12-10T01:00:00Z", 5),
    )
    .unwrap();
    for a in 0..5 {
        std::fs::write(
            dir.join(format!("lead-1/subagents/agent-a{a}.jsonl")),
            sub_msg(&format!("s{a}"), "2026-12-10T01:01:00Z", 1),
        )
        .unwrap();
    }
    let addr = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    {
        let client = Client {
            tracker: Tracker::with_policy(&format!("http://{addr}"), "tok", policy),
            agent: "claude-code".into(),
            default_dir: tmp.path().to_path_buf(),
            machine: None,
            state_dir: None,
        };
        let started = Instant::now();
        let e = client
            .record_lead_usage_at(&profile, "WEB", "lead-1", None)
            .await
            .unwrap_err();
        let took = started.elapsed();
        assert!(took < budget * 3, "{addr}: {took:?} for 5 subagents: {e:#}");
        // The session's own stream was tried after the first subagent.
        assert!(took > budget * 3 / 2, "{addr}: {took:?}: {e:#}");
        assert!(format!("{e:#}").contains("lead_usage_mark"), "{e:#}");
    }
}

/// A subagent call the server does not answer (a 502, not retried for
/// `lead_usage_mark`) stops the later subagents but not the session's own
/// stream, which is recorded and renews the lease. The next call records
/// what was left, each window once (AB-4294).
#[tokio::test]
async fn a_subagent_with_no_answer_still_records_the_sessions_own_stream() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::extract::Request;
    use axum::middleware::Next;
    use axum::response::IntoResponse;
    use serde_json::Value;

    let failed = Arc::new(AtomicBool::new(false));
    let failed2 = failed.clone();
    let (svc, alice, client, profile, _tmp) = serve_with(move |app, _, _| {
        app.layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let failed = failed2.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                        && v["params"]["name"] == "lead_usage_mark"
                        && v["params"]["arguments"]["agent_id"] == "b"
                        && !failed.swap(true, Ordering::SeqCst)
                    {
                        return axum::http::StatusCode::BAD_GATEWAY.into_response();
                    }
                    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                        .await
                }
            },
        ))
    })
    .await;
    let dir = profile.join("projects/-Users-x-repo");
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m1", "2026-12-10T01:00:00Z", 1000),
    )
    .unwrap();
    for (a, input) in [("a", 1), ("b", 10), ("c", 100)] {
        std::fs::write(
            dir.join(format!("lead-1/subagents/agent-{a}.jsonl")),
            sub_msg(&format!("{a}1"), "2026-12-10T01:01:00Z", input),
        )
        .unwrap();
    }
    svc.claim_lead(
        &alice,
        "WEB",
        &autobahn_server::service::leads::NewLeadClaim {
            session: "lead-1".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert!(failed.load(Ordering::SeqCst));
    assert_eq!(r.recorded, 1, "the session's own row: {}", r.note);
    assert!(r.lease_renewed, "{}", r.note);
    let agents: Vec<_> = r.subagents.iter().map(|s| s.agent_id.as_str()).collect();
    assert_eq!(agents, ["a"]);
    assert_eq!(r.subagent_errors.len(), 2, "{:?}", r.subagent_errors);
    assert!(
        r.subagent_errors[0].starts_with("agent b:")
            && r.subagent_errors[0].contains("did not answer"),
        "{:?}",
        r.subagent_errors
    );
    assert!(
        r.subagent_errors[1].starts_with("agent c: not tried"),
        "{:?}",
        r.subagent_errors
    );
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 1001, "m1 and a1");

    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert!(r.subagent_errors.is_empty(), "{:?}", r.subagent_errors);
    let agents: Vec<_> = r
        .subagents
        .iter()
        .map(|s| (s.agent_id.as_str(), s.recorded))
        .collect();
    assert_eq!(agents, [("b", 1), ("c", 1)]);
    assert_eq!(r.recorded, 0);
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.input_tokens, 1111, "each window once");
    assert_eq!(p.lead.totals.records, 4);
}

/// A subagent's message stamped ahead of now does not hold the lease of a
/// session whose own messages are past the quiet bound, as the session's
/// own does not (AB-4294).
#[tokio::test]
async fn a_subagents_message_in_the_future_does_not_renew() {
    let (svc, clock, alice, client, profile, _tmp) = lease_world().await;
    let dir = profile.join("projects/-Users-x-repo");
    // The session's own message, 3 hours old, before its mark.
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m0", "2026-12-10T00:00:00Z", 1),
    )
    .unwrap();
    let sub = dir.join("lead-1/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        sub.join("agent-r1.jsonl"),
        sub_msg("r1", &stamp(LEASE_T0 + 15 * MINUTE), 1),
    )
    .unwrap();
    let r = client
        .record_lead_usage(&profile, "WEB", "lead-1")
        .await
        .unwrap();
    assert_eq!(r.subagents.len(), 1, "{:?}", r.subagent_errors);
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    clock.advance(10 * MINUTE);
    assert_eq!(
        stop_renewing(&svc, &alice, &mut rx).await,
        Some(LEASE_T0 + 30 * MINUTE)
    );
    // Once that time has come, the message counts.
    advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
}

/// A subagent's recording the server does not answer (a 502 at
/// `record_lead_usage`, after its transcript was read) still counts its
/// messages as work: a session whose own last message is past the quiet
/// bound, and whose subagent has a fresh one, has its lease renewed
/// (AB-4851).
#[tokio::test]
async fn an_unanswered_subagents_messages_renew_the_lease() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use axum::extract::Request;
    use axum::middleware::Next;
    use axum::response::IntoResponse;
    use serde_json::Value;

    let failed = Arc::new(AtomicUsize::new(0));
    let failed2 = failed.clone();
    let (svc, clock, alice, client, profile, _tmp) = lease_world_with(move |app| {
        app.layer(axum::middleware::from_fn(
            move |req: Request, next: Next| {
                let failed = failed2.clone();
                async move {
                    let (parts, body) = req.into_parts();
                    let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    if let Ok(v) = serde_json::from_slice::<Value>(&bytes)
                        && v["params"]["name"] == "record_lead_usage"
                        && v["params"]["arguments"]["agent_id"] == "r1"
                    {
                        failed.fetch_add(1, Ordering::SeqCst);
                        return axum::http::StatusCode::BAD_GATEWAY.into_response();
                    }
                    next.run(Request::from_parts(parts, axum::body::Body::from(bytes)))
                        .await
                }
            },
        ))
    })
    .await;
    let dir = profile.join("projects/-Users-x-repo");
    // The session's own message, 3 hours old, before its mark.
    std::fs::write(
        dir.join("lead-1.jsonl"),
        msg("m0", "2026-12-10T00:00:00Z", 1),
    )
    .unwrap();
    // The subagent's message is fresh and not yet recorded, so its
    // recording sends a window, which gets the 502.
    let sub = dir.join("lead-1/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(
        sub.join("agent-r1.jsonl"),
        sub_msg("r1", &stamp(LEASE_T0), 1),
    )
    .unwrap();
    let (_cadence, mut rx, _task) = start_recorder(&client, &clock, &profile);
    advance_and_renew(&svc, &alice, &clock, &mut rx, 10 * MINUTE).await;
    assert!(failed.load(Ordering::SeqCst) > 0, "r1 got its 502");
    let p = svc.project_usage(&alice, "WEB").await.unwrap();
    assert_eq!(p.lead.totals.records, 1, "only lease_world's m1");
}
