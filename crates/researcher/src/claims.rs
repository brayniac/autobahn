//! Judge claims (docs/design-serve-writes.md, "Judge claims").
//!
//! A judge holds a claim on each pair it is about to judge, so two judges
//! on one database do not ask the model about the same pair. `serve` keeps
//! the claims in memory ([`Table`]), each owned by the connection that took
//! it, and drops a connection's claims when it closes. The judge takes and
//! releases them on one connection it keeps open for its run
//! ([`ClaimsConn`]); [`probe`] opens it.
//!
//! A pair is (`paper_id`, `profile`, `model`, `prompt`), the `judgements`
//! primary key.

use crate::db::SCHEMA_VERSION;
use crate::write::{self, Attempt, Kind, PROTOCOL, Request, Retry, Unreached};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tracing::{info, warn};

/// Most pairs in one `claims.take` or `claims.release`.
pub const MAX_PAIRS: usize = 512;

/// One profile's prompt, as `claims.*` names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimPrompt {
    pub profile: String,
    /// The prompt hash ([`crate::judge::Prompt::hash`]).
    pub prompt: String,
}

/// Arguments of `claims.take` and `claims.release`: the pairs
/// (`papers[i]`, `prompts[j]`) for each `[i, j]` in `pairs`, with `model`.
/// `claims.take` answers `granted` and `held`, indexes into `pairs`;
/// `claims.release` answers `released`, the number of claims it dropped.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimsArgs {
    pub model: String,
    pub prompts: Vec<ClaimPrompt>,
    pub papers: Vec<String>,
    pub pairs: Vec<[usize; 2]>,
}

/// (`paper_id`, `profile`, `model`, `prompt`).
type Key = (String, String, String, String);

/// `serve`'s claims: each pair's owner, a connection id.
#[derive(Default)]
pub(crate) struct Table(Mutex<HashMap<Key, u64>>);

impl Table {
    /// Answer `claims.take` or `claims.release` from connection `conn`.
    pub(crate) fn answer(
        &self,
        conn: u64,
        op: &str,
        args: Value,
    ) -> std::result::Result<Value, (Kind, String)> {
        let take = match op {
            "claims.take" => true,
            "claims.release" => false,
            _ => {
                return Err((
                    Kind::Protocol,
                    format!("unknown operation {op:?} in protocol version {PROTOCOL}"),
                ));
            }
        };
        let args: ClaimsArgs = serde_json::from_value(args)
            .map_err(|e| (Kind::Invalid, format!("{op} arguments: {e}")))?;
        let keys = keys(&args).map_err(|e| (Kind::Invalid, e))?;
        let mut owners = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if take {
            let (mut granted, mut held) = (Vec::new(), Vec::new());
            for (i, key) in keys.into_iter().enumerate() {
                let owner = *owners.entry(key).or_insert(conn);
                if owner == conn {
                    granted.push(i);
                } else {
                    held.push(i);
                }
            }
            Ok(json!({ "granted": granted, "held": held }))
        } else {
            let mut released = 0;
            for key in keys {
                if owners.get(&key) == Some(&conn) {
                    owners.remove(&key);
                    released += 1;
                }
            }
            Ok(json!({ "released": released }))
        }
    }

    /// Drop every claim connection `conn` holds; how many.
    pub(crate) fn drop_conn(&self, conn: u64) -> usize {
        let mut owners = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let before = owners.len();
        owners.retain(|_, owner| *owner != conn);
        before - owners.len()
    }
}

/// The pairs `args` names, or why it is refused.
fn keys(args: &ClaimsArgs) -> std::result::Result<Vec<Key>, String> {
    if args.pairs.len() > MAX_PAIRS {
        return Err(format!("{} pairs; at most {MAX_PAIRS}", args.pairs.len()));
    }
    args.pairs
        .iter()
        .map(|&[paper, prompt]| {
            let (Some(id), Some(p)) = (args.papers.get(paper), args.prompts.get(prompt)) else {
                return Err(format!(
                    "pair [{paper}, {prompt}] is out of range: {} papers, {} prompts",
                    args.papers.len(),
                    args.prompts.len()
                ));
            };
            Ok((
                id.clone(),
                p.profile.clone(),
                args.model.clone(),
                p.prompt.clone(),
            ))
        })
        .collect()
}

