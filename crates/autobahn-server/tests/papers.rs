//! `search_papers` and `get_paper` end to end: a real autobahn server and
//! MCP client, and a fake `researcher serve` answering
//! `/api/v1/papers/search` and `/api/v1/papers/<id>/text` (AB-5856).

use std::sync::{Arc, Mutex};

use axum::Router;
use axum::extract::{Path, RawQuery};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use rmcp::ServiceExt;
use rmcp::model::{CallToolRequestParams, CallToolResult, ClientConfig};
use rmcp::service::RunningService;
use rmcp::transport::StreamableHttpClientTransport;
use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
use serde_json::{Value, json};

use autobahn_server::api;
use autobahn_server::service::Service;

/// What the fake researcher answers on the text route.
#[derive(Clone)]
enum TextMode {
    Pages(Vec<String>),
    Error(u16, &'static str),
}

#[derive(Clone)]
struct Fake {
    text: Arc<Mutex<TextMode>>,
    seen: Arc<Mutex<Vec<String>>>,
    /// When set, every request without `Authorization: Bearer <it>` gets
    /// the researcher's `401 unauthorized`.
    required: Arc<Mutex<Option<String>>>,
    /// The Authorization header of each request, if it had one.
    auth: Arc<Mutex<Vec<Option<String>>>>,
}

/// Fixture values, not deployed tokens.
const RESEARCHER_TOKEN: &str = "fixture-researcher-token";
const WRONG_TOKEN: &str = "fixture-wrong-token";

/// The message of a fake 400: a parser error echoing the caller's
/// argument, as every researcher 400 on these routes is.
const BAD_REQUEST_MESSAGE: &str = "invalid id 2612.00001: not an arXiv id";

fn envelope(status: u16, code: &str) -> Response {
    // Every other message names a path on the researcher's host, as the
    // real researcher's messages can; it must not reach the tool result.
    let message = if status == 400 {
        BAD_REQUEST_MESSAGE
    } else {
        "/srv/arxiv/secret-root/pdf: failed"
    };
    let body = json!({
        "api_version": 1,
        "error": { "code": code, "message": message },
    });
    (StatusCode::from_u16(status).unwrap(), axum::Json(body)).into_response()
}

async fn start_fake(text: TextMode) -> (String, Fake) {
    let fake = Fake {
        text: Arc::new(Mutex::new(text)),
        seen: Arc::new(Mutex::new(Vec::new())),
        required: Arc::new(Mutex::new(None)),
        auth: Arc::new(Mutex::new(Vec::new())),
    };
    let (f1, f2, f3) = (fake.clone(), fake.clone(), fake.clone());
    let app = Router::new()
        .route(
            "/api/v1/papers/search",
            get(move |RawQuery(q): RawQuery| {
                let f = f1.clone();
                async move {
                    let q = q.unwrap_or_default();
                    f.seen.lock().unwrap().push(format!("search?{q}"));
                    if q.contains("q=boom") {
                        return envelope(503, "busy");
                    }
                    let hit = |id: &str, title: &str, score: f64| {
                        json!({
                            "id": id,
                            "title": title,
                            "snippet": "a **tail** **latency** study",
                            "categories": ["cs.DC", "cs.PF"],
                            "submitted": "2026-12-01T00:00:00Z",
                            "link": format!("https://arxiv.org/abs/{id}"),
                            "score": score,
                        })
                    };
                    axum::Json(json!({
                        "api_version": 1,
                        "q": "tail latency",
                        "k": 3,
                        "fts_query": "\"tail\" AND \"latency\"",
                        "matched": "all",
                        "highlight": ["**", "**"],
                        "hits": [
                            hit("2612.00001", "Tail latency at scale", -9.5),
                            hit("2611.01234", "Latency tails in queues", -7.0),
                            hit("cs/0701001", "Old tail paper", -3.1),
                        ],
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v1/papers/{*rest}",
            get(move |Path(rest): Path<String>| {
                let f = f2.clone();
                async move {
                    f.seen.lock().unwrap().push(rest.clone());
                    let Some(id) = rest.strip_suffix("/text") else {
                        return envelope(404, "unknown_route");
                    };
                    match f.text.lock().unwrap().clone() {
                        TextMode::Error(s, code) => envelope(s, code),
                        TextMode::Pages(pages) => axum::Json(json!({
                            "api_version": 1,
                            "id": id,
                            "version": 2,
                            "status": "ok",
                            "source": "extracted",
                            "pages": pages,
                            "bytes": 1234,
                            "extractor": "pdftotext 24.02.0",
                            "extracted_at": "2026-12-31T00:00:00Z",
                            "link": format!("https://arxiv.org/abs/{id}"),
                        }))
                        .into_response(),
                    }
                }
            }),
        )
        .layer(axum::middleware::from_fn(
            move |req: axum::extract::Request, next: axum::middleware::Next| {
                let f = f3.clone();
                async move {
                    let given = req
                        .headers()
                        .get(axum::http::header::AUTHORIZATION)
                        .map(|v| v.to_str().unwrap().to_string());
                    f.auth.lock().unwrap().push(given.clone());
                    let required = f.required.lock().unwrap().clone();
                    if let Some(t) = required
                        && given.as_deref() != Some(format!("Bearer {t}").as_str())
                    {
                        // The real researcher's 401 envelope, with the
                        // message the researcher sends.
                        let body = json!({
                            "api_version": 1,
                            "error": {
                                "code": "unauthorized",
                                "message": "this API requires Authorization: Bearer <token>",
                            },
                        });
                        return (StatusCode::UNAUTHORIZED, axum::Json(body)).into_response();
                    }
                    next.run(req).await
                }
            },
        ));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), fake)
}

/// An autobahn server with `researcher_url`, and a token for alice.
async fn serve(researcher_url: Option<String>) -> (String, String) {
    serve_with(researcher_url, None).await
}

/// As [`serve`], sending `researcher_token` to the researcher.
async fn serve_with(
    researcher_url: Option<String>,
    researcher_token: Option<&str>,
) -> (String, String) {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    svc.create_user("alice", "Alice", false).await.unwrap();
    let (_, token) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let app = api::router(
        svc,
        api::Config {
            researcher_url,
            researcher_token: researcher_token.map(str::to_string),
            ..Default::default()
        },
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), token)
}

async fn connect(base: &str, token: &str) -> RunningService<rmcp::RoleClient, ClientConfig> {
    let cfg =
        StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp")).auth_header(token);
    ClientConfig::default()
        .serve(StreamableHttpClientTransport::from_config(cfg))
        .await
        .unwrap()
}

async fn call(
    c: &RunningService<rmcp::RoleClient, ClientConfig>,
    tool: &'static str,
    args: Value,
) -> CallToolResult {
    let params = CallToolRequestParams::new(tool).with_arguments(args.as_object().unwrap().clone());
    c.call_tool(params).await.unwrap()
}

fn raw(r: &CallToolResult) -> String {
    serde_json::to_string(&r.content).unwrap()
}

/// The result's JSON; panics on a tool error.
fn ok(r: &CallToolResult) -> Value {
    assert_ne!(r.is_error, Some(true), "{}", raw(r));
    r.structured_content
        .clone()
        .unwrap_or_else(|| panic!("no structured content: {}", raw(r)))
}

/// The tool error's text; panics on success.
fn err(r: &CallToolResult) -> String {
    assert_eq!(r.is_error, Some(true), "{}", raw(r));
    raw(r)
}

#[tokio::test]
async fn search_papers_returns_ranked_hits() {
    let (fake_url, fake) = start_fake(TextMode::Pages(vec![])).await;
    let (base, token) = serve(Some(fake_url.clone())).await;
    let c = connect(&base, &token).await;

    let r = call(
        &c,
        "search_papers",
        json!({"query": "tail latency", "k": 2, "category": "cs.DC", "since": "2026-01-01"}),
    )
    .await;
    let v = ok(&r);
    assert_eq!(v["matched"], "all");
    let hits = v["hits"].as_array().unwrap();
    // k is passed on, and the result holds at most k even if more come back.
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["id"], "2612.00001");
    assert_eq!(hits[1]["id"], "2611.01234");
    assert_eq!(hits[0]["title"], "Tail latency at scale");
    assert_eq!(hits[0]["snippet"], "a **tail** **latency** study");
    assert_eq!(hits[0]["categories"], json!(["cs.DC", "cs.PF"]));
    assert_eq!(hits[0]["submitted"], "2026-12-01T00:00:00Z");
    assert_eq!(hits[0]["link"], "https://arxiv.org/abs/2612.00001");
    // The researcher's internals stay out.
    assert!(hits[0].get("score").is_none());
    assert!(v.get("fts_query").is_none());
    assert!(!raw(&r).contains(&fake_url));

    let seen = fake.seen.lock().unwrap().clone();
    assert_eq!(
        seen,
        vec!["search?q=tail+latency&k=2&category=cs.DC&since=2026-01-01"]
    );

    // Arguments are checked before the researcher is asked.
    let e = err(&call(&c, "search_papers", json!({"query": "x", "k": 26})).await);
    assert!(e.contains("k must be from 1 to 25"), "{e}");
    let e = err(&call(&c, "search_papers", json!({"query": "x", "since": "Jan 1"})).await);
    assert!(e.contains("since"), "{e}");
    assert_eq!(fake.seen.lock().unwrap().len(), 1);

    // A researcher error is named by its code.
    let e = err(&call(&c, "search_papers", json!({"query": "boom"})).await);
    assert!(e.contains("busy:"), "{e}");
    assert!(!e.contains("/srv/arxiv") && !e.contains(&fake_url), "{e}");
}

#[tokio::test]
async fn get_paper_returns_text_in_capped_parts() {
    let pages: Vec<String> = (1..=40)
        .map(|n| format!("Page {n} text. {}", "word ".repeat(800)))
        .collect();
    let (fake_url, fake) = start_fake(TextMode::Pages(pages.clone())).await;
    let (base, token) = serve(Some(fake_url.clone())).await;
    let c = connect(&base, &token).await;

    let first = ok(&call(&c, "get_paper", json!({"id": "arXiv:2612.00001v2"})).await);
    assert_eq!(first["id"], "2612.00001");
    assert_eq!(first["version"], 2);
    assert_eq!(first["status"], "ok");
    assert_eq!(first["pages"], 40);
    assert_eq!(first["link"], "https://arxiv.org/abs/2612.00001");
    assert_eq!(first["offset"], 0);
    let total = first["total_chars"].as_u64().unwrap();
    assert!(total > 160_000, "{total}");
    // Default part size: 20000 characters, not the whole paper.
    assert_eq!(first["text"].as_str().unwrap().chars().count(), 20_000);
    assert!(
        first["text"]
            .as_str()
            .unwrap()
            .starts_with("[page 1/40]\nPage 1 text.")
    );
    assert_eq!(first["next_offset"], 20_000);
    assert!(first.get("extractor").is_none() && first.get("source").is_none());

    // Follow next_offset to the end at the largest part size.
    let mut joined = first["text"].as_str().unwrap().to_string();
    let mut next = first["next_offset"].as_u64();
    let mut calls = 1;
    while let Some(o) = next {
        let part = ok(&call(
            &c,
            "get_paper",
            json!({"id": "2612.00001", "offset": o, "max_chars": 50_000}),
        )
        .await);
        assert_eq!(part["offset"].as_u64(), Some(o));
        let t = part["text"].as_str().unwrap();
        assert!(t.chars().count() <= 50_000);
        joined.push_str(t);
        next = part["next_offset"].as_u64();
        calls += 1;
    }
    assert_eq!(joined.chars().count() as u64, total);
    assert!(joined.contains("[page 40/40]\nPage 40 text."));
    assert_eq!(calls, 1 + (total - 20_000).div_ceil(50_000));

    let e = err(&call(
        &c,
        "get_paper",
        json!({"id": "2612.00001", "max_chars": 50_001}),
    )
    .await);
    assert!(e.contains("max_chars must be from 1 to 50000"), "{e}");
    let e = err(&call(
        &c,
        "get_paper",
        json!({"id": "2612.00001", "offset": total}),
    )
    .await);
    assert!(e.contains("past the end"), "{e}");
    let e = err(&call(&c, "get_paper", json!({"id": "../../etc"})).await);
    assert!(e.contains("invalid arXiv id"), "{e}");

    // An old-style id reaches the researcher's route whole.
    ok(&call(&c, "get_paper", json!({"id": "cs/0701001"})).await);
    assert!(
        fake.seen
            .lock()
            .unwrap()
            .contains(&"cs/0701001/text".to_string())
    );
}

#[tokio::test]
async fn get_paper_names_why_a_text_is_not_retrievable() {
    let (fake_url, fake) = start_fake(TextMode::Error(404, "not_in_bucket")).await;
    let (base, token) = serve(Some(fake_url.clone())).await;
    let c = connect(&base, &token).await;
    for (status, code, want) in [
        (
            404,
            "not_in_bucket",
            "not_in_bucket: paper 2612.00001 has no PDF",
        ),
        (
            404,
            "not_found",
            "not_found: paper 2612.00001 is not in the corpus",
        ),
        (
            422,
            "extraction_failed",
            "extraction_failed: the PDF of paper 2612.00001",
        ),
        (422, "too_large", "too_large:"),
        (502, "bucket_error", "bucket_error:"),
        (503, "busy", "busy:"),
        (503, "no_mirror", "no_mirror:"),
        (503, "no_extractor", "no_extractor:"),
        (503, "read_only", "read_only:"),
        (503, "text_missing", "text_missing:"),
        (404, "unknown_route", "researcher_outdated:"),
        (400, "bad_request", "bad_request: invalid id"),
    ] {
        *fake.text.lock().unwrap() = TextMode::Error(status, code);
        let e = err(&call(&c, "get_paper", json!({"id": "2612.00001"})).await);
        assert!(e.contains(want), "{code}: {e}");
        assert!(!e.contains("/srv/arxiv") && !e.contains(&fake_url), "{e}");
        if status == 400 {
            // A 400's message describes the caller's arguments and is
            // passed on whole.
            assert!(e.contains(BAD_REQUEST_MESSAGE), "{e}");
        }
    }
}

#[tokio::test]
async fn a_down_or_missing_researcher_is_a_named_error() {
    // A port nothing listens on: bind one, then drop the listener.
    let closed = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        format!("http://{}", l.local_addr().unwrap())
    };
    let (base, token) = serve(Some(closed.clone())).await;
    let c = connect(&base, &token).await;
    let e = err(&call(&c, "search_papers", json!({"query": "tail latency"})).await);
    assert!(e.contains("researcher_unavailable:"), "{e}");
    assert!(!e.contains(&closed), "{e}");
    let e = err(&call(&c, "get_paper", json!({"id": "2612.00001"})).await);
    assert!(e.contains("researcher_unavailable:"), "{e}");

    let (base, token) = serve(None).await;
    let c = connect(&base, &token).await;
    for (tool, args) in [
        ("search_papers", json!({"query": "tail latency"})),
        ("get_paper", json!({"id": "2612.00001"})),
    ] {
        let e = err(&call(&c, tool, args).await);
        assert!(e.contains("not_configured:"), "{tool}: {e}");
    }
}

#[tokio::test]
async fn the_tools_need_a_token() {
    let (fake_url, _fake) = start_fake(TextMode::Pages(vec![])).await;
    let (base, _token) = serve(Some(fake_url)).await;
    let r = reqwest::Client::new()
        .post(format!("{base}/mcp"))
        .body("{}")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 401);
}

#[tokio::test]
async fn the_researcher_token_is_sent_and_a_refusal_is_named() {
    let (fake_url, fake) = start_fake(TextMode::Pages(vec!["one page".into()])).await;
    *fake.required.lock().unwrap() = Some(RESEARCHER_TOKEN.into());
    let no_token = |s: &str| !s.contains(RESEARCHER_TOKEN) && !s.contains(WRONG_TOKEN);

    // With the right token both tools answer, and the token is in no result.
    let (base, token) = serve_with(Some(fake_url.clone()), Some(RESEARCHER_TOKEN)).await;
    let c = connect(&base, &token).await;
    let r = call(&c, "search_papers", json!({"query": "tail latency"})).await;
    ok(&r);
    assert!(no_token(&raw(&r)), "{}", raw(&r));
    let r = call(&c, "get_paper", json!({"id": "2612.00001"})).await;
    ok(&r);
    assert!(no_token(&raw(&r)), "{}", raw(&r));
    let want = format!("Bearer {RESEARCHER_TOKEN}");
    assert_eq!(
        fake.auth.lock().unwrap().clone(),
        vec![Some(want.clone()), Some(want)]
    );

    // With no token or the wrong one, a coded error naming neither token
    // nor the researcher's message.
    for sent in [None, Some(WRONG_TOKEN)] {
        fake.auth.lock().unwrap().clear();
        let (base, token) = serve_with(Some(fake_url.clone()), sent).await;
        let c = connect(&base, &token).await;
        for (tool, args) in [
            ("search_papers", json!({"query": "tail latency"})),
            ("get_paper", json!({"id": "2612.00001"})),
        ] {
            let e = err(&call(&c, tool, args).await);
            assert!(
                e.contains("researcher_unauthorized:"),
                "{tool} {sent:?}: {e}"
            );
            assert!(no_token(&e), "{tool}: {e}");
            assert!(!e.contains("Authorization: Bearer"), "{tool}: {e}");
            assert!(!e.contains(&fake_url), "{tool}: {e}");
        }
        let want = sent.map(|t| format!("Bearer {t}"));
        assert_eq!(fake.auth.lock().unwrap().clone(), vec![want.clone(), want]);
    }
}
