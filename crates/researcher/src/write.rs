//! Writes through `serve` (docs/design-write-api.md and
//! docs/design-serve-writes.md).
//!
//! `serve` listens on a Unix socket at `<db>.write.sock` ([`Listener`]) and
//! writes each request it receives in one transaction. The judge sends its
//! verdicts there in batches ([`Writer`]) and writes a batch directly when
//! `serve` does not take it.
//!
//! The protocol is one JSON object per line in each direction. Version 2
//! is a [`Request`] naming an operation (`op`) and a [`Reply`] carrying its
//! `result`. Version 1, the judge's batch of verdicts ([`RequestV1`] and
//! [`ReplyV1`]), is what a 0.9.6 judge sends; `serve` still answers it as
//! version 1 did, and the [`Writer`] still sends it until the client moves
//! to version 2.

use crate::db::{Db, SCHEMA_VERSION};
use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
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
/// How long the judge waits for a reply. `serve` waits up to 30 s for the
/// write lock.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `serve` waits for the write lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `serve` waits for a request on an open connection before
/// closing it. A writer sends one request per connection.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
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
    /// unchanged on every retry of it.
    pub id: String,
    /// The operation, such as `runs.start`.
    pub op: String,
    /// The operation's arguments: [`UpsertArgs`], [`RunsStartArgs`],
    /// [`RunsProgressArgs`] or [`RunsFinishArgs`].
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

