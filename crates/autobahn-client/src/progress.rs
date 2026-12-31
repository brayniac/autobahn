//! A dispatched worker's deadline and what moves it (docs/design.md,
//! "Worker deadlines"). The supervisor stops the worker when it has shown
//! no progress for its idle timeout, or at its hard cap, whichever is
//! first; `extend_job` can push the idle deadline out, up to the cap.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use tokio::time::Instant;

use crate::git::Repo;

/// How often the supervisor looks for progress.
pub const PROGRESS_EVERY: Duration = Duration::from_secs(10);
/// How long a worker has to exit after SIGTERM before its group gets
/// SIGKILL.
pub const TERM_GRACE: Duration = Duration::from_secs(60);
/// The longest each part of a progress check may take: reading the files and
/// processes, then the git call. File reads that take longer find nothing; a
/// git call that takes longer leaves `HEAD` as last read.
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);

/// What the supervisor saw that counts as progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The worker was spawned.
    Started,
    /// `worker.log` or a file under the job's trajectory directory grew or
    /// changed.
    Output,
    /// The worktree's `HEAD` moved.
    Commit,
    /// The handoff file appeared, changed or was removed.
    Handoff,
    /// A member of the worker's process group has a child in another
    /// group.
    ToolCall,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Started => "started",
            Kind::Output => "output",
            Kind::Commit => "commit",
            Kind::Handoff => "handoff",
            Kind::ToolCall => "tool_call",
        }
    }
}

/// The worker's deadline: the last progress plus the idle timeout, or a
/// later `extend_job` deadline, and never later than the start plus the
/// cap. Without an idle timeout it is the cap.
#[derive(Debug, Clone)]
pub struct Deadline {
    started: Instant,
    cap: Duration,
    idle: Option<Duration>,
    last_progress: Instant,
    extended: Option<Instant>,
}

impl Deadline {
    pub fn new(started: Instant, cap: Duration, idle: Option<Duration>) -> Self {
        Self {
            started,
            cap,
            idle,
            last_progress: started,
            extended: None,
        }
    }

    pub fn progress(&mut self, at: Instant) {
        self.last_progress = self.last_progress.max(at);
    }

    /// Keep the worker running until at least `until`, within the cap.
    pub fn extend(&mut self, until: Instant) {
        self.extended = Some(self.extended.map_or(until, |e| e.max(until)));
    }

    pub fn cap_at(&self) -> Instant {
        self.started + self.cap
    }

    pub fn last_progress(&self) -> Instant {
        self.last_progress
    }

    pub fn idle(&self) -> Option<Duration> {
        self.idle
    }

    pub fn cap(&self) -> Duration {
        self.cap
    }

    /// When the worker is stopped.
    pub fn at(&self) -> Instant {
        let cap = self.cap_at();
        match self.idle {
            None => cap,
            Some(i) => {
                let mut d = self.last_progress + i;
                if let Some(e) = self.extended {
                    d = d.max(e);
                }
                d.min(cap)
            }
        }
    }

    /// Whether the deadline is the cap rather than the idle deadline.
    pub fn is_cap(&self) -> bool {
        self.at() >= self.cap_at()
    }
}

/// What the progress check compares between rounds.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Marks {
    log: Option<(u64, Option<SystemTime>)>,
    trajectory: (u64, u64, Option<SystemTime>),
    head: Option<String>,
    handoff: Option<(u64, Option<SystemTime>)>,
}

/// Looks for a worker's progress between calls to [`Probe::check`].
pub struct Probe {
    log: PathBuf,
    trajectory_dir: PathBuf,
    worktree: PathBuf,
    handoff: PathBuf,
    pgid: Option<i32>,
    repo: Option<Repo>,
    /// The shared repository and the job's sandbox, for the check of the
    /// tree before `HEAD` is read ([`Probe::checked_tree`]).
    tree: Option<(PathBuf, Option<crate::sandbox::SandboxSpec>)>,
    last: Option<Marks>,
    head_timeout: Duration,
    /// Test hook: how long each read of `HEAD` waits before it starts.
    head_delay: Option<Duration>,
}

