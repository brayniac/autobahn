//! Writes through `serve` (docs/design-write-api.md and
//! docs/design-serve-writes.md).
//!
//! `serve` listens on a Unix socket at `<db>.write.sock` ([`Listener`]) and
//! writes each request it receives in one transaction. A command sends
//! each write there with [`send`], which applies the retry rule, and writes
//! directly when no `serve` listens or the one listening cannot take it
//! ([`Client`]). The judge's verdicts go in batches ([`Writer`]).
//!
//! The protocol is one JSON object per line in each direction. Version 2
//! is a [`Request`] naming an operation (`op`) and a [`Reply`] carrying its
//! `result`; the clients here send it. Version 1, the judge's batch of
//! verdicts ([`RequestV1`] and [`ReplyV1`]), is what a 0.9.6 judge sends;
//! `serve` still answers it as version 1 did.

use crate::db::{Db, SCHEMA_VERSION};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDate, Utc};
use rusqlite::{Connection, OpenFlags, ffi, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// The protocol version `serve` speaks. Raise it when [`Request`] or
/// [`Reply`] changes; `serve` answers a version it does not know with
/// `protocol`, and the client then writes directly.
pub const PROTOCOL: u32 = 2;
/// The version of a 0.9.6 judge's batches, which `serve` still answers.
pub const PROTOCOL_V1: u32 = 1;
/// Most rows `serve` accepts in one request.
pub const MAX_ROWS: usize = 1000;
/// Longest request line `serve` reads, in bytes.
pub const MAX_LINE: usize = 4 << 20;
/// Connections `serve` handles at once; a further one is closed. During a
/// stall each waiting write holds one.
pub const MAX_CONNECTIONS: usize = 32;
/// How long a client waits to send a request and read its reply. `serve`
/// waits up to 30 s for the write lock.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `serve` waits for the write lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `serve` waits for a request on an open connection before
/// closing it. A writer sends one request per connection. A judge's claims
/// connection has no such limit.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the accept loop checks for a stop.
const ACCEPT_POLL: Duration = Duration::from_millis(50);
/// How long `serve` keeps the reply to a request `id` answered `ok` or
/// `conflict`, for a retry whose first reply was lost.
const REPLAY_FOR: Duration = Duration::from_secs(15 * 60);
/// A write slower than this, from the request to the commit, is logged as
/// a warning.
const SLOW_WRITE: Duration = Duration::from_secs(5);

/// One verdict, as stored in `judgements`. `matches` is the JSON array
/// text the column holds; `judged_at` is set when the judge received the
/// verdict, so writing a row twice stores the same values.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VerdictRow {
    pub paper_id: String,
    pub profile: String,
    pub model: String,
    pub prompt: String,
    pub verdict: String,
    pub matches: String,
    pub reason: String,
    pub mechanism: Option<String>,
    pub secs: f64,
    pub judged_at: String,
}

/// A version 1 request: a batch of verdicts from a judge.
#[derive(Debug, Serialize, Deserialize)]
pub struct RequestV1 {
    /// [`PROTOCOL_V1`].
    pub v: u32,
    /// [`SCHEMA_VERSION`] of the sender.
    pub schema: i64,
    pub judgements: Vec<VerdictRow>,
}

/// `serve`'s answer to a [`RequestV1`].
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct ReplyV1 {
    pub ok: bool,
    #[serde(default)]
    pub written: usize,
    /// `schema`, `invalid` or `database` when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ReplyV1 {
    fn refused(kind: &str, error: impl Into<String>) -> Self {
        ReplyV1 {
            ok: false,
            written: 0,
            kind: Some(kind.to_string()),
            error: Some(error.into()),
        }
    }
}

/// A version 2 request: one operation.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Request {
    /// [`PROTOCOL`] of the sender.
    pub v: u32,
    /// [`SCHEMA_VERSION`] of the sender.
    pub schema: i64,
    /// 128 random bits in hex, made once per request by the client and sent
    /// unchanged on every retry of it. Empty in a `claims.*` request, which
    /// is not cached; still sent, because a 0.9.7 `serve` cannot parse a
    /// request without it and would answer `invalid`, not `protocol`.
    #[serde(default)]
    pub id: String,
    /// The operation, such as `runs.start`.
    pub op: String,
    /// The operation's arguments, one of this module's `*Args` types or
    /// [`crate::claims::ClaimsArgs`].
    pub args: Value,
    /// Always sent, and empty: a version 1 `serve` needs the field to parse
    /// the request, and then answers `protocol version 2, not 1`.
    #[serde(default)]
    pub judgements: Vec<Value>,
}

/// `serve`'s answer to a [`Request`]: `{"ok": true, "result": {...}}` or
/// `{"ok": false, "kind": "...", "error": "..."}`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Reply {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    /// A [`Kind`] when `ok` is false; a client treats a kind it does not
    /// know as permanent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Reply {
    fn done(result: Value) -> Self {
        Reply {
            ok: true,
            result: Some(result),
            kind: None,
            error: None,
        }
    }

    fn refused(kind: Kind, error: impl Into<String>) -> Self {
        Reply {
            ok: false,
            result: None,
            kind: Some(kind.as_str().to_string()),
            error: Some(error.into()),
        }
    }
}

/// Why `serve` refused a version 2 request (docs/design-serve-writes.md,
/// "Protocol").
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// Not written, and a later try may be: busy or locked past the busy
    /// timeout, or `serve` stopping. The client retries.
    Database,
    /// An earlier attempt with this `id` is still being written. The
    /// client retries.
    Pending,
    /// The request's, `serve`'s or the database's schema versions differ.
    /// The client writes directly.
    Schema,
    /// `serve` does not know the request's `v` or `op`. The client writes
    /// directly.
    Protocol,
    /// The request is malformed or a row fails a check or a constraint.
    /// The write fails.
    Invalid,
    /// The operation's own refusal; the caller decides.
    Conflict,
    /// The database cannot be written until someone acts. The write fails.
    Storage,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Database => "database",
            Kind::Pending => "pending",
            Kind::Schema => "schema",
            Kind::Protocol => "protocol",
            Kind::Invalid => "invalid",
            Kind::Conflict => "conflict",
            Kind::Storage => "storage",
        }
    }
}

/// The `kind` for a failed statement or commit, by its SQLite primary
/// result code (docs/design-serve-writes.md, "How `serve` maps errors").
/// An error that did not come from SQLite is `storage`: an unknown error is
/// not retried blind.
pub fn error_kind(e: &rusqlite::Error) -> Kind {
    let Some(code) = e.sqlite_error().map(|f| f.extended_code & 0xff) else {
        return Kind::Storage;
    };
    match code {
        ffi::SQLITE_BUSY | ffi::SQLITE_LOCKED | ffi::SQLITE_PROTOCOL => Kind::Database,
        ffi::SQLITE_CONSTRAINT | ffi::SQLITE_MISMATCH | ffi::SQLITE_TOOBIG | ffi::SQLITE_RANGE => {
            Kind::Invalid
        }
        // SQLITE_FULL, SQLITE_IOERR, SQLITE_CORRUPT, SQLITE_NOTADB,
        // SQLITE_READONLY, SQLITE_CANTOPEN and anything else.
        _ => Kind::Storage,
    }
}

/// The `kind` for an operation's error: `conflict` for the operation's own
/// refusal ([`Conflict`]), [`error_kind`] for a SQLite error, and `invalid`
/// for an argument the operation refused, which is the only other error an
/// operation returns.
fn op_error_kind(e: &anyhow::Error) -> Kind {
    if e.downcast_ref::<Conflict>().is_some() {
        return Kind::Conflict;
    }
    match e.chain().find_map(|c| c.downcast_ref::<rusqlite::Error>()) {
        Some(e) => error_kind(e),
        None => Kind::Invalid,
    }
}

/// Arguments of `judgements.upsert`. Its result is `written`, the number of
/// rows sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertArgs {
    pub rows: Vec<VerdictRow>,
}

/// Arguments of `runs.start`, as [`crate::runs::start`] takes them. Its
/// result is `id`, the new row's id.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunsStartArgs {
    pub kind: String,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub url: Option<String>,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// Arguments of `runs.progress`. Its result is `changed`, 0 or 1.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunsProgressArgs {
    pub id: i64,
    pub done: Option<i64>,
    pub total: Option<i64>,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// Arguments of `runs.finish`. Its result is `changed`, 1; a missing `id`
/// is `invalid`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunsFinishArgs {
    pub id: i64,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub status: String,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// Arguments of `posted.insert` and `posted.prepare`: the pair's `posted`
/// row as `match post` writes it before `create_task`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedRowArgs {
    pub paper_id: String,
    pub profile: String,
    pub verdict: String,
    pub prompt: String,
    /// RFC 3339, set by the client.
    pub posted_at: String,
}

/// Arguments of `posted.stamp`. Its result is `changed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedStampArgs {
    pub paper_id: String,
    pub profile: String,
    /// RFC 3339, set by the client.
    pub posted_at: String,
}

/// Arguments of `posted.set_task_ref`. Its result is `changed`; a
/// `task_ref` already on another pair is `conflict`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedSetTaskRefArgs {
    pub paper_id: String,
    pub profile: String,
    pub task_ref: String,
    pub verdict: String,
}

/// Arguments of `posted.link`: the pair's task is another profile's task for
/// the same paper in the same project, so none is created. The pair's row
/// (inserted with `task_ref` NULL) becomes kind `link:<link_of>`. Its result
/// is `changed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedLinkArgs {
    pub paper_id: String,
    pub profile: String,
    /// The profile whose row holds the task.
    pub link_of: String,
    pub verdict: String,
    pub prompt: String,
    /// RFC 3339, set by the client.
    pub posted_at: String,
}

/// Arguments of `posted.raise`. Its result is `changed`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PostedRaiseArgs {
    pub paper_id: String,
    pub profile: String,
}

/// Arguments of `feedback.record`: one answer read from a task. Its result
/// is `inserted` and `same`; a different row for the `task_ref` is
/// `conflict`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeedbackRecordArgs {
    pub paper_id: String,
    pub profile: String,
    pub source: String,
    pub answer: String,
    pub reason: Option<String>,
    pub task_ref: Option<String>,
    /// RFC 3339.
    pub answered_at: String,
}

/// Arguments of `feedback.revise`: a revised answer read from a task whose
/// answer is recorded. It replaces that row's source, answer, reason and
/// time. Its result is `changed`: 0 if the task has no row read from it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FeedbackReviseArgs {
    pub task_ref: String,
    pub source: String,
    pub answer: String,
    pub reason: Option<String>,
    /// RFC 3339.
    pub answered_at: String,
}

/// One row of `digested.record`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DigestedRow {
    pub paper_id: String,
    pub profile: String,
    pub verdict: String,
}

