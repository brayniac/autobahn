//! HTTP server: bearer-token auth, the MCP endpoint at `/mcp`, a JSON API at
//! `/api`, and the read-only web UI ([`crate::web`]) at `/`, `/p`, `/t`,
//! `/d`, `/inbox` and `/activity`. The JSON API is mostly read-only; its
//! writes are `POST /api/attempts`, to record a worker run (too large for an
//! MCP call, with its trajectory), `POST /api/projects/{key}/journal`, to
//! sync a repository's journal, the lead lease routes, the owner question
//! routes, which the web inbox's answer form posts to with an answer token,
//! and the web UI's accept and decline of a proposed task, which take only a
//! web sign-in session (AB-5906).

use std::sync::Arc;

use autobahn_types::journal::{JournalState, JournalSync, JournalSyncAck};
use autobahn_types::memory::{MemoryContext, MemorySurface};
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::mcp::{Mcp, WhoAmI};
use crate::model::{
    Actor, Attempt, Doc, DocHit, DocSummary, Event, Handoff, KnowledgeSource, NewAttempt, Project,
    ProjectBrief, Task, TaskDetail, TaskState, Workstream,
};
use crate::service::accounting::{AttemptUsage, ProjectUsage, TaskUsage, UsageByDay};
use crate::service::leads::{LeadClaim, LeadLease, LeadRelease, NewLeadClaim, NewLeadRelease};
use crate::service::questions::{AskedQuestion, NewAnswer, NewQuestion, OwnerQuestion};
use crate::service::{DocScope, MemoryContextQuery, Service, TaskFilter};

/// Request body limit for `POST /api/attempts`: the largest trajectory,
/// diff and prompt the server keeps, plus room for JSON escaping.
const ATTEMPT_BODY_LIMIT: usize = 48 * 1024 * 1024;

/// Request body limit for `POST /api/projects/{key}/journal`: the most
/// markdown one sync can carry, plus room for JSON escaping.
const JOURNAL_BODY_LIMIT: usize = 3 * autobahn_types::journal::MAX_TOTAL_BYTES;

#[derive(Default)]
pub struct Config {
    /// Hostnames accepted in the `Host` header on `/mcp`, `/metrics` and the
    /// web UI. Loopback names are
    /// always accepted.
    pub allowed_hosts: Vec<String>,
    /// Project keys left out of `/metrics` entirely.
    pub metrics_exclude_projects: Vec<String>,
    /// Project keys the web UI hides: left out of every list and feed, and
    /// answered with 404 on their own pages. `serve` defaults it to
    /// `metrics_exclude_projects`.
    pub ui_exclude_projects: Vec<String>,
    /// Optional base URL of a `researcher serve` instance. When `Some`,
    /// `/research*` routes are mounted, the `Research` nav tab is shown,
    /// and the `search_papers` and `get_paper` MCP tools proxy its paper
    /// corpus.
    pub researcher_url: Option<String>,
    /// The bearer token sent to that researcher (`serve
    /// --researcher-token-file`, AB-6235). `None`: requests carry none.
    pub researcher_token: Option<String>,
    /// Web sign-in, from `serve --config` (AB-3948). When `Some`, the
    /// sign-in routes are mounted and a session cookie authenticates
    /// wherever an answer token does, and on the web UI's accept and
    /// decline of a proposed task, which take nothing else (AB-5906). When
    /// `None`, nothing changes.
    pub web_auth: Option<Arc<crate::signin::WebAuth>>,
}

