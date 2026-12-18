//! The judge's verdicts written through `serve` (docs/design-write-api.md).
//!
//! `serve` listens on a Unix socket at `<db>.write.sock` ([`Listener`]) and
//! writes each batch of verdicts it receives in one transaction. The judge
//! sends its verdicts there in batches ([`Writer`]) and writes a batch
//! directly when `serve` does not take it.
//!
//! The protocol is one JSON object per line in each direction: a
//! [`Request`] from the judge, a [`Reply`] from `serve`.

use crate::db::{Db, SCHEMA_VERSION};
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// The protocol version. Raise it when [`Request`] or [`Reply`] changes;
/// `serve` refuses a version it does not know, and the judge then writes
/// directly.
pub const PROTOCOL: u32 = 1;
/// Most rows `serve` accepts in one request.
pub const MAX_ROWS: usize = 1000;
/// Longest request line `serve` reads, in bytes.
pub const MAX_LINE: usize = 4 << 20;
/// Connections `serve` handles at once; a further one is closed.
pub const MAX_CONNECTIONS: usize = 8;
/// How long the judge waits for a reply. `serve` waits up to 30 s for the
/// write lock.
pub const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
/// How long `serve` waits for the write lock.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `serve` waits for a request on an open connection before
/// closing it. The judge sends one request per connection.
const IDLE_TIMEOUT: Duration = Duration::from_secs(60);
/// How often the accept loop checks for a stop.
const ACCEPT_POLL: Duration = Duration::from_millis(50);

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

/// A batch of verdicts from the judge.
#[derive(Debug, Serialize, Deserialize)]
pub struct Request {
    /// [`PROTOCOL`] of the sender.
    pub v: u32,
    /// [`SCHEMA_VERSION`] of the sender.
    pub schema: i64,
    pub judgements: Vec<VerdictRow>,
}