/// The `claims.*` request line for `op` and `args`.
fn request_line(op: &str, args: &ClaimsArgs) -> Vec<u8> {
    let mut line = serde_json::to_vec(&Request {
        v: PROTOCOL,
        schema: SCHEMA_VERSION,
        id: String::new(),
        op: op.to_string(),
        args: serde_json::to_value(args).expect("claims arguments serialise"),
        judgements: Vec::new(),
    })
    .expect("a request serialises");
    line.push(b'\n');
    line
}

/// What [`probe`] found.
pub enum Probe {
    /// `serve` takes claims: the judge holds the shared judge lock and takes
    /// claims on this connection.
    Claims(ClaimsConn),
    /// No claims: no `serve` listens, or the one listening cannot take
    /// claims. The judge holds the judge lock exclusive. The reason.
    None(String),
}

/// Open the judge's claims connection to the `serve` on `socket` and send
/// the start probe, a `claims.take` with no pairs
/// (docs/design-serve-writes.md, "No `serve` listening"):
///
/// - `ok`: [`Probe::Claims`].
/// - No socket file, or a path too long for a socket: [`Probe::None`] at
///   once.
/// - A refused connect, as from a socket file a killed `serve` left: tried
///   again with `retry`'s waits until `refused_for` has passed, so a judge
///   that starts while `serve` restarts finds the new one; then
///   [`Probe::None`].
/// - `schema`, `protocol`, or a version 1 `serve`'s `protocol version`:
///   [`Probe::None`].
/// - `database`, `pending`, no reply or a closed connection: tried again
///   until `retry.retry_for` has passed; then an error.
/// - Any other refusal, a malformed reply or another connect error: an
///   error.
pub fn probe(socket: &Path, model: &str, retry: &Retry, refused_for: Duration) -> Result<Probe> {
    let first = Instant::now();
    let mut wait = retry.first_wait;
    let line = request_line("claims.take", &args_for(model, &[], &[]));
    // The first refused connect since a `serve` last answered one, so a
    // `serve` that hung before it was restarted does not use up the window.
    let mut refused_since: Option<Instant> = None;
    loop {
        let stream = match write::connect(socket) {
            Ok(s) => {
                refused_since = None;
                s
            }
            Err(Unreached::NoServe(e)) if e.kind() == std::io::ErrorKind::ConnectionRefused => {
                let since = *refused_since.get_or_insert_with(|| {
                    wait = retry.first_wait;
                    Instant::now()
                });
                let left = refused_for.saturating_sub(since.elapsed());
                if left.is_zero() {
                    return Ok(Probe::None(format!(
                        "connecting to {} was refused for {} s: {e}",
                        socket.display(),
                        refused_for.as_secs()
                    )));
                }
                // The last wait ends with the window, for one more try then.
                std::thread::sleep(wait.min(left));
                wait = (wait * 2).min(retry.max_wait);
                continue;
            }
            Err(Unreached::NoServe(e)) => {
                return Ok(Probe::None(format!(
                    "connecting to {}: {e}",
                    socket.display()
                )));
            }
            Err(Unreached::Broken(e)) => bail!("the judge's claims connection: {e}"),
        };
        let error = match write::exchange(&stream, &line, retry.reply_timeout) {
            Attempt::Reply(r) if r.ok => {
                return Ok(Probe::Claims(ClaimsConn {
                    socket: socket.to_path_buf(),
                    model: model.to_string(),
                    reply_timeout: retry.reply_timeout,
                    stream: Some(stream),
                    warned: false,
                    without: 0,
                }));
            }
            Attempt::Reply(r) => {
                let kind = r.kind.unwrap_or_default();
                let error = r.error.unwrap_or_default();
                let refused = format!("serve refused the start probe ({kind}): {error}");
                match kind.as_str() {
                    "schema" | "protocol" => return Ok(Probe::None(refused)),
                    "invalid" if error.starts_with("protocol version") => {
                        return Ok(Probe::None(refused));
                    }
                    "database" | "pending" => refused,
                    _ => bail!("the judge's claims connection: {refused}"),
                }
            }
            Attempt::Lost { error, .. } => error,
            Attempt::Broken { error, .. } => bail!("the judge's claims connection: {error}"),
            Attempt::NoServe(_) => unreachable!("exchange does not connect"),
        };
        let _ = stream.shutdown(std::net::Shutdown::Both);
        if first.elapsed() + wait > retry.retry_for {
            bail!("the judge's start probe to serve: {error}");
        }
        std::thread::sleep(wait);
        wait = (wait * 2).min(retry.max_wait);
    }
}

