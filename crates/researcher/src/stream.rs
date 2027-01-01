//! The paper metadata stream: `researcher serve` answers
//! `GET /stream?after=<seq>&limit=<n>` from its database, and
//! `researcher fetch --from <URL>` pulls that stream into another database.
//!
//! A response body is JSON lines. Each line but the last is
//! `{"paper": {...}}`: every `papers` column, `seq` included, and the
//! paper's categories, in `seq` order from the first `seq` greater than
//! `after`. The last line is
//! `{"end": {"last": <seq>, "more": <bool>, "head": <seq>, "producer": <id>}}`:
//! the last `seq` sent (`after` itself when the page is empty), whether
//! rows with a greater `seq` remain, the producer's sequence counter (the
//! largest `seq` it has assigned), and the producer's random id from
//! `papers_seq`. A body without that line was cut off, and the consumer
//! applies none of it.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::ffi::c_int;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::api::{self, ApiRoute, JsonResponse};
use crate::db::{Db, SCHEMA_VERSION};
use crate::fetch_write::FetchWriter;
use crate::fulltext::FullText;
use crate::portal::{self, Portal};
use crate::write::{Counts, StreamCategory, StreamCursor, StreamRow, Target};

/// Default `serve --listen` address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8095";
/// Rows per page when the request names no `limit`.
pub const DEFAULT_LIMIT: u64 = 1000;
/// The largest `limit` the server honours; a larger one is reduced to it.
pub const MAX_LIMIT: u64 = 10_000;
/// Threads answering requests, each with its own read-only connection.
const SERVE_THREADS: usize = 8;
/// Maximum concurrent heavy portal/API queries; leaves at least four of the
/// eight worker threads free for `/stream` and `/api/v1/health`.
const MAX_HEAVY_QUERIES: usize = 4;
/// Default SQLite `busy_timeout` for `/stream` and baseline worker connections.
const STREAM_BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// Shorter SQLite `busy_timeout` during API/portal queries so WAL contention
/// surfaces `503 busy` before the upstream HTTP client times out.
const API_BUSY_TIMEOUT: Duration = Duration::from_secs(5);
/// SQLite `progress_handler` deadline for `/api/v1/overview`, `/api/v1/papers`,
/// and the corresponding standalone HTML pages.
const OVERVIEW_PAPERS_TIMEOUT: Duration = Duration::from_millis(9_000);
/// SQLite `progress_handler` deadline for `/api/v1/day/*`, `/api/v1/papers/*`,
/// `/api/v1/runs`, `/api/v1/digest`, `/api/v1/feedback`, and `/day/*`.
const SHORT_API_TIMEOUT: Duration = Duration::from_millis(4_500);
/// SQLite VM opcodes between `progress_handler` deadline checks.
const PROGRESS_HANDLER_STEPS: c_int = 10_000;

#[derive(Debug, Clone, Copy)]
struct RequestLimits {
    heavy_limit: usize,
    overview_papers_timeout: Duration,
    short_timeout: Duration,
    api_busy_timeout: Duration,
    progress_steps: c_int,
}

impl Default for RequestLimits {
    fn default() -> Self {
        Self {
            heavy_limit: MAX_HEAVY_QUERIES,
            overview_papers_timeout: OVERVIEW_PAPERS_TIMEOUT,
            short_timeout: SHORT_API_TIMEOUT,
            api_busy_timeout: API_BUSY_TIMEOUT,
            progress_steps: PROGRESS_HANDLER_STEPS,
        }
    }
}

/// Bounded in-flight counter gating heavy portal/API queries.
struct HeavySlots {
    in_flight: AtomicUsize,
    limit: usize,
}

struct HeavySlotGuard<'a> {
    slots: &'a HeavySlots,
}

impl HeavySlots {
    fn new(limit: usize) -> Self {
        Self {
            in_flight: AtomicUsize::new(0),
            limit,
        }
    }

    fn try_acquire(&self) -> Option<HeavySlotGuard<'_>> {
        let mut cur = self.in_flight.load(Ordering::Acquire);
        loop {
            if cur >= self.limit {
                return None;
            }
            match self.in_flight.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(HeavySlotGuard { slots: self }),
                Err(actual) => cur = actual,
            }
        }
    }
}