pub fn router(svc: Service, config: Config) -> Router {
    let mut hosts: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    hosts.extend(config.allowed_hosts);
    let metrics_hosts = hosts.clone();
    let mcp_svc = svc.clone();
    // search_papers and get_paper proxy the same researcher as /research.
    let research = config.researcher_url.as_deref().and_then(|u| {
        crate::web::research_client::ResearchClient::new(u)
            .map(|c| c.with_token(config.researcher_token.clone()))
            .inspect_err(|e| tracing::error!(error = %e, "paper corpus tools disabled"))
            .ok()
    });
    let mcp = StreamableHttpService::new(
        move || Ok(Mcp::new(mcp_svc.clone()).with_research(research.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_allowed_hosts(hosts),
    );

    let exclude = Arc::new(config.metrics_exclude_projects);
    let metrics_hosts = Arc::new(metrics_hosts);
    // The web accept and decline answer a task the UI hides as a missing
    // one, as its pages do.
    let ui_exclude = UiExclude(Arc::new(config.ui_exclude_projects.clone()));
    let ui = crate::web::router(
        metrics_hosts.clone(),
        config.ui_exclude_projects,
        config.researcher_url,
        config.researcher_token,
        config.web_auth.clone(),
    );
    let api = Router::new()
        .route("/me", get(me))
        .route("/projects", get(projects))
        .route("/projects/{key}", get(project_brief))
        .route("/projects/{key}/workstreams", get(workstreams))
        .route("/projects/{key}/lead/claim", post(claim_lead))
        .route("/projects/{key}/lead/renew", post(renew_lead))
        .route("/projects/{key}/lead/release", post(release_lead))
        .route(
            "/projects/{key}/journal",
            get(journal_state)
                .post(sync_journal)
                .layer(DefaultBodyLimit::max(JOURNAL_BODY_LIMIT)),
        )
        .route("/tasks", get(tasks))
        .route("/tasks/{reference}", get(task))
        .route("/tasks/{reference}/handoffs", get(handoffs))
        .route("/tasks/{reference}/questions", post(ask_owner))
        .route(
            "/tasks/{reference}/accept",
            post(web_accept_task).layer(axum::Extension(ui_exclude.clone())),
        )
        .route(
            "/tasks/{reference}/decline",
            post(web_decline_task).layer(axum::Extension(ui_exclude)),
        )
        .route("/questions/{id}", get(get_question))
        .route("/questions/{id}/answer", post(answer_question))
        .route("/questions/{id}/apply", post(apply_answer))
        .route("/questions/{id}/withdraw", post(withdraw_question))
        .route("/tasks/{reference}/usage", get(task_usage))
        .route("/projects/{key}/usage", get(project_usage))
        .route("/projects/{key}/usage/daily", get(usage_by_day))
        .route("/attempts/{id}/usage", get(attempt_usage))
        .route(
            "/attempts",
            post(record_attempt).layer(DefaultBodyLimit::max(ATTEMPT_BODY_LIMIT)),
        )
        .route("/docs", get(docs))
        .route("/docs/read", get(read_doc))
        .route("/search", get(search))
        .route("/memories/context", get(memory_context))
        .route("/activity", get(activity))
        .route("/attention", get(attention))
        .route("/lead_demand", get(lead_demand))
        .route("/stuck", get(stuck))
        .route("/clients/{id}", put(register_client))
        .route("/catchup", get(catch_up));

    // The fallback sits inside the authentication layer, so an unknown path
    // (under /api or not) answers 401 without a valid token, as it did before
    // the UI routes were merged in, and an unauthenticated caller cannot tell
    // real /api routes from missing ones.
    let auth_state = AuthState {
        svc: svc.clone(),
        web_auth: config.web_auth,
    };
    Router::new()
        .nest("/api", api)
        .nest_service("/mcp", mcp)
        .fallback(|| async { Error::NotFound("no such route".into()) })
        .layer(middleware::from_fn_with_state(auth_state, authenticate))
        .merge(ui)
        .route("/healthz", get(|| async { "ok" }))
        .route(
            "/metrics",
            get(move |State(svc): State<Service>| metrics(svc, exclude.clone())).layer(
                middleware::from_fn(move |req: Request, next: Next| {
                    let hosts = metrics_hosts.clone();
                    async move {
                        if host_allowed(req.headers(), &hosts) {
                            next.run(req).await
                        } else {
                            axum::http::StatusCode::FORBIDDEN.into_response()
                        }
                    }
                }),
            ),
        )
        .with_state(svc)
}

/// The authentication layer's state: the service, and web sign-in when
/// `serve --config` turned it on.
#[derive(Clone)]
struct AuthState {
    svc: Service,
    web_auth: Option<Arc<crate::signin::WebAuth>>,
}

/// Resolve `Authorization: Bearer <token>` to an [`Actor`] and attach it to
/// the request. With web sign-in configured, a request without that header
/// may instead carry the session cookie, which resolves to the mapped
/// user's human actor with [`Actor::answer_only`] set, so a session is
/// accepted exactly where an answer token is (AB-3948). Rejects the
/// request with 401 otherwise.
async fn authenticate(
    State(st): State<AuthState>,
    mut req: Request,
    next: Next,
) -> Result<Response> {
    let svc = &st.svc;
    let bearer = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    let actor = match bearer {
        Some(token) => svc.authenticate(token.trim()).await?,
        None => session_actor(&st, req.method().clone(), req.headers()).await?,
    };
    // The long-lived token of a role that runs jobs may call three MCP tools,
    // which `Mcp::call_tool` checks, and `/api/me`. An answer token, and a
    // web sign-in session, may call the MCP tools `Mcp::call_tool` lets it,
    // `/api/me`, and read and answer a question. The web UI's accept and
    // decline take a web sign-in session only.
    let path = req.uri().path();
    let mcp_or_me = matches!(path, "/api/me" | "/mcp" | "/mcp/");
    if intake_route(req.method(), path) {
        // Accepting or declining from the web UI (AB-5906) takes a web
        // sign-in session and nothing else: not an answer token, and not
        // an agent's, a role's or a job's token, which have accept_task
        // and update_task over MCP where their actor may use them.
        if !actor.web_session {
            return Err(Error::Forbidden(
                "accepting or declining a task here takes a web sign-in session; \
                 with a token, use accept_task or update_task"
                    .into(),
            ));
        }
    } else if !mcp_or_me {
        actor.refuse_only_mints()?;
        if !answer_token_route(req.method(), path) {
            actor.refuse_answer_only()?;
        }
    }
    req.extensions_mut().insert(actor);
    Ok(next.run(req).await)
}

/// The actor of the request's session cookie: the mapped user's human
/// actor, [`Actor::answer_only`]. Unauthorized without web sign-in, a
/// cookie, or a live session, or when the mapped user no longer exists. A
/// write (a non-GET method) must also carry the page's own `Origin`: the
/// `SameSite=Strict` cookie already keeps a cross-site page from sending
/// the session, so this is a second fence, as in bark.
async fn session_actor(
    st: &AuthState,
    method: axum::http::Method,
    headers: &axum::http::HeaderMap,
) -> Result<Actor> {
    let auth = st.web_auth.as_ref().ok_or(Error::Unauthorized)?;
    let id = auth.session_id(headers).ok_or(Error::Unauthorized)?;
    let handle = auth.sessions.actor_for(id).ok_or(Error::Unauthorized)?;
    if method != axum::http::Method::GET
        && method != axum::http::Method::HEAD
        && !auth.same_origin(headers)
    {
        return Err(Error::Forbidden("cross-origin request refused".into()));
    }
    let mut actor = st
        .svc
        .human_actor(&handle)
        .await
        .map_err(|_| Error::Unauthorized)?;
    actor.answer_only = true;
    actor.web_session = true;
    Ok(actor)
}

/// Whether `method path` is the web UI's accept or decline of a task,
/// `POST /api/tasks/{reference}/accept` or `/decline`.
fn intake_route(method: &axum::http::Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/tasks/") else {
        return false;
    };
    method == axum::http::Method::POST
        && matches!(rest.split_once('/'), Some((r, "accept" | "decline")) if !r.is_empty())
}

/// Whether an answer token may call `method path`, besides `/api/me` and
/// `/mcp`: `GET /api/questions/{id}` and `POST /api/questions/{id}/answer`.
fn answer_token_route(method: &axum::http::Method, path: &str) -> bool {
    let Some(rest) = path.strip_prefix("/api/questions/") else {
        return false;
    };
    match rest.split_once('/') {
        None => method == axum::http::Method::GET && !rest.is_empty(),
        Some((id, "answer")) => method == axum::http::Method::POST && !id.is_empty(),
        Some(_) => false,
    }
}

/// Normalise metrics exclusion entries, from `--metrics-exclude-project` and
/// AUTOBAHN_METRICS_EXCLUDE_PROJECTS: trim, upper-case, drop empty entries, and require each to be a valid project key. An entry that is not
/// a valid project key (quotes, spaces, a wrong separator) is an error. A
/// valid key that matches no project is accepted, and `serve` logs a warning
/// for it.
pub fn normalize_exclude_projects(raw: &[String]) -> std::result::Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    for entry in raw {
        let key = entry.trim().to_ascii_uppercase();
        if key.is_empty() {
            continue;
        }
        crate::service::validate_project_key(&key)
            .map_err(|e| format!("metrics exclude entry {entry:?}: {e}"))?;
        if !out.contains(&key) {
            out.push(key);
        }
    }
    Ok(out)
}

