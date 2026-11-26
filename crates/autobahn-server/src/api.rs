//! HTTP server: bearer-token auth, the MCP endpoint at `/mcp`, and a JSON
//! API at `/api`. The API is read-only for the web UI, except
//! `POST /api/attempts`, which autobahn-client uses to record a worker run
//! (too large for an MCP call, with its trajectory).

use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::{StreamableHttpServerConfig, StreamableHttpService};
use serde::Deserialize;

use crate::error::{Error, Result};
use crate::mcp::{Mcp, WhoAmI};
use crate::model::{
    Actor, Attempt, Doc, DocHit, DocSummary, Event, Handoff, NewAttempt, Project, ProjectBrief,
    Task, TaskDetail, TaskState,
};
use crate::service::{DocScope, Service, TaskFilter};

/// Request body limit for `POST /api/attempts`: the largest trajectory,
/// diff and prompt the server keeps, plus room for JSON escaping.
const ATTEMPT_BODY_LIMIT: usize = 48 * 1024 * 1024;

pub struct Config {
    /// Hostnames accepted in the `Host` header on `/mcp`. Loopback names are
    /// always accepted.
    pub allowed_hosts: Vec<String>,
}

pub fn router(svc: Service, config: Config) -> Router {
    let mut hosts: Vec<String> = vec!["localhost".into(), "127.0.0.1".into(), "::1".into()];
    hosts.extend(config.allowed_hosts);
    let mcp_svc = svc.clone();
    let mcp = StreamableHttpService::new(
        move || Ok(Mcp::new(mcp_svc.clone())),
        Arc::new(LocalSessionManager::default()),
        StreamableHttpServerConfig::default().with_allowed_hosts(hosts),
    );

    let api = Router::new()
        .route("/me", get(me))
        .route("/projects", get(projects))
        .route("/projects/{key}", get(project_brief))
        .route("/tasks", get(tasks))
        .route("/tasks/{reference}", get(task))
        .route("/tasks/{reference}/handoffs", get(handoffs))
        .route(
            "/attempts",
            post(record_attempt).layer(DefaultBodyLimit::max(ATTEMPT_BODY_LIMIT)),
        )
        .route("/docs", get(docs))
        .route("/docs/read", get(read_doc))
        .route("/search", get(search))
        .route("/activity", get(activity));

    Router::new()
        .nest("/api", api)
        .nest_service("/mcp", mcp)
        .layer(middleware::from_fn_with_state(svc.clone(), authenticate))
        .route("/healthz", get(|| async { "ok" }))
        .with_state(svc)
}

/// Resolve `Authorization: Bearer <token>` to an [`Actor`] and attach it to
/// the request. Rejects the request with 401 otherwise.
async fn authenticate(
    State(svc): State<Service>,
    mut req: Request,
    next: Next,
) -> Result<Response> {
    let token = req
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .ok_or(Error::Unauthorized)?;
    let actor = svc.authenticate(token.trim()).await?;
    req.extensions_mut().insert(actor);
    Ok(next.run(req).await)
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
    limit: Option<i64>,
}

async fn search(
    State(svc): State<Service>,
    axum::Extension(a): Me,
    Query(q): Query<SearchQ>,
) -> Result<Json<Vec<DocHit>>> {
    let scope = DocScope {
        customer: q.customer,
        project: q.project,
    };
    Ok(Json(
        svc.search_knowledge(&a, &q.q, &scope, q.limit.unwrap_or(20))
            .await?,
    ))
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
        )
        .await?,
    ))
}