/// Arguments of `digested.record`: the pairs the digest named `digest` (its
/// UTC date) reported, at most [`MAX_DIGEST_ROWS`]. Its result is
/// `written`, the number of rows.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DigestedRecordArgs {
    pub digest: String,
    pub rows: Vec<DigestedRow>,
}

/// Most rows of one `digested.record`, which is never split
/// (docs/design-serve-writes.md, "The digest's rows and files").
pub const MAX_DIGEST_ROWS: usize = 20_000;

/// One OAI-PMH record as `papers.upsert_records` writes it: the `papers`
/// columns and the categories, not the parser's [`crate::oai::Record`], so
/// a parser change does not change the protocol. Times are RFC 3339 as
/// stored. A deleted record carries only `id` and `datestamp`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordRow {
    pub id: String,
    /// `YYYY-MM-DD`.
    pub datestamp: String,
    pub deleted: bool,
    pub submitted: Option<String>,
    pub latest_version: Option<String>,
    pub latest_posted: Option<String>,
    pub title: Option<String>,
    pub authors: Option<String>,
    #[serde(rename = "abstract")]
    pub abstract_text: Option<String>,
    pub comments: Option<String>,
    pub license: Option<String>,
    /// In order; the first is the primary category.
    pub categories: Vec<String>,
}

/// Arguments of `papers.upsert_records`. Its result is `written`, the
/// number of rows sent.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertRecordsArgs {
    pub records: Vec<RecordRow>,
    /// RFC 3339, set by the client: the rows' `harvested_at`.
    pub at: String,
}

/// One paper from RSS or Atom as `papers.upsert` writes it: the columns of
/// [`crate::db::PaperUpsert`], times as RFC 3339 strings.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PaperRow {
    pub id: String,
    /// `YYYY-MM-DD`.
    pub datestamp: String,
    pub submitted: Option<String>,
    pub submitted_is_fallback: bool,
    pub latest_version: Option<String>,
    pub latest_posted: Option<String>,
    pub categories: Vec<String>,
    pub title: String,
    pub authors: String,
    #[serde(rename = "abstract")]
    pub abstract_text: String,
    pub comments: Option<String>,
    pub license: Option<String>,
}

/// Arguments of `papers.upsert`. Its result is `written`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpsertPapersArgs {
    pub papers: Vec<PaperRow>,
    /// RFC 3339, set by the client: the rows' `harvested_at`.
    pub at: String,
}

/// Arguments of `harvests.put`: one attempt at a set's day (`subset`
/// null, a `harvests` row) or a subset's (a `harvest_subsets` row),
/// complete when `as_of` is set. Its result is `attempts`, the row's count
/// after the write.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarvestPutArgs {
    pub set: String,
    pub subset: Option<String>,
    /// `YYYY-MM-DD`.
    pub day: String,
    pub records: u64,
    pub skipped: u64,
    /// RFC 3339.
    pub as_of: Option<String>,
    pub error: Option<String>,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// Arguments of `harvests.not_attempted`: a row with no attempts for each
/// of `sets` on each of `days` that has none. Its result is `inserted`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NotAttemptedArgs {
    pub sets: Vec<String>,
    /// `YYYY-MM-DD` each.
    pub days: Vec<String>,
    pub error: String,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// Arguments of `oai_sets.replace`: the `ListSets` answer of `base_url`.
/// Its result is `written`. Never split: the old list is deleted and the
/// new one inserted in one transaction.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OaiSetsArgs {
    pub base_url: String,
    pub sets: Vec<String>,
    /// RFC 3339, set by the client.
    pub at: String,
}

/// One category of a [`StreamRow`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamCategory {
    pub category: String,
    pub is_primary: i64,
}

/// One paper of a stream page as `stream.apply` writes it: every `papers`
/// column but `seq`, which the consumer's triggers assign, and its
/// categories. Not [`crate::stream::Paper`], which carries the producer's
/// `seq`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamRow {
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
    pub categories: Vec<StreamCategory>,
}

/// Where a stream cursor moves: the producer's id and its last `seq`
/// applied.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamCursor {
    pub producer: String,
    pub last: i64,
}

/// Arguments of `stream.apply`: papers pulled from `source` and, in the
/// last request of a page only, the cursor (`end`). Its result is
/// `written`, the number of papers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamApplyArgs {
    pub source: String,
    pub papers: Vec<StreamRow>,
    pub end: Option<StreamCursor>,
    /// RFC 3339, set by the client: the cursor's `pulled_at`.
    pub at: String,
}

/// Arguments of `stream.forget`. Its result is `removed`, whether a cursor
/// was stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StreamForgetArgs {
    pub source: String,
}

/// A client splits a write of rows into requests of at most this many
/// rows ([`MAX_ROWS`]) ...
pub const SPLIT_ROWS: usize = MAX_ROWS;
/// ... and at most this many bytes of rows' JSON, which leaves room under
/// [`MAX_LINE`] for a row of tens of kilobytes
/// (docs/design-serve-writes.md, "Limits").
pub const SPLIT_BYTES: usize = 1 << 20;

/// `rows` split into runs of at most [`SPLIT_ROWS`] rows and, unless one
/// row is larger alone, at most [`SPLIT_BYTES`] bytes of JSON, in order.
/// No rows give one empty run, so a write with no rows still sends one
/// request.
pub fn split<T: Serialize>(rows: &[T]) -> Vec<&[T]> {
    let mut runs = Vec::new();
    // A run's JSON is its rows, a comma after each but the last, and the
    // brackets: one byte more than the rows and their commas.
    let (mut start, mut bytes) = (0, 1);
    for (i, row) in rows.iter().enumerate() {
        let size = serde_json::to_vec(row).map_or(0, |v| v.len()) + 1;
        if i > start && (i - start == SPLIT_ROWS || bytes + size > SPLIT_BYTES) {
            runs.push(&rows[start..i]);
            (start, bytes) = (i, 1);
        }
        bytes += size;
    }
    if start < rows.len() || runs.is_empty() {
        runs.push(&rows[start..]);
    }
    runs
}

/// What an insert that may meet its own earlier row found:
/// `posted.insert` and `feedback.record`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Inserted {
    /// The row was inserted.
    New,
    /// An identical row was there: this request written before, its reply
    /// lost. Nothing was written.
    Same,
    /// A different row was there: the operation's own refusal.
    Conflict(String),
}

impl Inserted {
    /// The `result` of an `ok` reply: `New` or `Same`.
    fn result(&self) -> Value {
        json!({"inserted": *self == Inserted::New, "same": *self == Inserted::Same})
    }

    /// Read an `ok` reply's `result`.
    pub fn from_result(r: &Value) -> Result<Self> {
        match (r["inserted"].as_bool(), r["same"].as_bool()) {
            (Some(true), Some(false)) => Ok(Inserted::New),
            (Some(false), Some(true)) => Ok(Inserted::Same),
            _ => bail!("no inserted and same in {r}"),
        }
    }
}

/// An operation's own refusal, answered `conflict`.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Conflict(pub String);

/// One write operation with its checked arguments. [`Op::apply`] runs the
/// function the direct path also calls, so the SQL exists once.
enum Op {
    Upsert(Vec<VerdictRow>),
    RunsStart(RunsStartArgs, DateTime<Utc>),
    RunsProgress(RunsProgressArgs, DateTime<Utc>),
    RunsFinish(RunsFinishArgs, DateTime<Utc>),
    PostedInsert(PostedRowArgs),
    PostedStamp(PostedStampArgs),
    PostedPrepare(PostedRowArgs),
    PostedSetTaskRef(PostedSetTaskRefArgs),
    PostedLink(PostedLinkArgs),
    PostedRaise(PostedRaiseArgs),
    FeedbackRecord(FeedbackRecordArgs),
    FeedbackRevise(FeedbackReviseArgs),
    DigestedRecord(DigestedRecordArgs),
    UpsertRecords(Vec<RecordRow>, DateTime<Utc>),
    UpsertPapers(Vec<PaperRow>, DateTime<Utc>),
    HarvestPut(HarvestPut),
    NotAttempted {
        sets: Vec<String>,
        days: Vec<NaiveDate>,
        error: String,
        at: DateTime<Utc>,
    },
    OaiSetsReplace(OaiSetsArgs, DateTime<Utc>),
    StreamApply(StreamApplyArgs, DateTime<Utc>),
    StreamForget(String),
}

/// `harvests.put`'s arguments, checked.
struct HarvestPut {
    set: String,
    subset: Option<String>,
    day: NaiveDate,
    records: usize,
    skipped: usize,
    as_of: Option<DateTime<Utc>>,
    error: Option<String>,
    at: DateTime<Utc>,
}

