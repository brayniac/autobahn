//! Web sign-in (AB-3948): the OIDC flow against a fake provider, the
//! session cookie, the allowlist, logout, the restart via the state file,
//! and the unchanged behavior without `serve --config`.

use std::sync::Arc;

use autobahn_server::api;
use autobahn_server::model::TaskState;
use autobahn_server::service::questions::{NewQuestion, QuestionOption};
use autobahn_server::service::{NewTask, Service};
use autobahn_server::signin;
use reqwest::header;
use serde_json::{Value, json};

#[path = "../../../test-support/fake_idp.rs"]
mod fake_idp;

const PUBLIC_ORIGIN: &str = "https://autobahn.example.test";

struct World {
    base: String,
    svc: Service,
    idp: fake_idp::Idp,
    /// The question to answer, `WEB-1#q1`.
    question: String,
    /// The sign-in config, for starting a second server on the same state.
    config_path: std::path::PathBuf,
    client: reqwest::Client,
    _dir: tempfile::TempDir,
}

/// Writes the sign-in config beside the client secret (0600) and, when
/// `state_file`, a session state file path; seeds alice (a person in acme,
/// project WEB, one open owner question asked by her lead agent) plus the
/// allowlist entries owner@example.test -> alice and ghost@example.test ->
/// ghost (a handle that names no user).
async fn world(state_file: bool) -> World {
    let dir = tempfile::tempdir().unwrap();
    let idp = fake_idp::Idp::start().await;

    let secret_path = dir.path().join("client-secret");
    std::fs::write(&secret_path, format!("{}\n", fake_idp::CLIENT_SECRET)).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret_path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let state_line = if state_file {
        format!(
            "[session]\nstate_file = {:?}\n",
            dir.path().join("sessions")
        )
    } else {
        String::new()
    };
    let config_path = dir.path().join("config.toml");
    std::fs::write(
        &config_path,
        format!(
            r#"
public_origin = "{PUBLIC_ORIGIN}"
{state_line}
[oidc]
issuer = "{}"
client_id = "{}"
client_secret_file = {:?}

[[web.users]]
email = "owner@example.test"
actor = "alice"

[[web.users]]
email = "ghost@example.test"
actor = "ghost"
"#,
            idp.issuer,
            fake_idp::CLIENT_ID,
            secret_path
        ),
    )
    .unwrap();

    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    let task = svc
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
    let asked = svc
        .ask_owner(
            &lead,
            &task,
            &NewQuestion {
                question: "Which?".into(),
                options: vec![
                    QuestionOption {
                        id: "a".into(),
                        label: "A".into(),
                        detail: None,
                    },
                    QuestionOption {
                        id: "b".into(),
                        label: "B".into(),
                        detail: None,
                    },
                ],
                recommendation: "a".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let base = serve(&svc, Some(web_auth(&config_path))).await;
    World {
        base,
        svc,
        idp,
        question: asked.question.id,
        config_path,
        client: client(),
        _dir: dir,
    }
}

/// A client that follows no redirects and keeps no cookies: the tests
/// read and send every cookie themselves, so the `Secure` attribute can
/// stay on over the test's plain http.
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .unwrap()
}

fn web_auth(config_path: &std::path::Path) -> Arc<signin::WebAuth> {
    let cfg = signin::Config::load(config_path).unwrap();
    let secret = signin::read_client_secret(&cfg.oidc.client_secret_file).unwrap();
    Arc::new(signin::WebAuth::new(&cfg, secret).unwrap())
}

async fn serve(svc: &Service, web_auth: Option<Arc<signin::WebAuth>>) -> String {
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: vec![],
            researcher_url: None,
            web_auth,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// What the redirect to the provider carried.
struct SignIn {
    state: String,
    nonce: String,
    challenge: String,
}

impl World {
    /// `GET /api/oidc/login`, checking the redirect it answers.
    async fn start_sign_in(&self) -> SignIn {
        let r = self
            .client
            .get(format!("{}/api/oidc/login", self.base))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 302);
        let location =
            reqwest::Url::parse(r.headers()[header::LOCATION].to_str().unwrap()).unwrap();
        assert_eq!(
            location.as_str().split('?').next().unwrap(),
            format!("{}/authorize", self.idp.issuer)
        );
        let q: std::collections::HashMap<String, String> =
            location.query_pairs().into_owned().collect();
        assert_eq!(q["response_type"], "code");
        assert_eq!(q["scope"], "openid email");
        assert_eq!(q["client_id"], fake_idp::CLIENT_ID);
        assert_eq!(
            q["redirect_uri"],
            format!("{PUBLIC_ORIGIN}/api/oidc/callback")
        );
        assert_eq!(q["code_challenge_method"], "S256");
        let cookie = r.headers()[header::SET_COOKIE].to_str().unwrap();
        assert!(
            cookie.starts_with(&format!("autobahn_oidc_state={};", q["state"]))
                && cookie.contains("SameSite=Lax")
                && cookie.contains("HttpOnly")
                && cookie.contains("Path=/api/oidc"),
            "{cookie}"
        );
        SignIn {
            state: q["state"].clone(),
            nonce: q["nonce"].clone(),
            challenge: q["code_challenge"].clone(),
        }
    }

    /// A whole sign-in as `email`: the response of the callback.
    async fn sign_in(&self, email: &str) -> reqwest::Response {
        let s = self.start_sign_in().await;
        let code = format!("code-{}", signin::random_hex());
        let token = fake_idp::keys()[0].sign("k1", &self.idp.claims(&s.nonce, email));
        self.idp.grant(&code, token, &s.challenge);
        self.client
            .get(format!("{}/api/oidc/callback", self.base))
            .query(&[("code", code.as_str()), ("state", s.state.as_str())])
            .header(header::COOKIE, format!("autobahn_oidc_state={}", s.state))
            .send()
            .await
            .unwrap()
    }

    /// Signs in as `email` and returns the session cookie's value.
    async fn session(&self, email: &str) -> String {
        let r = self.sign_in(email).await;
        assert_eq!(r.status(), 200);
        let cookie = session_set_cookie(&r).expect("a session cookie");
        // The acceptance criteria: HttpOnly, SameSite=Strict and Secure.
        for attr in ["HttpOnly", "SameSite=Strict", "Secure", "Path=/"] {
            assert!(cookie.contains(attr), "{attr} missing: {cookie}");
        }
        let value = cookie
            .strip_prefix("autobahn_session=")
            .and_then(|rest| rest.split(';').next())
            .unwrap()
            .to_string();
        assert_eq!(value.len(), 64, "{cookie}");
        value
    }

    async fn get(&self, path: &str, session: Option<&str>) -> (u16, Value) {
        let mut r = self.client.get(format!("{}{path}", self.base));
        if let Some(id) = session {
            r = r.header(header::COOKIE, format!("autobahn_session={id}"));
        }
        let resp = r.send().await.unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    /// POST with the session cookie and, unless `origin` overrides it, the
    /// page's own Origin header.
    async fn post(
        &self,
        path: &str,
        session: &str,
        origin: Option<&str>,
        body: Option<Value>,
    ) -> (u16, Value) {
        let mut r = self
            .client
            .post(format!("{}{path}", self.base))
            .header(header::COOKIE, format!("autobahn_session={session}"));
        if let Some(o) = origin {
            r = r.header(header::ORIGIN, o);
        }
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

    fn answer_path(&self) -> String {
        format!(
            "/api/questions/{}/answer",
            self.question.replace('#', "%23")
        )
    }
}

/// The `Set-Cookie` that names the session cookie, if the response set one.
fn session_set_cookie(r: &reqwest::Response) -> Option<String> {
    r.headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .find(|v| v.starts_with("autobahn_session="))
        .map(str::to_string)
}

#[tokio::test]
async fn signing_in_answers_a_question_as_the_person() {
    let w = world(false).await;
    let session = w.session("owner@example.test").await;

    // The session is the person, answer-only.
    let (s, me) = w.get("/api/me", Some(&session)).await;
    assert_eq!(s, 200, "{me}");
    assert_eq!(me["actor"]["display"], "alice");
    assert_eq!(me["actor"]["answer_only"], true);

    // It reads the question and answers it, and the answer is recorded as
    // the person.
    let qpath = format!("/api/questions/{}", w.question.replace('#', "%23"));
    let (s, q) = w.get(&qpath, Some(&session)).await;
    assert_eq!(s, 200, "{q}");
    assert_eq!(q["state"], "open");
    let (s, q) = w
        .post(
            &w.answer_path(),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "answer": "b", "note": "from the inbox" })),
        )
        .await;
    assert_eq!(s, 200, "{q}");
    assert_eq!(q["state"], "answered");
    assert_eq!(q["answered_by"], "alice");

    // The owner_answered event names the person.
    let alice = w.svc.human_actor("alice").await.unwrap();
    let events = w
        .svc
        .recent_activity(&alice, None, None, 50, false)
        .await
        .unwrap();
    let answered = events
        .iter()
        .find(|e| e.kind == "owner_answered")
        .expect("an owner_answered event");
    assert_eq!(answered.actor.as_deref(), Some("alice"));

    // Beyond answering, the session has an answer token's limits.
    for path in ["/api/tasks", "/api/projects", "/api/activity"] {
        let (s, b) = w.get(path, Some(&session)).await;
        assert_eq!(s, 403, "{path}: {b}");
        assert!(b["error"].as_str().unwrap().contains("answer token"), "{b}");
    }

    // A garbage cookie is unauthorized.
    let (s, _) = w.get("/api/me", Some("not-a-session")).await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn a_non_allowlisted_email_gets_a_refusal_and_no_cookie() {
    let w = world(false).await;
    let r = w.sign_in("evil@example.test").await;
    assert_eq!(r.status(), 403);
    assert!(session_set_cookie(&r).is_none(), "a session cookie was set");
    let body = r.text().await.unwrap();
    assert!(body.contains("not allowed to sign in"), "{body}");

    // An allowlisted email mapped to a handle that names no user is
    // refused too: a config typo must not mint a session.
    let r = w.sign_in("ghost@example.test").await;
    assert_eq!(r.status(), 403);
    assert!(session_set_cookie(&r).is_none(), "a session cookie was set");
    let body = r.text().await.unwrap();
    assert!(body.contains("names no user"), "{body}");
}

#[tokio::test]
async fn the_callback_needs_this_browsers_state_cookie() {
    let w = world(false).await;
    let s = w.start_sign_in().await;
    let code = format!("code-{}", signin::random_hex());
    let token = fake_idp::keys()[0].sign("k1", &w.idp.claims(&s.nonce, "owner@example.test"));
    w.idp.grant(&code, token, &s.challenge);
    // The callback URL is right, but this "browser" has no state cookie:
    // someone else's sign-in link cannot sign this browser in.
    let r = w
        .client
        .get(format!("{}/api/oidc/callback", w.base))
        .query(&[("code", code.as_str()), ("state", s.state.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 400);
    assert!(session_set_cookie(&r).is_none());
}

#[tokio::test]
async fn a_write_needs_the_pages_own_origin() {
    let w = world(false).await;
    let session = w.session("owner@example.test").await;
    let body = json!({ "answer": "a" });
    // No Origin, and a foreign Origin, are refused before any write.
    for origin in [None, Some("https://evil.example.test")] {
        let (s, b) = w
            .post(&w.answer_path(), &session, origin, Some(body.clone()))
            .await;
        assert_eq!(s, 403, "{origin:?}: {b}");
        assert!(b["error"].as_str().unwrap().contains("cross-origin"), "{b}");
    }
    let (s, q) = w
        .get(
            &format!("/api/questions/{}", w.question.replace('#', "%23")),
            Some(&session),
        )
        .await;
    assert_eq!(s, 200);
    assert_eq!(q["state"], "open", "the refused writes must not answer");
}

#[tokio::test]
async fn logout_ends_the_session() {
    let w = world(false).await;
    let session = w.session("owner@example.test").await;
    let (s, _) = w.get("/api/me", Some(&session)).await;
    assert_eq!(s, 200);

    let r = w
        .client
        .post(format!("{}/api/logout", w.base))
        .header(header::COOKIE, format!("autobahn_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 204);
    let cleared = session_set_cookie(&r).expect("the clearing cookie");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");

    let (s, _) = w.get("/api/me", Some(&session)).await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn sessions_survive_a_restart_via_the_state_file() {
    let w = world(true).await;
    let session = w.session("owner@example.test").await;

    // A second server, as after a restart: same config, same state file.
    let restarted = serve(&w.svc, Some(web_auth(&w.config_path))).await;
    let r = w
        .client
        .get(format!("{restarted}/api/me"))
        .header(header::COOKIE, format!("autobahn_session={session}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let me: Value = r.json().await.unwrap();
    assert_eq!(me["actor"]["display"], "alice");

    // Without the state file (a config without [session]), a restart logs
    // everyone out: the in-memory store starts empty.
    let w2 = world(false).await;
    let session2 = w2.session("owner@example.test").await;
    let fresh = serve(&w2.svc, Some(web_auth(&w2.config_path))).await;
    let r = w2
        .client
        .get(format!("{fresh}/api/me"))
        .header(header::COOKIE, format!("autobahn_session={session2}"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn the_inbox_pages_carry_the_signed_in_state() {
    let w = world(false).await;

    // Signed out: web sign-in is configured, nobody is signed in.
    let (s, b) = w.get("/inbox.json", None).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["auth"], json!({ "actor": null }));

    // Signed in: the pages name the person.
    let session = w.session("owner@example.test").await;
    let (s, b) = w.get("/inbox.json", Some(&session)).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["auth"]["actor"], "alice");
    let (s, page) = w.get("/inbox/token", Some(&session)).await;
    assert_eq!(s, 200);
    let page = page.as_str().unwrap();
    assert!(page.contains("\"auth\":{\"actor\":\"alice\"}"), "{page}");
}

#[tokio::test]
async fn without_the_config_nothing_changes() {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let base = serve(&svc, None).await;
    let client = client();

    // The sign-in routes are not advertised: like any unknown path they
    // answer 401 behind the bearer layer, exactly as before AB-3948.
    for (method, path) in [
        (reqwest::Method::GET, "/api/oidc/login"),
        (reqwest::Method::GET, "/api/oidc/callback"),
        (reqwest::Method::POST, "/api/logout"),
    ] {
        let r = client
            .request(method.clone(), format!("{base}{path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), 401, "{method} {path}");
    }

    // A session cookie authenticates nothing.
    let r = client
        .get(format!("{base}/api/me"))
        .header(
            header::COOKIE,
            format!("autobahn_session={}", signin::random_hex()),
        )
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);

    // The token page still works, and says sign-in is not configured.
    let r = client
        .get(format!("{base}/inbox/token"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let page = r.text().await.unwrap();
    assert!(page.contains("\"auth\":null"), "{page}");
    let r = client
        .get(format!("{base}/inbox.json"))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    let b: Value = r.json().await.unwrap();
    assert_eq!(b["auth"], Value::Null);
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