impl Probe {
    pub fn new(
        log: PathBuf,
        trajectory_dir: PathBuf,
        worktree: PathBuf,
        handoff: PathBuf,
        pgid: Option<i32>,
    ) -> Self {
        Self {
            log,
            trajectory_dir,
            worktree,
            handoff,
            pgid,
            repo: None,
            tree: None,
            last: None,
            head_timeout: CHECK_TIMEOUT,
            head_delay: None,
        }
    }

    /// Read `HEAD` in the job's tree only once it is checked against the
    /// shared repository at `repo_root`, with git under the job's `sandbox`
    /// ([`crate::git::open_job_tree_of`], AB-4850). A tree that fails the
    /// check shows no commits; the other marks still count. Without this
    /// (unit tests), the tree is opened as [`Repo::open_job_tree`] does.
    pub fn checked_tree(
        &mut self,
        repo_root: PathBuf,
        sandbox: Option<crate::sandbox::SandboxSpec>,
    ) {
        self.tree = Some((repo_root, sandbox));
    }

    /// Test hook: make each read of `HEAD` wait `delay` first, and, when
    /// `timeout` is given, give up on it after that long.
    pub fn slow_head(&mut self, delay: Option<Duration>, timeout: Option<Duration>) {
        self.head_delay = delay;
        self.head_timeout = timeout.unwrap_or(self.head_timeout);
    }

    /// The progress since the last call, if any. The first call records
    /// where things stand and reports a running tool call only.
    ///
    /// The files are read before git is asked for `HEAD`, and each has its
    /// own timeout, so a slow git call does not discard output progress.
    /// Timeouts are logged, which in the supervisor writes to
    /// `supervisor.log`.
    pub async fn check(&mut self) -> Option<Kind> {
        let (log, traj, handoff, pgid) = (
            self.log.clone(),
            self.trajectory_dir.clone(),
            self.handoff.clone(),
            self.pgid,
        );
        let files = tokio::task::spawn_blocking(move || {
            let marks = Marks {
                log: file_mark(&log),
                trajectory: tree_mark(&traj),
                head: None,
                handoff: file_mark(&handoff),
            };
            let tool_call =
                pgid.is_some_and(|g| crate::procs::child_outside_group(g).unwrap_or(false));
            (marks, tool_call)
        });
        let (mut marks, tool_call) = match tokio::time::timeout(CHECK_TIMEOUT, files).await {
            Ok(read) => read.ok()?,
            Err(_) => {
                tracing::warn!("progress check timed out after {CHECK_TIMEOUT:?}");
                return None;
            }
        };
        let head = match tokio::time::timeout(self.head_timeout, self.head()).await {
            Ok(head) => head,
            Err(_) => {
                tracing::warn!(
                    "progress check: reading HEAD with git timed out after {:?}",
                    self.head_timeout
                );
                None
            }
        };
        marks.head = head.or_else(|| self.last.as_ref().and_then(|l| l.head.clone()));
        let kind = self.last.as_ref().and_then(|l| {
            // A first successful read of `HEAD` is not a commit.
            if l.head.is_some() && l.head != marks.head {
                Some(Kind::Commit)
            } else if l.handoff != marks.handoff {
                Some(Kind::Handoff)
            } else if l.log != marks.log || l.trajectory != marks.trajectory {
                Some(Kind::Output)
            } else {
                None
            }
        });
        self.last = Some(marks);
        kind.or(tool_call.then_some(Kind::ToolCall))
    }

    async fn head(&mut self) -> Option<String> {
        if let Some(delay) = self.head_delay {
            tokio::time::sleep(delay).await;
        }
        if self.repo.is_none() {
            self.repo = match &self.tree {
                Some((root, sb)) => crate::git::open_job_tree_of(&self.worktree, root, sb.as_ref())
                    .await
                    .ok(),
                None => Repo::open_job_tree(&self.worktree).await.ok(),
            };
        }
        self.repo.as_ref()?.head().await.ok()
    }
}