/// Whether the `Host` header (port removed) is an IP literal or one of
/// `hosts`. IP literals cannot be DNS-rebound to a browser's origin. A request
/// without a Host header is refused.
pub(crate) fn host_allowed(headers: &axum::http::HeaderMap, hosts: &[String]) -> bool {
    let Some(raw) = headers
        .get(axum::http::header::HOST)
        .and_then(|v| v.to_str().ok())
    else {
        return false;
    };
    let host = if let Some(rest) = raw.strip_prefix('[') {
        // [::1]:7400
        match rest.split_once(']') {
            Some((h, _)) => h,
            None => return false,
        }
    } else if raw.parse::<std::net::Ipv6Addr>().is_ok() {
        raw
    } else {
        raw.rsplit_once(':').map_or(raw, |(h, _)| h)
    };
    host.parse::<std::net::IpAddr>().is_ok() || hosts.iter().any(|h| h.eq_ignore_ascii_case(host))
}

/// Prometheus text exposition of attempt outcomes, reviews and usage.
/// Outside the authentication layer: anyone who can reach the port can read
/// it, if its `Host` is an IP literal, loopback or an allowed host. Projects
/// listed in `Config::metrics_exclude_projects` are left out.
async fn metrics(
    svc: Service,
    exclude: Arc<Vec<String>>,
) -> Result<([(axum::http::HeaderName, &'static str); 1], String)> {
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4; charset=utf-8",
        )],
        crate::metrics::render(&svc, &exclude).await?,
    ))
}