impl Op {
    /// Parse and check `args` for `op`. `Err` is the refusal.
    fn parse(op: &str, args: Value) -> std::result::Result<Self, (Kind, String)> {
        fn args_of<T: serde::de::DeserializeOwned>(
            op: &str,
            args: Value,
        ) -> std::result::Result<T, (Kind, String)> {
            serde_json::from_value(args)
                .map_err(|e| (Kind::Invalid, format!("{op} arguments: {e}")))
        }
        fn time(at: &str) -> std::result::Result<DateTime<Utc>, (Kind, String)> {
            DateTime::parse_from_rfc3339(at)
                .map(|t| t.with_timezone(&Utc))
                .map_err(|e| (Kind::Invalid, format!("at {at:?}: {e}")))
        }
        fn pair(paper_id: &str, profile: &str) -> std::result::Result<(), (Kind, String)> {
            if paper_id.is_empty() || profile.is_empty() {
                return Err((
                    Kind::Invalid,
                    format!("paper_id and profile must not be empty: {paper_id:?} {profile:?}"),
                ));
            }
            Ok(())
        }
        fn day(d: &str) -> std::result::Result<NaiveDate, (Kind, String)> {
            NaiveDate::parse_from_str(d, "%Y-%m-%d")
                .ok()
                .filter(|p| p.to_string() == d)
                .ok_or_else(|| (Kind::Invalid, format!("day {d:?} is not YYYY-MM-DD")))
        }
        fn rows<T>(n: &[T]) -> std::result::Result<(), (Kind, String)> {
            if n.len() > MAX_ROWS {
                return Err((
                    Kind::Invalid,
                    format!("{} rows; at most {MAX_ROWS}", n.len()),
                ));
            }
            Ok(())
        }
        fn named(what: &str, v: &str) -> std::result::Result<(), (Kind, String)> {
            if v.is_empty() {
                return Err((Kind::Invalid, format!("{what} must not be empty")));
            }
            Ok(())
        }
        fn flag(verdict: &str) -> std::result::Result<(), (Kind, String)> {
            match verdict {
                "strong" | "weak" => Ok(()),
                _ => Err((Kind::Invalid, format!("verdict {verdict:?} is not a flag"))),
            }
        }
        match op {
            "judgements.upsert" => {
                let a: UpsertArgs = args_of(op, args)?;
                check_rows(&a.rows).map_err(|e| (Kind::Invalid, e))?;
                Ok(Op::Upsert(a.rows))
            }
            "runs.start" => {
                let a: RunsStartArgs = args_of(op, args)?;
                let at = time(&a.at)?;
                Ok(Op::RunsStart(a, at))
            }
            "runs.progress" => {
                let a: RunsProgressArgs = args_of(op, args)?;
                let at = time(&a.at)?;
                Ok(Op::RunsProgress(a, at))
            }
            "runs.finish" => {
                let a: RunsFinishArgs = args_of(op, args)?;
                let at = time(&a.at)?;
                Ok(Op::RunsFinish(a, at))
            }
            "posted.insert" | "posted.prepare" => {
                let a: PostedRowArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                flag(&a.verdict)?;
                time(&a.posted_at)?;
                Ok(if op == "posted.insert" {
                    Op::PostedInsert(a)
                } else {
                    Op::PostedPrepare(a)
                })
            }
            "posted.stamp" => {
                let a: PostedStampArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                time(&a.posted_at)?;
                Ok(Op::PostedStamp(a))
            }
            "posted.set_task_ref" => {
                let a: PostedSetTaskRefArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                flag(&a.verdict)?;
                if a.task_ref.is_empty() {
                    return Err((Kind::Invalid, "task_ref must not be empty".into()));
                }
                Ok(Op::PostedSetTaskRef(a))
            }
            "posted.link" => {
                let a: PostedLinkArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                pair(&a.paper_id, &a.link_of)?;
                flag(&a.verdict)?;
                time(&a.posted_at)?;
                Ok(Op::PostedLink(a))
            }
            "posted.raise" => {
                let a: PostedRaiseArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                Ok(Op::PostedRaise(a))
            }
            "feedback.record" => {
                let a: FeedbackRecordArgs = args_of(op, args)?;
                pair(&a.paper_id, &a.profile)?;
                if !matches!(a.answer.as_str(), "relevant" | "not-relevant" | "none") {
                    return Err((Kind::Invalid, format!("unknown answer {:?}", a.answer)));
                }
                time(&a.answered_at)?;
                Ok(Op::FeedbackRecord(a))
            }
            "feedback.revise" => {
                let a: FeedbackReviseArgs = args_of(op, args)?;
                named("task_ref", &a.task_ref)?;
                named("source", &a.source)?;
                if !matches!(a.answer.as_str(), "relevant" | "not-relevant") {
                    return Err((Kind::Invalid, format!("{:?} is not a revision", a.answer)));
                }
                time(&a.answered_at)?;
                Ok(Op::FeedbackRevise(a))
            }
            "digested.record" => {
                let a: DigestedRecordArgs = args_of(op, args)?;
                if a.rows.len() > MAX_DIGEST_ROWS {
                    return Err((
                        Kind::Invalid,
                        format!("{} rows; at most {MAX_DIGEST_ROWS}", a.rows.len()),
                    ));
                }
                if a.digest.is_empty() {
                    return Err((Kind::Invalid, "digest must not be empty".into()));
                }
                for r in &a.rows {
                    pair(&r.paper_id, &r.profile)?;
                    flag(&r.verdict)?;
                }
                Ok(Op::DigestedRecord(a))
            }
            "papers.upsert_records" => {
                let a: UpsertRecordsArgs = args_of(op, args)?;
                rows(&a.records)?;
                for r in &a.records {
                    named("id", &r.id)?;
                    day(&r.datestamp)?;
                    if !r.deleted && (r.title.is_none() || r.authors.is_none()) {
                        return Err((
                            Kind::Invalid,
                            format!("record {:?} is live and has no title or authors", r.id),
                        ));
                    }
                }
                let at = time(&a.at)?;
                Ok(Op::UpsertRecords(a.records, at))
            }
            "papers.upsert" => {
                let a: UpsertPapersArgs = args_of(op, args)?;
                rows(&a.papers)?;
                for p in &a.papers {
                    named("id", &p.id)?;
                    day(&p.datestamp)?;
                }
                let at = time(&a.at)?;
                Ok(Op::UpsertPapers(a.papers, at))
            }
            "harvests.put" => {
                let a: HarvestPutArgs = args_of(op, args)?;
                named("set", &a.set)?;
                if let Some(s) = &a.subset {
                    named("subset", s)?;
                }
                let as_of = a.as_of.as_deref().map(time).transpose()?;
                if as_of.is_none() == a.error.is_none() {
                    return Err((
                        Kind::Invalid,
                        "exactly one of as_of and error must be given".into(),
                    ));
                }
                Ok(Op::HarvestPut(HarvestPut {
                    day: day(&a.day)?,
                    at: time(&a.at)?,
                    set: a.set,
                    subset: a.subset,
                    records: a.records as usize,
                    skipped: a.skipped as usize,
                    as_of,
                    error: a.error,
                }))
            }
            "harvests.not_attempted" => {
                let a: NotAttemptedArgs = args_of(op, args)?;
                if a.sets.len().saturating_mul(a.days.len()) > MAX_ROWS {
                    return Err((
                        Kind::Invalid,
                        format!(
                            "{} sets on {} days; at most {MAX_ROWS} rows",
                            a.sets.len(),
                            a.days.len()
                        ),
                    ));
                }
                for s in &a.sets {
                    named("set", s)?;
                }
                let days = a
                    .days
                    .iter()
                    .map(|d| day(d))
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                Ok(Op::NotAttempted {
                    sets: a.sets,
                    days,
                    error: a.error,
                    at: time(&a.at)?,
                })
            }
            "oai_sets.replace" => {
                let a: OaiSetsArgs = args_of(op, args)?;
                named("base_url", &a.base_url)?;
                let at = time(&a.at)?;
                Ok(Op::OaiSetsReplace(a, at))
            }
            "stream.apply" => {
                let a: StreamApplyArgs = args_of(op, args)?;
                named("source", &a.source)?;
                rows(&a.papers)?;
                for p in &a.papers {
                    named("id", &p.id)?;
                }
                if let Some(end) = &a.end {
                    named("producer", &end.producer)?;
                }
                let at = time(&a.at)?;
                Ok(Op::StreamApply(a, at))
            }
            "stream.forget" => {
                let a: StreamForgetArgs = args_of(op, args)?;
                named("source", &a.source)?;
                Ok(Op::StreamForget(a.source))
            }
            _ => Err((
                Kind::Protocol,
                format!("unknown operation {op:?} in protocol version {PROTOCOL}"),
            )),
        }
    }

    fn name(&self) -> &'static str {
        match self {
            Op::Upsert(_) => "judgements.upsert",
            Op::RunsStart(..) => "runs.start",
            Op::RunsProgress(..) => "runs.progress",
            Op::RunsFinish(..) => "runs.finish",
            Op::PostedInsert(_) => "posted.insert",
            Op::PostedStamp(_) => "posted.stamp",
            Op::PostedPrepare(_) => "posted.prepare",
            Op::PostedSetTaskRef(_) => "posted.set_task_ref",
            Op::PostedLink(_) => "posted.link",
            Op::PostedRaise(_) => "posted.raise",
            Op::FeedbackRecord(_) => "feedback.record",
            Op::FeedbackRevise(_) => "feedback.revise",
            Op::DigestedRecord(_) => "digested.record",
            Op::UpsertRecords(..) => "papers.upsert_records",
            Op::UpsertPapers(..) => "papers.upsert",
            Op::HarvestPut(_) => "harvests.put",
            Op::NotAttempted { .. } => "harvests.not_attempted",
            Op::OaiSetsReplace(..) => "oai_sets.replace",
            Op::StreamApply(..) => "stream.apply",
            Op::StreamForget(_) => "stream.forget",
        }
    }

    fn rows(&self) -> usize {
        match self {
            Op::Upsert(rows) => rows.len(),
            Op::DigestedRecord(a) => a.rows.len(),
            Op::UpsertRecords(rows, _) => rows.len(),
            Op::UpsertPapers(rows, _) => rows.len(),
            Op::NotAttempted { sets, days, .. } => sets.len() * days.len(),
            Op::OaiSetsReplace(a, _) => a.sets.len(),
            Op::StreamApply(a, _) => a.papers.len(),
            _ => 1,
        }
    }

    /// Write on `conn`, in the caller's transaction; the reply's `result`.
    fn apply(&self, conn: &Connection) -> Result<Value> {
        use crate::runs;
        Ok(match self {
            Op::Upsert(rows) => {
                upsert(conn, rows)?;
                json!({"written": rows.len()})
            }
            Op::RunsStart(a, at) => {
                let id = runs::start_on(conn, &a.kind, a.done, a.total, a.url.as_deref(), *at)?;
                json!({ "id": id })
            }
            Op::RunsProgress(a, at) => {
                let changed = runs::update_progress_on(conn, a.id, a.done, a.total, *at)?;
                json!({ "changed": changed })
            }
            Op::RunsFinish(a, at) => {
                let changed = runs::finish_on(conn, a.id, a.done, a.total, &a.status, *at)?;
                json!({ "changed": changed })
            }
            Op::PostedInsert(a) => match crate::post::posted_insert(conn, a)? {
                Inserted::Conflict(e) => return Err(Conflict(e).into()),
                done => done.result(),
            },
            Op::PostedStamp(a) => json!({ "changed": crate::post::posted_stamp(conn, a)? }),
            Op::PostedPrepare(a) => json!({ "changed": crate::post::posted_prepare(conn, a)? }),
            Op::PostedSetTaskRef(a) => {
                json!({ "changed": crate::post::posted_set_task_ref(conn, a)? })
            }
            Op::PostedLink(a) => json!({ "changed": crate::post::posted_link(conn, a)? }),
            Op::PostedRaise(a) => json!({ "changed": crate::post::posted_raise(conn, a)? }),
            Op::FeedbackRecord(a) => match crate::post::feedback_record(conn, a)? {
                Inserted::Conflict(e) => return Err(Conflict(e).into()),
                done => done.result(),
            },
            Op::FeedbackRevise(a) => json!({ "changed": crate::post::feedback_revise(conn, a)? }),
            Op::DigestedRecord(a) => {
                crate::digest::insert_rows(conn, &a.rows, &a.digest)?;
                json!({ "written": a.rows.len() })
            }
            Op::UpsertRecords(rows, at) => {
                crate::db::upsert_record_rows(conn, rows, *at)?;
                json!({ "written": rows.len() })
            }
            Op::UpsertPapers(rows, at) => {
                crate::db::upsert_paper_rows(conn, rows, *at)?;
                json!({ "written": rows.len() })
            }
            Op::HarvestPut(h) => {
                let slot = match &h.subset {
                    None => crate::db::Slot::Set(&h.set),
                    Some(subset) => crate::db::Slot::Subset {
                        set: &h.set,
                        subset,
                    },
                };
                let attempts = crate::db::put_harvest(
                    conn,
                    slot,
                    h.day,
                    h.records,
                    h.skipped,
                    h.as_of,
                    h.error.as_deref(),
                    h.at,
                )?;
                json!({ "attempts": attempts })
            }
            Op::NotAttempted {
                sets,
                days,
                error,
                at,
            } => {
                let n = crate::db::record_not_attempted(conn, sets, days, error, *at)?;
                json!({ "inserted": n })
            }
            Op::OaiSetsReplace(a, at) => {
                crate::db::replace_listed_sets(conn, &a.base_url, &a.sets, *at)?;
                json!({ "written": a.sets.len() })
            }
            Op::StreamApply(a, at) => {
                crate::stream::apply_rows_on(conn, &a.source, &a.papers, a.end.as_ref(), *at)?;
                json!({ "written": a.papers.len() })
            }
            Op::StreamForget(source) => {
                json!({ "removed": crate::stream::forget_on(conn, source)? })
            }
        })
    }
}

