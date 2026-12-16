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
use chrono::{SecondsFormat, Utc};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Arc;
#[cfg(test)]
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use tracing::{info, warn};

use crate::db::{Db, SCHEMA_VERSION};
use crate::portal::{self, Portal};

/// Default `serve --listen` address.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8095";
/// Rows per page when the request names no `limit`.
pub const DEFAULT_LIMIT: u64 = 1000;
/// The largest `limit` the server honours; a larger one is reduced to it.
pub const MAX_LIMIT: u64 = 10_000;
/// Threads answering requests, each with its own read-only connection.
const SERVE_THREADS: usize = 4;

#[cfg(test)]
const TEST_PANIC_PATH: &str = "/test-panic";

#[cfg(test)]
static TEST_PANIC_ARMED: AtomicBool = AtomicBool::new(false);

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
    conn.busy_timeout(Duration::from_secs(30))?;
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
    /// pages (`/`, `/days`, `/day/<date>`; see [`crate::portal`]) and
    /// `/papers` ([`crate::papers`]).
    pub fn start_with(db_path: &Path, addr: &str, portal: Option<Portal>) -> Result<Self> {
        // Fail at start, not on the first request, if the database is unusable.
        drop(open_read_only(db_path)?);
        let http = Arc::new(
            tiny_http::Server::http(addr)
                .map_err(|e| anyhow::anyhow!("listening on {addr}: {e}"))?,
        );
        let portal = Arc::new(portal);
        let mut threads = Vec::new();
        for _ in 0..SERVE_THREADS {
            let db = Db::from_read_only(open_read_only(db_path)?);
            let http = Arc::clone(&http);
            let portal = Arc::clone(&portal);
            threads.push(std::thread::spawn(move || {
                for request in http.incoming_requests() {
                    // A panic while answering ends this request only: the
                    // request is dropped, which sends a 500 if nothing was
                    // sent, and the thread takes the next one. Without
                    // this, each panic would end one of the SERVE_THREADS
                    // workers for good while the process stayed up.
                    let url = request.url().to_string();
                    let answered = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        respond(&db, portal.as_ref().as_ref(), request)
                    }));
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

fn respond(db: &Db, portal: Option<&Portal>, request: tiny_http::Request) {
    let conn = &db.conn;
    let started = Instant::now();
    let url = request.url().to_string();
    let (path, query) = url.split_once('?').unwrap_or((&url, ""));
    #[cfg(test)]
    if path == TEST_PANIC_PATH && TEST_PANIC_ARMED.load(Ordering::SeqCst) {
        panic!("test hook armed: panicking while answering {url}");
    }
    let text = |code: u16, msg: String| {
        tiny_http::Response::from_string(msg + "\n").with_status_code(code)
    };
    let result = if *request.method() != tiny_http::Method::Get {
        request.respond(text(405, "only GET is supported".into()))
    } else if let Some(page) = portal.and_then(|p| portal::route(db, p, path, query)) {
        info!(
            "GET {url}: {}, {} bytes, {:.3} s",
            page.status,
            page.html.len(),
            started.elapsed().as_secs_f64()
        );
        let header =
            tiny_http::Header::from_bytes(&b"Content-Type"[..], &b"text/html; charset=utf-8"[..])
                .expect("static header is valid");
        request.respond(
            tiny_http::Response::from_data(page.html)
                .with_status_code(page.status)
                .with_header(header),
        )
    } else if path != "/stream" {
        let msg = if portal.is_some() {
            "not found; the endpoints are /, /days, /day/<YYYY-MM-DD>, /papers and /stream"
        } else {
            "not found; the only endpoint is /stream"
        };
        request.respond(text(404, msg.into()))
    } else {
        match parse_query(query) {
            Err(e) => request.respond(text(400, format!("{e:#}"))),
            Ok(q) => match read_page(conn, q.after, q.limit).and_then(|(papers, end)| {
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

/// Apply one page in one transaction: each paper replaces the stored row
/// of its id (every column but `seq`, which the triggers assign), its
/// categories replace the stored ones, and the cursor for `source` moves
/// to `end.last` with the producer id `end.producer`. The cursor commits
/// with the page or not at all.
pub fn apply_page(db: &mut Db, source: &str, papers: &[Paper], end: &End) -> Result<()> {
    let tx = db
        .conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    {
        let mut put = tx.prepare_cached(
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
        let mut clear = tx.prepare_cached("DELETE FROM paper_categories WHERE paper_id = ?1")?;
        let mut cat = tx.prepare_cached(
            "INSERT INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
        )?;
        for p in papers {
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
        tx.execute(
            "INSERT INTO stream_cursors (source, producer, after, pulled_at) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (source) DO UPDATE SET producer = excluded.producer,
                 after = excluded.after, pulled_at = excluded.pulled_at",
            params![
                source,
                end.producer,
                end.last,
                Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
            ],
        )?;
    }
    tx.commit()?;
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
    Ok(db.conn.execute(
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
}

#[derive(Debug, Default, PartialEq)]
pub struct PullReport {
    pub pages: usize,
    pub papers: usize,
    pub bytes: u64,
    /// The cursor before and after the run.
    pub from: i64,
    pub to: i64,
}

/// Pull pages from `<source>/stream` after the stored cursor until the
/// producer reports no more rows, applying each page in its own
/// transaction. An error leaves the pages applied so far, and their
/// cursor, in place.
///
/// Fails without applying the page if the producer's id differs from the
/// one stored with the cursor (its database was created again, or another
/// database answers at the URL), or if the
/// producer's counter is behind the cursor (its database went back to an
/// earlier copy). In both cases the rows it changes from then on would
/// have `seq` values at or below the cursor, and would never be pulled.
pub fn pull(db: &mut Db, plan: &PullPlan) -> Result<PullReport> {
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
            apply_page(db, &plan.source, &papers, &end)?;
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

    /// Without the `catch_unwind`, the first four panics end the four workers,
    /// and the fifth `/test-panic` request times out.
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
        // serve runs SERVE_THREADS (4) workers; 8 panics is more than enough
        // to end all of them if a panic is not caught.
        for _ in 0..8 {
            let r = get(TEST_PANIC_PATH);
            assert_eq!(r.status().as_u16(), 500, "the panicking request");
        }
        drop(hook);
        // Nothing is armed now; both pages must still answer.
        for _ in 0..4 {
            for path in ["/", "/stream"] {
                let r = get(path);
                assert_eq!(r.status().as_u16(), 200, "{path} after the panics");
            }
        }
        server.stop();
    }
}
