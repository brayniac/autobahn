//! End to end: a real autobahn-server and a Claude Code profile with one
//! lead-session transcript. record_lead_usage sends the session's usage,
//! and a second call after the transcript grows sends only the new messages.

use std::io::Write;

use autobahn_client::Client;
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
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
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