/// `<db>.write.sock`, with the database's path resolved, as
/// [`crate::mirror::lock_path`] resolves it.
pub fn socket_path(db_path: &Path) -> Result<PathBuf> {
    let db_path = std::fs::canonicalize(db_path)
        .with_context(|| format!("resolving {}", db_path.display()))?;
    let mut path = db_path.into_os_string();
    path.push(".write.sock");
    Ok(PathBuf::from(path))
}

/// Insert `rows` into `judgements` on `conn`, in whatever transaction the
/// caller holds, keeping the first verdict for a pair that already has one
/// (docs/design-serve-writes.md, "Two verdicts for one pair"). This is
/// `judgements.upsert`, for `serve` and the direct path.
pub(crate) fn upsert(conn: &Connection, rows: &[VerdictRow]) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                 secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (paper_id, profile, model, prompt) DO NOTHING",
    )?;
    for r in rows {
        stmt.execute(params![
            r.paper_id,
            r.profile,
            r.model,
            r.prompt,
            r.verdict,
            r.matches,
            r.reason,
            r.secs,
            r.judged_at,
            r.mechanism
        ])?;
    }
    Ok(())
}

/// Write `rows` to `db` directly: one row as one statement, more in one
/// `BEGIN IMMEDIATE` transaction.
pub fn write_direct(db: &mut Db, rows: &[VerdictRow]) -> Result<()> {
    match rows {
        [] => Ok(()),
        [_] => upsert(&db.conn, rows),
        _ => {
            let tx = db
                .conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
            upsert(&tx, rows)?;
            tx.commit()?;
            Ok(())
        }
    }
}

/// Why a row is refused, or `None` if it may be stored.
fn invalid_row(r: &VerdictRow) -> Option<String> {
    if r.paper_id.is_empty() || r.profile.is_empty() || r.model.is_empty() || r.prompt.is_empty() {
        return Some(format!(
            "paper_id, profile, model and prompt must not be empty: {:?} {:?}",
            r.paper_id, r.profile
        ));
    }
    if crate::judge::Verdict::parse(&r.verdict).is_none() {
        return Some(format!("unknown verdict {:?}", r.verdict));
    }
    None
}

/// Why a batch of verdicts is refused: too many rows, or a row that fails
/// [`invalid_row`].
fn check_rows(rows: &[VerdictRow]) -> std::result::Result<(), String> {
    if rows.len() > MAX_ROWS {
        return Err(format!("{} rows; at most {MAX_ROWS}", rows.len()));
    }
    match rows.iter().find_map(invalid_row) {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// How long a write through `serve` is retried before it fails
/// (docs/design-serve-writes.md, "The retry rule").
pub const RETRY_FOR: Duration = Duration::from_secs(10 * 60);
/// The wait before the first retry; it doubles up to [`MAX_WAIT`].
const FIRST_WAIT: Duration = Duration::from_millis(500);
/// The longest wait between two attempts.
const MAX_WAIT: Duration = Duration::from_secs(30);
/// Longest reply a client reads, in bytes.
const MAX_REPLY: usize = 64 * 1024;
/// The variable that chooses where every command that writes through
/// `serve` writes: `serve` (the default) or `direct`.
pub const WRITES_ENV: &str = "RESEARCHER_WRITES";

/// The timings of the retry rule. [`Retry::default`] is what the commands
/// use; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retry {
    /// No attempt starts once this has passed since the first. Zero means
    /// one attempt and no retry.
    pub retry_for: Duration,
    /// How long one attempt may take to send its request and read the
    /// reply.
    pub reply_timeout: Duration,
    /// The wait before the first retry; it doubles up to `max_wait`.
    pub first_wait: Duration,
    /// The longest wait between two attempts.
    pub max_wait: Duration,
}

impl Default for Retry {
    fn default() -> Self {
        Self {
            retry_for: RETRY_FOR,
            reply_timeout: REPLY_TIMEOUT,
            first_wait: FIRST_WAIT,
            max_wait: MAX_WAIT,
        }
    }
}

impl Retry {
    /// The same timings with one attempt and no retry.
    pub fn once(self) -> Self {
        Self {
            retry_for: Duration::ZERO,
            ..self
        }
    }
}

/// Where a command writes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// On the command's own connection, as before `serve` took writes.
    Direct,
    /// Through the `serve` listening on a socket, under the retry rule.
    Serve(Serve),
}

/// The `serve` a [`Target::Serve`] writes through.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Serve {
    pub socket: PathBuf,
    pub retry: Retry,
}

impl Target {
    /// Through the `serve` listening on `socket`, with the default timings.
    pub fn serve(socket: PathBuf) -> Self {
        Target::Serve(Serve {
            socket,
            retry: Retry::default(),
        })
    }
}

/// The value of [`WRITES_ENV`], or of a command's own switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Writes {
    Serve,
    Direct,
}

impl Writes {
    /// `given`, a command's own switch, if it is set; else `env`, the value
    /// of [`WRITES_ENV`]; else `serve`. An empty `env` counts as unset.
    pub fn choose(given: Option<Writes>, env: Option<&str>) -> Result<Writes> {
        if let Some(w) = given {
            return Ok(w);
        }
        match env.map(str::trim) {
            None | Some("") | Some("serve") => Ok(Writes::Serve),
            Some("direct") => Ok(Writes::Direct),
            Some(other) => bail!("{WRITES_ENV}={other:?}: expected serve or direct"),
        }
    }

    /// [`Writes::choose`] with [`WRITES_ENV`] read from the environment.
    pub fn from_env(given: Option<Writes>) -> Result<Writes> {
        let env = std::env::var(WRITES_ENV).ok();
        Self::choose(given, env.as_deref())
    }

    /// The [`Target`] for the database at `db_path`.
    pub fn target(self, db_path: &Path) -> Result<Target> {
        Ok(match self {
            Writes::Direct => Target::Direct,
            Writes::Serve => Target::serve(socket_path(db_path)?),
        })
    }
}

/// What became of a write sent with [`send`].
#[derive(Debug, Clone, PartialEq)]
pub enum Sent {
    /// `serve` wrote it; the reply's `result`.
    Written(Value),
    /// `serve` answered `conflict`, the operation's own refusal; its error.
    Conflict(String),
    /// The caller writes it directly. `unknown_outcome`: an earlier attempt
    /// may have been written, as in [`Failed::unknown_outcome`]; a direct
    /// write then writes it again.
    Direct { why: Direct, unknown_outcome: bool },
}

/// Why a write goes directly.
#[derive(Debug, Clone, PartialEq)]
pub enum Direct {
    /// No `serve` listens on the socket: no socket file, a socket file left
    /// by a killed `serve`, or a path too long for a socket.
    NoServe(String),
    /// The `serve` listening cannot take the write: it answered `schema` or
    /// `protocol`, or is a version 1 `serve`.
    Cannot(String),
}

/// A write through `serve` that failed: refused for good, or not written
/// when its `retry_for` had passed.
#[derive(Debug, thiserror::Error)]
#[error("{error}")]
pub struct Failed {
    pub error: String,
    /// The write was retried until its `retry_for` passed.
    pub retries_used_up: bool,
    /// An attempt may have been written: after the request was sent, it
    /// had no reply within `reply_timeout`, its connection closed, its
    /// reply could not be read, or the reply was `ok` with no result.
    pub unknown_outcome: bool,
}

/// One attempt's outcome.
pub(crate) enum Attempt {
    Reply(Reply),
    /// The connect found no `serve` listening.
    NoServe(std::io::Error),
    /// No reply. `sent`: the whole request was sent, so `serve` may write
    /// it.
    Lost {
        error: String,
        sent: bool,
    },
    /// Neither a reply nor a reason to retry: another connect error, such
    /// as `EACCES`, or a reply that cannot be read. `sent` as in
    /// [`Attempt::Lost`].
    Broken {
        error: String,
        sent: bool,
    },
}

/// 128 random bits in hex, from the system's random source. Should that
/// fail, a hash of the time, the process and a counter, under a random
/// key, which is unique enough for the 15 minutes `serve` keeps an id.
fn new_id() -> String {
    let mut bits = [0u8; 16];
    if File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bits))
        .is_err()
    {
        use std::hash::{BuildHasher, Hasher};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        for half in bits.chunks_mut(8) {
            let mut h = std::collections::hash_map::RandomState::new().build_hasher();
            h.write_u128(
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos(),
            );
            h.write_u32(std::process::id());
            h.write_usize(n);
            half.copy_from_slice(&h.finish().to_le_bytes());
        }
    }
    bits.iter().map(|b| format!("{b:02x}")).collect()
}

/// The most [`attempt`] gives one write to the socket, in bytes.
const SEND_PIECE: usize = 4096;

/// Send `line` on a new connection and read one reply line, the send and
/// the reply within `timeout` together. The connect is a plain blocking
/// one (docs/design-serve-writes.md, "The retry rule").
fn attempt(socket: &Path, line: &[u8], timeout: Duration) -> Attempt {
    match connect(socket) {
        Ok(stream) => exchange(&stream, line, timeout),
        Err(Unreached::NoServe(e)) => Attempt::NoServe(e),
        Err(Unreached::Broken(error)) => Attempt::Broken { error, sent: false },
    }
}

/// Why [`connect`] failed.
pub(crate) enum Unreached {
    /// No `serve` listens: no socket file, a socket file left by a killed
    /// `serve`, or a path too long for a socket.
    NoServe(std::io::Error),
    /// Another error, such as `EACCES`.
    Broken(String),
}

/// Connect to `socket`.
pub(crate) fn connect(socket: &Path) -> std::result::Result<UnixStream, Unreached> {
    use std::io::ErrorKind;
    UnixStream::connect(socket).map_err(|e| {
        if matches!(
            e.kind(),
            ErrorKind::NotFound | ErrorKind::ConnectionRefused | ErrorKind::InvalidInput
        ) {
            Unreached::NoServe(e)
        } else {
            Unreached::Broken(format!("connecting to {}: {e}", socket.display()))
        }
    })
}