/// The `trajectory_format` of a Claude Code worker run with
/// `--output-format stream-json`.
pub const CLAUDE_STREAM_JSON: &str = "claude-stream-json";
/// How long a `claude-stream-json` worker may stay alive after its final
/// `result` event before it is stopped, when its config does not say.
pub const RESULT_GRACE: Duration = Duration::from_secs(60);
/// The most of the stream one [`ResultWatch::poll`] reads.
const RESULT_READ_BYTES: u64 = 4 * 1024 * 1024;
/// A line longer than this is skipped. It counts as activity after a
/// result, never as a result.
const RESULT_LINE_BYTES: usize = 4 * 1024 * 1024;

/// What a Claude Code stream-json `result` event says about the run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResultEvent {
    pub subtype: Option<String>,
    pub is_error: bool,
}

impl ResultEvent {
    /// Whether the run failed: `is_error` is true, or the subtype is not
    /// `success` (Claude Code's error subtypes start with `error_`).
    pub fn failed(&self) -> bool {
        self.is_error || self.subtype.as_deref().is_some_and(|s| s != "success")
    }

    /// The subtype, for messages.
    pub fn subtype(&self) -> &str {
        self.subtype.as_deref().unwrap_or("no subtype")
    }
}

/// Watches a Claude Code stream-json file for the worker's final `result`
/// event (docs/design.md, "The final result"). A result is final while
/// nothing but more results and `command_lifecycle` lines that are not
/// `started` follow it: a fired scheduled wakeup writes a
/// `command_lifecycle` line with `"state": "started"`; a finished background
/// task writes `task_updated`, `task_notification` and
/// `background_tasks_changed`; either is followed by a new turn.
///
/// A result written while a background task runs is never final. Claude
/// Code writes a `system` line with `"subtype": "background_tasks_changed"`
/// and the full list of running background tasks (`tasks`) each time the
/// list changes, and it writes the result at the end of a turn even while
/// that list is non-empty (tests/fixtures/claude-p-background-bash.jsonl;
/// tests/fixtures/claude-p-two-background-bash.jsonl shows the line written
/// when one of two tasks ends still listing the other).
pub struct ResultWatch {
    path: PathBuf,
    offset: u64,
    partial: Vec<u8>,
    /// Set while the rest of an overlong line is being skipped.
    skipping: bool,
    seen: Option<(ResultEvent, Instant)>,
    /// Whether the last `background_tasks_changed` line listed a task.
    background: bool,
}

/// The fields of a stream-json line the watch reads.
#[derive(serde::Deserialize)]
struct StreamLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    subtype: Option<String>,
    is_error: Option<bool>,
    state: Option<String>,
    tasks: Option<serde_json::Value>,
}