type Me = axum::Extension<Actor>;

async fn me(State(svc): State<Service>, axum::Extension(a): Me) -> Result<Json<WhoAmI>> {
    let customers = svc.list_customers(&a).await?;
    Ok(Json(WhoAmI {
        actor: a,
        customers,
    }))
}

#[derive(Deserialize)]
struct ProjectsQ {
    customer: Option<String>,
    #[serde(default)]
    include_inactive: bool,
}

async fn projects(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<ProjectsQ>,
) -> Result<Json<Vec<Project>>> {
    Ok(Json(
        svc.list_projects(&a, q.customer.as_deref(), q.include_inactive)
            .await?,
    ))
}

async fn project_brief(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
) -> Result<Json<ProjectBrief>> {
    Ok(Json(svc.project_brief(&a, &key).await?))
}

async fn workstreams(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
) -> Result<Json<Vec<Workstream>>> {
    Ok(Json(svc.list_workstreams(&a, &key, None).await?))
}

async fn journal_state(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
) -> Result<Json<JournalState>> {
    Ok(Json(svc.journal_state(&a, &key).await?))
}

async fn sync_journal(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
    Json(body): Json<JournalSync>,
) -> Result<Json<JournalSyncAck>> {
    Ok(Json(svc.sync_journal(&a, &key, &body).await?))
}