/// Send `line` on `stream` and read one reply line, the send and the reply
/// within `timeout` together. The judge's claims connection sends each of
/// its requests this way, on one connection for the run.
pub(crate) fn exchange(stream: &UnixStream, line: &[u8], timeout: Duration) -> Attempt {
    use std::io::ErrorKind;
    let deadline = Instant::now() + timeout;
    // A zero timeout is refused by the socket calls.
    let left = || {
        deadline
            .saturating_duration_since(Instant::now())
            .max(Duration::from_millis(1))
    };
    let not_sent = |e: &dyn std::fmt::Display| Attempt::Lost {
        error: format!("sending the request: {e}"),
        sent: false,
    };
    // In pieces, with the time left set for each: the kernel starts the
    // socket's timeout again whenever the peer reads some of a write, so one
    // large write to a slow reader has no bound.
    let mut rest = line;
    while !rest.is_empty() {
        if Instant::now() >= deadline {
            return not_sent(&format!("not taken within {} ms", timeout.as_millis()));
        }
        if let Err(e) = stream.set_write_timeout(Some(left())) {
            return not_sent(&e);
        }
        match (&*stream).write(&rest[..rest.len().min(SEND_PIECE)]) {
            Ok(0) => return not_sent(&"the connection takes no more"),
            Ok(n) => rest = &rest[n..],
            // Out of time: the check above ends the send.
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) => {}
            Err(e) => return not_sent(&e),
        }
    }
    let no_reply = || Attempt::Lost {
        error: format!("no reply within {} ms", timeout.as_millis()),
        sent: true,
    };
    let mut reply = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if Instant::now() >= deadline {
            return no_reply();
        }
        // macOS refuses this with EINVAL once the peer has closed; the read
        // then returns what it sent, or end of file, without blocking.
        let _ = stream.set_read_timeout(Some(left()));
        match (&*stream).read(&mut buf) {
            Ok(0) => {
                return Attempt::Lost {
                    error: "serve closed the connection without a reply".into(),
                    sent: true,
                };
            }
            Ok(n) => {
                reply.extend_from_slice(&buf[..n]);
                if let Some(end) = reply.iter().position(|&b| b == b'\n') {
                    reply.truncate(end);
                    break;
                }
                if reply.len() > MAX_REPLY {
                    return Attempt::Broken {
                        error: format!("a reply longer than {MAX_REPLY} bytes"),
                        sent: true,
                    };
                }
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                return no_reply();
            }
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => {
                return Attempt::Lost {
                    error: format!("reading the reply: {e}"),
                    sent: true,
                };
            }
        }
    }
    match serde_json::from_slice::<Reply>(&reply) {
        Ok(r) => Attempt::Reply(r),
        Err(e) => Attempt::Broken {
            error: format!(
                "a malformed reply ({e}): {:?}",
                String::from_utf8_lossy(&reply)
            ),
            sent: true,
        },
    }
}

/// Send operation `op` with `args` to the `serve` listening on `socket`
/// and apply the retry rule (docs/design-serve-writes.md, "The retry
/// rule"): retry `database`, `pending`, a reply timeout and a closed
/// connection with the same request id until `retry.retry_for` has passed,
/// the last wait cut so that one attempt starts as it ends;
/// answer [`Sent::Direct`] when no `serve` listens or the one listening
/// cannot take it; fail on any other refusal. `retries` counts the retries
/// made.
pub fn send(
    socket: &Path,
    op: &str,
    args: &Value,
    retry: &Retry,
    retries: &mut usize,
) -> std::result::Result<Sent, Failed> {
    let mut line = serde_json::to_vec(&Request {
        v: PROTOCOL,
        schema: SCHEMA_VERSION,
        id: new_id(),
        op: op.to_string(),
        args: args.clone(),
        judgements: Vec::new(),
    })
    .expect("a request serialises");
    line.push(b'\n');
    let first = Instant::now();
    let mut wait = retry.first_wait;
    let mut unknown_outcome = false;
    let fail = |error: String, retries_used_up: bool, unknown_outcome: bool| Failed {
        error: format!("{op} through serve at {}: {error}", socket.display()),
        retries_used_up,
        unknown_outcome,
    };
    // `serve` refuses a line over MAX_LINE and closes the connection while
    // the client may still be sending, which the client would see as a lost
    // connection and retry for `retry_for`. Such a request is not sent; it
    // fails at once, unless no `serve` listens, when it is written directly.
    if line.len() > MAX_LINE {
        return match connect(socket) {
            Err(Unreached::NoServe(e)) => Ok(Sent::Direct {
                why: Direct::NoServe(format!("connecting to {}: {e}", socket.display())),
                unknown_outcome: false,
            }),
            Err(Unreached::Broken(error)) => Err(fail(error, false, false)),
            Ok(_) => Err(fail(
                format!(
                    "a request of {} bytes, over the {MAX_LINE} bytes serve reads; not sent",
                    line.len()
                ),
                false,
                false,
            )),
        };
    }
    loop {
        // The last error, and the text to log with a retry: a refusal is
        // logged by its kind, so a retried `database` does not log
        // serve's "database is locked".
        let (error, logged) = match attempt(socket, &line, retry.reply_timeout) {
            Attempt::NoServe(e) => {
                return Ok(Sent::Direct {
                    why: Direct::NoServe(format!("connecting to {}: {e}", socket.display())),
                    unknown_outcome,
                });
            }
            Attempt::Broken { error, sent } => {
                return Err(fail(error, false, unknown_outcome || sent));
            }
            Attempt::Lost { error, sent } => {
                unknown_outcome |= sent;
                (error.clone(), error)
            }
            Attempt::Reply(r) if r.ok => {
                return match r.result {
                    Some(result) => Ok(Sent::Written(result)),
                    None => Err(fail("an ok reply with no result".into(), false, true)),
                };
            }
            Attempt::Reply(r) => {
                let kind = r.kind.unwrap_or_default();
                let error = r.error.unwrap_or_default();
                let refused = format!("serve refused it ({kind}): {error}");
                match kind.as_str() {
                    "database" | "pending" => (refused, format!("serve answered {kind}")),
                    "schema" | "protocol" => {
                        return Ok(Sent::Direct {
                            why: Direct::Cannot(refused),
                            unknown_outcome,
                        });
                    }
                    // A version 1 serve's answer to a version 2 request.
                    "invalid" if error.starts_with("protocol version") => {
                        return Ok(Sent::Direct {
                            why: Direct::Cannot(refused),
                            unknown_outcome,
                        });
                    }
                    "conflict" => return Ok(Sent::Conflict(error)),
                    _ => return Err(fail(refused, false, unknown_outcome)),
                }
            }
        };
        // The wait is cut to the time left, so the last attempt starts as
        // `retry_for` ends rather than up to one wait before it.
        let Some(left) = retry
            .retry_for
            .checked_sub(first.elapsed())
            .filter(|l| !l.is_zero())
        else {
            return Err(fail(error, !retry.retry_for.is_zero(), unknown_outcome));
        };
        let this_wait = wait.min(left);
        warn!(
            op,
            error = logged,
            wait_ms = this_wait.as_millis() as u64,
            "retrying a write"
        );
        std::thread::sleep(this_wait);
        wait = (wait * 2).min(retry.max_wait);
        *retries += 1;
    }
}

/// How many writes a command made, and how: what a run prints at its end.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Counts {
    /// Writes `serve` took.
    pub via_serve: usize,
    /// Writes made on the command's own connection.
    pub direct: usize,
    /// Retries of writes through `serve`.
    pub retries: usize,
}

impl Counts {
    /// The line a command logs at the end of its run.
    pub fn summary(&self) -> String {
        format!(
            "writes: {} through serve, {} directly, {} retries",
            self.via_serve, self.direct, self.retries
        )
    }
}

/// One command's writes through `serve`, or directly, with what a run
/// prints at its end. Each write is decided on its own: nothing but the
/// counts and the once-per-run log lines is kept from one write to the
/// next.
pub struct Client {
    target: Target,
    /// Writes `serve` took.
    pub via_serve: usize,
    /// Writes made on the command's own connection.
    pub direct: usize,
    /// Retries of writes through `serve`.
    pub retries: usize,
    /// Writes that found no `serve` listening.
    pub no_serve: usize,
    /// Whether a write was retried until its `retry_for` passed.
    pub retries_used_up: bool,
    /// Whether the last write that returned an error may have been written
    /// all the same: after an attempt through `serve` sent its request, it
    /// had no reply, lost its connection, got a reply that could not be read
    /// or an `ok` with no result, or `serve` answered `ok` with a result the
    /// caller could not read.
    pub may_have_written: bool,
    told_no_serve: bool,
    warned_cannot: bool,
}

impl Client {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            via_serve: 0,
            direct: 0,
            retries: 0,
            no_serve: 0,
            retries_used_up: false,
            may_have_written: false,
            told_no_serve: false,
            warned_cannot: false,
        }
    }

    pub fn target(&self) -> &Target {
        &self.target
    }

    /// The counts a run prints at its end.
    pub fn counts(&self) -> Counts {
        Counts {
            via_serve: self.via_serve,
            direct: self.direct,
            retries: self.retries,
        }
    }

    /// The timings a write through `serve` uses, with `retry_for` in place
    /// of the target's; `None` for [`Target::Direct`].
    pub fn retry_for(&self, retry_for: Duration) -> Option<Retry> {
        match &self.target {
            Target::Serve(s) => Some(Retry {
                retry_for,
                ..s.retry
            }),
            Target::Direct => None,
        }
    }

    /// Write `op` with `args`: through `serve` under the retry rule, with
    /// `retry` in place of the target's timings if given, and `result`
    /// reading `serve`'s result; or with `direct` when the target is
    /// [`Target::Direct`] or `serve` says to write directly. A `conflict`
    /// reply is an error.
    pub fn write<T>(
        &mut self,
        op: &str,
        args: impl Serialize,
        retry: Option<Retry>,
        direct: impl FnOnce() -> Result<T>,
        result: impl FnOnce(Value) -> Result<T>,
    ) -> Result<T> {
        self.write_or_conflict(op, args, retry, direct, result, |error| {
            bail!("{op}: serve refused it (conflict): {error}")
        })
    }

    /// [`Client::write`], with a `conflict` reply, the operation's own
    /// refusal, passed to `conflict` with its error.
    pub fn write_or_conflict<T>(
        &mut self,
        op: &str,
        args: impl Serialize,
        retry: Option<Retry>,
        direct: impl FnOnce() -> Result<T>,
        result: impl FnOnce(Value) -> Result<T>,
        conflict: impl FnOnce(String) -> Result<T>,
    ) -> Result<T> {
        self.may_have_written = false;
        let Target::Serve(serve) = &self.target else {
            let t = direct()?;
            self.direct += 1;
            return Ok(t);
        };
        let args = serde_json::to_value(args)?;
        let retry = retry.unwrap_or(serve.retry);
        let sent = send(&serve.socket, op, &args, &retry, &mut self.retries);
        let (why, unknown_outcome) = match sent {
            Ok(Sent::Written(r)) => {
                self.via_serve += 1;
                let read = result(r).with_context(|| format!("{op}: serve's result"));
                self.may_have_written = read.is_err();
                return read;
            }
            Ok(Sent::Conflict(error)) => return conflict(error),
            Ok(Sent::Direct {
                why,
                unknown_outcome,
            }) => (why, unknown_outcome),
            Err(e) => {
                self.retries_used_up |= e.retries_used_up;
                self.may_have_written = e.unknown_outcome;
                return Err(e.into());
            }
        };
        let reason = match &why {
            Direct::NoServe(error) => {
                self.no_serve += 1;
                if !self.told_no_serve {
                    self.told_no_serve = true;
                    info!(socket = %serve.socket.display(), error,
                          "no serve listening; writing directly");
                }
                "no serve listening"
            }
            Direct::Cannot(error) => {
                if !self.warned_cannot {
                    self.warned_cannot = true;
                    warn!(socket = %serve.socket.display(), error,
                          "serve cannot take this command's writes; writing directly. \
                           Restart researcher-serve after an upgrade");
                }
                "serve cannot take it"
            }
        };
        match direct().with_context(|| format!("{op}, written directly ({reason})")) {
            Ok(t) => {
                self.direct += 1;
                Ok(t)
            }
            Err(e) => {
                self.may_have_written = unknown_outcome;
                Err(e)
            }
        }
    }

    /// The line a command logs at the end of its run.
    pub fn summary(&self) -> String {
        self.counts().summary()
    }
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true)
}

