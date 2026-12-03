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
/// The longest one progress check may take; one that takes longer finds
/// nothing.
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
    last: Option<Marks>,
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
            last: None,
        }
    }

    /// The progress since the last call, if any. The first call records
    /// where things stand and reports a running tool call only.
    pub async fn check(&mut self) -> Option<Kind> {
        tokio::time::timeout(CHECK_TIMEOUT, self.check_inner())
            .await
            .ok()
            .flatten()
    }

    async fn check_inner(&mut self) -> Option<Kind> {
        let head = self.head().await;
        let (log, traj, handoff, pgid) = (
            self.log.clone(),
            self.trajectory_dir.clone(),
            self.handoff.clone(),
            self.pgid,
        );
        let (marks, tool_call) = tokio::task::spawn_blocking(move || {
            let marks = Marks {
                log: file_mark(&log),
                trajectory: tree_mark(&traj),
                head,
                handoff: file_mark(&handoff),
            };
            let tool_call =
                pgid.is_some_and(|g| crate::procs::child_outside_group(g).unwrap_or(false));
            (marks, tool_call)
        })
        .await
        .ok()?;
        let kind = self.last.as_ref().and_then(|l| {
            if l.head != marks.head {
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
        if self.repo.is_none() {
            self.repo = Repo::open(&self.worktree).await.ok();
        }
        self.repo.as_ref()?.head().await.ok()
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