/// The `kind` for an operation's error: [`error_kind`] for a SQLite error,
/// and `invalid` for an argument the operation refused, which is the only
/// other error an operation returns.
fn op_error_kind(e: &anyhow::Error) -> Kind {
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

/// One write operation with its checked arguments. [`Op::apply`] runs the
/// function the direct path also calls, so the SQL exists once.
enum Op {
    Upsert(Vec<VerdictRow>),
    RunsStart(RunsStartArgs, DateTime<Utc>),
    RunsProgress(RunsProgressArgs, DateTime<Utc>),
    RunsFinish(RunsFinishArgs, DateTime<Utc>),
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
        }
    }

    fn rows(&self) -> usize {
        match self {
            Op::Upsert(rows) => rows.len(),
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

/// Upsert `rows` into `judgements` on `conn`, in whatever transaction the
/// caller holds. This is `judgements.upsert`, for `serve` and the direct
/// path.
pub(crate) fn upsert(conn: &Connection, rows: &[VerdictRow]) -> Result<()> {
    let mut stmt = conn.prepare_cached(
        "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches, reason,
                                 secs, judged_at, mechanism)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
         ON CONFLICT (paper_id, profile, model, prompt) DO UPDATE SET
             verdict = excluded.verdict, matches = excluded.matches, reason = excluded.reason,
             secs = excluded.secs, judged_at = excluded.judged_at,
             mechanism = excluded.mechanism",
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

/// Where the judge writes its verdicts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// Each verdict in its own statement, on the judge's connection.
    Direct,
    /// In batches through the `serve` listening on this socket, falling
    /// back to direct writes.
    Serve(PathBuf),
}

/// The judge's side: sends batches to `serve` and writes a batch directly
/// when `serve` does not take it. After the first fallback it writes
/// directly, one row at a time, for the rest of its life (one judge run).
pub struct Writer {
    target: Target,
    fell_back: bool,
    /// Verdicts `serve` wrote.
    pub via_serve: usize,
    /// Verdicts written on the judge's connection.
    pub direct: usize,
    /// Writes on the judge's connection, each one statement or one
    /// transaction.
    pub direct_writes: usize,
}

impl Writer {
    pub fn new(target: Target) -> Self {
        Self {
            target,
            fell_back: false,
            via_serve: 0,
            direct: 0,
            direct_writes: 0,
        }
    }

    /// Rows to buffer before a write: 64 while writing through `serve`, and
    /// 1 for direct writes, so each verdict is stored when it arrives.
    pub fn batch_rows(&self) -> usize {
        match self.target {
            Target::Serve(_) if !self.fell_back => 64,
            _ => 1,
        }
    }

    /// Store `rows`: through `serve` if it takes them, else directly. An
    /// error means the direct write failed.
    pub fn write(&mut self, db: &mut Db, rows: &[VerdictRow]) -> Result<()> {
        if rows.is_empty() {
            return Ok(());
        }
        if let Target::Serve(socket) = &self.target
            && !self.fell_back
        {
            match send(socket, rows) {
                Ok(()) => {
                    self.via_serve += rows.len();
                    return Ok(());
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    if e.downcast_ref::<std::io::Error>().is_some_and(|e| {
                        matches!(
                            e.kind(),
                            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
                        )
                    }) {
                        // No serve on this host or for this database, as
                        // for a backfill on a laptop. ConnectionRefused is
                        // the socket file of a serve that was killed.
                        info!(socket = %socket.display(), error,
                              "no serve to take the verdicts; writing them directly");
                    } else {
                        warn!(socket = %socket.display(), error,
                              "serve did not take a batch of verdicts; writing them \
                               directly for the rest of this run");
                    }
                    self.fell_back = true;
                }
            }
        }
        write_direct(db, rows)?;
        self.direct += rows.len();
        self.direct_writes += 1;
        Ok(())
    }
}

/// Send `rows` to the `serve` listening on `socket`, on a new connection,
/// as a version 1 request, and wait up to [`REPLY_TIMEOUT`] for its reply.
/// A version 2 `serve` answers it as version 1 did.
fn send(socket: &Path, rows: &[VerdictRow]) -> Result<()> {
    let stream = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    let mut line = serde_json::to_vec(&RequestV1 {
        v: PROTOCOL_V1,
        schema: SCHEMA_VERSION,
        judgements: rows.to_vec(),
    })?;
    line.push(b'\n');
    (&stream).write_all(&line).context("sending a batch")?;
    let mut reply = String::new();
    let n = BufReader::new(&stream)
        .take(64 * 1024)
        .read_line(&mut reply)
        .context("reading the reply")?;
    if n == 0 {
        bail!("serve closed the connection without a reply");
    }
    let reply: ReplyV1 = serde_json::from_str(&reply)
        .with_context(|| format!("a malformed reply: {:?}", reply.trim_end()))?;
    if !reply.ok {
        bail!(
            "serve refused the batch ({}): {}",
            reply.kind.unwrap_or_default(),
            reply.error.unwrap_or_default()
        );
    }
    if reply.written != rows.len() {
        bail!("serve wrote {} of {} rows", reply.written, rows.len());
    }
    Ok(())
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
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            busy_timeout: BUSY_TIMEOUT,
            before_commit: None,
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
            .and_then(|()| stream.set_read_timeout(Some(IDLE_TIMEOUT)))
            .and_then(|()| stream.set_write_timeout(Some(IDLE_TIMEOUT)))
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
        std::thread::spawn(move || handle(stream, &slot.shared));
    }
}

/// Answer requests on one connection until it closes.
fn handle(stream: UnixStream, shared: &Shared) {
    let Ok(mut out) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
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
        let mut text = if too_long {
            serde_json::to_vec(&ReplyV1::refused(
                "invalid",
                format!("a request line longer than {MAX_LINE} bytes"),
            ))
        } else {
            answer(&line, shared)
        }
        .expect("a reply serialises");
        text.push(b'\n');
        if out.write_all(&text).is_err() || too_long {
            return;
        }
    }
}

/// The reply line, without its newline, to one request line.
fn answer(line: &[u8], shared: &Shared) -> serde_json::Result<Vec<u8>> {
    #[derive(Deserialize)]
    struct Version {
        v: u32,
    }
    match serde_json::from_slice::<Version>(line) {
        Ok(Version { v: PROTOCOL }) => serde_json::to_vec(&answer_v2(line, shared)),
        // A line with no version, or version 1, is answered as version 1
        // answered it.
        Err(_) | Ok(Version { v: PROTOCOL_V1 }) => serde_json::to_vec(&answer_v1(line, shared)),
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

/// Answer a version 2 request, through the request-id cache.
fn answer_v2(line: &[u8], shared: &Shared) -> Reply {
    let req: Request = match serde_json::from_slice(line) {
        Ok(r) => r,
        Err(e) => return Reply::refused(Kind::Invalid, format!("not a request: {e}")),
    };
    if req.schema != SCHEMA_VERSION {
        return Reply::refused(Kind::Schema, schema_error(req.schema));
    }
    let op = match Op::parse(&req.op, req.args) {
        Ok(op) => op,
        Err((kind, error)) => return Reply::refused(kind, error),
    };
    if !req.judgements.is_empty() {
        return Reply::refused(
            Kind::Invalid,
            "judgements must be empty in a version 2 request",
        );
    }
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