impl Drop for HeavySlotGuard<'_> {
    fn drop(&mut self) {
        self.slots.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
const TEST_PANIC_PATH: &str = "/test-panic";
#[cfg(test)]
const TEST_BUSY_TIMEOUT_PATH: &str = "/test-busy-timeout";
#[cfg(test)]
const TEST_HOLD_HEAVY_PATH: &str = "/test-hold-heavy";

#[cfg(test)]
static TEST_PANIC_ARMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
#[cfg(test)]
static TEST_HOLD_BARRIER: std::sync::Mutex<Option<Arc<(std::sync::Barrier, std::sync::Barrier)>>> =
    std::sync::Mutex::new(None);

/// Arm the test-only panic route in `respond` until the guard drops.
#[cfg(test)]
struct TestPanicGuard;

#[cfg(test)]
impl TestPanicGuard {
    fn arm() -> Self {
        TEST_PANIC_ARMED.store(true, Ordering::SeqCst);
        Self
    }
}

#[cfg(test)]
impl Drop for TestPanicGuard {
    fn drop(&mut self) {
        TEST_PANIC_ARMED.store(false, Ordering::SeqCst);
    }
}

/// One `papers` row and its categories. The column list here is the one
/// both `serve` and `fetch --from` use: `SELECT_PAPERS` reads these
/// columns in this order and `apply_page` writes them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Paper {
    pub id: String,
    pub datestamp: String,
    pub submitted: Option<String>,
    pub latest_version: Option<String>,
    pub latest_posted: Option<String>,
    pub primary_category: Option<String>,
    pub title: Option<String>,
    pub authors: Option<String>,
    #[serde(rename = "abstract")]
    pub abstract_text: Option<String>,
    pub comments: Option<String>,
    pub license: Option<String>,
    pub deleted: i64,
    pub harvested_at: String,
    /// The producer's `seq`. The consumer stores its own.
    pub seq: i64,
    pub categories: Vec<Category>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Category {
    pub category: String,
    pub is_primary: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct End {
    /// The last `seq` in the page, or `after` if the page is empty.
    pub last: i64,
    /// Whether rows with a `seq` greater than `last` remain.
    pub more: bool,
    /// The producer's sequence counter when the page was read.
    pub head: i64,
    /// The producer database's id (`papers_seq.producer`).
    pub producer: String,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Line {
    Paper(Box<Paper>),
    End(End),
}

const SELECT_PAPERS: &str = "SELECT id, datestamp, submitted, latest_version, latest_posted,
        primary_category, title, authors, abstract, comments, license, deleted,
        harvested_at, seq
     FROM papers WHERE seq > ?1 ORDER BY seq LIMIT ?2";

/// Read up to `limit` rows after `after`, in one read transaction so the
/// papers and their categories come from one snapshot.
pub fn read_page(conn: &Connection, after: i64, limit: u64) -> Result<(Vec<Paper>, End)> {
    let limit = limit.clamp(1, MAX_LIMIT);
    let tx = conn.unchecked_transaction()?;
    let mut papers = {
        let mut stmt = tx.prepare_cached(SELECT_PAPERS)?;
        stmt.query_map(params![after, limit as i64 + 1], |r| {
            Ok(Paper {
                id: r.get(0)?,
                datestamp: r.get(1)?,
                submitted: r.get(2)?,
                latest_version: r.get(3)?,
                latest_posted: r.get(4)?,
                primary_category: r.get(5)?,
                title: r.get(6)?,
                authors: r.get(7)?,
                abstract_text: r.get(8)?,
                comments: r.get(9)?,
                license: r.get(10)?,
                deleted: r.get(11)?,
                harvested_at: r.get(12)?,
                seq: r.get(13)?,
                categories: Vec::new(),
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let more = papers.len() as u64 > limit;
    papers.truncate(limit as usize);
    {
        let mut cats = tx.prepare_cached(
            "SELECT category, is_primary FROM paper_categories WHERE paper_id = ?1 ORDER BY category",
        )?;
        for p in &mut papers {
            p.categories = cats
                .query_map(params![p.id], |r| {
                    Ok(Category {
                        category: r.get(0)?,
                        is_primary: r.get(1)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
        }
    }
    let (head, producer): (i64, String) =
        tx.query_row("SELECT value, producer FROM papers_seq", [], |r| {
            Ok((r.get(0)?, r.get(1)?))
        })?;
    tx.finish()?;
    let last = papers.last().map_or(after, |p| p.seq);
    Ok((
        papers,
        End {
            last,
            more,
            head,
            producer,
        },
    ))
}

/// Encode a page as the JSON lines of a `/stream` response body.
pub fn encode_page(papers: Vec<Paper>, end: End) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for p in papers {
        serde_json::to_writer(&mut out, &Line::Paper(Box::new(p)))?;
        out.push(b'\n');
    }
    serde_json::to_writer(&mut out, &Line::End(end))?;
    out.push(b'\n');
    Ok(out)
}

/// Parse a `/stream` response body. Fails if the end line is missing or is
/// not the last line, or if a line does not parse.
pub fn decode_page(body: &str) -> Result<(Vec<Paper>, End)> {
    let mut papers = Vec::new();
    let mut end = None;
    for (n, line) in body.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        if end.is_some() {
            bail!("line {}: data after the end line", n + 1);
        }
        match serde_json::from_str(line).with_context(|| format!("line {}", n + 1))? {
            Line::Paper(p) => papers.push(*p),
            Line::End(e) => end = Some(e),
        }
    }
    let end = end.context("the response has no end line; it was cut off")?;
    Ok((papers, end))
}

/// Open `path` read-only for `serve`. The database must already be at this
/// binary's schema version; `serve` does not migrate it.
pub fn open_read_only(path: &Path) -> Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("opening {} read-only", path.display()))?;
    conn.busy_timeout(STREAM_BUSY_TIMEOUT)?;
    let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != SCHEMA_VERSION {
        bail!(
            "{} has schema version {version}, not {SCHEMA_VERSION}; serve does not migrate, \
             so run another command on it first (fetch, for example)",
            path.display()
        );
    }
    Ok(conn)
}

/// The query of a `/stream` request.
#[derive(Debug, PartialEq)]
pub struct StreamQuery {
    pub after: i64,
    pub limit: u64,
}

/// Parse the query string of a `/stream` request. `after` defaults to 0,
/// `limit` to `DEFAULT_LIMIT`, and a `limit` over `MAX_LIMIT` is reduced
/// to it.
pub fn parse_query(query: &str) -> Result<StreamQuery> {
    let mut q = StreamQuery {
        after: 0,
        limit: DEFAULT_LIMIT,
    };
    for pair in query.split('&').filter(|p| !p.is_empty()) {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        match k {
            "after" => {
                q.after = v
                    .parse()
                    .ok()
                    .filter(|a| *a >= 0)
                    .with_context(|| format!("after must be a whole number: {v:?}"))?
            }
            "limit" => {
                q.limit = v
                    .parse()
                    .ok()
                    .filter(|l| *l >= 1)
                    .with_context(|| format!("limit must be a whole number from 1: {v:?}"))?
            }
            _ => bail!("unknown parameter {k:?}"),
        }
    }
    q.limit = q.limit.min(MAX_LIMIT);
    Ok(q)
}

/// A running `serve`: answers requests until the process exits.
pub struct Server {
    http: Arc<tiny_http::Server>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl Server {
    /// Listen on `addr` and answer `/stream` from the database at
    /// `db_path`, opened read-only once per worker thread. The progress
    /// pages and `/papers` answer 404.
    pub fn start(db_path: &Path, addr: &str) -> Result<Self> {
        Self::start_with(db_path, addr, None)
    }

    /// As [`Server::start`], and with `portal`, also answer the progress
    /// pages (`/`, `/days`, `/day/<date>`; see [`crate::portal`]), `/papers`
    /// ([`crate::papers`]), and the read-only JSON API (`/api/v1/*`; see
    /// [`crate::api`]).
    pub fn start_with(db_path: &Path, addr: &str, portal: Option<Portal>) -> Result<Self> {
        Self::start_full(db_path, addr, portal, None)
    }

    /// As [`Server::start_with`], and with `text`, also fetch and extract
    /// papers for `/api/v1/papers/<id>/text` ([`crate::fulltext`]). Without
    /// it that route answers `503 no_mirror`.
    pub fn start_full(
        db_path: &Path,
        addr: &str,
        portal: Option<Portal>,
        text: Option<FullText>,
    ) -> Result<Self> {
        Self::start_with_token(db_path, addr, portal, text, None)
    }

    /// As [`Server::start_full`], and with `api_token`, every `/api/v1/*`
    /// route but `/api/v1/health` answers `401 unauthorized` unless the
    /// request carries `Authorization: Bearer <api_token>`. Without it the
    /// API is open to anyone who can reach `addr`. `/stream` and the HTML
    /// pages are not covered.
    pub fn start_with_token(
        db_path: &Path,
        addr: &str,
        portal: Option<Portal>,
        text: Option<FullText>,
        api_token: Option<String>,
    ) -> Result<Self> {
        Self::start_with_limits(
            db_path,
            addr,
            portal,
            text,
            api_token,
            RequestLimits::default(),
        )
    }

    fn start_with_limits(
        db_path: &Path,
        addr: &str,
        portal: Option<Portal>,
        text: Option<FullText>,
        api_token: Option<String>,
        limits: RequestLimits,
    ) -> Result<Self> {
        // Fail at start, not on the first request, if the database is unusable.
        drop(open_read_only(db_path)?);
        let http = Arc::new(
            tiny_http::Server::http(addr)
                .map_err(|e| anyhow::anyhow!("listening on {addr}: {e}"))?,
        );
        let portal = Arc::new(portal);
        let text = Arc::new(text);
        let api_token = Arc::new(api_token);
        let slots = Arc::new(HeavySlots::new(limits.heavy_limit));
        let mut threads = Vec::new();
        for _ in 0..SERVE_THREADS {
            let mut db = Db::from_read_only(open_read_only(db_path)?);
            let http = Arc::clone(&http);
            let portal = Arc::clone(&portal);
            let text = Arc::clone(&text);
            let api_token = Arc::clone(&api_token);
            let slots = Arc::clone(&slots);
            threads.push(std::thread::spawn(move || {
                for request in http.incoming_requests() {
                    // A panic while answering ends this request only: the
                    // request is dropped, which sends a 500 if nothing was
                    // sent, and the thread takes the next one. Without
                    // this, each panic would end one of the SERVE_THREADS
                    // workers for good while the process stayed up.
                    let url = request.url().to_string();
                    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        respond(
                            &mut db,
                            portal.as_ref().as_ref(),
                            text.as_ref().as_ref(),
                            api_token.as_deref(),
                            &slots,
                            limits,
                            request,
                        )
                    }));
                    // Unconditionally clear the SQLite progress_handler and
                    // restore the 30 s busy_timeout after catch_unwind returns
                    // so a panic never poisons subsequent requests on this thread.
                    reset_db_limits(&mut db);
                    if answered.is_err() {
                        warn!("GET {url}: panicked while answering; the worker carries on");
                    }
                }
            }));
        }
        Ok(Self { http, threads })
    }

    /// The address the server listens on (useful with port 0).
    pub fn addr(&self) -> std::net::SocketAddr {
        self.http
            .server_addr()
            .to_ip()
            .expect("serve listens on an IP address")
    }

    /// Block until the worker threads end (they do not, unless `stop` is
    /// called from another thread).
    pub fn join(self) {
        for t in self.threads {
            let _ = t.join();
        }
    }

    /// Stop accepting requests and end the worker threads.
    pub fn stop(self) {
        self.http.unblock();
        for _ in 1..self.threads.len() {
            self.http.unblock();
        }
        self.join();
    }
}

fn apply_query_limits(
    db: &mut Db,
    timeout: Duration,
    busy_timeout: Duration,
    progress_steps: c_int,
) {
    let deadline = Instant::now() + timeout;
    if let Err(e) = db
        .conn
        .progress_handler(progress_steps, Some(move || Instant::now() >= deadline))
    {
        warn!("setting request progress_handler: {e}");
    }
    if let Err(e) = db.conn.busy_timeout(busy_timeout) {
        warn!("setting request busy_timeout: {e}");
    }
}

fn reset_db_limits(db: &mut Db) {
    if let Err(e) = db.conn.progress_handler(0, None::<fn() -> bool>) {
        warn!("clearing progress_handler: {e}");
    }
    if let Err(e) = db.conn.busy_timeout(STREAM_BUSY_TIMEOUT) {
        warn!("restoring busy_timeout: {e}");
    }
}

fn send_json(
    request: tiny_http::Request,
    url: &str,
    started: Instant,
    resp: JsonResponse,
) -> std::io::Result<()> {
    info!(
        "GET {url}: {}, {} bytes, {:.3} s",
        resp.status,
        resp.body.len(),
        started.elapsed().as_secs_f64()
    );
    let ct = tiny_http::Header::from_bytes(
        &b"Content-Type"[..],
        &b"application/json; charset=utf-8"[..],
    )
    .expect("static header is valid");
    let mut http_resp = tiny_http::Response::from_data(resp.body)
        .with_status_code(resp.status)
        .with_header(ct);
    if let Some(secs) = resp.retry_after {
        let retry = tiny_http::Header::from_bytes(&b"Retry-After"[..], secs.to_string().as_bytes())
            .expect("numeric Retry-After header is valid");
        http_resp = http_resp.with_header(retry);
    }
    if resp.status == 401 {
        let auth = tiny_http::Header::from_bytes(&b"WWW-Authenticate"[..], &b"Bearer"[..])
            .expect("static header is valid");
        http_resp = http_resp.with_header(auth);
    }
    request.respond(http_resp)
}

fn send_html(
    request: tiny_http::Request,
    url: &str,
    started: Instant,
    page: portal::Page,
    retry_after: Option<u32>,
) -> std::io::Result<()> {
    info!(
        "GET {url}: {}, {} bytes, {:.3} s",
        page.status,
        page.html.len(),
        started.elapsed().as_secs_f64()
    );
    let ct = tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
        .expect("static header is valid");
    let mut http_resp = tiny_http::Response::from_data(page.html)
        .with_status_code(page.status)
        .with_header(ct);
    if let Some(secs) = retry_after {
        let retry = tiny_http::Header::from_bytes(&b"Retry-After"[..], secs.to_string().as_bytes())
            .expect("numeric Retry-After header is valid");
        http_resp = http_resp.with_header(retry);
    }
    request.respond(http_resp)
}

fn respond(
    db: &mut Db,
    portal: Option<&Portal>,
    text_cfg: Option<&FullText>,
    api_token: Option<&str>,
    slots: &HeavySlots,
    limits: RequestLimits,
    request: tiny_http::Request,
) {
    let started = Instant::now();
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    #[cfg(test)]
    if path == TEST_PANIC_PATH && TEST_PANIC_ARMED.load(Ordering::SeqCst) {
        // Install an expired progress_handler and a 1 ms busy_timeout right
        // before panicking to verify that the worker loop clears both after
        // catch_unwind returns.
        let _ = db.conn.progress_handler(1, Some(|| true));
        let _ = db.conn.busy_timeout(Duration::from_millis(1));
        panic!("test hook armed: panicking while answering {url}");
    }
    #[cfg(test)]
    if path == TEST_BUSY_TIMEOUT_PATH {
        let ms: i64 = db
            .conn
            .pragma_query_value(None, "busy_timeout", |r| r.get(0))
            .unwrap_or(-1);
        let _ = request.respond(tiny_http::Response::from_string(format!("{ms}\n")));
        return;
    }
    #[cfg(test)]
    if path == TEST_HOLD_HEAVY_PATH {
        let Some(_guard) = slots.try_acquire() else {
            let _ = send_json(
                request,
                &url,
                started,
                api::busy("too many concurrent portal queries; retry shortly"),
            );
            return;
        };
        let barriers = TEST_HOLD_BARRIER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(barriers) = barriers {
            barriers.0.wait();
            barriers.1.wait();
        }
        let _ = request.respond(tiny_http::Response::from_string("ok\n"));
        return;
    }
    let text = |code: u16, msg: String| {
        tiny_http::Response::from_string(msg + "\n").with_status_code(code)
    };
    let is_api = portal.is_some() && api::is_api_v1_path(path);
    // Checked before the method, so a request without the token learns
    // nothing about the routes but health.
    let result = if is_api
        && path != "/api/v1/health"
        && api_token.is_some_and(|t| !bearer_matches(&request, t))
    {
        send_json(request, &url, started, api::unauthorized())
    } else if *request.method() != tiny_http::Method::Get {
        if is_api {
            send_json(request, &url, started, api::method_not_allowed())
        } else {
            request.respond(text(405, "only GET is supported".into()))
        }
    } else if let Some((p, api_route)) = portal.and_then(|p| api::classify(path).map(|r| (p, r))) {
        match api_route {
            ApiRoute::Health => {
                let resp = api::handle(db, p, text_cfg, api_route, path, query);
                send_json(request, &url, started, resp)
            }
            ApiRoute::Unknown => send_json(request, &url, started, api::unknown_route(path)),
            // Light reads of a few rows and one file; the one fetch at a
            // time is limited by its own lock, not a heavy slot.
            ApiRoute::PaperText(_) => {
                apply_query_limits(
                    db,
                    limits.short_timeout,
                    limits.api_busy_timeout,
                    limits.progress_steps,
                );
                let resp = api::handle(db, p, text_cfg, api_route, path, query);
                send_json(request, &url, started, resp)
            }
            ApiRoute::Overview
            | ApiRoute::Papers
            | ApiRoute::PaperSearch
            | ApiRoute::Day(_)
            | ApiRoute::PaperDetail(_)
            | ApiRoute::Runs
            | ApiRoute::Digest
            | ApiRoute::Feedback => {
                let Some(_slot) = slots.try_acquire() else {
                    let resp = api::busy("too many concurrent portal queries; retry shortly");
                    let _ = send_json(request, &url, started, resp);
                    return;
                };
                let timeout = match api_route {
                    ApiRoute::Day(_)
                    | ApiRoute::PaperDetail(_)
                    | ApiRoute::Runs
                    | ApiRoute::Digest
                    | ApiRoute::Feedback => limits.short_timeout,
                    ApiRoute::Overview | ApiRoute::Papers | ApiRoute::PaperSearch => {
                        limits.overview_papers_timeout
                    }
                    ApiRoute::Health | ApiRoute::Unknown | ApiRoute::PaperText(_) => {
                        unreachable!()
                    }
                };
                apply_query_limits(db, timeout, limits.api_busy_timeout, limits.progress_steps);
                let resp = api::handle(db, p, text_cfg, api_route, path, query);
                send_json(request, &url, started, resp)
            }
        }
    } else if let Some(p) = portal.filter(|_| portal::is_portal_path(path)) {
        let Some(_slot) = slots.try_acquire() else {
            let page = portal::error_page_response(
                503,
                "too many concurrent portal queries; retry shortly",
            );
            let _ = send_html(request, &url, started, page, Some(1));
            return;
        };
        let timeout = if path.starts_with("/day/") {
            limits.short_timeout
        } else {
            limits.overview_papers_timeout
        };
        apply_query_limits(db, timeout, limits.api_busy_timeout, limits.progress_steps);
        let (page, busy) = portal::route_with_retry(db, p, path, query)
            .expect("is_portal_path matches every portal::route path");
        send_html(request, &url, started, page, busy.then_some(1))
    } else if path != "/stream" {
        let msg = if portal.is_some() {
            "not found; the endpoints are /, /days, /day/<YYYY-MM-DD>, /papers, \
             /api/v1/{health,overview,day/<YYYY-MM-DD>,papers,papers/search,papers/<id>,\
             papers/<id>/text,runs,digest,feedback} \
             and /stream"
        } else {
            "not found; the only endpoint is /stream"
        };
        request.respond(text(404, msg.into()))
    } else {
        match parse_query(query) {
            Err(e) => request.respond(text(400, format!("{e:#}"))),
            Ok(q) => match read_page(&db.conn, q.after, q.limit).and_then(|(papers, end)| {
                let n = papers.len();
                let (last, more) = (end.last, end.more);
                Ok((encode_page(papers, end)?, n, last, more))
            }) {
                Err(e) => {
                    warn!("GET {url}: {e:#}");
                    request.respond(text(500, format!("{e:#}")))
                }
                Ok((body, n, last, more)) => {
                    info!(
                        "GET {url}: {n} papers, {} bytes, last {}, more {}, {:.3} s",
                        body.len(),
                        last,
                        more,
                        started.elapsed().as_secs_f64()
                    );
                    let header = tiny_http::Header::from_bytes(
                        &b"Content-Type"[..],
                        &b"application/x-ndjson"[..],
                    )
                    .expect("static header is valid");
                    request.respond(tiny_http::Response::from_data(body).with_header(header))
                }
            },
        }
    };
    if let Err(e) = result {
        warn!("GET {url}: writing the response: {e}");
    }
}

/// Whether `request` carries `Authorization: Bearer <token>`. The compare
/// takes the same time wherever the tokens first differ.
fn bearer_matches(request: &tiny_http::Request, token: &str) -> bool {
    let Some(given) = request
        .headers()
        .iter()
        .find(|h| h.field.equiv("Authorization"))
        .and_then(|h| {
            let v = h.value.as_str();
            let (scheme, rest) = v.split_once(' ')?;
            scheme.eq_ignore_ascii_case("bearer").then(|| rest.trim())
        })
    else {
        return false;
    };
    // Walk every byte the caller sent, whatever the token's length, so the
    // time taken does not tell the caller how long the token is.
    let (a, b) = (given.as_bytes(), token.as_bytes());
    let diff = a.iter().enumerate().fold(0u8, |acc, (i, x)| {
        acc | (x ^ b.get(i).copied().unwrap_or(!x))
    });
    diff == 0 && a.len() == b.len()
}

/// Apply one page in one transaction: each paper replaces the stored row
/// of its id (every column but `seq`, which the triggers assign), its
/// categories replace the stored ones, and the cursor for `source` moves
/// to `end.last` with the producer id `end.producer`. The cursor commits
/// with the page or not at all.
pub fn apply_page(db: &mut Db, source: &str, papers: &[Paper], end: &End) -> Result<()> {
    let rows: Vec<StreamRow> = papers.iter().map(StreamRow::from).collect();
    apply_rows(db, source, &rows, Some(&cursor_of(end)), Utc::now())
}

/// [`apply_page`] of rows in their wire form, with the cursor only if
/// `end` is given, in one transaction: what `stream.apply` writes.
pub fn apply_rows(
    db: &mut Db,
    source: &str,
    rows: &[StreamRow],
    end: Option<&StreamCursor>,
    at: DateTime<Utc>,
) -> Result<()> {
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    apply_rows_on(&tx, source, rows, end, at)?;
    tx.commit()?;
    Ok(())
}

/// The cursor a page's end line moves to.
pub fn cursor_of(end: &End) -> StreamCursor {
    StreamCursor {
        producer: end.producer.clone(),
        last: end.last,
    }
}

impl From<&Paper> for StreamRow {
    fn from(p: &Paper) -> Self {
        StreamRow {
            id: p.id.clone(),
            datestamp: p.datestamp.clone(),
            submitted: p.submitted.clone(),
            latest_version: p.latest_version.clone(),
            latest_posted: p.latest_posted.clone(),
            primary_category: p.primary_category.clone(),
            title: p.title.clone(),
            authors: p.authors.clone(),
            abstract_text: p.abstract_text.clone(),
            comments: p.comments.clone(),
            license: p.license.clone(),
            deleted: p.deleted,
            harvested_at: p.harvested_at.clone(),
            categories: p
                .categories
                .iter()
                .map(|c| StreamCategory {
                    category: c.category.clone(),
                    is_primary: c.is_primary,
                })
                .collect(),
        }
    }
}

/// Write `rows` and, if `end` is given, the cursor of `source` on `conn`,
/// in the caller's transaction: the SQL of `stream.apply`, for `serve` and
/// the direct path. `at` is the cursor's `pulled_at`.
pub(crate) fn apply_rows_on(
    conn: &Connection,
    source: &str,
    rows: &[StreamRow],
    end: Option<&StreamCursor>,
    at: DateTime<Utc>,
) -> Result<()> {
    let mut put = conn.prepare_cached(
        "INSERT INTO papers (id, datestamp, submitted, latest_version, latest_posted,
             primary_category, title, authors, abstract, comments, license, deleted, harvested_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT (id) DO UPDATE SET
             datestamp = excluded.datestamp, submitted = excluded.submitted,
             latest_version = excluded.latest_version, latest_posted = excluded.latest_posted,
             primary_category = excluded.primary_category, title = excluded.title,
             authors = excluded.authors, abstract = excluded.abstract,
             comments = excluded.comments, license = excluded.license,
             deleted = excluded.deleted, harvested_at = excluded.harvested_at",
    )?;
    let mut clear = conn.prepare_cached("DELETE FROM paper_categories WHERE paper_id = ?1")?;
    let mut cat = conn.prepare_cached(
        "INSERT INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
    )?;
    for p in rows {
        put.execute(params![
            p.id,
            p.datestamp,
            p.submitted,
            p.latest_version,
            p.latest_posted,
            p.primary_category,
            p.title,
            p.authors,
            p.abstract_text,
            p.comments,
            p.license,
            p.deleted,
            p.harvested_at,
        ])?;
        clear.execute(params![p.id])?;
        for c in &p.categories {
            cat.execute(params![p.id, c.category, c.is_primary])?;
        }
    }
    if let Some(end) = end {
        conn.execute(
            "INSERT INTO stream_cursors (source, producer, after, pulled_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source) DO UPDATE SET producer = excluded.producer,
                 after = excluded.after, pulled_at = excluded.pulled_at",
            params![
                source,
                end.producer,
                end.last,
                at.to_rfc3339_opts(SecondsFormat::Millis, true)
            ],
        )?;
    }
    Ok(())
}

/// The stored cursor for `source`: the last producer `seq` applied, or 0.
pub fn cursor(db: &Db, source: &str) -> Result<i64> {
    Ok(stored_cursor(db, source)?.map_or(0, |(after, _)| after))
}

/// The stored cursor for `source` and the producer id it belongs to.
pub fn stored_cursor(db: &Db, source: &str) -> Result<Option<(i64, String)>> {
    Ok(db
        .conn
        .query_row(
            "SELECT after, producer FROM stream_cursors WHERE source = ?1",
            params![source],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// The producer base URLs this database has pulled from.
pub fn sources(db: &Db) -> Result<Vec<String>> {
    let mut stmt = db
        .conn
        .prepare("SELECT source FROM stream_cursors ORDER BY source")?;
    let rows = stmt.query_map([], |r| r.get(0))?;
    Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
}

/// Delete the stored cursor for `source`, so the next pull starts from
/// `after=0` and accepts whatever producer id it finds. Returns whether a
/// cursor was stored.
pub fn forget_cursor(db: &Db, source: &str) -> Result<bool> {
    forget_on(&db.conn, source)
}

/// Delete the cursor of `source` on `conn`: the SQL of `stream.forget`.
pub(crate) fn forget_on(conn: &Connection, source: &str) -> Result<bool> {
    Ok(conn.execute(
        "DELETE FROM stream_cursors WHERE source = ?1",
        params![source],
    )? > 0)
}

/// Normalise a producer base URL: it must be http or https, the scheme is
/// lowercased and a trailing `/` is dropped, so `HTTP://h:8095/` and
/// `http://h:8095` share a cursor.
pub fn normalise_source(url: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(url).with_context(|| format!("not a URL: {url:?}"))?;
    if !matches!(parsed.scheme(), "http" | "https") {
        bail!("the stream source must be an http or https URL: {url:?}");
    }
    if parsed.query().is_some() || parsed.fragment().is_some() {
        bail!("the stream source must be a base URL with no query or fragment: {url:?}");
    }
    let n = parsed.scheme().len();
    let rest = match url.get(..n) {
        Some(scheme) if scheme.eq_ignore_ascii_case(parsed.scheme()) => &url[n..],
        _ => bail!("the stream source must start with http:// or https://: {url:?}"),
    };
    Ok(format!("{}{}", parsed.scheme(), rest.trim_end_matches('/')))
}

/// Where and how `pull` reads the stream.
pub struct PullPlan {
    /// Producer base URL, normalised by `normalise_source`.
    pub source: String,
    /// Rows per request.
    pub limit: u64,
    /// Stop after this many pages (for tests; `None` in normal use).
    pub max_pages: Option<usize>,
    /// Where the pull writes: through `serve`, or directly.
    pub writes: Target,
}

#[derive(Debug, Default, PartialEq)]
pub struct PullReport {
    pub pages: usize,
    pub papers: usize,
    pub bytes: u64,
    /// The cursor before and after the run.
    pub from: i64,
    pub to: i64,
    /// How the run's writes went.
    pub writes: Counts,
}

/// Pull pages from `<source>/stream` after the stored cursor until the
/// producer reports no more rows, applying each page with
/// [`FetchWriter::stream_apply`]: in one transaction with
/// [`Target::Direct`] (`RESEARCHER_WRITES=direct`), and otherwise in
/// requests of at most 1,000 papers or 1 MiB, the cursor in the last, also
/// when no `serve` listens and each is written directly. An error leaves
/// the pages applied so far, and their cursor, in place; papers of the
/// page it stopped in may be stored, with the cursor before them.
///
/// Fails without applying the page if the producer's id differs from the
/// one stored with the cursor (its database was created again, or another
/// database answers at the URL), or if the
/// producer's counter is behind the cursor (its database went back to an
/// earlier copy). In both cases the rows it changes from then on would
/// have `seq` values at or below the cursor, and would never be pulled.
pub fn pull(db: &mut Db, plan: &PullPlan) -> Result<PullReport> {
    pull_to(db, &mut FetchWriter::new(plan.writes.clone()), plan)
}

/// [`pull`], writing with `w` in place of a writer for `plan.writes`, so a
/// `fetch --restart` makes its `stream.forget` and the pull's writes with
/// one writer. The report's counts are `w`'s.
pub fn pull_to(db: &mut Db, w: &mut FetchWriter, plan: &PullPlan) -> Result<PullReport> {
    let r = pull_with(db, w, plan);
    w.log_counts_on_error(r)
}

/// [`pull_to`] but for logging the counts of a pull that fails.
fn pull_with(db: &mut Db, w: &mut FetchWriter, plan: &PullPlan) -> Result<PullReport> {
    let client = reqwest::blocking::Client::builder()
        .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
        .timeout(Duration::from_secs(300))
        .build()?;
    let stored = stored_cursor(db, &plan.source)?;
    let mut after = stored.as_ref().map_or(0, |(a, _)| *a);
    let mut producer = stored.map(|(_, p)| p);
    let mut report = PullReport {
        from: after,
        to: after,
        ..Default::default()
    };
    loop {
        if plan.max_pages.is_some_and(|m| report.pages >= m) {
            break;
        }
        let url = format!(
            "{}/stream?after={after}&limit={}",
            plan.source,
            plan.limit.clamp(1, MAX_LIMIT)
        );
        let resp = client
            .get(&url)
            .send()
            .with_context(|| format!("GET {url}"))?;
        let status = resp.status();
        let body = resp.text().with_context(|| format!("reading {url}"))?;
        if !status.is_success() {
            bail!("GET {url}: HTTP {status}: {}", body.trim());
        }
        report.bytes += body.len() as u64;
        let (papers, end) = decode_page(&body).with_context(|| format!("GET {url}"))?;
        if let Some(p) = producer.as_deref().filter(|p| *p != end.producer) {
            bail!(
                "{}: the producer's database id is {}, but this database's cursor (seq {after}) \
                 was stored for id {p}; the producer's database is not the one the cursor was \
                 stored for (it was created again, or another database now answers at this \
                 URL), so its seq values no longer match the cursor. Run `fetch --restart` to pull everything \
                 from seq 0",
                plan.source,
                end.producer
            );
        }
        if after > end.head {
            bail!(
                "{}: the producer's sequence counter is {}, behind this database's cursor {after}; \
                 the producer's database was probably restored from an earlier copy, and rows it \
                 changes until its counter passes {after} would not be pulled. Run \
                 `fetch --restart` to pull everything from seq 0",
                plan.source,
                end.head
            );
        }
        if let Some(p) = papers.iter().find(|p| p.seq <= after) {
            bail!(
                "GET {url}: paper {} has seq {}, not after {after}",
                p.id,
                p.seq
            );
        }
        if end.last < after || end.last > end.head {
            bail!(
                "GET {url}: end line names last {}, outside after {after} to head {}",
                end.last,
                end.head
            );
        }
        // An empty page that does not move the cursor writes nothing, so a
        // pull with nothing new leaves the database as it was.
        if !papers.is_empty() || end.last != after {
            w.stream_apply(db, &plan.source, &papers, &end, Utc::now())?;
        }
        report.pages += 1;
        report.papers += papers.len();
        after = end.last;
        report.to = after;
        producer = Some(end.producer);
        if !end.more {
            break;
        }
        if papers.is_empty() {
            bail!("GET {url}: an empty page says more rows remain");
        }
    }
    report.writes = w.counts();
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_defaults_and_cap() {
        assert_eq!(
            parse_query("").unwrap(),
            StreamQuery {
                after: 0,
                limit: DEFAULT_LIMIT
            }
        );
        assert_eq!(
            parse_query("after=5&limit=99999").unwrap(),
            StreamQuery {
                after: 5,
                limit: MAX_LIMIT
            }
        );
        assert!(parse_query("after=-1").is_err());
        assert!(parse_query("limit=0").is_err());
        assert!(parse_query("x=1").is_err());
    }

    #[test]
    fn sources_differing_in_scheme_case_or_trailing_slash_share_a_cursor() {
        for s in ["http://h:8095", "HTTP://h:8095/", "Http://h:8095//"] {
            assert_eq!(normalise_source(s).unwrap(), "http://h:8095", "{s}");
        }
        assert!(normalise_source(" http://h").is_err());
        assert!(normalise_source("ftp://h").is_err());
    }

    #[test]
    fn a_body_without_its_end_line_is_rejected() {
        let p = Paper {
            id: "1".into(),
            datestamp: "2026-12-01".into(),
            submitted: None,
            latest_version: None,
            latest_posted: None,
            primary_category: None,
            title: None,
            authors: None,
            abstract_text: None,
            comments: None,
            license: None,
            deleted: 0,
            harvested_at: "x".into(),
            seq: 1,
            categories: vec![],
        };
        let body = String::from_utf8(
            encode_page(
                vec![p.clone()],
                End {
                    last: 1,
                    more: false,
                    head: 1,
                    producer: "x".into(),
                },
            )
            .unwrap(),
        )
        .unwrap();
        let (papers, end) = decode_page(&body).unwrap();
        assert_eq!(papers, vec![p]);
        assert_eq!(
            end,
            End {
                last: 1,
                more: false,
                head: 1,
                producer: "x".into(),
            }
        );
        let cut = body.lines().next().unwrap();
        assert!(decode_page(cut).is_err());
    }

    /// Without the `catch_unwind` and post-panic reset, the panics either end
    /// the worker threads or leave an expired `progress_handler` and 1 ms
    /// `busy_timeout` poisoning every subsequent request on those threads.
    #[test]
    fn a_panicking_request_leaves_the_workers_answering() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("r.db");
        drop(Db::open(&db_path).unwrap());
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
            profiles.join("valuecache.toml"),
        )
        .unwrap();
        let portal = Portal {
            profiles,
            model: Some("test-model".into()),
            post_from: None,
            autobahn_url: None,
        };
        let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("http://{}{path}", server.addr()))
                .send()
                .unwrap_or_else(|e| panic!("GET {path}: {e}"))
        };
        let hook = TestPanicGuard::arm();
        // serve runs SERVE_THREADS (8) workers; 24 panics hits every worker
        // thread multiple times with an immediately-interrupting
        // progress_handler and a 1 ms busy_timeout installed right before panic.
        for _ in 0..(SERVE_THREADS * 3) {
            let r = get(TEST_PANIC_PATH);
            assert_eq!(r.status().as_u16(), 500, "the panicking request");
        }
        drop(hook);
        // Nothing is armed now; every worker's progress_handler must be cleared
        // and its busy_timeout restored to 30_000 ms.
        for _ in 0..(SERVE_THREADS * 2) {
            for path in ["/", "/stream", "/api/v1/health", "/api/v1/overview"] {
                let r = get(path);
                assert_eq!(r.status().as_u16(), 200, "{path} after the panics");
            }
            let r = get(TEST_BUSY_TIMEOUT_PATH);
            assert_eq!(r.status().as_u16(), 200);
            assert_eq!(
                r.text().unwrap().trim(),
                STREAM_BUSY_TIMEOUT.as_millis().to_string(),
                "busy_timeout must be restored after panic"
            );
        }
        server.stop();
    }

    #[test]
    fn progress_handler_interrupts_api_and_portal_with_504_while_stream_and_health_succeed() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("r.db");
        {
            let db = Db::open(&db_path).unwrap();
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, primary_category, title,
                                         authors, abstract, harvested_at)
                     VALUES ('2612.00001', '2026-12-01', '2026-12-01T00:00:00Z', 'cs.OS',
                             'Title', 'Author', 'Abstract', '2026-12-01T00:00:00Z')",
                    [],
                )
                .unwrap();
        }
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
            profiles.join("valuecache.toml"),
        )
        .unwrap();
        let portal = Portal {
            profiles,
            model: Some("test-model".into()),
            post_from: None,
            autobahn_url: None,
        };
        let limits = RequestLimits {
            overview_papers_timeout: Duration::ZERO,
            short_timeout: Duration::ZERO,
            progress_steps: 1,
            ..RequestLimits::default()
        };
        let server =
            Server::start_with_limits(&db_path, "127.0.0.1:0", Some(portal), None, None, limits)
                .unwrap();
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("http://{}{path}", server.addr()))
                .send()
                .unwrap_or_else(|e| panic!("GET {path}: {e}"))
        };

        for path in [
            "/api/v1/overview",
            "/api/v1/papers",
            "/api/v1/day/2026-12-01",
            "/api/v1/papers/2612.00001",
            "/api/v1/digest",
            "/api/v1/digest?mode=pending",
            "/api/v1/feedback",
        ] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 504, "{path}");
            assert_eq!(
                r.headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("application/json; charset=utf-8")
            );
            let body: serde_json::Value = serde_json::from_str(&r.text().unwrap()).unwrap();
            assert_eq!(body["api_version"], 1);
            assert_eq!(body["error"]["code"], "timeout", "{path}: {body}");
        }

        let html_resp = get("/");
        assert_eq!(html_resp.status().as_u16(), 504);

        // /stream and /api/v1/health have no short progress_handler deadline.
        for path in ["/stream", "/api/v1/health"] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 200, "{path} must not be interrupted");
        }
        server.stop();

        // Verify the 4.5 s short_timeout (not the 9 s overview/papers timeout) governs
        // /api/v1/day/*, /api/v1/papers/*, /api/v1/digest, and /api/v1/feedback.
        let short_only_limits = RequestLimits {
            overview_papers_timeout: Duration::from_secs(9),
            short_timeout: Duration::ZERO,
            progress_steps: 1,
            ..RequestLimits::default()
        };
        let short_server = Server::start_with_limits(
            &db_path,
            "127.0.0.1:0",
            Some(Portal {
                profiles: dir.path().join("profiles"),
                model: Some("test-model".into()),
                post_from: None,
                autobahn_url: None,
            }),
            None,
            None,
            short_only_limits,
        )
        .unwrap();
        for path in ["/api/v1/overview", "/api/v1/papers"] {
            let r = client
                .get(format!("http://{}{path}", short_server.addr()))
                .send()
                .unwrap();
            assert_eq!(
                r.status().as_u16(),
                200,
                "{path} must use overview_papers_timeout"
            );
        }
        for path in [
            "/api/v1/day/2026-12-01",
            "/api/v1/papers/2612.00001",
            "/api/v1/digest",
            "/api/v1/digest?mode=pending",
            "/api/v1/feedback",
        ] {
            let r = client
                .get(format!("http://{}{path}", short_server.addr()))
                .send()
                .unwrap();
            assert_eq!(r.status().as_u16(), 504, "{path} must use short_timeout");
        }
        short_server.stop();
    }

    #[test]
    fn heavy_query_cap_returns_503_busy_while_stream_and_health_stay_responsive() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("r.db");
        drop(Db::open(&db_path).unwrap());
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
            profiles.join("valuecache.toml"),
        )
        .unwrap();
        let portal = Portal {
            profiles,
            model: Some("test-model".into()),
            post_from: None,
            autobahn_url: None,
        };
        let server = Server::start_with(&db_path, "127.0.0.1:0", Some(portal)).unwrap();
        let addr = server.addr();

        let enter = std::sync::Barrier::new(MAX_HEAVY_QUERIES + 1);
        let release = std::sync::Barrier::new(MAX_HEAVY_QUERIES + 1);
        let barriers = Arc::new((enter, release));
        *TEST_HOLD_BARRIER.lock().unwrap() = Some(Arc::clone(&barriers));

        let mut holders = Vec::new();
        for _ in 0..MAX_HEAVY_QUERIES {
            holders.push(std::thread::spawn(move || {
                let c = reqwest::blocking::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .unwrap();
                let r = c
                    .get(format!("http://{addr}{TEST_HOLD_HEAVY_PATH}"))
                    .send()
                    .unwrap();
                assert_eq!(r.status().as_u16(), 200);
            }));
        }
        // Wait until all 4 heavy slots (and 4 of the 8 threads) are occupied.
        barriers.0.wait();

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("http://{addr}{path}"))
                .send()
                .unwrap_or_else(|e| panic!("GET {path}: {e}"))
        };

        for path in [
            "/api/v1/overview",
            "/api/v1/papers",
            "/api/v1/day/2026-12-01",
            "/api/v1/papers/2612.00001",
            "/api/v1/digest",
            "/api/v1/feedback",
        ] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 503, "{path}");
            assert_eq!(
                r.headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1"),
                "{path} missing Retry-After: 1"
            );
            let body: serde_json::Value = serde_json::from_str(&r.text().unwrap()).unwrap();
            assert_eq!(body["api_version"], 1);
            assert_eq!(body["error"]["code"], "busy", "{path}: {body}");
        }

        for path in ["/", "/papers"] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 503, "{path}");
            assert_eq!(
                r.headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1"),
                "{path} missing Retry-After: 1"
            );
        }

        // The remaining 4 threads stay free for /stream and /api/v1/health.
        for path in ["/stream", "/api/v1/health"] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 200, "{path} must stay available");
        }
        // Unknown API route and non-GET bypass heavy slots.
        assert_eq!(get("/api/v1/nope").status().as_u16(), 404);
        assert_eq!(
            client
                .post(format!("http://{addr}/api/v1/overview"))
                .send()
                .unwrap()
                .status()
                .as_u16(),
            405
        );

        // Release all 4 slots and verify heavy queries succeed again.
        barriers.1.wait();
        for h in holders {
            h.join().unwrap();
        }
        *TEST_HOLD_BARRIER.lock().unwrap() = None;

        let r = get("/api/v1/overview");
        assert_eq!(r.status().as_u16(), 200);
        server.stop();
    }

    #[test]
    fn sqlite_busy_surfaces_503_busy_with_retry_after() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("r.db");
        {
            let db = Db::open(&db_path).unwrap();
            // Switch to rollback journal mode before starting the server so an
            // EXCLUSIVE transaction blocks read-only worker connections.
            db.conn
                .execute_batch("PRAGMA journal_mode = DELETE;")
                .unwrap();
        }
        let profiles = dir.path().join("profiles");
        std::fs::create_dir_all(&profiles).unwrap();
        std::fs::copy(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/valuecache.toml"),
            profiles.join("valuecache.toml"),
        )
        .unwrap();
        let portal = Portal {
            profiles,
            model: Some("test-model".into()),
            post_from: None,
            autobahn_url: None,
        };
        let limits = RequestLimits {
            api_busy_timeout: Duration::from_millis(50),
            ..RequestLimits::default()
        };
        let server =
            Server::start_with_limits(&db_path, "127.0.0.1:0", Some(portal), None, None, limits)
                .unwrap();
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        let get = |path: &str| {
            client
                .get(format!("http://{}{path}", server.addr()))
                .send()
                .unwrap_or_else(|e| panic!("GET {path}: {e}"))
        };

        let locker = Connection::open(&db_path).unwrap();
        locker.execute_batch("BEGIN EXCLUSIVE;").unwrap();

        for path in [
            "/api/v1/overview",
            "/api/v1/papers",
            "/api/v1/day/2026-12-01",
            "/api/v1/papers/2612.00001",
            "/api/v1/digest",
            "/api/v1/feedback",
        ] {
            let r = get(path);
            assert_eq!(r.status().as_u16(), 503, "{path}");
            assert_eq!(
                r.headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()),
                Some("1"),
                "{path} missing Retry-After: 1"
            );
            let body: serde_json::Value = serde_json::from_str(&r.text().unwrap()).unwrap();
            assert_eq!(body["api_version"], 1);
            assert_eq!(body["error"]["code"], "busy", "{path}: {body}");
        }
        let html_r = get("/");
        assert_eq!(html_r.status().as_u16(), 503);
        assert_eq!(
            html_r
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok()),
            Some("1")
        );

        locker.execute_batch("COMMIT;").unwrap();
        drop(locker);

        assert_eq!(get("/api/v1/overview").status().as_u16(), 200);
        server.stop();
    }
}