#[derive(Deserialize)]
struct TasksQ {
    query: Option<String>,
    customer: Option<String>,
    project: Option<String>,
    /// Comma-separated states.
    states: Option<String>,
    #[serde(default)]
    all: bool,
    #[serde(default)]
    mine: bool,
    /// Workstream slug; empty for tasks with no workstream.
    workstream: Option<String>,
    label: Option<String>,
    /// `true`: only proposed tasks; `false`: only tasks that are not;
    /// omitted: both.
    proposed: Option<bool>,
    limit: Option<i64>,
}

async fn tasks(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<TasksQ>,
) -> Result<Json<Vec<Task>>> {
    let states = match q.states.as_deref() {
        None | Some("") => vec![],
        Some(s) => s
            .split(',')
            .map(|st| {
                serde_json::from_value::<TaskState>(serde_json::Value::String(
                    st.trim().to_string(),
                ))
                .map_err(|_| Error::Invalid(format!("unknown state {st:?}")))
            })
            .collect::<Result<_>>()?,
    };
    let f = TaskFilter {
        query: q.query,
        customer: q.customer,
        project: q.project,
        states,
        open_only: !q.all,
        mine: q.mine,
        workstream: q.workstream,
        label: q.label,
        proposed: q.proposed,
        limit: q.limit,
    };
    Ok(Json(svc.search_tasks(&a, &f).await?))
}

async fn task(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(reference): Path<String>,
) -> Result<Json<TaskDetail>> {
    Ok(Json(svc.get_task(&a, &reference).await?))
}

#[derive(Deserialize)]
struct LimitQ {
    limit: Option<i64>,
}

async fn handoffs(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(reference): Path<String>,
    Query(q): Query<LimitQ>,
) -> Result<Json<Vec<Handoff>>> {
    Ok(Json(
        svc.list_handoffs(&a, &reference, q.limit.unwrap_or(10))
            .await?,
    ))
}

async fn task_usage(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(reference): Path<String>,
) -> Result<Json<TaskUsage>> {
    Ok(Json(svc.task_usage(&a, &reference).await?))
}

async fn project_usage(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
) -> Result<Json<ProjectUsage>> {
    Ok(Json(svc.project_usage(&a, &key).await?))
}

#[derive(Deserialize)]
struct DaysQ {
    from: Option<String>,
    to: Option<String>,
}

async fn usage_by_day(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
    Query(q): Query<DaysQ>,
) -> Result<Json<UsageByDay>> {
    Ok(Json(
        svc.usage_by_day(&a, &key, q.from.as_deref(), q.to.as_deref())
            .await?,
    ))
}

#[derive(Deserialize)]
struct TurnsQ {
    #[serde(default)]
    turns: bool,
}

async fn attempt_usage(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
    Query(q): Query<TurnsQ>,
) -> Result<Json<AttemptUsage>> {
    Ok(Json(svc.attempt_usage(&a, &id, q.turns).await?))
}

async fn claim_lead(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
    Json(body): Json<NewLeadClaim>,
) -> Result<Json<LeadClaim>> {
    Ok(Json(svc.claim_lead(&a, &key, &body).await?))
}

#[derive(Deserialize)]
struct RenewLeadBody {
    #[serde(default)]
    scope: Option<String>,
    session: String,
}

async fn renew_lead(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
    Json(body): Json<RenewLeadBody>,
) -> Result<Json<LeadLease>> {
    Ok(Json(
        svc.renew_lead(&a, &key, body.scope.as_deref(), &body.session)
            .await?,
    ))
}

async fn release_lead(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(key): Path<String>,
    Json(body): Json<NewLeadRelease>,
) -> Result<Json<LeadRelease>> {
    Ok(Json(svc.release_lead(&a, &key, &body).await?))
}