/// `claims.*` arguments for `pairs`, each a paper id and an index into
/// `prompts`, in order, so index `i` of a reply is `pairs[i]`.
fn args_for(model: &str, prompts: &[ClaimPrompt], pairs: &[(&str, usize)]) -> ClaimsArgs {
    let mut papers: Vec<String> = Vec::new();
    let mut index: HashMap<&str, usize> = HashMap::new();
    let pairs = pairs
        .iter()
        .map(|&(id, prompt)| {
            let i = *index.entry(id).or_insert_with(|| {
                papers.push(id.to_string());
                papers.len() - 1
            });
            [i, prompt]
        })
        .collect();
    ClaimsArgs {
        model: model.to_string(),
        prompts: prompts.to_vec(),
        papers,
        pairs,
    }
}

/// What a `claims.take` answered: indexes into the pairs sent.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Taken {
    /// Now held by this connection.
    pub granted: Vec<usize>,
    /// Held by another connection.
    pub held: Vec<usize>,
}

/// The judge's claims connection, open for its run. Each request is sent
/// and its reply read within the reply timeout, in pieces as
/// [`write::exchange`] sends them.
pub struct ClaimsConn {
    socket: PathBuf,
    model: String,
    reply_timeout: Duration,
    /// `None` after a failure closed it; the next take opens a new one.
    stream: Option<UnixStream>,
    warned: bool,
    /// Slices judged without claims, because a take failed twice.
    pub without: usize,
}