/// `runs.start`, or [`crate::runs::start`] directly: the new row's id.
pub fn run_start(
    client: &mut Client,
    db: &Db,
    kind: &str,
    done: Option<i64>,
    total: Option<i64>,
    url: Option<&str>,
    at: DateTime<Utc>,
) -> Result<i64> {
    let args = RunsStartArgs {
        kind: kind.to_string(),
        done,
        total,
        url: url.map(str::to_string),
        at: rfc3339(at),
    };
    client.write(
        "runs.start",
        args,
        None,
        || crate::runs::start(db, kind, done, total, url, at),
        |r| r["id"].as_i64().with_context(|| format!("no id in {r}")),
    )
}

/// `runs.progress`, or [`crate::runs::update_progress`] directly.
pub fn run_progress(
    client: &mut Client,
    db: &Db,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    at: DateTime<Utc>,
    retry: Option<Retry>,
) -> Result<()> {
    let args = RunsProgressArgs {
        id,
        done,
        total,
        at: rfc3339(at),
    };
    client.write(
        "runs.progress",
        args,
        retry,
        || crate::runs::update_progress(db, id, done, total, at),
        |_| Ok(()),
    )
}

/// `runs.finish`, or [`crate::runs::finish`] directly.
#[allow(clippy::too_many_arguments)]
pub fn run_finish(
    client: &mut Client,
    db: &Db,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    status: &str,
    at: DateTime<Utc>,
    retry: Option<Retry>,
) -> Result<()> {
    let args = RunsFinishArgs {
        id,
        done,
        total,
        status: status.to_string(),
        at: rfc3339(at),
    };
    client.write(
        "runs.finish",
        args,
        retry,
        || crate::runs::finish(db, id, done, total, status, at),
        |_| Ok(()),
    )
}

/// The judge's writes: its verdicts in batches, and its `runs` row.
pub struct Writer {
    client: Client,
    /// Verdicts `serve` wrote.
    pub via_serve: usize,
    /// Verdicts written on the judge's connection.
    pub direct: usize,
    /// Verdict writes on the judge's connection, each one statement or one
    /// transaction.
    pub direct_writes: usize,
}

impl Writer {
    pub fn new(target: Target) -> Self {
        Self {
            client: Client::new(target),
            via_serve: 0,
            direct: 0,
            direct_writes: 0,
        }
    }

    /// Rows to buffer before a write: 64 when writing through `serve`,
    /// whether a batch then goes through `serve` or directly, and 1 for
    /// [`Target::Direct`], so each verdict is stored when it arrives.
    pub fn batch_rows(&self) -> usize {
        match self.client.target() {
            Target::Serve(_) => 64,
            Target::Direct => 1,
        }
    }

    /// Retries of writes through `serve`.
    pub fn retries(&self) -> usize {
        self.client.retries
    }

    /// Writes that found no `serve` listening.
    pub fn no_serve(&self) -> usize {
        self.client.no_serve
    }

    /// Whether a write was retried until its `retry_for` passed. The run
    /// then spends no more time on `serve`: its last `runs.finish` is one
    /// attempt.
    pub fn retries_used_up(&self) -> bool {
        self.client.retries_used_up
    }

    /// The timings for one attempt and no retry.
    fn once(&self) -> Option<Retry> {
        match self.client.target() {
            Target::Serve(s) => Some(s.retry.once()),
            Target::Direct => None,
        }
    }

    /// Store `rows`: through `serve` under the retry rule, or directly when
    /// no `serve` listens or it cannot take them. An error means the write
    /// failed.
    pub fn write(&mut self, db: &mut Db, rows: &[VerdictRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        let n = rows.len();
        let mut wrote_direct = false;
        self.client.write(
            "judgements.upsert",
            json!({ "rows": rows }),
            None,
            || {
                wrote_direct = true;
                write_direct(db, rows)
            },
            |r| match r["written"].as_u64() {
                Some(w) if w as usize == n => Ok(()),
                _ => bail!("serve answered {r} for {n} rows"),
            },
        )?;
        if wrote_direct {
            self.direct += n;
            self.direct_writes += 1;
        } else {
            self.via_serve += n;
        }
        Ok(())
    }

    /// Start the judge's `runs` row; its id.
    pub fn run_start(
        &mut self,
        db: &Db,
        total: usize,
        url: &str,
        at: DateTime<Utc>,
    ) -> Result<i64> {
        run_start(
            &mut self.client,
            db,
            "judge",
            Some(0),
            Some(total as i64),
            Some(url),
            at,
        )
    }

    /// Update the row's `done`: one attempt, since the next update carries
    /// the count. The caller warns on an error and goes on.
    pub fn run_progress(&mut self, db: &Db, id: i64, done: usize, at: DateTime<Utc>) -> Result<()> {
        let once = self.once();
        run_progress(&mut self.client, db, id, Some(done as i64), None, at, once)
    }

    /// Finish the row: one attempt once a write has used up its retries,
    /// else with the retry rule.
    pub fn run_finish(
        &mut self,
        db: &Db,
        id: i64,
        done: usize,
        total: usize,
        status: &str,
        at: DateTime<Utc>,
    ) -> Result<()> {
        let retry = if self.retries_used_up() {
            self.once()
        } else {
            None
        };
        run_finish(
            &mut self.client,
            db,
            id,
            Some(done as i64),
            Some(total as i64),
            status,
            at,
            retry,
        )
    }
}

/// Called by `serve` inside each write's transaction, after the operation
/// and before the commit, with the operation's name. An error is taken as
/// the operation's error. For tests: one can hold a write, or inject a
/// SQLite error such as `SQLITE_FULL`.
pub type Hook = Arc<dyn Fn(&str) -> rusqlite::Result<()> + Send + Sync>;

/// How a [`Listener`] writes. [`Settings::default`] is what `serve` uses.
#[derive(Clone)]
pub struct Settings {
    /// How long a write waits for another connection's lock before it is
    /// refused with `database`.
    pub busy_timeout: Duration,
    /// See [`Hook`].
    pub before_commit: Option<Hook>,
    /// How long a connection may wait between requests before `serve`
    /// closes it, unless it is a claims connection.
    pub idle_timeout: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            busy_timeout: BUSY_TIMEOUT,
            before_commit: None,
            idle_timeout: IDLE_TIMEOUT,
        }
    }
}

/// What a lookup in [`Replays`] found.
enum Seen {
    /// Not seen; now marked in progress.
    New,
    /// An earlier attempt is being written.
    Writing,
    /// Answered before, with this reply.
    Done(Reply),
}

enum Entry {
    Writing,
    Done(Reply, Instant),
}

/// The request ids `serve` has seen (docs/design-serve-writes.md,
/// "Replays"): in progress, or answered `ok` or `conflict` within
/// [`REPLAY_FOR`].
#[derive(Default)]
struct Replays(Mutex<HashMap<String, Entry>>);

impl Replays {
    /// Look `id` up and, if it is new, mark it in progress, in one step
    /// under one lock, so two attempts cannot both find it new.
    fn begin(&self, id: &str) -> Seen {
        self.begin_at(id, Instant::now())
    }

    fn begin_at(&self, id: &str, now: Instant) -> Seen {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        seen.retain(|_, e| match e {
            Entry::Writing => true,
            Entry::Done(_, at) => now.duration_since(*at) < REPLAY_FOR,
        });
        match seen.get(id) {
            Some(Entry::Writing) => Seen::Writing,
            Some(Entry::Done(reply, _)) => Seen::Done(reply.clone()),
            None => {
                seen.insert(id.to_string(), Entry::Writing);
                Seen::New
            }
        }
    }

    /// Record the answer to `id`: keep it if it is `ok` or `conflict`,
    /// since the request was written or was the operation's own refusal;
    /// otherwise clear the id, since nothing was written.
    fn end(&self, id: &str, reply: &Reply) {
        let mut seen = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if reply.ok || reply.kind.as_deref() == Some(Kind::Conflict.as_str()) {
            seen.insert(id.to_string(), Entry::Done(reply.clone(), Instant::now()));
        } else {
            seen.remove(id);
        }
    }

    fn clear(&self, id: &str) {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).remove(id);
    }
}

/// The in-progress mark of one id. Dropped without [`Mark::end`], as when
/// the write panics, it clears the id: nothing was written.
struct Mark<'a> {
    replays: &'a Replays,
    id: &'a str,
    ended: bool,
}

impl Mark<'_> {
    fn end(mut self, reply: &Reply) {
        self.replays.end(self.id, reply);
        self.ended = true;
    }
}

impl Drop for Mark<'_> {
    fn drop(&mut self) {
        if !self.ended {
            self.replays.clear(self.id);
        }
    }
}

/// What every connection thread shares.
struct Shared {
    /// The one write connection; its mutex makes `serve` one writer.
    conn: Mutex<Connection>,
    stop: AtomicBool,
    written: AtomicUsize,
    streams: Mutex<Vec<(u64, UnixStream)>>,
    replays: Replays,
    before_commit: Option<Hook>,
    idle_timeout: Duration,
    /// The judges' claims, each owned by the connection that took it.
    claims: crate::claims::Table,
}

/// One open connection's place in [`Shared::streams`], given up when its
/// thread ends, by a panic too, so a panic cannot use up a connection.
struct Slot {
    shared: Arc<Shared>,
    id: u64,
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.shared
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(i, _)| *i != self.id);
    }
}