async fn ask_owner(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(reference): Path<String>,
    Json(body): Json<NewQuestion>,
) -> Result<Json<AskedQuestion>> {
    Ok(Json(svc.ask_owner(&a, &reference, &body).await?))
}

/// The question id in a path: "AB-12#q1", sent with `#` as `%23`.
async fn get_question(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
) -> Result<Json<OwnerQuestion>> {
    Ok(Json(svc.get_question(&a, &id).await?))
}

async fn answer_question(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
    Json(body): Json<NewAnswer>,
) -> Result<Json<OwnerQuestion>> {
    Ok(Json(svc.answer_question(&a, &id, &body).await?))
}

/// `POST /api/tasks/{reference}/accept`: the web UI's Accept (AB-5906).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebAcceptBody {
    /// The task's updated_at as the page showed it (RFC 3339).
    updated_at: String,
    #[serde(default)]
    state: Option<TaskState>,
    #[serde(default)]
    priority: Option<i64>,
}

/// `POST /api/tasks/{reference}/decline`: the web UI's Decline (AB-5906).
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WebDeclineBody {
    updated_at: String,
    /// One line on why, recorded as a progress note.
    reason: String,
}

/// What the web UI's accept and decline answer: the task as it is now.
/// On a refusal because the task changed since the page read it (409),
/// the body is `{"error": ..., "task": ...}`, so the page can show the
/// current task.
#[derive(serde::Serialize)]
struct IntakeTask {
    reference: String,
    title: String,
    state: String,
    priority: i64,
    proposed: bool,
    #[serde(serialize_with = "crate::model::ts::ser")]
    updated_at: i64,
    /// The body's first characters.
    excerpt: String,
    /// Whether it carries the research-flag label, which the web UI's
    /// accept and decline refuse: a lead answers a flag.
    research_flag: bool,
}

impl From<Task> for IntakeTask {
    fn from(t: Task) -> Self {
        IntakeTask {
            excerpt: t.body.trim().chars().take(300).collect(),
            research_flag: t
                .labels
                .iter()
                .any(|l| l == crate::service::RESEARCH_FLAG_LABEL),
            reference: t.reference,
            title: t.title,
            state: t.state,
            priority: t.priority,
            proposed: t.proposed,
            updated_at: t.updated_at,
        }
    }
}

/// The answer to a web accept or decline: the task, or the error, with the
/// current task on a conflict.
async fn intake_answer(svc: &Service, a: &Actor, reference: &str, r: Result<Task>) -> Response {
    match r {
        Ok(t) => Json(IntakeTask::from(t)).into_response(),
        Err(Error::Conflict(msg)) => {
            let current = svc
                .get_task(a, reference)
                .await
                .ok()
                .map(|d| IntakeTask::from(d.task));
            (
                axum::http::StatusCode::CONFLICT,
                Json(serde_json::json!({ "error": msg, "task": current })),
            )
                .into_response()
        }
        Err(e) => e.into_response(),
    }
}

/// The project keys the web UI hides, as configured
/// (`Config::ui_exclude_projects`).
#[derive(Clone)]
struct UiExclude(Arc<Vec<String>>);

/// The web UI's own checks on an accept or decline: the hidden projects,
/// expanded with their aliases and merged projects as the UI's pages do.
async fn web_intake(svc: &Service, exclude: &UiExclude) -> Result<crate::service::WebIntake> {
    Ok(crate::service::WebIntake {
        hidden: crate::web::hidden_keys(svc, &exclude.0).await?,
    })
}

/// The same `Service::accept_task` as the MCP tool, so the gate, the
/// `updated_at` check and the `task_accepted` event are one; with the web
/// UI's own checks ([`crate::service::WebIntake`]).
async fn web_accept_task(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    axum::Extension(exclude): axum::Extension<UiExclude>,
    Path(reference): Path<String>,
    Json(body): Json<WebAcceptBody>,
) -> Response {
    let web = match web_intake(&svc, &exclude).await {
        Ok(w) => w,
        Err(e) => return e.into_response(),
    };
    let r = svc
        .accept_task_checked(
            &a,
            &reference,
            &body.updated_at,
            body.state,
            body.priority,
            Some(&web),
        )
        .await;
    intake_answer(&svc, &a, &reference, r).await
}