/// `serve`'s answer to a [`Request`].
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Reply {
    pub ok: bool,
    #[serde(default)]
    pub written: usize,
    /// `schema`, `invalid` or `database` when `ok` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl Reply {
    fn refused(kind: &str, error: impl Into<String>) -> Self {
        Reply {
            ok: false,
            written: 0,
            kind: Some(kind.to_string()),
            error: Some(error.into()),
        }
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
/// caller holds.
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
                    if e.downcast_ref::<std::io::Error>()
                        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
                    {
                        // No serve on this host or for this database, as
                        // for a backfill on a laptop.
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
/// and wait up to [`REPLY_TIMEOUT`] for its reply.
fn send(socket: &Path, rows: &[VerdictRow]) -> Result<()> {
    let stream = UnixStream::connect(socket)
        .with_context(|| format!("connecting to {}", socket.display()))?;
    stream.set_read_timeout(Some(REPLY_TIMEOUT))?;
    stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
    let mut line = serde_json::to_vec(&Request {
        v: PROTOCOL,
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
    let reply: Reply = serde_json::from_str(&reply)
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

/// `serve`'s side: a thread accepting connections on `<db>.write.sock`.
pub struct Listener {
    socket: PathBuf,
    stop: Arc<AtomicBool>,
    written: Arc<AtomicUsize>,
    streams: Arc<Mutex<Vec<(u64, UnixStream)>>>,
    thread: Option<std::thread::JoinHandle<()>>,
    _lock: File,
}

impl Listener {
    /// Open the database at `db_path` read-write and listen on its socket.
    /// `Ok(None)` when another `serve` holds `<db>.serve-lock`, and so owns
    /// the socket. Fails if the database is not at [`SCHEMA_VERSION`]:
    /// `serve` does not migrate.
    pub fn start(db_path: &Path) -> Result<Option<Self>> {
        let Some(lock) = crate::mirror::try_lock_runs(db_path, "serve")? else {
            return Ok(None);
        };
        let conn = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("opening {} read-write", db_path.display()))?;
        conn.busy_timeout(BUSY_TIMEOUT)?;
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
        let conn = Arc::new(Mutex::new(conn));
        let stop = Arc::new(AtomicBool::new(false));
        let written = Arc::new(AtomicUsize::new(0));
        let streams: Arc<Mutex<Vec<(u64, UnixStream)>>> = Arc::default();
        let thread = {
            let (stop, written, streams) = (stop.clone(), written.clone(), streams.clone());
            std::thread::spawn(move || accept(listener, conn, stop, written, streams))
        };
        Ok(Some(Self {
            socket,
            stop,
            written,
            streams,
            thread: Some(thread),
            _lock: lock,
        }))
    }

    /// The socket's path.
    pub fn socket(&self) -> &Path {
        &self.socket
    }

    /// Rows written since start.
    pub fn written(&self) -> usize {
        self.written.load(Ordering::SeqCst)
    }

    /// Stop accepting, close every open connection and remove the socket.
    pub fn stop(mut self) {
        self.shut();
    }

    fn shut(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for (_, s) in self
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

/// How often [`Retry`] tries [`Listener::start`] again.
pub const RETRY_INTERVAL: Duration = Duration::from_secs(60);

/// `serve`'s retry of [`Listener::start`] after it failed, as when the
/// database has an older schema version because the daily run has not
/// migrated it yet. A thread tries again every `interval` and holds the
/// listener once it starts, so the write socket appears without a restart.
/// It stops trying when another `serve` holds the lock. Dropping it stops
/// the thread and the listener.
pub struct Retry {
    stop: Arc<AtomicBool>,
    listener: Arc<Mutex<Option<Listener>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Retry {
    pub fn spawn(db_path: &Path, interval: Duration) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let listener: Arc<Mutex<Option<Listener>>> = Arc::default();
        let thread = {
            let (stop, listener, db_path) = (stop.clone(), listener.clone(), db_path.to_owned());
            std::thread::spawn(move || {
                loop {
                    let until = Instant::now() + interval;
                    while Instant::now() < until {
                        if stop.load(Ordering::SeqCst) {
                            return;
                        }
                        std::thread::sleep(ACCEPT_POLL.min(interval));
                    }
                    match Listener::start(&db_path) {
                        Ok(Some(l)) => {
                            eprintln!("taking the judge's verdicts on {}", l.socket().display());
                            *listener.lock().unwrap_or_else(|e| e.into_inner()) = Some(l);
                            return;
                        }
                        Ok(None) => return,
                        Err(e) => info!("still serving without a write socket: {e:#}"),
                    }
                }
            })
        };
        Self {
            stop,
            listener,
            thread: Some(thread),
        }
    }

    /// Rows written by the listener, once it has started; 0 before.
    pub fn written(&self) -> usize {
        self.listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map_or(0, Listener::written)
    }

    /// The socket's path once the listener has started.
    pub fn socket(&self) -> Option<PathBuf> {
        self.listener
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|l| l.socket().to_owned())
    }
}

impl Drop for Retry {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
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

fn accept(
    listener: UnixListener,
    conn: Arc<Mutex<Connection>>,
    stop: Arc<AtomicBool>,
    written: Arc<AtomicUsize>,
    streams: Arc<Mutex<Vec<(u64, UnixStream)>>>,
) {
    // Non-blocking, polled, so a stop is seen within ACCEPT_POLL whatever
    // happened to the socket file.
    if let Err(e) = listener.set_nonblocking(true) {
        warn!("the write socket accepts nothing: {e}");
        return;
    }
    let mut next_id = 0u64;
    while !stop.load(Ordering::SeqCst) {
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
            let mut open = streams.lock().unwrap_or_else(|e| e.into_inner());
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
        let (conn, stop, written, streams) =
            (conn.clone(), stop.clone(), written.clone(), streams.clone());
        std::thread::spawn(move || {
            handle(stream, &conn, &stop, &written);
            streams
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|(i, _)| *i != id);
        });
    }
}

/// Answer requests on one connection until it closes.
fn handle(stream: UnixStream, conn: &Mutex<Connection>, stop: &AtomicBool, written: &AtomicUsize) {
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
            Ok(0) | Err(e) => info!("still serving without a write socket: {e:#}"),
            Ok(_) => {}
        }
        if stop.load(Ordering::SeqCst) {
            return;
        }
        let too_long = line.len() > MAX_LINE;
        let reply = if too_long {
            Reply::refused(
                "invalid",
                format!("a request line longer than {MAX_LINE} bytes"),
            )
        } else {
            answer(&line, conn, stop, written)
        };
        let mut text = serde_json::to_vec(&reply).expect("a reply serialises");
        text.push(b'\n');
        if out.write_all(&text).is_err() || too_long {
            return;
        }
    }
}

fn answer(
    line: &[u8],
    conn: &Mutex<Connection>,
    stop: &AtomicBool,
    written: &AtomicUsize,
) -> Reply {
    let req: Request = match serde_json::from_slice(line) {
        Ok(r) => r,
        Err(e) => return Reply::refused("invalid", format!("not a request: {e}")),
    };
    if req.v != PROTOCOL {
        return Reply::refused(
            "invalid",
            format!("protocol version {}, not {PROTOCOL}", req.v),
        );
    }
    if req.schema != SCHEMA_VERSION {
        return Reply::refused(
            "schema",
            format!(
                "the writer has schema version {}, serve has {SCHEMA_VERSION}; \
                 restart researcher-serve after an upgrade",
                req.schema
            ),
        );
    }
    if req.judgements.len() > MAX_ROWS {
        return Reply::refused(
            "invalid",
            format!("{} rows; at most {MAX_ROWS}", req.judgements.len()),
        );
    }
    if let Some(e) = req.judgements.iter().find_map(invalid_row) {
        return Reply::refused("invalid", e);
    }
    let mut conn = conn.lock().unwrap_or_else(|e| e.into_inner());
    if stop.load(Ordering::SeqCst) {
        return Reply::refused("database", "serve is stopping");
    }
    let asked = Instant::now();
    let result = (|| -> Result<std::result::Result<(Duration, Duration), i64>> {
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let waited = asked.elapsed();
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version != SCHEMA_VERSION {
            return Ok(Err(version));
        }
        let t = Instant::now();
        upsert(&tx, &req.judgements)?;
        tx.commit()?;
        Ok(Ok((waited, t.elapsed())))
    })();
    match result {
        Ok(Ok((waited, took))) => {
            let n = req.judgements.len();
            written.fetch_add(n, Ordering::SeqCst);
            info!(
                rows = n,
                lock_wait_ms = waited.as_millis() as u64,
                write_ms = took.as_millis() as u64,
                "wrote a batch of verdicts"
            );
            Reply {
                ok: true,
                written: n,
                kind: None,
                error: None,
            }
        }
        Ok(Err(version)) => Reply::refused(
            "schema",
            format!(
                "the database has schema version {version}, serve has {SCHEMA_VERSION}; \
                 restart researcher-serve"
            ),
        ),
        Err(e) => {
            warn!("writing a batch of verdicts: {e:#}");
            Reply::refused("database", format!("{e:#}"))
        }
    }
}