/// Why a write did not commit.
enum WriteError {
    /// `serve` is stopping; nothing was written.
    Stopping,
    /// The database is at this schema version, not [`SCHEMA_VERSION`].
    Schema(i64),
    /// The operation, `BEGIN IMMEDIATE`, the hook or the commit failed.
    Failed(anyhow::Error),
}

/// `serve`'s side: a thread accepting connections on `<db>.write.sock`.
pub struct Listener {
    socket: PathBuf,
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    _lock: File,
}

impl Listener {
    /// Open the database at `db_path` read-write and listen on its socket.
    /// `Ok(None)` when another `serve` holds `<db>.serve-lock`, and so owns
    /// the socket. Fails if the database is not at [`SCHEMA_VERSION`]:
    /// `serve` does not migrate.
    pub fn start(db_path: &Path) -> Result<Option<Self>> {
        Self::start_with(db_path, Settings::default())
    }

    /// [`Listener::start`] with `settings`.
    pub fn start_with(db_path: &Path, settings: Settings) -> Result<Option<Self>> {
        let Some(lock) = crate::mirror::try_lock_runs(db_path, "serve")? else {
            return Ok(None);
        };
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-write", db_path.display()))?;
        conn.busy_timeout(settings.busy_timeout)?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA_VERSION {
            bail!(
                "{} has schema version {version}, not {SCHEMA_VERSION}; serve does not migrate, \
                 so run another command on it first (fetch, for example)",
                db_path.display()
            );
        }
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let socket = socket_path(db_path)?;
        let listener = bind_private(&socket)?;
        let shared = Arc::new(Shared {
            conn: Mutex::new(conn),
            stop: AtomicBool::new(false),
            written: AtomicUsize::new(0),
            streams: Mutex::default(),
            replays: Replays::default(),
            before_commit: settings.before_commit,
            idle_timeout: settings.idle_timeout,
            claims: crate::claims::Table::default(),
        });
        let thread = {
            let shared = shared.clone();
            std::thread::spawn(move || accept(listener, shared))
        };
        Ok(Some(Self {
            socket,
            shared,
            thread: Some(thread),
            _lock: lock,
        }))
    }

    /// The socket's path.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Verdicts written since start, by version 1 requests and
    /// `judgements.upsert`.
    pub fn written(&self) -> usize {
        self.shared.written.load(Ordering::SeqCst)
    }

    /// Stop accepting, close every open connection and remove the socket.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for (_, s) in self
            .shared
            .streams
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
        {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
        let _ = std::fs::remove_file(&self.socket);
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if self.thread.is_some() {
            self.shut();
        }
    }
}

/// Bind `socket` with mode 0600. The socket is bound at a temporary name
/// and renamed once its mode is set, so it is never at `socket` with
/// another mode. The rename replaces a socket left at `socket` by a
/// stopped `serve`; the caller holds the serve lock, so no running `serve`
/// owns it.
fn bind_private(socket: &Path) -> Result<UnixListener> {
    let mut tmp = socket.as_os_str().to_owned();
    tmp.push(format!(".{}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let _ = std::fs::remove_file(&tmp);
    let listener =
        UnixListener::bind(&tmp).with_context(|| format!("binding {}", tmp.display()))?;
    let placed = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))
        .and_then(|()| std::fs::rename(&tmp, socket));
    if let Err(e) = placed {
        let _ = std::fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("placing {}", socket.display()));
    }
    Ok(listener)
}

fn accept(listener: UnixListener, shared: Arc<Shared>) {
    // Non-blocking, polled, so a stop is seen within ACCEPT_POLL whatever
    // happened to the socket file.
    if let Err(e) = listener.set_nonblocking(true) {
        warn!("the write socket accepts nothing: {e}");
        return;
    }
    let mut next_id = 0u64;
    while !shared.stop.load(Ordering::SeqCst) {
        let stream = match listener.accept() {
            Ok((s, _)) => s,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(ACCEPT_POLL);
                continue;
            }
            Err(e) => {
                // Such as EMFILE: wait longer, so the warning repeats at
                // most once a second.
                warn!("accepting a write connection: {e}");
                std::thread::sleep(Duration::from_secs(1));
                continue;
            }
        };
        // An accepted socket inherits O_NONBLOCK on macOS, not on Linux.
        if let Err(e) = stream
            .set_nonblocking(false)
            .and_then(|()| stream.set_read_timeout(Some(shared.idle_timeout)))
            .and_then(|()| stream.set_write_timeout(Some(shared.idle_timeout)))
        {
            warn!("setting up a write connection: {e}");
            continue;
        }
        let id = next_id;
        next_id += 1;
        {
            let mut open = shared.streams.lock().unwrap_or_else(|e| e.into_inner());
            if open.len() >= MAX_CONNECTIONS {
                warn!("{MAX_CONNECTIONS} write connections are open; closing a new one");
                continue;
            }
            match stream.try_clone() {
                Ok(c) => open.push((id, c)),
                Err(e) => {
                    warn!("cloning a write connection: {e}");
                    continue;
                }
            }
        }
        let slot = Slot {
            shared: shared.clone(),
            id,
        };
        std::thread::spawn(move || handle(stream, &slot.shared, slot.id));
    }
}

/// What a connection carries, decided by its first request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    /// No request yet.
    New,
    /// Writes: one request, as clients send it, or several.
    Write,
    /// A judge's `claims.*` requests, for its whole run.
    Claims,
}

/// Drops a claims connection's claims when its thread ends, by a panic
/// too.
struct Holder<'a> {
    shared: &'a Shared,
    conn: u64,
    role: Role,
}

impl Drop for Holder<'_> {
    fn drop(&mut self) {
        if self.role == Role::Claims {
            let n = self.shared.claims.drop_conn(self.conn);
            if n > 0 {
                info!(pairs = n, "a claims connection closed; its claims are free");
            }
        }
    }
}

/// Answer requests on connection `conn` until it closes.
fn handle(stream: UnixStream, shared: &Shared, conn: u64) {
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut holder = Holder {
        shared,
        conn,
        role: Role::New,
    };
    loop {
        let mut line = Vec::new();
        match reader
            .by_ref()
            .take(MAX_LINE as u64 + 1)
            .read_until(b'\n', &mut line)
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        if shared.stop.load(Ordering::SeqCst) {
            return;
        }
        let too_long = line.len() > MAX_LINE;
        // A version 2 line that ends at the connection's close is not
        // written: its client may have run out of time just before the
        // newline, and then counts the attempt as not sent.
        let unterminated = !too_long && line.last() != Some(&b'\n') && is_v2(&line);
        let mut text = if too_long {
            serde_json::to_vec(&ReplyV1::refused(
                "invalid",
                format!("a request line longer than {MAX_LINE} bytes"),
            ))
        } else if unterminated {
            serde_json::to_vec(&Reply::refused(
                Kind::Invalid,
                "a request with no newline: the connection closed before its end",
            ))
        } else {
            let was = holder.role;
            let text = answer(&line, shared, conn, &mut holder.role);
            // A judge can go minutes between takes, or sit in a write's
            // retries, so a claims connection waits for its next request
            // for as long as the judge runs.
            if was != Role::Claims
                && holder.role == Role::Claims
                && reader.get_ref().set_read_timeout(None).is_err()
            {
                return;
            }
            text
        }
        .expect("a reply serialises");
        text.push(b'\n');
        if out.write_all(&text).is_err() || too_long || unterminated {
            return;
        }
    }
}

/// Whether `line` is a version 2 request, by its `v`.
fn is_v2(line: &[u8]) -> bool {
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    matches!(
        serde_json::from_slice::<Version>(line),
        Ok(Version { v: PROTOCOL })
    )
}

/// The reply line, without its newline, to one request line on connection
/// `conn`, whose role the request may decide.
fn answer(line: &[u8], shared: &Shared, conn: u64, role: &mut Role) -> serde_json::Result<Vec<u8>> {
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    match serde_json::from_slice::<Version>(line) {
        Ok(Version { v: PROTOCOL }) => serde_json::to_vec(&answer_v2(line, shared, conn, role)),
        // A line with no version, or version 1, is answered as version 1
        // answered it.
        Err(_) | Ok(Version { v: PROTOCOL_V1 }) => {
            if *role == Role::Claims {
                return serde_json::to_vec(&ReplyV1::refused(
                    "invalid",
                    "a write on a claims connection",
                ));
            }
            *role = Role::Write;
            serde_json::to_vec(&answer_v1(line, shared))
        }
        Ok(Version { v }) => serde_json::to_vec(&Reply::refused(
            Kind::Protocol,
            format!("protocol version {v}; serve speaks {PROTOCOL_V1} and {PROTOCOL}"),
        )),
    }
}

/// Answer a version 1 request as version 1 did: every write error is
/// `database`.
fn answer_v1(line: &[u8], shared: &Shared) -> ReplyV1 {
    let req: RequestV1 = match serde_json::from_slice(line) {
        Ok(r) => r,
        Err(e) => return ReplyV1::refused("invalid", format!("not a request: {e}")),
    };
    if req.v != PROTOCOL_V1 {
        return ReplyV1::refused(
            "invalid",
            format!("protocol version {}, not {PROTOCOL_V1}", req.v),
        );
    }
    if req.schema != SCHEMA_VERSION {
        return ReplyV1::refused("schema", schema_error(req.schema));
    }
    if let Err(e) = check_rows(&req.judgements) {
        return ReplyV1::refused("invalid", e);
    }
    let n = req.judgements.len();
    match write(shared, &Op::Upsert(req.judgements)) {
        Ok(_) => ReplyV1 {
            ok: true,
            written: n,
            kind: None,
            error: None,
        },
        Err(WriteError::Stopping) => ReplyV1::refused("database", "serve is stopping"),
        Err(WriteError::Schema(version)) => {
            ReplyV1::refused("schema", database_schema_error(version))
        }
        Err(WriteError::Failed(e)) => {
            warn!("writing a batch of verdicts: {e:#}");
            ReplyV1::refused("database", format!("{e:#}"))
        }
    }
}