impl ResultWatch {
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            offset: 0,
            partial: Vec::new(),
            skipping: false,
            seen: None,
            background: false,
        }
    }

    /// Read what was appended since the last call. Returns the final result
    /// event and when it was first seen (`now` at the call that read it),
    /// or `None` when the stream has no result or went on after it.
    pub fn poll(&mut self, now: Instant) -> Option<&(ResultEvent, Instant)> {
        let chunk = self.read();
        let mut rest = &chunk[..];
        while let Some(i) = rest.iter().position(|&b| b == b'\n') {
            let (head, tail) = rest.split_at(i);
            rest = &tail[1..];
            if self.skipping {
                self.skipping = false;
                self.partial.clear();
                self.seen = None;
                continue;
            }
            self.partial.extend_from_slice(head);
            let line = std::mem::take(&mut self.partial);
            self.line(&line, now);
        }
        if !self.skipping {
            self.partial.extend_from_slice(rest);
            if self.partial.len() > RESULT_LINE_BYTES {
                self.partial.clear();
                self.skipping = true;
                self.seen = None;
            }
        }
        self.seen.as_ref()
    }

    fn line(&mut self, line: &[u8], now: Instant) {
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            return;
        }
        let Ok(l) = serde_json::from_slice::<StreamLine>(line) else {
            // Not stream-json (stderr in the log, say): no evidence either
            // way.
            return;
        };
        match l.kind.as_deref() {
            Some("result") if self.background => self.seen = None,
            Some("result") => {
                let ev = ResultEvent {
                    subtype: l.subtype,
                    is_error: l.is_error.unwrap_or(false),
                };
                let at = self.seen.as_ref().map_or(now, |(_, t)| *t);
                self.seen = Some((ev, at));
            }
            Some("command_lifecycle") if l.state.as_deref() != Some("started") => {}
            Some("system") if l.subtype.as_deref() == Some("background_tasks_changed") => {
                // Anything but an empty array counts as a running task, so
                // a format change cannot make the rule fire.
                self.background = !l
                    .tasks
                    .as_ref()
                    .and_then(|t| t.as_array())
                    .is_some_and(|t| t.is_empty());
                self.seen = None;
            }
            _ => self.seen = None,
        }
    }

    /// Up to [`RESULT_READ_BYTES`] from the offset; empty when the file
    /// cannot be read. Starts again from 0 when the file shrank.
    fn read(&mut self) -> Vec<u8> {
        use std::io::{Read, Seek, SeekFrom};
        let Ok(mut f) = std::fs::File::open(&self.path) else {
            return Vec::new();
        };
        let len = f.metadata().map(|m| m.len()).unwrap_or(0);
        if len < self.offset {
            self.offset = 0;
            self.partial.clear();
            self.skipping = false;
            self.seen = None;
            self.background = false;
        }
        if f.seek(SeekFrom::Start(self.offset)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        // On an error, what was read before it is kept and used.
        let _ = f.take(RESULT_READ_BYTES).read_to_end(&mut buf);
        self.offset += buf.len() as u64;
        buf
    }
}

/// A regular file's length and modification time; `None` when it is
/// missing or not a regular file.
fn file_mark(p: &Path) -> Option<(u64, Option<SystemTime>)> {
    let m = std::fs::symlink_metadata(p).ok()?;
    m.is_file().then(|| (m.len(), m.modified().ok()))
}