/// The same `Service::update_task` as the MCP tool, with state canceled:
/// a decline, its reason recorded as the progress note a lead writes
/// before declining ([`crate::service::TaskPatch::decline`]).
async fn web_decline_task(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    axum::Extension(exclude): axum::Extension<UiExclude>,
    Path(reference): Path<String>,
    Json(body): Json<WebDeclineBody>,
) -> Response {
    let web = match web_intake(&svc, &exclude).await {
        Ok(w) => w,
        Err(e) => return e.into_response(),
    };
    let patch = crate::service::TaskPatch::decline(&body.updated_at, &body.reason, web);
    let r = svc.update_task(&a, &reference, patch).await;
    intake_answer(&svc, &a, &reference, r).await
}

#[derive(Deserialize)]
struct ApplyAnswerBody {
    note: String,
    #[serde(default)]
    client: Option<String>,
}

async fn apply_answer(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
    Json(body): Json<ApplyAnswerBody>,
) -> Result<Json<OwnerQuestion>> {
    Ok(Json(
        svc.apply_answer(&a, &id, &body.note, body.client.as_deref())
            .await?,
    ))
}

#[derive(Deserialize)]
struct WithdrawBody {
    reason: String,
}

async fn withdraw_question(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
    Json(body): Json<WithdrawBody>,
) -> Result<Json<OwnerQuestion>> {
    Ok(Json(svc.withdraw_question(&a, &id, &body.reason).await?))
}

async fn record_attempt(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Json(body): Json<NewAttempt>,
) -> Result<Json<Attempt>> {
    Ok(Json(svc.record_attempt(&a, &body).await?))
}

#[derive(Deserialize)]
struct ScopeQ {
    customer: Option<String>,
    project: Option<String>,
}

async fn docs(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<ScopeQ>,
) -> Result<Json<Vec<DocSummary>>> {
    Ok(Json(
        svc.list_docs(
            &a,
            &DocScope {
                customer: q.customer,
                project: q.project,
            },
        )
        .await?,
    ))
}

#[derive(Deserialize)]
struct ReadDocQ {
    customer: Option<String>,
    project: Option<String>,
    path: String,
    version: Option<i64>,
}

async fn read_doc(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<ReadDocQ>,
) -> Result<Json<Doc>> {
    let scope = DocScope {
        customer: q.customer,
        project: q.project,
    };
    Ok(Json(svc.read_doc(&a, &scope, &q.path, q.version).await?))
}

#[derive(Deserialize)]
struct SearchQ {
    q: String,
    customer: Option<String>,
    project: Option<String>,
    /// Comma-separated sources (`doc`, `handoff`, `review`, `journal`,
    /// `memory`). Default all.
    sources: Option<String>,
    limit: Option<i64>,
}

async fn search(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<SearchQ>,
) -> Result<Json<Vec<DocHit>>> {
    let sources = match q.sources.as_deref() {
        None | Some("") => vec![],
        Some(s) => s
            .split(',')
            .map(|src| {
                serde_json::from_value::<KnowledgeSource>(serde_json::Value::String(
                    src.trim().to_string(),
                ))
                .map_err(|_| Error::Invalid(format!("unknown source {src:?}")))
            })
            .collect::<Result<_>>()?,
    };
    let scope = DocScope {
        customer: q.customer,
        project: q.project,
    };
    Ok(Json(
        svc.search_knowledge_sources(&a, &q.q, &scope, &sources, q.limit.unwrap_or(20))
            .await?,
    ))
}

#[derive(Deserialize)]
struct MemoryContextQ {
    surface: MemorySurface,
    task: Option<String>,
    project: Option<String>,
    repo: Option<String>,
    max_bytes: Option<i64>,
    max_items: Option<i64>,
}