/// Answer a version 2 request: a `claims.*` request from the claims
/// table, a write through the request-id cache.
fn answer_v2(line: &[u8], shared: &Shared, conn: u64, role: &mut Role) -> Reply {
    let req: Request = match serde_json::from_slice(line) {
        Ok(r) => r,
        Err(e) => return Reply::refused(Kind::Invalid, format!("not a request: {e}")),
    };
    if req.schema != SCHEMA_VERSION {
        return Reply::refused(Kind::Schema, schema_error(req.schema));
    }
    if !req.judgements.is_empty() {
        return Reply::refused(
            Kind::Invalid,
            "judgements must be empty in a version 2 request",
        );
    }
    if req.op.starts_with("claims.") {
        // The first request decides: a connection that has carried a write
        // takes no claims, since writes do not keep their connection open
        // and its claims would be dropped with it.
        if *role == Role::Write {
            return Reply::refused(Kind::Invalid, "claims on a write connection");
        }
        *role = Role::Claims;
        return match shared.claims.answer(conn, &req.op, req.args) {
            Ok(result) => Reply::done(result),
            Err((kind, error)) => Reply::refused(kind, error),
        };
    }
    if *role == Role::Claims {
        return Reply::refused(Kind::Invalid, "a write on a claims connection");
    }
    *role = Role::Write;
    let op = match Op::parse(&req.op, req.args) {
        Ok(op) => op,
        Err((kind, error)) => return Reply::refused(kind, error),
    };
    if req.id.len() != 32 || !req.id.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Reply::refused(
            Kind::Invalid,
            format!("id {:?} is not 32 hex digits", req.id),
        );
    }
    let mark = match shared.replays.begin(&req.id) {
        Seen::New => Mark {
            replays: &shared.replays,
            id: &req.id,
            ended: false,
        },
        Seen::Writing => {
            return Reply::refused(
                Kind::Pending,
                format!("an earlier attempt of request {} is being written", req.id),
            );
        }
        Seen::Done(reply) => {
            info!(
                id = req.id,
                op = op.name(),
                "answered a retried request from memory"
            );
            return reply;
        }
    };
    let reply = match write(shared, &op) {
        Ok(result) => Reply::done(result),
        Err(WriteError::Stopping) => Reply::refused(Kind::Database, "serve is stopping"),
        Err(WriteError::Schema(version)) => {
            Reply::refused(Kind::Schema, database_schema_error(version))
        }
        Err(WriteError::Failed(e)) => {
            let kind = op_error_kind(&e);
            let error = format!("{e:#}");
            match kind {
                Kind::Storage => error!(
                    op = op.name(),
                    id = req.id,
                    error,
                    "serve cannot write the database until someone acts"
                ),
                _ => warn!(
                    op = op.name(),
                    id = req.id,
                    kind = kind.as_str(),
                    error,
                    "a write was refused"
                ),
            }
            Reply::refused(kind, error)
        }
    };
    mark.end(&reply);
    reply
}

fn schema_error(writer: i64) -> String {
    format!(
        "the writer has schema version {writer}, serve has {SCHEMA_VERSION}; \
         restart researcher-serve after an upgrade"
    )
}

fn database_schema_error(version: i64) -> String {
    format!(
        "the database has schema version {version}, serve has {SCHEMA_VERSION}; \
         restart researcher-serve"
    )
}

/// Write `op` on the write connection in one `BEGIN IMMEDIATE`
/// transaction, after checking the database's schema version, and log the
/// write with its waits; the reply's `result`.
fn write(shared: &Shared, op: &Op) -> std::result::Result<Value, WriteError> {
    let asked = Instant::now();
    let mut conn = shared.conn.lock().unwrap_or_else(|e| e.into_inner());
    let mutex_wait = asked.elapsed();
    if shared.stop.load(Ordering::SeqCst) {
        return Err(WriteError::Stopping);
    }
    let ms = |d: Duration| d.as_millis() as u64;
    let begun = Instant::now();
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|e| {
            warn!(
                op = op.name(),
                rows = op.rows(),
                mutex_wait_ms = ms(mutex_wait),
                lock_wait_ms = ms(begun.elapsed()),
                "a write did not get the database's write lock"
            );
            WriteError::Failed(e.into())
        })?;
    let lock_wait = begun.elapsed();
    let version: i64 = tx
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .map_err(|e| WriteError::Failed(e.into()))?;
    if version != SCHEMA_VERSION {
        return Err(WriteError::Schema(version));
    }
    let wrote = Instant::now();
    let result = op.apply(&tx).map_err(WriteError::Failed)?;
    if let Some(hook) = &shared.before_commit {
        hook(op.name()).map_err(|e| WriteError::Failed(e.into()))?;
    }
    let write_time = wrote.elapsed();
    let committing = Instant::now();
    tx.commit().map_err(|e| WriteError::Failed(e.into()))?;
    let commit_time = committing.elapsed();
    drop(conn);
    if let Op::Upsert(rows) = op {
        shared.written.fetch_add(rows.len(), Ordering::SeqCst);
    }
    let total = asked.elapsed();
    if total > SLOW_WRITE {
        warn!(
            op = op.name(),
            rows = op.rows(),
            mutex_wait_ms = ms(mutex_wait),
            lock_wait_ms = ms(lock_wait),
            write_ms = ms(write_time),
            commit_ms = ms(commit_time),
            total_ms = ms(total),
            "a slow write"
        );
    } else {
        info!(
            op = op.name(),
            rows = op.rows(),
            mutex_wait_ms = ms(mutex_wait),
            lock_wait_ms = ms(lock_wait),
            write_ms = ms(write_time),
            commit_ms = ms(commit_time),
            total_ms = ms(total),
            "wrote a request"
        );
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn code(c: std::os::raw::c_int) -> rusqlite::Error {
        rusqlite::Error::SqliteFailure(ffi::Error::new(c), None)
    }

    #[test]
    fn error_kind_retries_only_what_passes() {
        for c in [ffi::SQLITE_BUSY, ffi::SQLITE_LOCKED, ffi::SQLITE_PROTOCOL] {
            assert_eq!(error_kind(&code(c)), Kind::Database, "code {c}");
        }
        // Extended codes of the retried ones are retried too.
        for c in [ffi::SQLITE_BUSY_SNAPSHOT, ffi::SQLITE_LOCKED_SHAREDCACHE] {
            assert_eq!(error_kind(&code(c)), Kind::Database, "code {c}");
        }
        for c in [
            ffi::SQLITE_IOERR,
            ffi::SQLITE_IOERR_READ,
            ffi::SQLITE_IOERR_WRITE,
            ffi::SQLITE_IOERR_FSYNC,
            ffi::SQLITE_IOERR_SHORT_READ,
            ffi::SQLITE_IOERR_LOCK,
            ffi::SQLITE_FULL,
            ffi::SQLITE_CORRUPT,
            ffi::SQLITE_NOTADB,
            ffi::SQLITE_READONLY,
            ffi::SQLITE_CANTOPEN,
            ffi::SQLITE_PERM,
        ] {
            assert_eq!(error_kind(&code(c)), Kind::Storage, "code {c}");
        }
        for c in [
            ffi::SQLITE_CONSTRAINT,
            ffi::SQLITE_CONSTRAINT_TRIGGER,
            ffi::SQLITE_CONSTRAINT_PRIMARYKEY,
            ffi::SQLITE_MISMATCH,
            ffi::SQLITE_TOOBIG,
            ffi::SQLITE_RANGE,
        ] {
            assert_eq!(error_kind(&code(c)), Kind::Invalid, "code {c}");
        }
        // Not from SQLite: not retried blind.
        assert_eq!(
            error_kind(&rusqlite::Error::InvalidParameterCount(1, 2)),
            Kind::Storage
        );
    }

    #[test]
    fn a_second_verdict_for_a_pair_keeps_the_first() {
        let mut db = Db::open_in_memory().unwrap();
        let row = |verdict: &str, judged_at: &str| VerdictRow {
            paper_id: "2611.00001".into(),
            profile: "p".into(),
            model: "m".into(),
            prompt: "h".into(),
            verdict: verdict.into(),
            matches: "[]".into(),
            reason: "r".into(),
            mechanism: None,
            secs: 1.0,
            judged_at: judged_at.into(),
        };
        upsert(&db.conn, &[row("strong", "2026-12-18T00:00:00Z")]).unwrap();
        // Again, one row and a batch, as serve and the direct path write.
        upsert(&db.conn, &[row("none", "2026-12-18T01:00:00Z")]).unwrap();
        write_direct(
            &mut db,
            &[
                row("weak", "2026-12-18T02:00:00Z"),
                row("none", "2026-12-18T03:00:00Z"),
            ],
        )
        .unwrap();
        let stored: (String, String) = db
            .conn
            .query_row("SELECT verdict, judged_at FROM judgements", [], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap();
        assert_eq!(
            stored,
            ("strong".to_string(), "2026-12-18T00:00:00Z".to_string())
        );
    }

    #[test]
    fn a_command_switch_wins_over_researcher_writes() {
        use Writes::{Direct, Serve};
        assert_eq!(Writes::choose(None, None).unwrap(), Serve);
        assert_eq!(Writes::choose(None, Some("")).unwrap(), Serve);
        assert_eq!(Writes::choose(None, Some("direct")).unwrap(), Direct);
        assert_eq!(Writes::choose(Some(Serve), Some("direct")).unwrap(), Serve);
        assert_eq!(Writes::choose(Some(Direct), None).unwrap(), Direct);
        let e = Writes::choose(None, Some("both")).unwrap_err().to_string();
        assert!(e.contains("RESEARCHER_WRITES"), "{e}");
    }

    #[test]
    fn a_request_id_is_32_hex_digits_and_new_each_time() {
        let (a, b) = (new_id(), new_id());
        assert_eq!(a.len(), 32);
        assert!(a.bytes().all(|c| c.is_ascii_hexdigit()), "{a}");
        assert_ne!(a, b);
    }

    #[test]
    fn an_argument_an_operation_refuses_is_invalid() {
        assert_eq!(
            op_error_kind(&anyhow::anyhow!("no run with id 7")),
            Kind::Invalid
        );
        let e = anyhow::Error::from(code(ffi::SQLITE_BUSY)).context("writing");
        assert_eq!(op_error_kind(&e), Kind::Database);
    }

    #[test]
    fn an_id_is_marked_once_and_cleared_unless_kept() {
        let r = Replays::default();
        assert!(matches!(r.begin("a"), Seen::New));
        assert!(matches!(r.begin("a"), Seen::Writing));
        r.end("a", &Reply::refused(Kind::Database, "busy"));
        assert!(matches!(r.begin("a"), Seen::New));
        let ok = Reply::done(json!({"id": 1}));
        r.end("a", &ok);
        assert!(matches!(r.begin("a"), Seen::Done(ref x) if *x == ok));
        // A mark dropped without an answer, as in a panic, clears the id.
        assert!(matches!(r.begin("b"), Seen::New));
        drop(Mark {
            replays: &r,
            id: "b",
            ended: false,
        });
        assert!(matches!(r.begin("b"), Seen::New));
    }

    #[test]
    fn an_answer_is_forgotten_after_replay_for() {
        let r = Replays::default();
        assert!(matches!(r.begin("a"), Seen::New));
        r.end("a", &Reply::done(json!({"id": 1})));
        assert!(matches!(r.begin("writing"), Seen::New));
        let now = Instant::now();
        assert!(matches!(r.begin_at("a", now), Seen::Done(_)));
        // Any later request evicts it, and leaves one still being written.
        let later = now + REPLAY_FOR;
        assert!(matches!(r.begin_at("b", later), Seen::New));
        assert!(!r.0.lock().unwrap().contains_key("a"));
        assert!(matches!(r.begin_at("writing", later), Seen::Writing));
    }
}