impl ClaimsConn {
    /// Close the connection, which frees every claim it held.
    fn close(&mut self) {
        if let Some(s) = self.stream.take() {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }

    /// Send `line` on the connection, opening one if there is none, and
    /// read the result; on any failure the connection is closed.
    fn request(&mut self, line: &[u8]) -> std::result::Result<Value, String> {
        if self.stream.is_none() {
            match write::connect(&self.socket) {
                Ok(s) => self.stream = Some(s),
                Err(Unreached::NoServe(e)) => {
                    return Err(format!("connecting to {}: {e}", self.socket.display()));
                }
                Err(Unreached::Broken(e)) => return Err(e),
            }
        }
        let stream = self.stream.as_ref().expect("opened above");
        let outcome = match write::exchange(stream, line, self.reply_timeout) {
            Attempt::Reply(r) if r.ok => {
                r.result.ok_or_else(|| "an ok reply with no result".into())
            }
            Attempt::Reply(r) => Err(format!(
                "serve refused it ({}): {}",
                r.kind.unwrap_or_default(),
                r.error.unwrap_or_default()
            )),
            Attempt::Lost { error, .. } | Attempt::Broken { error, .. } => Err(error),
            Attempt::NoServe(_) => unreachable!("exchange does not connect"),
        };
        if outcome.is_err() {
            self.close();
        }
        outcome
    }

    /// Take claims on `pairs` (at most [`MAX_PAIRS`]), each a paper id and
    /// an index into `prompts`. A take that fails is sent once more on a
    /// new connection; if that fails too, `None`: the caller judges the
    /// pairs without claims, and the first such slice of the run logs a
    /// warning.
    pub fn take(&mut self, prompts: &[ClaimPrompt], pairs: &[(&str, usize)]) -> Option<Taken> {
        let line = request_line("claims.take", &args_for(&self.model, prompts, pairs));
        let mut error = String::new();
        for _ in 0..2 {
            match self.request(&line) {
                Ok(r) => match serde_json::from_value::<Taken>(r.clone()) {
                    Ok(t) if t.granted.iter().chain(&t.held).all(|&i| i < pairs.len()) => {
                        return Some(t);
                    }
                    _ => {
                        error = format!("a malformed claims.take result: {r}");
                        self.close();
                    }
                },
                Err(e) => error = e,
            }
        }
        self.without += 1;
        if !self.warned {
            self.warned = true;
            warn!(
                socket = %self.socket.display(),
                error,
                "serve took no claims; judging without them, so another judge may \
                 judge the same pairs. Claims are tried again at each slice"
            );
        } else {
            info!(error, "serve took no claims for a slice");
        }
        None
    }

    /// Release the claims on `pairs`, as [`ClaimsConn::take`] names them.
    /// Not retried: a failure closes the connection, which frees every
    /// claim it held.
    pub fn release(&mut self, prompts: &[ClaimPrompt], pairs: &[(&str, usize)]) {
        if self.stream.is_none() {
            return;
        }
        let line = request_line("claims.release", &args_for(&self.model, prompts, pairs));
        if let Err(error) = self.request(&line) {
            info!(
                error,
                "releasing claims failed; closed the claims connection"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(pairs: &[(&str, usize)]) -> Value {
        let prompts = [
            ClaimPrompt {
                profile: "a".into(),
                prompt: "h1".into(),
            },
            ClaimPrompt {
                profile: "b".into(),
                prompt: "h2".into(),
            },
        ];
        serde_json::to_value(args_for("m", &prompts, pairs)).unwrap()
    }

    fn take(t: &Table, conn: u64, pairs: &[(&str, usize)]) -> (Vec<usize>, Vec<usize>) {
        let r = t.answer(conn, "claims.take", args(pairs)).unwrap();
        let t: Taken = serde_json::from_value(r).unwrap();
        (t.granted, t.held)
    }

    #[test]
    fn a_pair_is_granted_to_one_connection_until_it_releases_or_closes() {
        let t = Table::default();
        assert_eq!(take(&t, 1, &[("p1", 0), ("p2", 0)]), (vec![0, 1], vec![]));
        // Taken again by its holder: still granted.
        assert_eq!(take(&t, 1, &[("p1", 0)]), (vec![0], vec![]));
        // Another profile of the same paper is another pair.
        assert_eq!(take(&t, 2, &[("p1", 1), ("p1", 0)]), (vec![0], vec![1]));
        let r = t.answer(2, "claims.release", args(&[("p1", 0)])).unwrap();
        assert_eq!(r["released"], 0, "not its claim");
        let r = t.answer(1, "claims.release", args(&[("p1", 0)])).unwrap();
        assert_eq!(r["released"], 1);
        assert_eq!(take(&t, 2, &[("p1", 0), ("p2", 0)]), (vec![0], vec![1]));
        assert_eq!(t.drop_conn(1), 1, "p2");
        assert_eq!(take(&t, 2, &[("p2", 0)]), (vec![0], vec![]));
    }

    #[test]
    fn a_take_over_max_pairs_or_out_of_range_is_invalid() {
        let t = Table::default();
        let ids: Vec<String> = (0..=MAX_PAIRS).map(|i| i.to_string()).collect();
        let pairs: Vec<(&str, usize)> = ids.iter().map(|i| (i.as_str(), 0)).collect();
        let e = t.answer(1, "claims.take", args(&pairs)).unwrap_err();
        assert_eq!(e.0, Kind::Invalid, "{e:?}");
        assert!(e.1.contains("at most 512"), "{e:?}");
        assert!(
            t.answer(1, "claims.take", args(&pairs[..MAX_PAIRS]))
                .is_ok()
        );
        let mut bad = args(&[("p1", 0)]);
        bad["pairs"] = json!([[0, 5]]);
        assert_eq!(
            t.answer(1, "claims.take", bad).unwrap_err().0,
            Kind::Invalid
        );
        let e = t.answer(1, "claims.steal", args(&[])).unwrap_err();
        assert_eq!(e.0, Kind::Protocol);
    }

    /// Doubling waits of 100 ms pass 700 ms and would next pass 1.5 s.
    #[test]
    fn a_refused_probe_is_retried_for_the_whole_window() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("s");
        drop(std::os::unix::net::UnixListener::bind(&socket).unwrap());
        let retry = Retry {
            first_wait: Duration::from_millis(100),
            max_wait: Duration::from_secs(30),
            reply_timeout: Duration::from_secs(1),
            retry_for: Duration::from_secs(30),
        };
        let window = Duration::from_secs(1);
        let t = Instant::now();
        let p = probe(&socket, "m", &retry, window).unwrap();
        assert!(matches!(p, Probe::None(_)));
        assert!(t.elapsed() >= window, "gave up after {:?}", t.elapsed());
    }
}