/// The memories to deliver on a surface (docs/memory.md Section 6).
async fn memory_context(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<MemoryContextQ>,
) -> Result<Json<MemoryContext>> {
    let q = MemoryContextQuery {
        surface: q.surface,
        task: q.task,
        project: q.project,
        repo: q.repo,
        max_bytes: q.max_bytes,
        max_items: q.max_items,
    };
    Ok(Json(svc.memory_context(&a, &q).await?))
}

#[derive(Deserialize)]
struct ActivityQ {
    customer: Option<String>,
    project: Option<String>,
    limit: Option<i64>,
}

async fn activity(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<ActivityQ>,
) -> Result<Json<Vec<Event>>> {
    Ok(Json(
        svc.recent_activity(
            &a,
            q.customer.as_deref(),
            q.project.as_deref(),
            q.limit.unwrap_or(50),
            false,
        )
        .await?,
    ))
}

#[derive(Deserialize)]
struct AttentionQ {
    project: Option<String>,
}

async fn attention(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<AttentionQ>,
) -> Result<Json<Vec<crate::service::AttentionItem>>> {
    Ok(Json(svc.attention(&a, q.project.as_deref()).await?))
}

#[derive(Deserialize)]
struct StuckQ {
    project: Option<String>,
    #[serde(default)]
    include_cleared: bool,
}

async fn stuck(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<StuckQ>,
) -> Result<Json<crate::service::stuck::StuckReport>> {
    Ok(Json(
        svc.stuck_report(&a, q.project.as_deref(), q.include_cleared)
            .await?,
    ))
}

#[derive(Deserialize)]
struct LeadDemandQ {
    project: String,
    client: Option<String>,
    #[serde(default)]
    research_inbox: bool,
    ready_aged_minutes: Option<u32>,
    /// Comma-separated `<experiment id>@<RFC 3339 time>`.
    finished: Option<String>,
}

async fn lead_demand(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<LeadDemandQ>,
) -> Result<Json<crate::service::lead_demand::LeadDemand>> {
    let query = crate::service::lead_demand::LeadDemandQuery {
        client: q.client,
        research_inbox: q.research_inbox,
        ready_aged_minutes: q.ready_aged_minutes,
        finished_experiments: match q.finished.as_deref() {
            Some(f) => crate::service::lead_demand::parse_finished(f)?,
            None => Vec::new(),
        },
    };
    Ok(Json(svc.lead_demand(&a, &q.project, &query).await?))
}

#[derive(Deserialize)]
struct CatchUpQ {
    /// RFC 3339.
    since: Option<String>,
    /// Event id; only events above it.
    after_event: Option<i64>,
    /// Comma-separated project keys.
    projects: Option<String>,
    limit: Option<i64>,
}

async fn catch_up(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<CatchUpQ>,
) -> Result<Json<crate::service::CatchUp>> {
    let since = q
        .since
        .as_deref()
        .map(crate::mcp::parse_since)
        .transpose()
        .map_err(Error::Invalid)?;
    let projects = q
        .projects
        .iter()
        .flat_map(|s| s.split(','))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let query = crate::service::CatchUpQuery {
        since,
        after_event: q.after_event,
        projects,
        limit: q.limit,
    };
    Ok(Json(svc.catch_up(&a, &query).await?))
}

async fn register_client(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Path(id): Path<String>,
    Json(body): Json<crate::service::clients::NewClientRegistration>,
) -> Result<Json<crate::service::clients::ClientInfo>> {
    Ok(Json(svc.register_client(&a, &id, &body).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{HeaderMap, HeaderValue};

    #[test]
    fn host_allowed_refuses_a_request_without_host() {
        assert!(!host_allowed(&HeaderMap::new(), &[]));
        assert!(!host_allowed(&HeaderMap::new(), &["autobahn".to_string()]));
        let mut h = HeaderMap::new();
        h.insert("host", HeaderValue::from_static("127.0.0.1:7400"));
        assert!(host_allowed(&h, &[]));
    }
}
