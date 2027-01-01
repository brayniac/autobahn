//! `/metrics` through the real router: project exclusion and the Host check.

use autobahn_server::api;
use autobahn_server::model::{AgentInfo, AttemptOutcome, NewAttempt, TaskState};
use autobahn_server::service::{NewTask, Service};

async fn serve(exclude: Vec<String>, allowed_hosts: Vec<String>) -> String {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    for key in ["WEB", "SECRET"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
        let t = svc
            .create_task(
                &alice,
                NewTask {
                    project: key.into(),
                    title: "t".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .reference;
        svc.claim_task(&alice, &t, None, None).await.unwrap();
        svc.record_attempt(
            &alice,
            &NewAttempt {
                job_id: None,
                served_models: None,
                agent_session_id: None,
                task: t,
                agent: AgentInfo {
                    agent: "pi".into(),
                    model: Some("m1".into()),
                    ..Default::default()
                },
                worker: None,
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
                usage: None,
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
    }
    let app = api::router(
        svc,
        api::Config {
            allowed_hosts,
            metrics_exclude_projects: exclude,
            ui_exclude_projects: vec![],
            researcher_url: None,
            researcher_token: None,
            web_auth: None,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn get(base: &str, host: Option<&str>) -> reqwest::Response {
    let mut r = reqwest::Client::new().get(format!("{base}/metrics"));
    if let Some(h) = host {
        r = r.header("host", h);
    }
    r.send().await.unwrap()
}

#[tokio::test]
async fn metrics_route_leaves_out_excluded_projects() {
    let base = serve(vec!["SECRET".into()], vec![]).await;
    let r = get(&base, None).await;
    assert_eq!(r.status(), 200);
    let body = r.text().await.unwrap();
    assert!(body.contains(r#"project="WEB""#), "{body}");
    assert!(!body.contains("SECRET"), "{body}");

    let base = serve(vec![], vec![]).await;
    let body = get(&base, None).await.text().await.unwrap();
    assert!(body.contains(r#"project="SECRET""#), "{body}");
}

#[tokio::test]
async fn metrics_checks_host() {
    let base = serve(vec![], vec!["autobahn.internal".into()]).await;
    for ok in [
        None,
        Some("localhost:7400"),
        Some("10.1.2.3:7400"),
        Some("[2001:db8::1]:7400"),
        Some("autobahn.internal"),
        Some("Autobahn.Internal:7400"),
    ] {
        assert_eq!(get(&base, ok).await.status(), 200, "{ok:?}");
    }
    for bad in [
        "evil.example",
        "evil.example:7400",
        "autobahn.internal.evil.example",
    ] {
        assert_eq!(get(&base, Some(bad)).await.status(), 403, "{bad}");
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