/// The total length, the number of files and the latest modification time
/// of the regular files under `dir`, at most four levels down and at most
/// 10,000 entries, so a worker that fills the directory cannot stall the
/// check.
fn tree_mark(dir: &Path) -> (u64, u64, Option<SystemTime>) {
    let mut total = (0u64, 0u64, None::<SystemTime>);
    let mut stack = vec![(dir.to_path_buf(), 0u32)];
    let mut seen = 0u32;
    while let Some((d, depth)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in rd.flatten() {
            seen += 1;
            if seen > 10_000 {
                return total;
            }
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() && depth < 4 && !e.file_type().is_ok_and(|t| t.is_symlink()) {
                stack.push((e.path(), depth + 1));
            } else if m.is_file() {
                total.0 += m.len();
                total.1 += 1;
                if let Ok(t) = m.modified() {
                    total.2 = Some(total.2.map_or(t, |x| x.max(t)));
                }
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: Duration = Duration::from_secs(60);

    #[test]
    fn idle_deadline_follows_progress_up_to_the_cap() {
        let t0 = Instant::now();
        let mut d = Deadline::new(t0, 240 * MIN, Some(20 * MIN));
        assert_eq!(d.at(), t0 + 20 * MIN);
        assert!(!d.is_cap());
        d.progress(t0 + 90 * MIN);
        assert_eq!(d.at(), t0 + 110 * MIN);
        // An older observation does not move it back.
        d.progress(t0 + 10 * MIN);
        assert_eq!(d.at(), t0 + 110 * MIN);
        d.progress(t0 + 230 * MIN);
        assert_eq!(d.at(), t0 + 240 * MIN);
        assert!(d.is_cap());
    }

    #[test]
    fn extend_moves_the_deadline_within_the_cap() {
        let t0 = Instant::now();
        let mut d = Deadline::new(t0, 60 * MIN, Some(20 * MIN));
        d.extend(t0 + 45 * MIN);
        assert_eq!(d.at(), t0 + 45 * MIN);
        // A shorter extension does not shorten it.
        d.extend(t0 + 30 * MIN);
        assert_eq!(d.at(), t0 + 45 * MIN);
        // Progress past the extension takes over.
        d.progress(t0 + 40 * MIN);
        assert_eq!(d.at(), t0 + 60 * MIN);
        d.extend(t0 + 500 * MIN);
        assert_eq!(d.at(), t0 + 60 * MIN);
        assert!(d.is_cap());
    }

    #[test]
    fn without_an_idle_timeout_the_deadline_is_the_cap() {
        let t0 = Instant::now();
        let mut d = Deadline::new(t0, 60 * MIN, None);
        d.progress(t0 + 59 * MIN);
        d.extend(t0 + 59 * MIN);
        assert_eq!(d.at(), t0 + 60 * MIN);
    }

    fn append(p: &Path, s: &str) {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(p)
            .unwrap();
        f.write_all(s.as_bytes()).unwrap();
    }

    #[tokio::test]
    async fn a_git_timeout_keeps_output_progress_and_the_last_head() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        let git = |args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(&repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        };
        git(&["init", "-q"]);
        git(&["commit", "-q", "--allow-empty", "-m", "one"]);
        let log = tmp.path().join("worker.log");
        let mut probe = Probe::new(
            log.clone(),
            tmp.path().join("trajectory"),
            repo.clone(),
            tmp.path().join("handoff"),
            None,
        );
        let slow = |p: &mut Probe| {
            p.slow_head(
                Some(Duration::from_secs(60)),
                Some(Duration::from_millis(10)),
            )
        };
        let quick = |p: &mut Probe| p.slow_head(None, Some(CHECK_TIMEOUT));

        // The baseline has no `HEAD`, but has the files.
        slow(&mut probe);
        assert_eq!(probe.check().await, None);
        append(&log, "a");
        assert_eq!(probe.check().await, Some(Kind::Output));
        // The first `HEAD` read is not a commit.
        quick(&mut probe);
        assert_eq!(probe.check().await, None);
        // A timeout keeps that `HEAD`, so neither it nor the next read is
        // a commit.
        slow(&mut probe);
        assert_eq!(probe.check().await, None);
        quick(&mut probe);
        assert_eq!(probe.check().await, None);
        // A commit made while git is slow is seen once it answers.
        git(&["commit", "-q", "--allow-empty", "-m", "two"]);
        slow(&mut probe);
        assert_eq!(probe.check().await, None);
        quick(&mut probe);
        assert_eq!(probe.check().await, Some(Kind::Commit));
    }

    /// A tree whose `.git` the worker pointed at another clone fails its
    /// check, so a commit there is not the job's progress (AB-4850).
    #[tokio::test]
    async fn a_commit_in_a_clone_the_trees_git_names_is_not_progress() {
        let tmp = tempfile::tempdir().unwrap();
        let git = |dir: &Path, args: &[&str]| {
            let ok = std::process::Command::new("git")
                .arg("-C")
                .arg(dir)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .status()
                .unwrap();
            assert!(ok.success(), "git {args:?}");
        };
        let shared = tmp.path().join("shared");
        let wt = tmp.path().join("wt");
        let decoy = tmp.path().join("decoy");
        std::fs::create_dir(&shared).unwrap();
        git(&shared, &["init", "-q"]);
        git(&shared, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git(
            &shared,
            &["worktree", "add", "-q", "-b", "job", wt.to_str().unwrap()],
        );
        git(
            tmp.path(),
            &[
                "clone",
                "-q",
                shared.to_str().unwrap(),
                decoy.to_str().unwrap(),
            ],
        );
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", decoy.join(".git").display()),
        )
        .unwrap();
        let mut probe = Probe::new(
            tmp.path().join("worker.log"),
            tmp.path().join("trajectory"),
            wt.clone(),
            tmp.path().join("handoff"),
            None,
        );
        probe.checked_tree(shared.clone(), None);
        assert_eq!(probe.check().await, None);
        assert_eq!(probe.check().await, None);
        git(&decoy, &["commit", "-q", "--allow-empty", "-m", "two"]);
        assert_eq!(probe.check().await, None, "a commit in the clone counted");
    }

    #[test]
    fn result_watch_finds_the_final_result_and_drops_it_when_the_stream_goes_on() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stdout.jsonl");
        let mut w = ResultWatch::new(p.clone());
        let t0 = Instant::now();
        assert!(w.poll(t0).is_none());
        append(
            &p,
            "{\"type\":\"assistant\"}\n{\"type\":\"result\",\"subtype\":\"succ",
        );
        assert!(w.poll(t0).is_none(), "a partial line is not read");
        append(&p, "ess\",\"is_error\":false}\n");
        let (ev, at) = w.poll(t0 + MIN).unwrap().clone();
        assert!(!ev.failed());
        assert_eq!(at, t0 + MIN);
        // Another result and a completed lifecycle line keep it, and the
        // time it was first seen.
        append(
            &p,
            "{\"type\":\"result\",\"subtype\":\"success\"}\n\
             {\"type\":\"command_lifecycle\",\"state\":\"completed\"}\nnot json\n",
        );
        assert_eq!(w.poll(t0 + 2 * MIN).unwrap().1, t0 + MIN);
        // A wakeup firing starts a new turn.
        append(
            &p,
            "{\"type\":\"command_lifecycle\",\"state\":\"started\"}\n",
        );
        assert!(w.poll(t0 + 3 * MIN).is_none());
        append(
            &p,
            "{\"type\":\"result\",\"subtype\":\"error_max_turns\",\"is_error\":true}\n",
        );
        let (ev, at) = w.poll(t0 + 4 * MIN).unwrap().clone();
        assert!(ev.failed());
        assert_eq!(ev.subtype(), "error_max_turns");
        assert_eq!(at, t0 + 4 * MIN);
    }

    /// A `claude -p` run captured on 2026-12-03 (fields cut to the ones the
    /// watch reads): the worker scheduled a 90 s wakeup and ended its turn,
    /// printed a result, stayed alive, then fired the wakeup and ran a
    /// second turn.
    #[test]
    fn result_watch_on_a_captured_scheduled_wakeup() {
        let fixture = include_str!("../tests/fixtures/claude-p-scheduled-wakeup.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stdout.jsonl");
        let mut w = ResultWatch::new(p.clone());
        let t0 = Instant::now();
        for l in &lines[..8] {
            append(&p, &format!("{l}\n"));
        }
        assert!(w.poll(t0).is_some(), "the first result");
        append(&p, &format!("{}\n", lines[8]));
        assert!(w.poll(t0).is_none(), "the wakeup started a turn");
        for l in &lines[9..] {
            append(&p, &format!("{l}\n"));
        }
        let (ev, _) = w.poll(t0).unwrap();
        assert!(!ev.failed());
    }

    /// A `claude -p` run (Claude Code 2.1.335) captured on 2026-12-03,
    /// fields cut: the worker started `sleep 75 && echo done` with
    /// `run_in_background` and ended its turn. The result came 1 s later,
    /// with the task still listed in `background_tasks_changed`; 74 s on,
    /// the task finished, a new turn ran and a second result followed.
    #[test]
    fn result_watch_on_a_captured_background_bash_task() {
        let fixture = include_str!("../tests/fixtures/claude-p-background-bash.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        assert!(lines[5].contains("background_tasks_changed") && lines[5].contains("b3qi5iirj"));
        assert!(lines[9].contains("\"type\":\"result\""));
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stdout.jsonl");
        let mut w = ResultWatch::new(p.clone());
        let t0 = Instant::now();
        for l in &lines[..10] {
            append(&p, &format!("{l}\n"));
        }
        assert!(
            w.poll(t0).is_none(),
            "a result while a background task runs is not final"
        );
        assert!(
            w.poll(t0 + 2 * MIN).is_none(),
            "nor later, with no new lines"
        );
        for l in &lines[10..] {
            append(&p, &format!("{l}\n"));
        }
        let (ev, at) = w.poll(t0 + 3 * MIN).unwrap().clone();
        assert!(!ev.failed());
        assert_eq!(at, t0 + 3 * MIN);
    }

    /// Two background Bash commands, `sleep 20` and `sleep 50`, started in
    /// one turn: the `background_tasks_changed` line written when the first
    /// ends still lists the second, so the result of the turn that first
    /// end starts is held too.
    #[test]
    fn result_watch_on_a_captured_pair_of_background_bash_tasks() {
        let fixture = include_str!("../tests/fixtures/claude-p-two-background-bash.jsonl");
        let lines: Vec<&str> = fixture.lines().collect();
        assert_eq!(lines.len(), 27);
        assert!(lines[10].contains("background_tasks_changed") && lines[10].contains("bh3jhy6lj"));
        assert!(lines[14].contains("\"result\":\"started\""));
        assert!(lines[15].contains("task_updated") && lines[15].contains("bh3jhy6lj"));
        assert!(
            lines[17].contains("background_tasks_changed")
                && lines[17].contains("b5ubxov5y")
                && !lines[17].contains("bh3jhy6lj")
        );
        assert!(lines[20].contains("\"result\":\"first\""));
        assert!(lines[23].contains("\"tasks\":[]"));
        assert!(lines[26].contains("\"result\":\"second\""));
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stdout.jsonl");
        let mut w = ResultWatch::new(p.clone());
        let t0 = Instant::now();
        for l in &lines[..15] {
            append(&p, &format!("{l}\n"));
        }
        assert!(w.poll(t0).is_none(), "two tasks run");
        for l in &lines[15..21] {
            append(&p, &format!("{l}\n"));
        }
        assert!(
            w.poll(t0 + MIN).is_none(),
            "the second task still runs after the first ends"
        );
        for l in &lines[21..] {
            append(&p, &format!("{l}\n"));
        }
        let (ev, at) = w.poll(t0 + 2 * MIN).unwrap().clone();
        assert!(!ev.failed());
        assert_eq!(at, t0 + 2 * MIN);
    }

    #[test]
    fn a_background_tasks_line_that_is_not_an_empty_list_holds_the_result() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("stdout.jsonl");
        let mut w = ResultWatch::new(p.clone());
        let t0 = Instant::now();
        for tasks in ["", ",\"tasks\":null", ",\"tasks\":{}"] {
            append(
                &p,
                &format!(
                    "{{\"type\":\"system\",\"subtype\":\"background_tasks_changed\"{tasks}}}\n\
                     {{\"type\":\"result\",\"subtype\":\"success\"}}\n"
                ),
            );
            assert!(w.poll(t0).is_none(), "tasks {tasks:?}");
        }
        append(
            &p,
            "{\"type\":\"system\",\"subtype\":\"background_tasks_changed\",\"tasks\":[]}\n\
             {\"type\":\"result\",\"subtype\":\"success\"}\n",
        );
        assert!(w.poll(t0).is_some());
    }

    #[test]
    fn a_result_subtype_other_than_success_is_a_failure() {
        let ev = |subtype: Option<&str>, is_error| ResultEvent {
            subtype: subtype.map(str::to_string),
            is_error,
        };
        assert!(!ev(Some("success"), false).failed());
        assert!(ev(Some("success"), true).failed());
        assert!(ev(Some("error_during_execution"), false).failed());
        assert!(!ev(None, false).failed());
    }

    #[test]
    fn tree_mark_sees_growth_below_the_top() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("a/b");
        std::fs::create_dir_all(&sub).unwrap();
        let before = tree_mark(tmp.path());
        std::fs::write(sub.join("s.jsonl"), b"{}\n").unwrap();
        let after = tree_mark(tmp.path());
        assert_ne!(before, after);
        assert_eq!(after.0, 3);
        assert_eq!(after.1, 1);
    }
}
