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
/// ghost (a handle that names no user), member@example.test -> bob and
/// admin@example.test -> root, who exist only where a test makes them.
async fn world(state_file: bool) -> World {
    world_excluding(state_file, &[]).await
}

/// [`world`], with the web UI hiding the projects `exclude` names.
async fn world_excluding(state_file: bool, exclude: &[&str]) -> World {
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

[[web.users]]
email = "member@example.test"
actor = "bob"

[[web.users]]
email = "admin@example.test"
actor = "root"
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

    let base = serve_excluding(&svc, Some(web_auth(&config_path)), exclude).await;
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
    serve_excluding(svc, web_auth, &[]).await
}

async fn serve_excluding(
    svc: &Service,
    web_auth: Option<Arc<signin::WebAuth>>,
    exclude: &[&str],
) -> String {
    let app = api::router(
        svc.clone(),
        api::Config {
            allowed_hosts: vec![],
            metrics_exclude_projects: vec![],
            ui_exclude_projects: exclude.iter().map(|k| k.to_string()).collect(),
            researcher_url: None,
            researcher_token: None,
            web_auth,
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

/// A callback's code and state.
struct Callback {
    code: String,
    state: String,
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
            cookie.starts_with(&format!("__Secure-autobahn_oidc_state={};", q["state"]))
                && cookie.contains("SameSite=Lax")
                && cookie.contains("HttpOnly")
                && cookie.contains("Path=/api/oidc")
                && cookie.contains("Max-Age=600")
                && cookie.contains("; Secure"),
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
        self.sign_in_with(|idp, nonce| fake_idp::keys()[0].sign("k1", &idp.claims(nonce, email)))
            .await
            .0
    }

    /// A whole sign-in whose ID token `token` makes from the provider and
    /// the nonce: the response of the callback, and the callback's URL
    /// and cookie, to send again.
    async fn sign_in_with(
        &self,
        token: impl FnOnce(&fake_idp::Idp, &str) -> String,
    ) -> (reqwest::Response, Callback) {
        let s = self.start_sign_in().await;
        let code = format!("code-{}", signin::random_hex());
        self.idp
            .grant(&code, token(&self.idp, &s.nonce), &s.challenge);
        let callback = Callback {
            code,
            state: s.state,
        };
        (self.callback(&callback).await, callback)
    }

    async fn callback(&self, c: &Callback) -> reqwest::Response {
        self.client
            .get(format!("{}/api/oidc/callback", self.base))
            .query(&[("code", c.code.as_str()), ("state", c.state.as_str())])
            .header(
                header::COOKIE,
                format!("__Secure-autobahn_oidc_state={}", c.state),
            )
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
        // A week, the default lifetime.
        for attr in [
            "HttpOnly",
            "SameSite=Strict",
            "; Secure",
            "; Path=/;",
            "Max-Age=604800",
        ] {
            assert!(cookie.contains(attr), "{attr} missing: {cookie}");
        }
        let value = cookie
            .strip_prefix("__Host-autobahn_session=")
            .and_then(|rest| rest.split(';').next())
            .unwrap()
            .to_string();
        assert_eq!(value.len(), 64, "{cookie}");
        value
    }

    async fn get(&self, path: &str, session: Option<&str>) -> (u16, Value) {
        let mut r = self.client.get(format!("{}{path}", self.base));
        if let Some(id) = session {
            r = r.header(header::COOKIE, format!("__Host-autobahn_session={id}"));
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
            .header(header::COOKIE, format!("__Host-autobahn_session={session}"));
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

    async fn logout(&self, session: &str, origin: Option<&str>) -> reqwest::Response {
        let mut r = self
            .client
            .post(format!("{}/api/logout", self.base))
            .header(header::COOKIE, format!("__Host-autobahn_session={session}"));
        if let Some(o) = origin {
            r = r.header(header::ORIGIN, o);
        }
        r.send().await.unwrap()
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
        .find(|v| v.starts_with("__Host-autobahn_session=") || v.starts_with("autobahn_session="))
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

    // A foreign Origin, or none, is refused and the session stays: logout
    // is a cookie-authenticated write like any other.
    for origin in [None, Some("https://evil.example.test")] {
        let r = w.logout(&session, origin).await;
        assert_eq!(r.status(), 403, "{origin:?}");
        assert!(session_set_cookie(&r).is_none(), "{origin:?}");
        let (s, _) = w.get("/api/me", Some(&session)).await;
        assert_eq!(s, 200, "{origin:?}: the session must stay");
    }

    let r = w.logout(&session, Some(PUBLIC_ORIGIN)).await;
    assert_eq!(r.status(), 204);
    let cleared = session_set_cookie(&r).expect("the clearing cookie");
    assert!(cleared.contains("Max-Age=0"), "{cleared}");

    let (s, _) = w.get("/api/me", Some(&session)).await;
    assert_eq!(s, 401);
}

#[tokio::test]
async fn with_secure_cookies_only_the_prefixed_cookie_counts() {
    // The world's config leaves `cookie_secure` on, its default.
    let w = world(false).await;
    let session = w.session("owner@example.test").await;
    let get_me = |cookie: String| {
        w.client
            .get(format!("{}/api/me", w.base))
            .header(header::COOKIE, cookie)
            .send()
    };
    let r = get_me(format!("autobahn_session={session}")).await.unwrap();
    assert_eq!(r.status(), 401, "the unprefixed cookie must not count");
    let r = get_me(format!("__Host-autobahn_session={session}"))
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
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
        .header(header::COOKIE, format!("__Host-autobahn_session={session}"))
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
        .header(
            header::COOKIE,
            format!("__Host-autobahn_session={session2}"),
        )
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
    assert_eq!(b["auth"], json!({ "actor": null, "can_accept": false }));

    // Signed in: the pages name the person.
    let session = w.session("owner@example.test").await;
    let (s, b) = w.get("/inbox.json", Some(&session)).await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["auth"]["actor"], "alice");
    let (s, page) = w.get("/inbox/token", Some(&session)).await;
    assert_eq!(s, 200);
    let page = page.as_str().unwrap();
    assert!(
        page.contains("\"auth\":{\"actor\":\"alice\",\"can_accept\":true}"),
        "{page}"
    );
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
            format!("__Host-autobahn_session={}", signin::random_hex()),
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

/// Asserts the callback refused the sign-in with `status` and set no
/// session cookie.
async fn refused(r: reqwest::Response, status: u16, what: &str) {
    assert_eq!(r.status(), status, "{what}");
    assert!(session_set_cookie(&r).is_none(), "{what}: a session cookie");
    let body = r.text().await.unwrap();
    assert!(!body.contains("Signed in"), "{what}: {body}");
}

/// The claims of a good token for owner@example.test, changed by `edit`.
fn owner_claims(idp: &fake_idp::Idp, nonce: &str, edit: impl FnOnce(&mut Value)) -> Value {
    let mut c = idp.claims(nonce, "owner@example.test");
    edit(&mut c);
    c
}

#[tokio::test]
async fn a_good_token_signs_in() {
    // The positive control for the refusals below: the same flow with an
    // unchanged token gets a session.
    let w = world(false).await;
    let (r, _) = w
        .sign_in_with(|idp, n| fake_idp::keys()[0].sign("k1", &owner_claims(idp, n, |_| {})))
        .await;
    assert_eq!(r.status(), 200);
    assert!(session_set_cookie(&r).is_some());
}

#[tokio::test]
async fn bad_signature_is_refused() {
    let w = world(false).await;
    // Signed by k2, which the provider does not publish, under k1's id.
    let (r, _) = w
        .sign_in_with(|idp, n| fake_idp::keys()[1].sign("k1", &owner_claims(idp, n, |_| {})))
        .await;
    refused(r, 400, "k2's signature under k1's id").await;
}

#[tokio::test]
async fn wrong_audience_is_refused() {
    let w = world(false).await;
    let (r, _) = w
        .sign_in_with(|idp, n| {
            let c = owner_claims(idp, n, |c| {
                c["aud"] = json!("someone-else.apps.example.test");
                c["azp"] = json!("someone-else.apps.example.test");
            });
            fake_idp::keys()[0].sign("k1", &c)
        })
        .await;
    refused(r, 400, "another client's aud").await;
}

#[tokio::test]
async fn several_audiences_need_azp_to_be_the_client() {
    let w = world(false).await;
    let aud = json!([fake_idp::CLIENT_ID, "other.apps.example.test"]);
    let (r, _) = w
        .sign_in_with(|idp, n| {
            let c = owner_claims(idp, n, |c| {
                c["aud"] = aud.clone();
                c["azp"] = json!("other.apps.example.test");
            });
            fake_idp::keys()[0].sign("k1", &c)
        })
        .await;
    refused(r, 400, "several aud, azp another client").await;
    // The same audiences with azp the client id sign in.
    let (r, _) = w
        .sign_in_with(|idp, n| {
            let c = owner_claims(idp, n, |c| c["aud"] = aud.clone());
            fake_idp::keys()[0].sign("k1", &c)
        })
        .await;
    assert_eq!(r.status(), 200);
    assert!(session_set_cookie(&r).is_some());
}

#[tokio::test]
async fn unverified_email_is_refused() {
    let w = world(false).await;
    for verified in [json!(false), json!("false"), json!(1), Value::Null] {
        let (r, _) = w
            .sign_in_with(|idp, n| {
                let c = owner_claims(idp, n, |c| {
                    if verified.is_null() {
                        c.as_object_mut().unwrap().remove("email_verified");
                    } else {
                        c["email_verified"] = verified.clone();
                    }
                });
                fake_idp::keys()[0].sign("k1", &c)
            })
            .await;
        refused(r, 403, &format!("email_verified {verified}")).await;
    }
}

#[tokio::test]
async fn expired_token_is_refused() {
    let w = world(false).await;
    let (r, _) = w
        .sign_in_with(|idp, n| {
            // Past the 60 s leeway.
            let c = owner_claims(idp, n, |c| c["exp"] = json!(fake_idp::now() - 120));
            fake_idp::keys()[0].sign("k1", &c)
        })
        .await;
    refused(r, 400, "exp two minutes ago").await;
}

#[tokio::test]
async fn future_nbf_is_refused() {
    let w = world(false).await;
    let (r, _) = w
        .sign_in_with(|idp, n| {
            let c = owner_claims(idp, n, |c| c["nbf"] = json!(fake_idp::now() + 600));
            fake_idp::keys()[0].sign("k1", &c)
        })
        .await;
    refused(r, 400, "nbf in ten minutes").await;
}

#[tokio::test]
async fn unknown_key_id_fetches_the_jwks_again() {
    let w = world(false).await;
    // The first sign-in caches the JWKS, which holds k1 only.
    w.session("owner@example.test").await;
    // The provider rotates to k2; a token under k2 makes the server fetch
    // the JWKS again rather than refuse it.
    w.idp.publish(&[&fake_idp::keys()[1]]);
    let (r, _) = w
        .sign_in_with(|idp, n| fake_idp::keys()[1].sign("k2", &owner_claims(idp, n, |_| {})))
        .await;
    assert_eq!(r.status(), 200);
    assert!(session_set_cookie(&r).is_some());
}

#[tokio::test]
async fn reused_state_is_refused() {
    let w = world(false).await;
    let (r, callback) = w
        .sign_in_with(|idp, n| fake_idp::keys()[0].sign("k1", &owner_claims(idp, n, |_| {})))
        .await;
    assert_eq!(r.status(), 200);
    // The same callback again: the fake provider would answer the code
    // again, so only the server's single-use state refuses it.
    refused(w.callback(&callback).await, 400, "a reused state").await;
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

// ---- Accept and Decline from the web UI (AB-5906) -------------------------

/// A held agent of alice's, whose tasks arrive proposed.
async fn finder(w: &World) -> autobahn_server::model::Actor {
    w.svc
        .create_token_with_intake("alice", Some("finder"), "", true)
        .await
        .unwrap()
        .0
}

/// A proposed task by `by`: its reference and the updated_at a page shows.
async fn propose(w: &World, by: &autobahn_server::model::Actor, title: &str) -> (String, String) {
    propose_in(w, by, "WEB", title, &[]).await
}

/// [`propose`] in `project`, with `labels`.
async fn propose_in(
    w: &World,
    by: &autobahn_server::model::Actor,
    project: &str,
    title: &str,
    labels: &[&str],
) -> (String, String) {
    let t = w
        .svc
        .create_task(
            by,
            NewTask {
                project: project.into(),
                title: title.into(),
                body: format!("the body of {title}"),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(t.proposed);
    let read = autobahn_server::model::ts::fmt(t.updated_at);
    (t.reference, read)
}

fn intake_path(reference: &str, action: &str) -> String {
    format!("/api/tasks/{reference}/{action}")
}

/// The task's events after its creation, as (kind, actor, data).
async fn events_after_creation(w: &World, reference: &str) -> Vec<(String, Option<String>, Value)> {
    let alice = w.svc.human_actor("alice").await.unwrap();
    let mut events: Vec<_> = w
        .svc
        .get_task(&alice, reference)
        .await
        .unwrap()
        .history
        .into_iter()
        .filter(|e| e.kind != "task_created")
        .collect();
    events.sort_by_key(|e| e.id);
    events
        .into_iter()
        .map(|e| (e.kind, e.actor, e.data))
        .collect()
}

/// The references of the proposed tasks `/inbox.json` lists.
async fn inbox_refs(w: &World, session: Option<&str>) -> Vec<String> {
    let (s, b) = w.get("/inbox.json", session).await;
    assert_eq!(s, 200, "{b}");
    b["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["reference"].as_str().unwrap().to_string())
        .collect()
}

#[tokio::test]
async fn a_signed_in_owner_accepts_and_declines_from_the_web() {
    let w = world(false).await;
    let finder = finder(&w).await;
    let (accept, accept_read) = propose(&w, &finder, "accept me").await;
    let (decline, decline_read) = propose(&w, &finder, "decline me").await;
    let session = w.session("owner@example.test").await;

    // The inbox lists both, with the updated_at to send, and says the
    // signed-in owner may accept.
    let (_, inbox) = w.get("/inbox.json", Some(&session)).await;
    assert_eq!(inbox["auth"]["can_accept"], true, "{inbox}");
    let item = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["reference"] == accept.as_str())
        .unwrap();
    assert_eq!(item["updated_at"], accept_read.as_str());

    // Accept to ready at P1.
    let (s, t) = w
        .post(
            &intake_path(&accept, "accept"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": accept_read, "state": "ready", "priority": 1 })),
        )
        .await;
    assert_eq!(s, 200, "{t}");
    assert_eq!(t["state"], "ready");
    assert_eq!(t["priority"], 1);
    assert_eq!(t["proposed"], false);
    let events = events_after_creation(&w, &accept).await;
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, "task_accepted");
    assert_eq!(events[0].1.as_deref(), Some("alice"));

    // Decline with a reason: the reason is a progress note by the owner,
    // then the decline, as a log_progress and an update_task would be.
    let (s, t) = w
        .post(
            &intake_path(&decline, "decline"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": decline_read, "reason": "out of scope" })),
        )
        .await;
    assert_eq!(s, 200, "{t}");
    assert_eq!(t["state"], "canceled");
    let events = events_after_creation(&w, &decline).await;
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0].0, "progress");
    assert_eq!(events[0].1.as_deref(), Some("alice"));
    assert_eq!(events[0].2, json!({ "note": "out of scope" }));
    assert_eq!(events[1].0, "task_updated");
    assert_eq!(events[1].2["declined"], true);
    assert_eq!(
        events[1].2["state"],
        json!({ "from": "backlog", "to": "canceled" })
    );

    // A second decline is refused, not recorded again.
    let (s, b) = w
        .post(
            &intake_path(&decline, "decline"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": t["updated_at"], "reason": "again" })),
        )
        .await;
    assert_eq!(s, 409, "{b}");
    assert!(
        b["error"].as_str().unwrap().contains("already canceled"),
        "{b}"
    );
    assert_eq!(events_after_creation(&w, &decline).await.len(), 2);

    // Neither is in the inbox any more.
    let refs = inbox_refs(&w, Some(&session)).await;
    assert!(
        !refs.contains(&accept) && !refs.contains(&decline),
        "{refs:?}"
    );

    // A decline needs a one-line reason.
    let (other, other_read) = propose(&w, &finder, "no reason").await;
    let long = "x".repeat(501);
    for reason in [
        "",
        "  ",
        "two\nlines",
        "a\u{2028}b",
        "a\u{2029}b",
        "a\tb",
        "a\u{7}b",
        long.as_str(),
    ] {
        let (s, b) = w
            .post(
                &intake_path(&other, "decline"),
                &session,
                Some(PUBLIC_ORIGIN),
                Some(json!({ "updated_at": other_read, "reason": reason })),
            )
            .await;
        assert_eq!(s, 400, "{reason:?}: {b}");
    }
    // Decline refuses a task that is not proposed rather than cancel it.
    let (s, b) = w
        .post(
            &intake_path(&accept, "decline"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": t["updated_at"], "reason": "no" })),
        )
        .await;
    assert_eq!(s, 409, "{b}");
    assert!(b["error"].as_str().unwrap().contains("not proposed"), "{b}");
    assert_eq!(b["task"]["state"], "ready");
}

#[tokio::test]
async fn a_stale_updated_at_is_refused_with_the_current_task() {
    let w = world(false).await;
    let finder = finder(&w).await;
    let (reference, read) = propose(&w, &finder, "first text").await;
    let session = w.session("owner@example.test").await;
    // The finder edits the text after the page was rendered.
    w.svc
        .update_task(
            &finder,
            &reference,
            autobahn_server::service::TaskPatch {
                title: Some("second text".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    for (action, body) in [
        ("accept", json!({ "updated_at": read })),
        ("decline", json!({ "updated_at": read, "reason": "stale" })),
    ] {
        let (s, b) = w
            .post(
                &intake_path(&reference, action),
                &session,
                Some(PUBLIC_ORIGIN),
                Some(body),
            )
            .await;
        assert_eq!(s, 409, "{action}: {b}");
        assert!(
            b["error"]
                .as_str()
                .unwrap()
                .contains("changed since you read it"),
            "{action}: {b}"
        );
        // The current task comes back, for the page to show.
        assert_eq!(b["task"]["title"], "second text", "{action}: {b}");
        assert_eq!(b["task"]["proposed"], true, "{action}: {b}");
        assert_ne!(b["task"]["updated_at"], read.as_str(), "{action}: {b}");
    }
    // Nothing was written: no accept, no note, no decline.
    let kinds: Vec<String> = events_after_creation(&w, &reference)
        .await
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert_eq!(kinds, ["task_updated"], "only the finder's edit");
    assert!(inbox_refs(&w, Some(&session)).await.contains(&reference));

    // With the updated_at the refusal returned, the accept goes through.
    let (_, current) = w.get("/inbox.json", Some(&session)).await;
    let now_read = current["items"][0]["updated_at"].clone();
    let (s, b) = w
        .post(
            &intake_path(&reference, "accept"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": now_read })),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    assert_eq!(b["state"], "backlog");
}

/// POST `path` with `token` as a bearer header and no cookie.
async fn post_bearer(w: &World, path: &str, token: &str, body: Value) -> (u16, Value) {
    let resp = w
        .client
        .post(format!("{}{path}", w.base))
        .bearer_auth(token)
        .header(header::ORIGIN, PUBLIC_ORIGIN)
        .json(&body)
        .send()
        .await
        .unwrap();
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap();
    (
        status,
        serde_json::from_str(&text).unwrap_or(Value::String(text)),
    )
}

#[tokio::test]
async fn only_a_signed_in_session_that_may_accept_uses_the_endpoint() {
    use autobahn_server::model::Role;
    let w = world(false).await;
    let finder = finder(&w).await;
    let (reference, read) = propose(&w, &finder, "guarded").await;
    let accept_body = json!({ "updated_at": read });
    let decline_body = json!({ "updated_at": read, "reason": "no" });

    // Tokens: alice's own full token, an agent's, an answer token, a role's
    // long-lived token and a job token. Each could accept over MCP if its
    // actor may; none may use the web routes.
    let (_, human) = w.svc.create_token("alice", None, "").await.unwrap();
    let (_, agent) = w
        .svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (_, answer) = w.svc.create_answer_token("alice", "").await.unwrap();
    let (_, role) = w
        .svc
        .create_role_token("alice", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();
    let integrator = w.svc.authenticate(&role).await.unwrap();
    let ready = w
        .svc
        .create_task(
            &w.svc.human_actor("alice").await.unwrap(),
            NewTask {
                project: "WEB".into(),
                title: "a job's task".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let job = w
        .svc
        .mint_job_token(&integrator, &ready, "19a2b3c4-100-1-0a1b2c3d")
        .await
        .unwrap();
    let job = job.worker_token.unwrap();
    for (who, token) in [
        ("human token", &human),
        ("agent token", &agent),
        ("answer token", &answer),
        ("role token", &role),
        ("job token", &job),
    ] {
        for (action, body) in [("accept", &accept_body), ("decline", &decline_body)] {
            let (s, b) =
                post_bearer(&w, &intake_path(&reference, action), token, body.clone()).await;
            assert_eq!(s, 403, "{who} {action}: {b}");
            assert!(
                b["error"].as_str().unwrap().contains("web sign-in session"),
                "{who} {action}: {b}"
            );
        }
        // A page requested with the token shows no controls.
        let r = w
            .client
            .get(format!("{}/t/{reference}", w.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let page = r.text().await.unwrap();
        assert!(!page.contains("intake-app"), "{who}");
        let r = w
            .client
            .get(format!("{}/inbox.json", w.base))
            .bearer_auth(token)
            .send()
            .await
            .unwrap();
        let b: Value = r.json().await.unwrap();
        assert_eq!(b["auth"]["can_accept"], false, "{who}: {b}");
    }

    // No cookie at all is unauthorized; a session from another origin is
    // refused before any write.
    let r = w
        .client
        .post(format!("{}{}", w.base, intake_path(&reference, "accept")))
        .json(&accept_body)
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
    let session = w.session("owner@example.test").await;
    for origin in [None, Some("https://evil.example.test")] {
        let (s, b) = w
            .post(
                &intake_path(&reference, "accept"),
                &session,
                origin,
                Some(accept_body.clone()),
            )
            .await;
        assert_eq!(s, 403, "{origin:?}: {b}");
    }

    // A signed-in owner whose actor cannot accept sees no controls and is
    // refused by the service's own check; so is a held one.
    for (setting, expect) in [("can_accept", "cannot accept"), ("held", "held actor")] {
        match setting {
            "can_accept" => {
                w.svc
                    .set_actor_can_accept("alice", None, false)
                    .await
                    .unwrap();
            }
            _ => {
                w.svc
                    .set_actor_can_accept("alice", None, true)
                    .await
                    .unwrap();
                w.svc.set_actor_intake("alice", None, "held").await.unwrap();
            }
        }
        let (_, inbox) = w.get("/inbox.json", Some(&session)).await;
        assert_eq!(inbox["auth"]["can_accept"], false, "{setting}: {inbox}");
        let (_, page) = w.get(&format!("/t/{reference}"), Some(&session)).await;
        assert!(!page.as_str().unwrap().contains("intake-app"), "{setting}");
        let (s, b) = w
            .post(
                &intake_path(&reference, "accept"),
                &session,
                Some(PUBLIC_ORIGIN),
                Some(accept_body.clone()),
            )
            .await;
        assert_eq!(s, 403, "{setting}: {b}");
        assert!(
            b["error"].as_str().unwrap().contains(expect),
            "{setting}: {b}"
        );
        let (s, b) = w
            .post(
                &intake_path(&reference, "decline"),
                &session,
                Some(PUBLIC_ORIGIN),
                Some(decline_body.clone()),
            )
            .await;
        assert_eq!(s, 403, "{setting}: {b}");
    }
    // Nothing was written by any of it.
    assert!(events_after_creation(&w, &reference).await.is_empty());
}

#[tokio::test]
async fn the_task_page_shows_the_controls_only_to_an_owner_who_may_accept() {
    let w = world(false).await;
    let finder = finder(&w).await;
    let (reference, read) = propose(&w, &finder, "on its page").await;
    let page = |session: Option<String>| {
        let w = &w;
        let reference = reference.clone();
        async move {
            let (s, p) = w.get(&format!("/t/{reference}"), session.as_deref()).await;
            assert_eq!(s, 200);
            p.as_str().unwrap().to_string()
        }
    };
    // Signed out: no controls, no script.
    let p = page(None).await;
    assert!(
        !p.contains("intake-app") && !p.contains("task-intake-"),
        "{p}"
    );
    // Signed in: the controls, with the updated_at to send, and the script.
    let session = w.session("owner@example.test").await;
    let p = page(Some(session.clone())).await;
    assert!(
        p.contains(&format!(
            "<div id=\"intake-app\" data-task=\"{reference}\" data-updated-at=\"{read}\">"
        )),
        "{p}"
    );
    assert!(
        p.contains(&format!(
            "<script type=\"module\" src=\"{}\">",
            autobahn_server::web::TASK_INTAKE_JS_PATH
        )),
        "{p}"
    );
    // The script is served.
    let r = w
        .client
        .get(format!(
            "{}{}",
            w.base,
            autobahn_server::web::TASK_INTAKE_JS_PATH
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 200);
    // Once the task is accepted, its page has no controls.
    let (s, _) = w
        .post(
            &intake_path(&reference, "accept"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": read })),
        )
        .await;
    assert_eq!(s, 200);
    let p = page(Some(session)).await;
    assert!(!p.contains("intake-app"), "{p}");
}

/// The web routes call the same service functions as the MCP tools: an
/// accept, and a decline with its reason, record the same events either
/// way (the ids and times apart).
#[tokio::test]
async fn the_mcp_and_web_paths_record_identical_events() {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientConfig};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let w = world(false).await;
    let finder = finder(&w).await;
    let (_, token) = w.svc.create_token("alice", None, "").await.unwrap();
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{}/mcp", w.base)).auth_header(token);
    let mcp = ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap();
    let call = |tool: &'static str, args: Value| {
        let mcp = &mcp;
        async move {
            let params =
                CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
            let r = mcp.call_tool(params).await.unwrap();
            assert_ne!(r.is_error, Some(true), "{tool}: {:?}", r.content);
        }
    };
    let session = w.session("owner@example.test").await;

    let (by_mcp, mcp_read) = propose(&w, &finder, "accept over MCP").await;
    let (by_web, web_read) = propose(&w, &finder, "accept on the web").await;
    call(
        "accept_task",
        json!({ "task": by_mcp, "updated_at": mcp_read, "state": "ready", "priority": 0 }),
    )
    .await;
    let (s, b) = w
        .post(
            &intake_path(&by_web, "accept"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": web_read, "state": "ready", "priority": 0 })),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    let mcp_events = events_after_creation(&w, &by_mcp).await;
    assert_eq!(mcp_events.len(), 1);
    assert_eq!(mcp_events, events_after_creation(&w, &by_web).await);

    // A decline over MCP is a progress note, then update_task to canceled.
    let (by_mcp, _) = propose(&w, &finder, "decline over MCP").await;
    let (by_web, web_read) = propose(&w, &finder, "decline on the web").await;
    call("log_progress", json!({ "task": by_mcp, "note": "not now" })).await;
    call(
        "update_task",
        json!({ "task": by_mcp, "state": "canceled" }),
    )
    .await;
    let (s, b) = w
        .post(
            &intake_path(&by_web, "decline"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": web_read, "reason": "not now" })),
        )
        .await;
    assert_eq!(s, 200, "{b}");
    let mcp_events = events_after_creation(&w, &by_mcp).await;
    assert_eq!(mcp_events.len(), 2);
    assert_eq!(mcp_events, events_after_creation(&w, &by_web).await);
}

/// POST an accept or decline and return the status and the body as text,
/// with `reference` replaced by `REF`, so the answers for two references
/// can be compared.
async fn intake_answer_text(
    w: &World,
    session: &str,
    reference: &str,
    action: &str,
    body: Value,
) -> (u16, String) {
    let (s, b) = w
        .post(
            &intake_path(reference, action),
            session,
            Some(PUBLIC_ORIGIN),
            Some(body),
        )
        .await;
    (s, b.to_string().replace(reference, "REF"))
}

/// A task in a project the UI hides is answered exactly as a missing one,
/// whatever else would refuse the request first, on both routes: the
/// hidden project is found at the point the task is looked up.
#[tokio::test]
async fn a_hidden_projects_task_is_answered_as_a_missing_one() {
    // The config names the project by its old key; it was renamed since.
    let w = world_excluding(false, &["OLDKEY"]).await;
    let alice = w.svc.human_actor("alice").await.unwrap();
    w.svc
        .create_project(&alice, "acme", "OLDKEY", "Secret", "", None)
        .await
        .unwrap();
    let finder = finder(&w).await;
    let (hidden, read) = propose_in(&w, &finder, "OLDKEY", "hidden", &[]).await;
    assert_eq!(hidden, "OLDKEY-1");
    w.svc
        .rename_project("OLDKEY", "SECRET", false)
        .await
        .unwrap();
    let session = w.session("owner@example.test").await;

    // Its page is a 404, and it is not in the inbox.
    let (s, _) = w.get("/t/SECRET-1", Some(&session)).await;
    assert_eq!(s, 404);
    assert!(inbox_refs(&w, Some(&session)).await.is_empty());

    let stale = "2020-01-01T00:00:00Z";
    let bodies = |updated_at: &str| {
        [
            ("accept", json!({ "updated_at": updated_at })),
            (
                "decline",
                json!({ "updated_at": updated_at, "reason": "no" }),
            ),
        ]
    };
    let pairs = [
        ("SECRET-1", "SECRET-99"),
        ("secret-1", "secret-99"),
        ("oldkey-1", "oldkey-99"),
        ("OLDKEY-1", "OLDKEY-99"),
    ];
    let check = |label: &'static str| {
        let w = &w;
        let session = session.clone();
        let read = read.clone();
        async move {
            for (hidden, missing) in pairs {
                for updated_at in [read.as_str(), stale, "not a time"] {
                    for (action, body) in bodies(updated_at) {
                        let h = intake_answer_text(w, &session, hidden, action, body.clone()).await;
                        let m = intake_answer_text(w, &session, missing, action, body).await;
                        assert_eq!(h, m, "{label} {hidden} {action} {updated_at}");
                        assert_ne!(h.0, 200, "{label} {hidden} {action} {updated_at}");
                    }
                }
            }
        }
    };
    check("can_accept on").await;
    w.svc
        .set_actor_can_accept("alice", None, false)
        .await
        .unwrap();
    check("can_accept off").await;
    w.svc
        .set_actor_can_accept("alice", None, true)
        .await
        .unwrap();

    // Nothing was written, and the task is still proposed.
    let t = w.svc.resolve_task(&alice, "SECRET-1").await.unwrap();
    assert!(t.proposed);
    assert_eq!(t.state, "backlog");
    let kinds: Vec<String> = events_after_creation(&w, "SECRET-1")
        .await
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert!(!kinds.iter().any(|k| k != "project_renamed"), "{kinds:?}");
}

/// A research flag is answered by a lead with the research skill: its page
/// and its inbox row have no controls, and both routes refuse it, also once
/// another actor has edited it (which takes it out of the flags count and
/// into the proposed list).
#[tokio::test]
async fn a_research_flag_gets_no_controls_and_is_refused() {
    let w = world(false).await;
    let finder = finder(&w).await;
    w.svc
        .set_actor_files_flags("alice", Some("finder"), true)
        .await
        .unwrap();
    let (flag, read) = propose_in(&w, &finder, "WEB", "a paper", &["research-flag"]).await;
    let session = w.session("owner@example.test").await;

    let refused = |read: String| {
        let w = &w;
        let session = session.clone();
        let flag = flag.clone();
        async move {
            for (action, body) in [
                ("accept", json!({ "updated_at": read })),
                ("decline", json!({ "updated_at": read, "reason": "no" })),
            ] {
                let (s, b) = w
                    .post(
                        &intake_path(&flag, action),
                        &session,
                        Some(PUBLIC_ORIGIN),
                        Some(body),
                    )
                    .await;
                assert_eq!(s, 409, "{action}: {b}");
                assert!(
                    b["error"].as_str().unwrap().contains("research flag"),
                    "{action}: {b}"
                );
                assert_eq!(b["task"]["research_flag"], true, "{action}: {b}");
            }
            let (_, page) = w.get(&format!("/t/{flag}"), Some(&session)).await;
            assert!(!page.as_str().unwrap().contains("intake-app"));
        }
    };
    // An open flag: counted, not listed.
    let (_, inbox) = w.get("/inbox.json", Some(&session)).await;
    assert_eq!(inbox["flags"][0]["count"], 1, "{inbox}");
    assert!(inbox_refs(&w, Some(&session)).await.is_empty());
    refused(read).await;

    // Edited by alice: no longer an open flag, so listed, marked as a flag.
    let alice = w.svc.human_actor("alice").await.unwrap();
    let t = w
        .svc
        .update_task(
            &alice,
            &flag,
            autobahn_server::service::TaskPatch {
                title: Some("a paper, retitled".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let (_, inbox) = w.get("/inbox.json", Some(&session)).await;
    let item = inbox["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|i| i["reference"] == flag.as_str())
        .unwrap_or_else(|| panic!("{inbox}"));
    assert_eq!(item["research_flag"], true, "{inbox}");
    refused(autobahn_server::model::ts::fmt(t.updated_at)).await;

    // Nothing but the edit was written; the flag is still proposed.
    let kinds: Vec<String> = events_after_creation(&w, &flag)
        .await
        .into_iter()
        .map(|e| e.0)
        .collect();
    assert_eq!(kinds, ["task_updated"]);
}

/// A second tab, or another owner, declined the task after the page was
/// rendered: the web accept is refused with the current task, and the
/// declined task's own page has no controls. Reopening it stays with
/// accept_task over MCP.
#[tokio::test]
async fn a_declined_task_is_refused_and_its_page_has_no_controls() {
    let w = world(false).await;
    let finder = finder(&w).await;
    let (reference, read) = propose(&w, &finder, "declined elsewhere").await;
    let session = w.session("owner@example.test").await;
    let (s, declined) = w
        .post(
            &intake_path(&reference, "decline"),
            &session,
            Some(PUBLIC_ORIGIN),
            Some(json!({ "updated_at": read, "reason": "no" })),
        )
        .await;
    assert_eq!(s, 200, "{declined}");
    assert_eq!(declined["proposed"], true);
    assert_eq!(declined["state"], "canceled");

    // Also with the updated_at the decline returned: it is closed.
    for updated_at in [read.as_str(), declined["updated_at"].as_str().unwrap()] {
        let (s, b) = w
            .post(
                &intake_path(&reference, "accept"),
                &session,
                Some(PUBLIC_ORIGIN),
                Some(json!({ "updated_at": updated_at })),
            )
            .await;
        assert_eq!(s, 409, "{b}");
        assert!(
            b["error"].as_str().unwrap().contains("already canceled"),
            "{b}"
        );
        assert_eq!(b["task"]["state"], "canceled", "{b}");
    }
    let (s, page) = w.get(&format!("/t/{reference}"), Some(&session)).await;
    assert_eq!(s, 200);
    assert!(!page.as_str().unwrap().contains("intake-app"), "{page}");

    // MCP's accept_task still reopens it.
    let alice = w.svc.human_actor("alice").await.unwrap();
    let t = w
        .svc
        .accept_task(
            &alice,
            &reference,
            declined["updated_at"].as_str().unwrap(),
            None,
            None,
        )
        .await
        .unwrap();
    assert!(!t.proposed);
    assert_eq!(t.state, "backlog");
}

/// AB-5349: with web sign-in, `/accounts` shows a client's budget only to
/// its owner and to an admin. bob shares WEB with alice and sees only his
/// own client; signed out, nothing shows.
#[tokio::test]
async fn accounts_shows_a_budget_only_to_its_owner_and_an_admin() {
    use autobahn_server::service::clients::NewClientRegistration;
    let w = world(false).await;
    let bob = w.svc.create_user("bob", "Bob", false).await.unwrap();
    w.svc.create_user("root", "Root", true).await.unwrap();
    w.svc.add_member("acme", "bob").await.unwrap();
    let alice = w.svc.human_actor("alice").await.unwrap();
    let budget = |name: &str| -> autobahn_types::budget::BudgetReport {
        serde_json::from_value(json!({
            "at": "2026-12-25T00:00:00Z",
            "subscriptions": [{
                "name": name, "vendor": "claude", "automatic_share": 0.5,
                "pacing": "linear", "burn_window_hours": 12.0,
                "burn_share": 1.0, "state": "under", "phase": "paced",
                "used_percent": 10.0, "allowed_percent": 28.6,
            }],
        }))
        .unwrap()
    };
    for (actor, id, display, sub) in [
        (&alice, "c1", "alice-box", "alice-max"),
        (&bob, "c2", "bob-box", "bob-pro"),
    ] {
        w.svc
            .register_client(
                actor,
                id,
                &NewClientRegistration {
                    display: display.into(),
                    version: "0.1.40".into(),
                    lead_projects: vec!["WEB".into()],
                    budget: Some(budget(sub)),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let shown = |v: &Value| -> Vec<(String, String)> {
        v["clients"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                (
                    c["display"].as_str().unwrap().to_string(),
                    c["subscriptions"][0]["name"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    };
    let pair = |a: &str, b: &str| (a.to_string(), b.to_string());

    let owner = w.session("owner@example.test").await;
    let (status, v) = w.get("/accounts.json", Some(&owner)).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(shown(&v), [pair("alice-box", "alice-max")]);
    assert_eq!(v["sign_in_needed"], false);

    let member = w.session("member@example.test").await;
    let (_, v) = w.get("/accounts.json", Some(&member)).await;
    assert_eq!(shown(&v), [pair("bob-box", "bob-pro")]);
    assert!(!v.to_string().contains("alice-max"), "{v}");
    // The page itself carries the same data.
    let (_, page) = w.get("/accounts", Some(&member)).await;
    let page = page.as_str().unwrap();
    assert!(
        page.contains("bob-pro") && !page.contains("alice-max"),
        "{page}"
    );

    let admin = w.session("admin@example.test").await;
    let (_, v) = w.get("/accounts.json", Some(&admin)).await;
    assert_eq!(
        shown(&v),
        [pair("alice-box", "alice-max"), pair("bob-box", "bob-pro")]
    );

    let (status, v) = w.get("/accounts.json", None).await;
    assert_eq!(status, 200, "{v}");
    assert_eq!(v["sign_in_needed"], true);
    assert_eq!(v["clients"], json!([]));
}
