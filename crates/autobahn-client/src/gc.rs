//! Bounding the disk used by `<state_dir>/jobs/` (docs/design.md, "Job
//! directories"): what is removed when a job ends, and the retention sweep
//! that runs at client start, hourly, and from `autobahn-client gc`.
//!
//! Rules, in the order the sweep applies them to one job directory:
//!
//! 1. A job that is not done (its `state.json` phase is not `done`), whose
//!    supervisor lock is held, or whose control directory is still being
//!    created, is left alone.
//! 2. A job directory with no control directory (written by a client from
//!    before the supervisors) is left alone until nothing in it at its top
//!    level has changed for [`NO_STATE_QUIET`].
//! 3. A job directory any process has its working directory in is left
//!    alone.
//! 4. Scratch: every entry of the job directory but [`KEEP`] is removed,
//!    each build directory in the worktree that git ignores (the job spec's
//!    `build_dirs`, else `[gc] build_dirs`), each untracked directory
//!    at any depth that holds cargo's `CACHEDIR.TAG`, and each directory
//!    git reports as ignored that holds cargo's `CACHEDIR.TAG` at its top.
//!    For an uploaded job (rule 7) past `uploaded_retention_days`,
//!    [`UPLOADED`] (`trajectory/` and `prompt.txt`) is removed too.
//! 5. A worktree is removed once the job ended `worktree_retention_days`
//!    ago, if it has no uncommitted change (untracked files included,
//!    cargo build directories not) and no commit that is on no
//!    remote-tracking branch; for a job whose spec has a push target, the
//!    remote's branches as `git ls-remote` reads them must also contain
//!    the worktree's HEAD and the job branch. Otherwise it is kept, and
//!    reported. A job whose worktree is gone but whose branch is left gets
//!    the branch deleted under the same check, only if the branch still has
//!    its `autobahn-job-branches` record (a succeeded job's record is
//!    removed at its end), points at the commit the job recorded, and is
//!    not checked out in a worktree whose directory exists.
//! 6. The whole job directory is removed once the job ended
//!    `job_dir_retention_days` ago, or `uploaded_retention_days` ago for an
//!    uploaded job (rule 7) whose `worker.log` is absent or empty, if its
//!    worktree is gone (or rule 5 found no work in it) and no attempt or
//!    release is pending for it. The shorter retention waits for
//!    `worktree_retention_days` while a branch a partial removal left
//!    still has its record, so rule 5 gets to check it.
//! 7. A done job counts as uploaded when its `state.json` has the
//!    attempt's id, no `attempt.pending.json` or `release.pending.json`
//!    exists for it, no job warning says the trajectory was left out of
//!    the attempt ([`crate::dispatch::TRAJECTORY_LEFT_OUT`]), its
//!    `trajectory/` holds only what the attempt uploads (top-level regular
//!    files; only `stdout.jsonl` with `trajectory_stdout`), and the job did
//!    not park its task (no `autobahn-park:` line in its handoff and no
//!    [`crate::dispatch::PARK_NOTE`] warning). Its control directory
//!    (`supervisors/<id>/`) is never removed, so `job_status` still
//!    answers for it.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::config::GcConfig;
use crate::dispatch::{PENDING_ATTEMPT_FILE, PROMPT_FILE, TRAJECTORY_DIR};
use crate::git::Repo;
use crate::jobfiles::{self, LOCK_FILE, Layout, Phase};
use crate::procs;
use crate::shared_state;

/// The entries of a job directory that rule 4 keeps: the worktree, what an
/// attempt is built from (`trajectory/`, `prompt.txt`), the worker's log,
/// what git in the worktree is configured with (`hooks/`, `hooks.gitconfig`),
/// and attempt files a client from before the control directories wrote
/// here. Names starting with `attempt.` are kept too, for the temporary
/// files of an upload in progress.
pub const KEEP: &[&str] = &[
    "worktree",
    TRAJECTORY_DIR,
    WORKER_LOG,
    PROMPT_FILE,
    shared_state::HOOKS_DIR,
    "hooks.gitconfig",
];

/// The entries of a job directory that rule 4 also removes for an uploaded
/// job past `uploaded_retention_days`, because the server has them: the
/// attempt's `prompt` is the text of `prompt.txt`, and its `trajectory` is
/// the top-level regular files of `trajectory/` (only `stdout.jsonl` for a
/// worker with `trajectory_stdout`), which rule 7 checks are all there is.
/// `worker.log` is not here: the server gets at most an 8 KiB tail of it,
/// and only when the worker wrote no handoff. `hooks/` and
/// `hooks.gitconfig` stay while the worktree does, since git in the
/// worktree is configured with them.
pub const UPLOADED: &[&str] = &[TRAJECTORY_DIR, PROMPT_FILE];

/// The worker's log, which the server does not have (see [`UPLOADED`]).
pub const WORKER_LOG: &str = "worker.log";

/// How long a job directory with no control directory must be unchanged
/// before the sweep touches it.
pub const NO_STATE_QUIET: Duration = Duration::from_secs(60 * 60);

/// The reason a done job is kept when another process holds its
/// supervisor lock.
pub const LOCK_HELD: &str = "its supervisor lock is held by another process";

/// How often a client's MCP server runs the sweep.
pub const SWEEP_EVERY: Duration = Duration::from_secs(60 * 60);

/// The lock one sweep holds, per state directory.
pub const GC_LOCK: &str = "gc.lock";

/// The prefix of the warning the sweep leaves in `state.json` for a kept
/// worktree; a later sweep replaces it.
const KEPT_WARNING_PREFIX: &str = "gc: worktree ";

/// What the sweep uses.
#[derive(Debug, Clone)]
pub struct Options {
    pub dry_run: bool,
    pub now_ms: u64,
    pub worktree_retention: Duration,
    pub job_dir_retention: Duration,
    /// Rule 6's retention for an uploaded job (rule 7).
    pub uploaded_retention: Duration,
    pub build_dirs: Vec<String>,
    /// Measure kept worktrees and directories too (the CLI does; the
    /// hourly sweep does not, to avoid walking large trees every hour).
    pub measure_kept: bool,
}

impl Options {
    pub fn from_config(gc: &GcConfig, dry_run: bool) -> Self {
        Self {
            dry_run,
            now_ms: jobfiles::now_ms(),
            worktree_retention: gc.worktree_retention(),
            job_dir_retention: gc.job_dir_retention(),
            uploaded_retention: gc.uploaded_retention(),
            build_dirs: gc.build_dirs(),
            measure_kept: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Removed, or with `dry_run`, would be.
    Removed,
    Kept,
}

/// One thing the sweep removed or kept.
#[derive(Debug, Clone)]
pub struct Item {
    pub job: String,
    pub path: PathBuf,
    pub action: Action,
    /// Bytes on disk (allocated blocks), when measured.
    pub bytes: Option<u64>,
    pub reason: String,
}

#[derive(Debug, Clone, Default)]
pub struct Report {
    pub items: Vec<Item>,
    /// Set when another sweep held the lock and this one did nothing.
    pub busy: bool,
    pub dry_run: bool,
}

impl Report {
    pub fn removed(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| i.action == Action::Removed)
    }

    pub fn kept(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| i.action == Action::Kept)
    }

    pub fn freed(&self) -> u64 {
        self.removed().filter_map(|i| i.bytes).sum()
    }

    /// The report as the CLI prints it.
    pub fn render(&self) -> String {
        if self.busy {
            return "another gc sweep holds the lock on this state directory; nothing done\n"
                .into();
        }
        let verb = if self.dry_run {
            "would remove"
        } else {
            "removed"
        };
        let mut out = String::new();
        for i in self.removed() {
            out.push_str(&format!(
                "{verb} {} ({}): {}\n",
                i.path.display(),
                human(i.bytes.unwrap_or(0)),
                i.reason
            ));
        }
        for i in self.kept() {
            let size = i
                .bytes
                .map(|b| format!(" ({})", human(b)))
                .unwrap_or_default();
            out.push_str(&format!("kept {}{size}: {}\n", i.path.display(), i.reason));
        }
        out.push_str(&format!(
            "{verb} {} path(s), {} freed{}; kept {} path(s){}\n",
            self.removed().count(),
            human(self.freed()),
            if self.dry_run { " if run" } else { "" },
            self.kept().count(),
            match self.kept().filter_map(|i| i.bytes).sum::<u64>() {
                0 => String::new(),
                b => format!(", {} in kept paths measured", human(b)),
            }
        ));
        out
    }
}

/// A job warning naming the untracked cargo build directories in `worktree`
/// (relative paths and sizes), which the finish commit leaves out and the
/// job's end removes. None when there are none.
pub async fn cache_dirs_warning(worktree: &Path, spec: Option<&jobfiles::Spec>) -> Option<String> {
    let dirs = cargo_cache_dirs(worktree, spec).await;
    if dirs.is_empty() {
        return None;
    }
    let list: Vec<String> = dirs
        .iter()
        .map(|(p, rel)| format!("{rel} ({})", human(disk_usage(p))))
        .collect();
    Some(format!(
        "untracked build directories marked with CACHEDIR.TAG are not committed and are removed with the job's build output: {}",
        list.join(", ")
    ))
}

/// Bytes in a short human form, powers of 1024.
pub fn human(b: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut v = b as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{b} B")
    } else {
        format!("{v:.1} {}", UNITS[u])
    }
}

/// Bytes allocated on disk for `path` and everything under it, without
/// following symlinks. Unreadable entries count as 0.
pub fn disk_usage(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    let Ok(m) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    let mut total = m.blocks() * 512;
    if m.is_dir()
        && let Ok(rd) = std::fs::read_dir(path)
    {
        for e in rd.flatten() {
            total += disk_usage(&e.path());
        }
    }
    total
}

fn remove_path(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Whether rule 4 keeps the job directory entry `name`.
pub fn is_kept_entry(name: &str) -> bool {
    KEEP.contains(&name) || name.starts_with("attempt.")
}

/// The entries of `job_dir` that rule 4 removes; with `uploaded`, those in
/// [`UPLOADED`] too.
pub fn scratch_entries(job_dir: &Path, uploaded: bool) -> Vec<PathBuf> {
    let Ok(rd) = std::fs::read_dir(job_dir) else {
        return Vec::new();
    };
    let keep = |name: &str| is_kept_entry(name) && !(uploaded && UPLOADED.contains(&name));
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| !e.file_name().to_str().is_some_and(keep))
        .map(|e| e.path())
        .collect();
    v.sort();
    v
}

/// A configured build directory as a path under `worktree`, or `None` for
/// one that is empty, absolute, or climbs out with `..`.
fn build_path(worktree: &Path, rel: &str) -> Option<PathBuf> {
    let p = Path::new(rel);
    let ok = !rel.is_empty()
        && p.components()
            .all(|c| matches!(c, std::path::Component::Normal(_)));
    ok.then(|| worktree.join(p))
}

/// The configured build directories that exist in `worktree` and that git
/// ignores, as (path, relative name). One git does not ignore can hold
/// work and is left out. git runs as [`open_worktree`] says.
pub async fn ignored_build_dirs(
    worktree: &Path,
    build_dirs: &[String],
    spec: Option<&jobfiles::Spec>,
) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    let present: Vec<(PathBuf, &String)> = build_dirs
        .iter()
        .filter_map(|rel| build_path(worktree, rel).map(|p| (p, rel)))
        .filter(|(p, _)| std::fs::symlink_metadata(p).is_ok())
        .collect();
    if present.is_empty() {
        return out;
    }
    let Ok(repo) = open_worktree(worktree, spec).await else {
        return out;
    };
    for (p, rel) in present {
        // `check-ignore` exits 0 when the path is ignored, 1 when not.
        if repo.git(&["check-ignore", "-q", "--", rel]).await.is_ok() {
            out.push((p, rel.clone()));
        }
    }
    out
}

/// Why git cannot run in `worktree` as [`open_worktree`] says (the tree
/// fails its check, or the job's sandbox cannot start), so that its build
/// output is neither searched nor removed; `None` when it can, or when
/// there is no worktree. For the job end, which names it in the job's
/// warnings: gc then keeps the tree until its retention ends and says
/// nothing more before that (AB-4850).
pub async fn build_output_unsearched(
    worktree: &Path,
    spec: Option<&jobfiles::Spec>,
) -> Option<String> {
    if !worktree.is_dir() {
        return None;
    }
    let r = match open_worktree(worktree, spec).await {
        Ok(repo) => repo.git(&["rev-parse", "--git-dir"]).await.map(|_| ()),
        Err(e) => Err(e),
    };
    r.err().map(|e| {
        format!(
            "the build output in {} was not searched or removed, because git cannot run there: {e:#}",
            worktree.display()
        )
    })
}

/// What [`worktree_common_dir`] found.
#[derive(Debug, PartialEq)]
pub enum CommonDir {
    Path(PathBuf),
    /// A file read on the way (`.git` or `commondir`) is a FIFO or device,
    /// so git would block on it too. The message names the file.
    Blocked(String),
    /// Cannot be worked out from the files.
    Unknown,
}

/// The git common directory of `worktree`, read from the files git writes
/// (`.git` as a directory or a symlink to one, or a `gitdir:` file plus the
/// `commondir` file), with no git command. Both files are read without
/// blocking on a FIFO a worker planted in their place.
pub fn worktree_common_dir(worktree: &Path) -> CommonDir {
    use crate::shared_state::{WatchedErr, read_watched_file};
    let dot_git = worktree.join(".git");
    // `metadata` follows a symlink, so `.git -> ../main/.git` counts as a
    // directory. A `.git` directory can itself be a linked worktree's gitdir
    // (`.git -> ../main/.git/worktrees/<name>`), so its `commondir` is read
    // too, as git does.
    let gitdir = if std::fs::metadata(&dot_git).is_ok_and(|md| md.is_dir()) {
        dot_git
    } else {
        let text = match read_watched_file(&dot_git) {
            Ok(Some(b)) => String::from_utf8_lossy(&b).into_owned(),
            Err(WatchedErr::Blocks(m)) => return CommonDir::Blocked(m),
            _ => return CommonDir::Unknown,
        };
        let Some(gitdir) = text
            .lines()
            .next()
            .and_then(|l| l.strip_prefix("gitdir:"))
            .map(str::trim)
        else {
            return CommonDir::Unknown;
        };
        worktree.join(gitdir)
    };
    match read_watched_file(&gitdir.join("commondir")) {
        Ok(Some(c)) => CommonDir::Path(gitdir.join(String::from_utf8_lossy(&c).trim())),
        Err(WatchedErr::Blocks(m)) => CommonDir::Blocked(m),
        _ => CommonDir::Path(gitdir),
    }
}

/// A message naming the file (`.git`, `commondir`, or the watched
/// `info/attributes` and `info/exclude` in the common directory) that would
/// block git in `worktree`, if there is one. Checked with no git command,
/// before any is run in a kept worktree.
pub fn blocked_git_in(worktree: &Path) -> Option<String> {
    match worktree_common_dir(worktree) {
        CommonDir::Path(p) => crate::shared_state::blocking_watched_file_in(&p),
        CommonDir::Blocked(m) => Some(m),
        CommonDir::Unknown => None,
    }
}

/// Open `worktree`, a job's tree, as a repository; `spec` is the job's,
/// when it is still there.
///
/// For a job whose spec has a `sandbox`, the tree must be its own clone
/// ([`crate::git::job_tree_git_dir`]), and every git command in it runs
/// under that sandbox with the checked directories set
/// ([`Repo::open_checked_job_tree`]): the worker can write the clone's
/// config, which can name a program git starts (a clean filter for
/// `status`). When the sandbox cannot be started, because its directory or
/// ruleset is gone, each command fails, and gc keeps the tree and skips
/// its build output; no git runs in it outside the sandbox. A job's own
/// clone with no spec is refused for the same reason (AB-2546).
///
/// Otherwise it must be a linked worktree that the shared repository
/// registered, and git runs with the checked directories set, so a `.git`
/// pointed at another clone, or rewritten after the check, does not send
/// gc's git there (AB-4850). With a spec, the shared repository is the
/// spec's `repo_root`. With none, it is the one the tree's `.git` names
/// ([`crate::git::linked_worktree_common_dir`]), which must lie outside the
/// job's own directory, the worktree's parent. As with
/// [`Repo::open_job_tree`], `status` skips changes inside submodules
/// unless the caller asks for them ([`Repo::with_submodule_changes`]).
async fn open_worktree(worktree: &Path, spec: Option<&jobfiles::Spec>) -> Result<Repo> {
    if let Some(sb) = spec.and_then(|s| s.sandbox.as_ref()) {
        let dirs = crate::git::job_tree_git_dir(worktree, None, true)?;
        return Repo::open_checked_job_tree(dirs, Some(sb)).await;
    }
    if crate::dispatch::is_own_clone(worktree) {
        bail!(
            "{} is a sandboxed job's own clone and its sandbox is not known, so no git \
             runs in it",
            worktree.display()
        );
    }
    let common = match spec {
        Some(s) => {
            let shared = Repo::open(&s.repo_root).await?;
            crate::shared_state::common_dir(&shared).await?
        }
        None => {
            let common = crate::git::linked_worktree_common_dir(worktree)?;
            let job_dir = worktree
                .parent()
                .with_context(|| format!("{} has no parent", worktree.display()))?
                .canonicalize()
                .with_context(|| format!("resolving the parent of {}", worktree.display()))?;
            if common.starts_with(&job_dir) {
                bail!(
                    "the repository {} that {} names is inside the job's own directory",
                    common.display(),
                    worktree.join(".git").display()
                );
            }
            common
        }
    };
    let dirs = crate::git::job_tree_git_dir(worktree, Some(&common), false)?;
    Ok(Repo::open_checked_job_tree(dirs, None)
        .await?
        .without_submodule_changes())
}

/// What rule 5 found in a worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Work {
    /// Nothing that is not on a remote.
    None,
    /// Uncommitted paths and commits on no remote-tracking branch.
    Unpushed { uncommitted: usize, unpushed: usize },
    /// Commits the job's remote does not have: `git ls-remote` showed no
    /// branch tip that contains them, whatever the remote-tracking refs say.
    NotOnRemote(String),
    /// The check could not be made, so the worktree is treated as holding
    /// work.
    Unknown(String),
}

impl Work {
    pub fn describe(&self) -> String {
        match self {
            Work::None => "no unpushed work".into(),
            Work::Unpushed {
                uncommitted,
                unpushed,
            } => format!("{uncommitted} uncommitted path(s) and {unpushed} commit(s) on no remote"),
            Work::NotOnRemote(e) => e.clone(),
            Work::Unknown(e) => format!("the check for unpushed work failed: {e}"),
        }
    }
}

/// The first line of the `CACHEDIR.TAG` file cargo writes in every target
/// directory (the Cache Directory Tagging Specification).
pub const CACHEDIR_SIGNATURE: &str = "Signature: 8a477f597d28d172789f06886806bc55";

/// Whether `path` is a regular file whose first line is
/// [`CACHEDIR_SIGNATURE`].
pub(crate) fn is_cachedir_tag(path: &Path) -> bool {
    use std::io::Read;
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file()) {
        return false;
    }
    let Ok(mut f) = std::fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 128];
    let mut n = 0;
    while n < buf.len() {
        match f.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(_) => return false,
        }
    }
    let first = buf[..n].split(|&b| b == b'\n').next().unwrap_or(&[]);
    first == CACHEDIR_SIGNATURE.as_bytes()
}

/// What `git status` shows in a worktree, with untracked cargo build
/// directories split out.
struct Status {
    /// Paths with a change, untracked files included, but not those under
    /// `cache_dirs`.
    uncommitted: usize,
    /// Untracked directories, relative to the worktree, that hold a
    /// `CACHEDIR.TAG` with cargo's signature and no tracked file: build
    /// output, not work. Outermost only.
    cache_dirs: Vec<String>,
}

async fn worktree_status(repo: &Repo) -> Result<Status> {
    // `--no-optional-locks`: no index refresh, so a dry run writes nothing.
    let out = repo
        .git(&[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--untracked-files=all",
        ])
        .await?;
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut tokens = out.split('\0');
    while let Some(t) = tokens.next() {
        if t.len() < 4 {
            continue;
        }
        let (xy, path) = (&t[..2], &t[3..]);
        if xy.starts_with('R') || xy.starts_with('C') {
            // The rename's source follows as its own field.
            tokens.next();
        }
        entries.push((xy.to_string(), path.to_string()));
    }
    let mut candidates: Vec<String> = entries
        .iter()
        .filter(|(xy, _)| xy == "??")
        .filter_map(|(_, p)| p.strip_suffix("/CACHEDIR.TAG").map(String::from))
        .filter(|d| !d.is_empty() && is_cachedir_tag(&repo.root.join(d).join("CACHEDIR.TAG")))
        .collect();
    candidates.sort_by_key(|d| d.len());
    let mut cache_dirs: Vec<String> = Vec::new();
    for d in candidates {
        if cache_dirs.iter().any(|c| d.starts_with(&format!("{c}/"))) {
            continue;
        }
        // A directory with a tracked file in it is not wholly build output.
        let tracked = repo
            .git(&["--literal-pathspecs", "ls-files", "-z", "--", &d])
            .await?;
        if tracked.is_empty() {
            cache_dirs.push(d);
        }
    }
    let uncommitted = entries
        .iter()
        .filter(|(_, p)| !cache_dirs.iter().any(|c| p.starts_with(&format!("{c}/"))))
        .count();
    Ok(Status {
        uncommitted,
        cache_dirs,
    })
}

/// The untracked cargo build directories in `repo`'s worktree (see
/// [`Status`]), relative to it. None when the check fails. The finish
/// commit and the attempt's diff leave them out.
pub(crate) async fn cache_dirs_in(repo: &Repo) -> Vec<String> {
    worktree_status(repo)
        .await
        .map(|s| s.cache_dirs)
        .unwrap_or_default()
}

/// The untracked cargo build directories in `worktree` (see [`Status`]), as
/// (path, relative name), with git run as [`open_worktree`] says. None when
/// the check fails.
pub async fn cargo_cache_dirs(
    worktree: &Path,
    spec: Option<&jobfiles::Spec>,
) -> Vec<(PathBuf, String)> {
    let Ok(repo) = open_worktree(worktree, spec).await else {
        return Vec::new();
    };
    match worktree_status(&repo).await {
        Ok(st) => st
            .cache_dirs
            .into_iter()
            .map(|d| (worktree.join(&d), d))
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// The directories git reports as ignored in `worktree` (`git status
/// --ignored=matching`) that hold a `CACHEDIR.TAG` with cargo's signature
/// at their top and no tracked file, as (path, relative name): a cargo
/// target directory under a name `build_dirs` does not list, such as
/// `target-clippy/`. Ignored files are not work to rule 5 either. git runs
/// as [`open_worktree`] says. None when the check fails.
pub async fn ignored_cache_dirs(
    worktree: &Path,
    spec: Option<&jobfiles::Spec>,
) -> Vec<(PathBuf, String)> {
    let Ok(repo) = open_worktree(worktree, spec).await else {
        return Vec::new();
    };
    let Ok(out) = repo
        .git(&[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "-z",
            "--ignored=matching",
            "--untracked-files=normal",
        ])
        .await
    else {
        return Vec::new();
    };
    let mut dirs = Vec::new();
    let mut tokens = out.split('\0');
    while let Some(t) = tokens.next() {
        if t.len() < 4 {
            continue;
        }
        let (xy, path) = (&t[..2], &t[3..]);
        if xy.starts_with('R') || xy.starts_with('C') {
            tokens.next();
        }
        let Some(d) = path.strip_suffix('/').filter(|_| xy == "!!") else {
            continue;
        };
        if d.is_empty() || !is_cachedir_tag(&repo.root.join(d).join("CACHEDIR.TAG")) {
            continue;
        }
        // Defensive: `git status --ignored=matching` does not list a
        // directory holding a tracked file, so this check is not expected
        // to find one. It stays as a second guard against removing one.
        match repo
            .git(&["--literal-pathspecs", "ls-files", "-z", "--", d])
            .await
        {
            Ok(tracked) if tracked.is_empty() => dirs.push((worktree.join(d), d.to_string())),
            _ => {}
        }
    }
    dirs
}

/// Whether `worktree` holds work that is not on any remote: a change git
/// status shows (untracked files included, ignored files and untracked
/// cargo build directories not), or a commit reachable from HEAD and from
/// no remote-tracking ref.
///
/// For a job whose spec has no sandbox, status sees changes inside a
/// submodule, as plain `git status` does. For one whose spec has a
/// sandbox, status runs under the job's profile and skips them
/// ([`crate::git::JOB_TREE_SUBMODULE_CONFIG`]), since looking inside starts
/// git in the submodule with its config, where the worker can name a clean
/// filter (AB-2362); each submodule that is checked out and may hold
/// changes by [`crate::submodule_stat::may_hold_changes`], which runs no
/// git in it, counts as one uncommitted change instead. A tree with no spec
/// gets plain status, unless it is a sandboxed job's own clone: no git runs
/// in that, and its work is unknown, so it is kept ([`open_worktree`]).
pub async fn unpushed_work(worktree: &Path, spec: Option<&jobfiles::Spec>) -> Work {
    let sandboxed = spec.is_some_and(|s| s.sandbox.is_some());
    let (repo, sandboxed) = match open_worktree(worktree, spec).await {
        Ok(r) if sandboxed => (r, true),
        Ok(r) => (r.with_submodule_changes(), false),
        Err(e) => return Work::Unknown(format!("{e:#}")),
    };
    let mut uncommitted = match worktree_status(&repo).await {
        Ok(s) => s.uncommitted,
        Err(e) => return Work::Unknown(format!("{e:#}")),
    };
    if sandboxed {
        match changed_submodules(&repo).await {
            Ok(n) => uncommitted += n,
            Err(e) => return Work::Unknown(format!("{e:#}")),
        }
    }
    // An own clone's branches, tags and stash go with it, so they count
    // with HEAD; a linked worktree's stay in the shared repository.
    let mut input = String::from("HEAD\n");
    if let (true, Some(s)) = (sandboxed, spec) {
        let tips = async {
            repo.check_loose_refs().await?;
            if has_stash(&repo).await? {
                return Ok(None);
            }
            let shared = Repo::open(&s.repo_root).await?;
            own_clone_tips(&repo, &shared).await.map(Some)
        };
        match tips.await {
            Ok(Some(tips)) => tips.iter().for_each(|t| input.push_str(&format!("{t}\n"))),
            Ok(None) => return Work::NotOnRemote(STASH_KEPT.into()),
            Err(e) => return Work::Unknown(format!("{e:#}")),
        }
    }
    let unpushed = match repo
        .git_stdin(
            &["rev-list", "--count", "--stdin", "--not", "--remotes"],
            &input,
        )
        .await
    {
        Ok(n) => match n.trim().parse::<usize>() {
            Ok(n) => n,
            Err(_) => return Work::Unknown(format!("git rev-list printed {n:?}")),
        },
        Err(e) => return Work::Unknown(format!("{e:#}")),
    };
    if uncommitted == 0 && unpushed == 0 {
        Work::None
    } else {
        Work::Unpushed {
            uncommitted,
            unpushed,
        }
    }
}

/// Why a job's own clone that holds a stash is kept: its entries are on
/// no remote, and the older ones are only in the stash's reflog.
const STASH_KEPT: &str = "the clone has a stash (refs/stash), which no push carries";

/// Whether `repo` has a `refs/stash`.
async fn has_stash(repo: &Repo) -> Result<bool> {
    let out = repo
        .git(&["for-each-ref", "--format=%(refname)", "refs/stash"])
        .await?;
    Ok(!out.trim().is_empty())
}

/// The tips of the branches and tags of `clone`, a job's own clone, whose
/// refs go with it when it is removed. A ref the shared repository
/// `shared` holds under the same name at the same object is left out: it
/// stays there, as the tags copied in when the clone was made do.
async fn own_clone_tips(clone: &Repo, shared: &Repo) -> Result<Vec<String>> {
    const ARGS: [&str; 4] = [
        "for-each-ref",
        "--format=%(objectname) %(refname)",
        "refs/heads",
        "refs/tags",
    ];
    let kept = shared.git(&ARGS).await?;
    let kept: std::collections::HashSet<&str> = kept.lines().collect();
    let out = clone.git(&ARGS).await?;
    Ok(out
        .lines()
        .filter(|l| !kept.contains(l))
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_string)
        .collect())
}

/// The number of submodules in `repo`'s index that are checked out and
/// may hold changes inside their own files, found without running git in
/// them ([`crate::submodule_stat`]).
async fn changed_submodules(repo: &Repo) -> Result<usize> {
    let mut paths = repo.gitlinks().await?;
    paths.dedup();
    let root = repo.root.clone();
    tokio::task::spawn_blocking(move || {
        paths
            .iter()
            .filter(|p| crate::submodule_stat::may_hold_changes(&root.join(p)))
            .count()
    })
    .await
    .context("checking submodules")
}

/// How long the sweep waits for `git ls-remote`.
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(30);

/// The number of commits reachable from `tips` that no branch on `remote`
/// contains, with the branch tips read from the remote now by
/// `git ls-remote`, so a stale remote-tracking ref does not count. A remote
/// tip whose commit is not in the local repository is skipped, which can
/// only make the count larger. Fails when the remote cannot be read.
///
/// `ls-remote` runs in `lister`, and the count in `repo`: for a sandboxed
/// job's own clone, `lister` is the shared repository, since `ls-remote`
/// runs outside the sandbox and would otherwise read the clone's config
/// (`remote.<r>.uploadpack`, `core.sshCommand`), which a worker on Linux
/// can write (AB-2517).
async fn commits_not_on_remote(
    repo: &Repo,
    lister: &Repo,
    remote: &str,
    tips: &[String],
) -> Result<usize> {
    let out = tokio::time::timeout(
        LS_REMOTE_TIMEOUT,
        lister.git(&["ls-remote", "--heads", "--", remote]),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!("git ls-remote {remote} timed out after {LS_REMOTE_TIMEOUT:?}")
    })??;
    let heads: Vec<&str> = out
        .lines()
        .filter_map(|l| l.split_whitespace().next())
        .filter(|h| h.len() >= 40 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        .collect();
    // On stdin, so a remote with many branches does not exceed the
    // argument size limit.
    let mut input = String::new();
    for t in tips {
        input.push_str(t);
        input.push('\n');
    }
    input.push_str("--not\n");
    for h in heads {
        input.push_str(h);
        input.push('\n');
    }
    let n = repo
        .git_stdin(
            &["rev-list", "--count", "--ignore-missing", "--stdin"],
            &input,
        )
        .await?;
    n.trim()
        .parse()
        .with_context(|| format!("git rev-list printed {n:?}"))
}

/// For a job whose spec has a push target: check with the remote itself
/// that it holds the worktree's HEAD (when `worktree` is given) and the
/// tip of the job's local branch. `Err` says why the work counts as not
/// pushed. Public for the tests, which check it apart from
/// [`unpushed_work`] ([`check_work`] runs it only after that passes).
pub async fn confirm_on_remote(spec: &jobfiles::Spec, worktree: Option<&Path>) -> Result<(), Work> {
    let unknown = |e: anyhow::Error| Work::Unknown(format!("{e:#}"));
    let shared = Repo::open(&spec.repo_root).await.map_err(unknown)?;
    let mut repo = shared.clone();
    let mut tips = Vec::new();
    if let Some(wt) = worktree {
        let w = open_worktree(wt, Some(spec)).await.map_err(unknown)?;
        tips.push(w.git(&["rev-parse", "HEAD"]).await.map_err(unknown)?);
        // A sandboxed job's clone has commits the shared repository does
        // not, which `rev-list --ignore-missing` there would skip, so its
        // check runs in the clone (AB-87).
        // Its branches, tags and stash go with it as well, so each tip
        // must be on the remote, and a stash keeps it.
        if crate::dispatch::is_own_clone(wt) {
            w.check_loose_refs().await.map_err(unknown)?;
            if has_stash(&w).await.map_err(unknown)? {
                return Err(Work::NotOnRemote(STASH_KEPT.into()));
            }
            tips.extend(own_clone_tips(&w, &shared).await.map_err(unknown)?);
            repo = w;
        }
    }
    if !spec.branch.is_empty()
        && let Ok(t) = repo
            .git(&[
                "rev-parse",
                "--verify",
                "-q",
                &format!("refs/heads/{}^{{commit}}", spec.branch),
            ])
            .await
    {
        tips.push(t);
    }
    tips.retain(|t| !t.is_empty());
    if tips.is_empty() {
        return Ok(());
    }
    match commits_not_on_remote(&repo, &shared, &spec.remote, &tips).await {
        Ok(0) => Ok(()),
        Ok(n) => Err(Work::NotOnRemote(format!(
            "{n} commit(s) on no remote branch of {} as `git ls-remote` shows it now \
             (a remote-tracking ref can be stale)",
            spec.remote
        ))),
        Err(e) => Err(Work::Unknown(format!(
            "could not read the branches of remote {}: {e:#}",
            spec.remote
        ))),
    }
}

/// Rule 5's check: [`unpushed_work`], then, for a job whose spec has a
/// push target, [`confirm_on_remote`]. A directory with no spec gets only
/// the local check, which reads remote-tracking refs and does not fetch.
/// `refs_deleted` is for an attempt group's job, whose end-of-job cleanup
/// deletes the pushed branch's remote-tracking ref: the local check then
/// reports its commits as unpushed, and only the remote is asked. The same
/// holds for a job whose spec has a sandbox: its clone's remote-tracking
/// refs are not moved by a push made from the supervisor's own repository
/// ([`crate::push_repo`]), so its pushed commits look unpushed locally, and
/// such a clone was kept for ever (AB-4850).
pub async fn check_work(
    worktree: &Path,
    spec: Option<&jobfiles::Spec>,
    refs_deleted: bool,
) -> Work {
    let w = unpushed_work(worktree, spec).await;
    let refs_stale = refs_deleted || spec.is_some_and(|s| s.sandbox.is_some());
    let only_refs = refs_stale && matches!(w, Work::Unpushed { uncommitted: 0, .. });
    if w != Work::None && !only_refs {
        return w;
    }
    match spec.filter(|s| !s.remote.is_empty()) {
        Some(s) => match confirm_on_remote(s, Some(worktree)).await {
            Ok(()) => Work::None,
            Err(w) => w,
        },
        None => w,
    }
}

/// Rule 4 for one job directory: remove its scratch entries and the build
/// directories git ignores in its worktree. With `uploaded`, also the
/// files the uploaded attempt was built from ([`UPLOADED`]). Returns what
/// was removed (or, with `dry_run`, would be) and what could not be. With
/// `use_git` false the worktree is not searched for build output, because
/// that runs git. git runs as [`open_worktree`] says for `spec`, the
/// job's spec.
pub async fn clean_scratch(
    job: &str,
    job_dir: &Path,
    build_dirs: &[String],
    dry_run: bool,
    use_git: bool,
    uploaded: bool,
    spec: Option<&jobfiles::Spec>,
) -> Vec<Item> {
    let mut items = Vec::new();
    let mut targets: Vec<(PathBuf, String)> = scratch_entries(job_dir, uploaded)
        .into_iter()
        .map(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let why = match name {
                TRAJECTORY_DIR if uploaded => {
                    "uploaded with the job's attempt; the server has its files in the attempt's trajectory"
                }
                PROMPT_FILE if uploaded => {
                    "uploaded with the job's attempt; the server has it as the attempt's prompt"
                }
                _ => "worker scratch in the job directory",
            };
            (p, why.to_string())
        })
        .collect();
    let worktree = job_dir.join("worktree");
    if use_git && worktree.is_dir() {
        for (p, rel) in ignored_build_dirs(&worktree, build_dirs, spec).await {
            targets.push((
                p,
                format!("build output ({rel}, ignored by git) in the worktree"),
            ));
        }
        for (p, rel) in cargo_cache_dirs(&worktree, spec).await {
            targets.push((
                p,
                format!("cargo build output ({rel}, untracked, has CACHEDIR.TAG) in the worktree"),
            ));
        }
        for (p, rel) in ignored_cache_dirs(&worktree, spec).await {
            if targets.iter().any(|(t, _)| *t == p) {
                continue;
            }
            targets.push((
                p,
                format!(
                    "cargo build output ({rel}, ignored by git, has CACHEDIR.TAG) in the worktree"
                ),
            ));
        }
    }
    for (p, reason) in targets {
        let bytes = {
            let p = p.clone();
            tokio::task::spawn_blocking(move || disk_usage(&p))
                .await
                .unwrap_or(0)
        };
        let result = if dry_run {
            Ok(())
        } else {
            let p = p.clone();
            tokio::task::spawn_blocking(move || remove_path(&p))
                .await
                .unwrap_or_else(|e| Err(std::io::Error::other(e)))
        };
        items.push(match result {
            Ok(()) => Item {
                job: job.to_string(),
                path: p,
                action: Action::Removed,
                bytes: Some(bytes),
                reason,
            },
            Err(e) => Item {
                job: job.to_string(),
                path: p,
                action: Action::Kept,
                bytes: Some(bytes),
                reason: format!("{reason}; removing it failed: {e}"),
            },
        });
    }
    items
}

/// The repository root and branch to remove a worktree with: from the
/// job's spec when there is one, else from the worktree itself.
async fn worktree_owner(
    worktree: &Path,
    spec: Option<&jobfiles::Spec>,
) -> Result<(PathBuf, String)> {
    if let Some(s) = spec {
        return Ok((s.repo_root.clone(), s.branch.clone()));
    }
    let repo = open_worktree(worktree, None).await?;
    let common = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await?;
    let common = PathBuf::from(common.trim());
    if common.file_name().and_then(|n| n.to_str()) != Some(".git") {
        bail!(
            "the worktree's repository {} is not a .git directory",
            common.display()
        );
    }
    let root = common
        .parent()
        .context("the repository's .git has no parent")?
        .to_path_buf();
    let branch = repo
        .git(&["symbolic-ref", "--short", "-q", "HEAD"])
        .await
        .unwrap_or_default();
    Ok((root, branch.trim().to_string()))
}

/// Remove `worktree` through git, its local branch if it is the job's,
/// and the job-branch record, as the success path does. With no spec, the
/// branch the worktree has checked out is deleted only if it has an
/// `autobahn-job-branches` record or starts with `task/`; otherwise it is
/// kept and the returned note says so.
async fn remove_worktree(worktree: &Path, spec: Option<&jobfiles::Spec>) -> Result<Option<String>> {
    let (root, mut branch) = worktree_owner(worktree, spec).await?;
    let repo = Repo::open(&root)
        .await
        .with_context(|| format!("opening the job's repository {}", root.display()))?;
    let mut note = None;
    if spec.is_none()
        && !branch.is_empty()
        && !branch.starts_with("task/")
        && !shared_state::has_job_branch_record(&repo, &branch).await
    {
        note = Some(format!(
            "branch {branch} kept: it has no autobahn-job-branches record and does not start \
             with task/"
        ));
        branch.clear();
    }
    if branch.is_empty() {
        let wt = worktree.to_str().context("worktree path is not UTF-8")?;
        repo.git(&["worktree", "remove", "--force", wt]).await?;
        let _ = repo.git(&["worktree", "prune"]).await;
        return Ok(note);
    }
    // The job's branch may not be what the worktree has checked out (a
    // worker that switched branches), so its commits are checked too
    // before `branch -D`.
    let full = format!("refs/heads/{branch}");
    if repo.ref_exists(&full).await? {
        let n = repo
            .git(&["rev-list", "--count", &full, "--not", "--remotes"])
            .await?;
        if n.trim() != "0" {
            bail!("branch {branch} has {} commit(s) on no remote", n.trim());
        }
    }
    crate::dispatch::remove_worktree_parts(&repo, worktree, &branch).await?;
    let _ = repo.git(&["worktree", "prune"]).await;
    shared_state::forget_job_branch(&repo, &branch).await;
    Ok(note)
}

/// Whether `branch` is checked out in a worktree of `repo` whose directory
/// exists. One whose directory is gone (git calls it prunable) does not
/// count.
async fn checked_out(repo: &Repo, branch: &str) -> Result<bool> {
    let list = repo.git(&["worktree", "list", "--porcelain"]).await?;
    let want = format!("branch refs/heads/{branch}");
    Ok(list.split("\n\n").any(|block| {
        let mut lines = block.lines();
        let path = lines.next().and_then(|l| l.strip_prefix("worktree "));
        path.is_some_and(|p| Path::new(p).exists()) && block.lines().any(|l| l == want)
    }))
}

/// The commit the job recorded for its branch: the handoff's code commit,
/// else the side branch's.
fn recorded_commit(ctl: &Path) -> Option<String> {
    let st = jobfiles::read_state(ctl).ok()?;
    st.job
        .code
        .map(|c| c.commit)
        .filter(|c| !c.is_empty())
        .or_else(|| st.side_branch.and_then(|s| s.commit))
        .filter(|c| !c.is_empty())
}

/// Whether `tip` (full sha) is the commit `recorded`, which may be
/// abbreviated (7 to 64 hex characters).
fn commit_matches(tip: &str, recorded: &str) -> bool {
    recorded.len() >= 7 && tip.starts_with(recorded)
}

/// A job whose worktree is gone but whose local branch is left, from a
/// removal that failed part way: delete the branch and its record if
/// nothing on it is missing from the remote (rule 5's check), prune git's
/// worktree list, and clear the earlier `gc: worktree` warning. The branch
/// is left alone unless it still has its record, points at the commit the
/// job recorded (`state.json`'s code commit or side branch commit), and is
/// not checked out in a worktree whose directory exists.
async fn finish_partial_removal(
    id: &str,
    ctl: &Path,
    worktree: &Path,
    spec: &jobfiles::Spec,
    opts: &Options,
) -> Option<Item> {
    let repo = Repo::open(&spec.repo_root).await.ok()?;
    let full = format!("refs/heads/{}", spec.branch);
    repo.git(&["show-ref", "--verify", "--quiet", &full])
        .await
        .ok()?;
    if checked_out(&repo, &spec.branch).await.unwrap_or(true) {
        return None;
    }
    // Only a branch whose removal failed part way keeps a record; a
    // succeeded job's record was forgotten, and a branch of that name is
    // someone else's now.
    if !shared_state::has_job_branch_record(&repo, &spec.branch).await {
        return None;
    }
    // A record is by name only; the branch must also be where the job left
    // it, or it is someone's later work.
    let recorded = recorded_commit(ctl)?;
    let tip = repo
        .git(&[
            "rev-parse",
            "--verify",
            "--quiet",
            &format!("{full}^{{commit}}"),
        ])
        .await
        .ok()?;
    if !commit_matches(tip.trim(), &recorded) {
        // The worker switched branches, or someone committed in a kept
        // worktree. This item is the only report: once rule 6 removes the
        // job dir, the branch and its record are left with nothing
        // reporting them.
        let short: String = recorded.chars().take(7).collect();
        return Some(kept(
            id,
            worktree,
            format!(
                "branch {} kept: branch moved off the job's commit {short}",
                spec.branch
            ),
            opts,
        ));
    }
    let label = format!(
        "branch {} of the removed worktree {}",
        spec.branch,
        worktree.display()
    );
    let check: Result<(), Work> = async {
        let n = repo
            .git(&["rev-list", "--count", &full, "--not", "--remotes"])
            .await
            .map_err(|e| Work::Unknown(format!("{e:#}")))?;
        let n: usize = n.trim().parse().unwrap_or(usize::MAX);
        if n != 0 {
            return Err(Work::Unpushed {
                uncommitted: 0,
                unpushed: n,
            });
        }
        if !spec.remote.is_empty() {
            confirm_on_remote(spec, None).await?;
        }
        Ok(())
    }
    .await;
    let failed = |reason: String| {
        if !opts.dry_run {
            add_kept_warning(
                ctl,
                &format!("{KEPT_WARNING_PREFIX}{} kept: {reason}", worktree.display()),
            );
        }
        Some(kept(id, worktree, reason, opts))
    };
    if let Err(w) = check {
        return failed(format!("{label} kept: {}", w.describe()));
    }
    let r: Result<()> = if opts.dry_run {
        Ok(())
    } else {
        async {
            crate::dispatch::remove_worktree_parts(&repo, worktree, &spec.branch).await?;
            let _ = repo.git(&["worktree", "prune"]).await;
            shared_state::forget_job_branch(&repo, &spec.branch).await;
            Ok(())
        }
        .await
    };
    match r {
        Ok(()) => {
            if !opts.dry_run {
                clear_kept_warning(ctl);
            }
            Some(Item {
                job: id.to_string(),
                path: worktree.to_path_buf(),
                action: Action::Removed,
                bytes: Some(0),
                reason: format!("{label}: an earlier removal left the branch; no unpushed work"),
            })
        }
        Err(e) => failed(format!("{label}; deleting it failed: {e:#}")),
    }
}

/// When a job directory with no control directory last showed activity, in
/// ms since the epoch: the newest modification time of its entries other
/// than `worktree`, and of the files in `trajectory/`, or the directory's
/// own when there are none. The worktree's time and the directory's own are
/// left out because removing an entry by hand (a `target/`, say) moves
/// them; a worker that is still running has its working directory in the
/// worktree, which rule 3 checks.
fn last_activity_ms(dir: &Path) -> u64 {
    let ms = |p: &Path| {
        std::fs::symlink_metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    };
    let mut newest = None;
    let mut see = |p: &Path| newest = Some(newest.unwrap_or(0).max(ms(p)));
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            if e.file_name() != "worktree" {
                see(&e.path());
            }
        }
    }
    if let Ok(rd) = std::fs::read_dir(dir.join(TRAJECTORY_DIR)) {
        for e in rd.flatten() {
            see(&e.path());
        }
    }
    newest.unwrap_or_else(|| ms(dir))
}

/// Take `gc.lock`, trying for up to [`GC_LOCK_WAIT`]. A sweep that has just
/// finished can still hold it through a child forked by another thread of
/// its process that has not yet called `exec` (the descriptor is
/// close-on-exec), so one failed try is not proof of a second sweep.
async fn lock_gc(path: &Path) -> std::io::Result<Option<std::fs::File>> {
    let started = std::time::Instant::now();
    loop {
        if let Some(l) = procs::try_lock(path)? {
            return Ok(Some(l));
        }
        if started.elapsed() >= GC_LOCK_WAIT {
            return Ok(None);
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// How long a sweep tries for `gc.lock` before it reports another sweep.
pub const GC_LOCK_WAIT: Duration = Duration::from_secs(5);

/// Run the sweep over every directory in `<state_dir>/jobs/`. Takes
/// `locks/gc.lock` for its duration unless `dry_run`; a sweep that finds
/// it held does nothing and says so.
pub async fn sweep(layout: &Layout, opts: &Options) -> Report {
    let mut report = Report {
        dry_run: opts.dry_run,
        ..Default::default()
    };
    let _gc_lock = if opts.dry_run {
        None
    } else {
        let _ = std::fs::create_dir_all(layout.locks());
        match lock_gc(&layout.locks().join(GC_LOCK)).await {
            Ok(Some(l)) => Some(l),
            Ok(None) => {
                report.busy = true;
                return report;
            }
            Err(e) => {
                tracing::warn!("gc: could not take {GC_LOCK}: {e}");
                report.busy = true;
                return report;
            }
        }
    };
    let jobs = layout.state_dir.join("jobs");
    let mut ids: Vec<String> = std::fs::read_dir(&jobs)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .filter_map(|e| e.file_name().to_str().map(String::from))
                .filter(|n| !n.starts_with('.'))
                .collect()
        })
        .unwrap_or_default();
    ids.sort();
    for id in ids {
        report.items.extend(sweep_job(layout, &id, opts).await);
    }
    report
}

fn kept(job: &str, path: &Path, reason: impl Into<String>, opts: &Options) -> Item {
    Item {
        job: job.to_string(),
        path: path.to_path_buf(),
        action: Action::Kept,
        bytes: opts.measure_kept.then(|| disk_usage(path)),
        reason: reason.into(),
    }
}

/// Rules 1 to 6 for one job directory.
async fn sweep_job(layout: &Layout, id: &str, opts: &Options) -> Vec<Item> {
    let job_dir = layout.job_dir(id);
    let ctl = layout.ctl(id);
    if layout.ctl_tmp(id).exists() {
        return vec![kept(id, &job_dir, "its job is being dispatched", opts)];
    }
    // Rule 1, and the end time for a job with a control directory.
    let mut lock = None;
    let mut state = None;
    let ended_ms;
    if ctl.join(jobfiles::STATE_FILE).exists() {
        let st = match jobfiles::read_state(&ctl) {
            Ok(s) => s,
            Err(e) => return vec![kept(id, &job_dir, format!("{e:#}"), opts)],
        };
        if st.phase != Phase::Done {
            return vec![kept(
                id,
                &job_dir,
                format!("its job is not done (phase {})", st.phase),
                opts,
            )];
        }
        match procs::try_lock_existing(&ctl.join(LOCK_FILE)) {
            Ok(Some(l)) => lock = Some(l),
            Ok(None) => {
                return vec![kept(id, &job_dir, LOCK_HELD, opts)];
            }
            Err(e) => {
                return vec![kept(
                    id,
                    &job_dir,
                    format!("its supervisor lock could not be taken: {e}"),
                    opts,
                )];
            }
        }
        // Read again under the lock.
        let st = match jobfiles::read_state(&ctl) {
            Ok(s) => s,
            Err(e) => return vec![kept(id, &job_dir, format!("{e:#}"), opts)],
        };
        if st.schema > jobfiles::SCHEMA {
            return vec![kept(
                id,
                &job_dir,
                format!(
                    "state.json is from a newer client (schema {}, phase {})",
                    st.schema, st.phase
                ),
                opts,
            )];
        }
        if matches!(st.phase, Phase::Unknown(_)) {
            return vec![kept(
                id,
                &job_dir,
                format!(
                    "state.json changed to a phase this client does not know ({})",
                    st.phase
                ),
                opts,
            )];
        }
        ended_ms = st.ended_at_ms.unwrap_or(st.updated_at_ms);
        state = Some(st);
        if opts.dry_run {
            // A dry run does not hold a job's lock past the check.
            lock = None;
        }
    } else {
        // Rule 2.
        ended_ms = last_activity_ms(&job_dir);
        let quiet = Duration::from_millis(opts.now_ms.saturating_sub(ended_ms));
        if quiet < NO_STATE_QUIET {
            return vec![kept(
                id,
                &job_dir,
                "no supervisor state, and changed within the last hour",
                opts,
            )];
        }
    }
    let _lock = lock;
    // Rule 3.
    match procs::pids_with_cwd_under(&job_dir) {
        Ok(pids) if pids.is_empty() => {}
        Ok(pids) => {
            return vec![kept(
                id,
                &job_dir,
                format!("in use: process(es) {pids:?} have their working directory in it"),
                opts,
            )];
        }
        Err(e) => {
            return vec![kept(
                id,
                &job_dir,
                format!("could not check which processes use it: {e}"),
                opts,
            )];
        }
    }
    let age = Duration::from_millis(opts.now_ms.saturating_sub(ended_ms));
    let worktree = job_dir.join("worktree");
    let spec = if state.is_some() {
        match jobfiles::read_spec(&ctl) {
            Ok(s) => Some(s),
            Err(e) => {
                return vec![kept(
                    id,
                    &job_dir,
                    format!("spec.json unreadable: {e:#}"),
                    opts,
                )];
            }
        }
    } else {
        None
    };
    // The credit guard's record of an ended credit-backed job (AB-3041),
    // written before anything of the job is removed; a job whose entry
    // cannot be written is kept, so its cost and its credit error stay seen.
    if !opts.dry_run
        && let (Some(st), Some(sp)) = (&state, &spec)
        && let Err(e) =
            crate::dispatch::record_credit_job(&layout.state_dir, id, st, sp, opts.now_ms as i64)
    {
        return vec![kept(
            id,
            &job_dir,
            format!("its API-credit ledger entry could not be written: {e:#}"),
            opts,
        )];
    }
    let worktree_present = std::fs::symlink_metadata(&worktree).is_ok();
    // Git blocks on a FIFO at `info/attributes` or `info/exclude` until its
    // 300 s timeout, once per command, and this sweep holds the job's lock
    // meanwhile. With one there, run no git in the worktree and keep it.
    let blocked = if worktree_present {
        let w = worktree.clone();
        tokio::task::spawn_blocking(move || blocked_git_in(&w))
            .await
            .unwrap_or(None)
    } else {
        None
    };
    let work = if let Some(b) = &blocked {
        (age >= opts.worktree_retention).then(|| {
            Work::Unknown(format!(
                "no git command was run in it, because {b} and git would block on it"
            ))
        })
    } else if worktree_present && age >= opts.worktree_retention {
        let refs_deleted = state.as_ref().is_some_and(|s| s.group.is_some());
        Some(check_work(&worktree, spec.as_ref(), refs_deleted).await)
    } else {
        None
    };
    // The job's own list when its spec has one; else this client's.
    let build_dirs = spec
        .as_ref()
        .and_then(|s| s.build_dirs.clone())
        .unwrap_or_else(|| opts.build_dirs.clone());
    let mut items = Vec::new();
    if let Some(sp) = &spec
        && !worktree_present
        && !sp.branch.is_empty()
        && age >= opts.worktree_retention
    {
        items.extend(finish_partial_removal(id, &ctl, &worktree, sp, opts).await);
    }
    let pending = [
        job_dir.join(PENDING_ATTEMPT_FILE),
        crate::dispatch::pending_attempt_in(&ctl),
        crate::supervisor::pending_release_in(&ctl),
    ]
    .into_iter()
    .find(|p| p.exists());
    // Rule 7.
    let stdout_only = spec
        .as_ref()
        .is_some_and(|s| s.worker_config.trajectory_stdout);
    let usage_only_trajectory = spec.as_ref().is_some_and(|s| {
        crate::dispatch::is_antigravity_worker(
            &s.worker_config.agent,
            s.worker_config.trajectory_format.as_deref(),
        )
    });
    let uploaded = pending.is_none()
        && state.as_ref().is_some_and(is_uploaded)
        && trajectory_uploaded(&job_dir, stdout_only, usage_only_trajectory);
    let uploaded_due = uploaded && age >= opts.uploaded_retention;
    // Rule 6's shorter retention for an uploaded job, unless the job
    // directory holds what the server does not have: a worker log.
    let log = has_worker_log(&job_dir);
    let mut dir_retention = if uploaded && !log {
        opts.uploaded_retention.min(opts.job_dir_retention)
    } else {
        opts.job_dir_retention
    };
    // A branch a partial removal left is checked by rule 5 only from
    // `worktree_retention`, and only while the job directory exists; with
    // the directory gone earlier, the branch and its record would stay with
    // nothing reporting them.
    let mut branch_wait = None;
    if age >= dir_retention
        && age < opts.worktree_retention
        && !worktree_present
        && let Some(sp) = &spec
        && !sp.branch.is_empty()
        && partial_branch_left(sp).await
    {
        dir_retention = opts.worktree_retention;
        branch_wait = Some(sp.branch.clone());
    }
    let dir_due = age >= dir_retention;
    // Rule 6, which takes rules 4 and 5 with it, so the directory is one
    // item in both a dry run and a real one.
    if dir_due && pending.is_none() && (!worktree_present || work == Some(Work::None)) {
        let bytes = {
            let p = job_dir.clone();
            tokio::task::spawn_blocking(move || disk_usage(&p))
                .await
                .unwrap_or(0)
        };
        let r = if opts.dry_run {
            Ok(None)
        } else {
            let wt = if worktree_present {
                remove_worktree(&worktree, spec.as_ref()).await
            } else {
                Ok(None)
            };
            match wt {
                Ok(note) => {
                    let p = job_dir.clone();
                    tokio::task::spawn_blocking(move || std::fs::remove_dir_all(&p))
                        .await
                        .unwrap_or_else(|e| Err(std::io::Error::other(e)))
                        .map_err(anyhow::Error::from)
                        .map(|()| note)
                }
                Err(e) => Err(e.context("removing its worktree")),
            }
        };
        items.push(match r {
            Ok(note) => Item {
                job: id.to_string(),
                path: job_dir.clone(),
                action: Action::Removed,
                bytes: Some(bytes),
                reason: format!(
                    "job directory past its retention ({}{}), no pending attempt or release, no unpushed work{}",
                    days_text(dir_retention),
                    if uploaded && !log {
                        ", attempt uploaded, no worker.log"
                    } else {
                        ""
                    },
                    note.map(|n| format!("; {n}")).unwrap_or_default()
                ),
            },
            Err(e) => {
                let reason = format!("job directory past its retention; removing it failed: {e:#}");
                if state.is_some() && !opts.dry_run {
                    add_kept_warning(
                        &ctl,
                        &format!("{KEPT_WARNING_PREFIX}{} kept: {reason}", worktree.display()),
                    );
                }
                Item {
                    job: id.to_string(),
                    path: job_dir.clone(),
                    action: Action::Kept,
                    bytes: Some(bytes),
                    reason,
                }
            }
        });
        return items;
    }
    // Rule 4.
    items.extend(
        clean_scratch(
            id,
            &job_dir,
            &build_dirs,
            opts.dry_run,
            blocked.is_none(),
            uploaded_due,
            spec.as_ref(),
        )
        .await,
    );
    if let (Some(b), None) = (&blocked, &work) {
        // Not past its retention, so rule 5 reports nothing; say why no git ran.
        items.push(kept(
            id,
            &worktree,
            format!("no git command was run in it, because {b} and git would block on it"),
            opts,
        ));
    }
    // Rule 5.
    let mut warning: Option<String> = None;
    match &work {
        None => {}
        Some(Work::None) => {
            let bytes = {
                let p = worktree.clone();
                tokio::task::spawn_blocking(move || disk_usage(&p))
                    .await
                    .unwrap_or(0)
            };
            let r = if opts.dry_run {
                Ok(None)
            } else {
                remove_worktree(&worktree, spec.as_ref()).await
            };
            match r {
                Ok(note) => items.push(Item {
                    job: id.to_string(),
                    path: worktree.clone(),
                    action: Action::Removed,
                    bytes: Some(bytes),
                    reason: format!(
                        "worktree past its retention ({}), no unpushed work{}",
                        days_text(opts.worktree_retention),
                        note.map(|n| format!("; {n}")).unwrap_or_default()
                    ),
                }),
                Err(e) => {
                    let reason = format!("worktree past its retention; removing it failed: {e:#}");
                    warning = Some(format!(
                        "{KEPT_WARNING_PREFIX}{} kept: {reason}",
                        worktree.display()
                    ));
                    items.push(Item {
                        job: id.to_string(),
                        path: worktree.clone(),
                        action: Action::Kept,
                        bytes: Some(bytes),
                        reason,
                    });
                }
            }
        }
        Some(w) => {
            let why = match w {
                Work::Unknown(_) => "kept because",
                _ => "but holds work not on any remote:",
            };
            let reason = format!(
                "worktree past its retention ({}) {why} {}",
                days_text(opts.worktree_retention),
                w.describe()
            );
            warning = Some(format!(
                "{KEPT_WARNING_PREFIX}{} kept: {reason}",
                worktree.display()
            ));
            items.push(kept(id, &worktree, reason, opts));
        }
    }
    match (&warning, &state, opts.dry_run) {
        (Some(w), Some(_), false) => add_kept_warning(&ctl, w),
        (None, Some(_), false) if work == Some(Work::None) => clear_kept_warning(&ctl),
        _ => {}
    }
    if let Some(b) = &branch_wait {
        items.push(kept(
            id,
            &job_dir,
            format!(
                "attempt uploaded, but branch {b} is left from a partial worktree removal; \
                 kept until the worktree retention ({}) so the branch is checked",
                days_text(opts.worktree_retention)
            ),
            opts,
        ));
    }
    if dir_due {
        if let Some(p) = &pending {
            items.push(kept(
                id,
                &job_dir,
                format!(
                    "past its retention, but {} is not uploaded yet",
                    p.display()
                ),
                opts,
            ));
        } else if worktree_present && work.is_none() {
            items.push(kept(
                id,
                &job_dir,
                "past its retention, but its worktree is not yet",
                opts,
            ));
        }
    }
    items
}

/// Whether the job directory has a worker log the sweep must keep: one that
/// is not an empty regular file. Anything it cannot read counts as one.
fn has_worker_log(job_dir: &Path) -> bool {
    match std::fs::symlink_metadata(job_dir.join(WORKER_LOG)) {
        Ok(m) => !(m.is_file() && m.len() == 0),
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
    }
}

/// Whether `trajectory/` holds only what an attempt uploads: regular files
/// at its top level, and with `stdout_only` (a worker with
/// `trajectory_stdout`) only `stdout.jsonl`. A subdirectory, a symlink,
/// another file, or any file of a usage-only format (`usage_only`, whose
/// transcript is never uploaded) was not uploaded, so the job does not count
/// as uploaded. A missing `trajectory/` holds nothing to lose.
fn trajectory_uploaded(job_dir: &Path, stdout_only: bool, usage_only: bool) -> bool {
    let rd = match std::fs::read_dir(job_dir.join(TRAJECTORY_DIR)) {
        Ok(rd) => rd,
        Err(e) => return e.kind() == std::io::ErrorKind::NotFound,
    };
    rd.into_iter().all(|e| {
        if usage_only {
            return false;
        }
        let Ok(e) = e else { return false };
        let file = std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.file_type().is_file());
        file && (!stdout_only || e.file_name() == crate::dispatch::TRAJECTORY_STDOUT_FILE)
    })
}

/// Whether the job's branch is still in its repository with its
/// `autobahn-job-branches` record, as a partial worktree removal leaves it
/// and [`finish_partial_removal`] finishes it. A succeeded job's record is
/// removed at its end, so its branch does not count.
async fn partial_branch_left(spec: &jobfiles::Spec) -> bool {
    let Ok(repo) = Repo::open(&spec.repo_root).await else {
        return false;
    };
    let full = format!("refs/heads/{}", spec.branch);
    repo.git(&["show-ref", "--verify", "--quiet", &full])
        .await
        .is_ok()
        && shared_state::has_job_branch_record(&repo, &spec.branch).await
}

/// Rule 7, apart from the pending files and `trajectory/`: the job's
/// attempt is on the server with its whole trajectory, and the job did not
/// park its task on experiments.
fn is_uploaded(st: &jobfiles::State) -> bool {
    let attempt = st.job.attempt.as_deref().is_some_and(|a| !a.is_empty());
    let left_out = st
        .job
        .warnings
        .iter()
        .any(|w| w.contains(crate::dispatch::TRAJECTORY_LEFT_OUT));
    let parked = st
        .job
        .handoff
        .as_ref()
        .is_some_and(|h| !crate::experiment::parked_experiments(&h.body).is_empty())
        // The handoff is read back from the server after the release, and
        // is None when that read failed; the park note is written anyway.
        || st
            .job
            .warnings
            .iter()
            .any(|w| w.contains(crate::dispatch::PARK_NOTE));
    attempt && !left_out && !parked
}

fn days_text(d: Duration) -> String {
    let days = d.as_secs() as f64 / 86_400.0;
    if days.fract() == 0.0 {
        format!("{days:.0} day(s)")
    } else {
        format!("{days:.2} day(s)")
    }
}

/// Put `warning` in the job's `state.json`, replacing an earlier sweep's.
/// The caller holds the job's supervisor lock. Keeps the job's end time.
fn add_kept_warning(ctl: &Path, warning: &str) {
    let Ok(mut st) = jobfiles::read_state(ctl) else {
        return;
    };
    if st.job.warnings.iter().any(|w| w == warning) {
        return;
    }
    st.job
        .warnings
        .retain(|w| !w.starts_with(KEPT_WARNING_PREFIX));
    st.job.warnings.push(warning.to_string());
    if st.ended_at_ms.is_none() {
        st.ended_at_ms = Some(st.updated_at_ms);
    }
    if let Err(e) = jobfiles::write_state(ctl, &mut st, false) {
        tracing::warn!("gc: writing {}: {e:#}", ctl.display());
    }
}

/// Remove the sweep's `gc: worktree` warnings from the job's `state.json`.
/// The caller holds the job's supervisor lock.
fn clear_kept_warning(ctl: &Path) {
    let Ok(mut st) = jobfiles::read_state(ctl) else {
        return;
    };
    if !st
        .job
        .warnings
        .iter()
        .any(|w| w.starts_with(KEPT_WARNING_PREFIX))
    {
        return;
    }
    st.job
        .warnings
        .retain(|w| !w.starts_with(KEPT_WARNING_PREFIX));
    if st.ended_at_ms.is_none() {
        st.ended_at_ms = Some(st.updated_at_ms);
    }
    if let Err(e) = jobfiles::write_state(ctl, &mut st, false) {
        tracing::warn!("gc: writing {}: {e:#}", ctl.display());
    }
}

/// `autobahn-client gc`: run the sweep now and print what it removed and
/// kept.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Remove finished jobs' build output, worker scratch, kept worktrees
    /// past `[gc] worktree_retention_days` and job directories past
    /// `[gc] job_dir_retention_days`, or past `[gc]
    /// uploaded_retention_days` for a job whose attempt is on the server
    /// (its trajectory and prompt; its directory too if its worker.log is
    /// empty), from the state directory, and print what was removed and kept, with
    /// sizes (docs/design.md, "Job directories").
    /// Never removes a worktree with an uncommitted change or a commit on
    /// no remote, a directory a process has its working directory in, or a
    /// running job's files.
    #[derive(Parser)]
    #[command(name = "autobahn-client gc")]
    struct Args {
        /// Print what would be removed; change nothing.
        #[arg(long)]
        dry_run: bool,
        /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
        /// ~/.local/state/autobahn.
        #[arg(long, env = "AUTOBAHN_STATE_DIR")]
        state_dir: Option<PathBuf>,
        /// Client config to read `[gc]` from. Default: $AUTOBAHN_CONFIG,
        /// else ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
    }
    let argv = std::iter::once("gc".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    // A dispatched worker's own client does not sweep (as
    // `Dispatcher::may_find`): its supervisor and other jobs' files are
    // in the same state directory.
    let env: Vec<(String, String)> = std::env::var_os(crate::dispatch::WORKER_ENV)
        .map(|v| {
            vec![(
                crate::dispatch::WORKER_ENV.to_string(),
                v.to_string_lossy().into_owned(),
            )]
        })
        .unwrap_or_default();
    if !a.dry_run && crate::dispatch::in_worker(&env) {
        eprintln!(
            "gc: refusing to run inside a dispatched worker (AUTOBAHN_WORKER is set); \
             --dry-run is allowed"
        );
        return 2;
    }
    let Some(state_dir) = a.state_dir.clone().or_else(|| {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state/autobahn"))
    }) else {
        eprintln!("gc: HOME is not set and no --state-dir was given");
        return 2;
    };
    let gc = match a
        .config
        .clone()
        .or_else(crate::config::Config::default_path)
    {
        Some(p) => match crate::config::Config::load(&p) {
            Ok(c) => c.gc,
            Err(e) => {
                eprintln!("gc: {e:#}");
                return 2;
            }
        },
        None => GcConfig::default(),
    };
    let mut opts = Options::from_config(&gc, a.dry_run);
    opts.measure_kept = true;
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("gc: {e}");
            return 1;
        }
    };
    let report = rt.block_on(sweep(&Layout::new(&state_dir), &opts));
    print!("{}", report.render());
    if report.busy { 1 } else { 0 }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A change inside a submodule counts when the submodule's path is not
    /// UTF-8 (AB-5865). Linux only: macOS file systems refuse such a name.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_changed_submodule_at_a_path_that_is_not_utf8_counts() {
        use std::os::unix::ffi::OsStrExt;
        let git_in = |dir: &Path, args: &[&str]| {
            let st = crate::hygiene::git_command(dir, args).status().unwrap();
            assert!(st.success(), "git {args:?} in {}", dir.display());
        };
        let d = tempfile::tempdir().unwrap();
        let sub = d.path().join(std::ffi::OsStr::from_bytes(b"s\xffb"));
        std::fs::create_dir(&sub).unwrap();
        for dir in [d.path(), sub.as_path()] {
            git_in(dir, &["init", "-q"]);
        }
        git_in(&sub, &["config", "user.name", "t"]);
        git_in(&sub, &["config", "user.email", "t@example.com"]);
        git_in(&sub, &["commit", "-q", "--allow-empty", "-m", "one"]);
        git_in(d.path(), &["add", "."]);
        let repo = Repo::open(d.path()).await.unwrap();
        std::fs::write(sub.join("new"), "x").unwrap();
        assert_eq!(changed_submodules(&repo).await.unwrap(), 1);
    }

    #[test]
    fn usage_only_trajectory_does_not_count_as_uploaded() {
        let dir = tempfile::tempdir().unwrap();
        let tdir = dir.path().join(TRAJECTORY_DIR);
        std::fs::create_dir_all(&tdir).unwrap();
        std::fs::write(tdir.join(crate::dispatch::TRAJECTORY_STDOUT_FILE), "{}\n").unwrap();
        assert!(trajectory_uploaded(dir.path(), true, false));
        assert!(!trajectory_uploaded(dir.path(), true, true));
    }

    /// Exercises `sweep` (not just `trajectory_uploaded`) to prove `sweep_job`
    /// keeps an agy job's `trajectory/stdout.jsonl` past
    /// `uploaded_retention` until `job_dir_retention`, while removing a normal
    /// `claude-stream-json` job's directory at `uploaded_retention`.
    #[tokio::test]
    async fn sweep_keeps_agy_usage_only_trajectory_past_uploaded_retention() {
        let tmp = tempfile::tempdir().unwrap();
        let layout = Layout::new(tmp.path());
        let ended = 1_700_000_000_000u64;
        let day_ms = 24 * 60 * 60 * 1000u64;

        let setup_job = |id: &str, agent: &str, format: &str| {
            let job_dir = layout.job_dir(id);
            let ctl = layout.ctl(id);
            let tdir = job_dir.join(TRAJECTORY_DIR);
            std::fs::create_dir_all(&tdir).unwrap();
            std::fs::create_dir_all(&ctl).unwrap();
            std::fs::write(tdir.join(crate::dispatch::TRAJECTORY_STDOUT_FILE), "{}\n").unwrap();
            std::fs::write(job_dir.join(PROMPT_FILE), "p").unwrap();
            std::fs::File::create(ctl.join(LOCK_FILE)).unwrap();

            let job = crate::dispatch::Job {
                id: id.into(),
                task: "WEB-1".into(),
                worker: agent.into(),
                agent: agent.into(),
                model: Some("m".into()),
                billing: crate::config::Billing::Subscription,
                state: crate::dispatch::JobState::Succeeded,
                branch: String::new(),
                base: "main".into(),
                warnings: vec![],
                worktree: job_dir.join("worktree"),
                cleaned_up: true,
                repo: tmp.path().to_path_buf(),
                log: job_dir.join(WORKER_LOG),
                exit_code: Some(0),
                error: None,
                code: None,
                handoff: None,
                base_commit: "93d4dfc".into(),
                attempt: Some("att-1".into()),
                phase: None,
                group: None,
                group_slot: None,
                role: None,
                end: None,
                queue: None,
                deadline_ms: None,
                max_deadline_ms: None,
                last_progress_ms: None,
                last_progress: None,
                stopped_after_result: false,
            };
            let mut st = jobfiles::State::new(job, "ready".into(), "alice/w".into());
            st.phase = Phase::Done;
            st.end = Some(jobfiles::End::Succeeded);
            st.ended_at_ms = Some(ended);
            st.updated_at_ms = ended;
            jobfiles::write_state(&ctl, &mut st, false).unwrap();

            let spec = jobfiles::Spec {
                spec_version: jobfiles::SPEC_VERSION,
                id: id.into(),
                task: "WEB-1".into(),
                worker: agent.into(),
                worker_actor: "alice/w".into(),
                worker_config: crate::config::WorkerConfig {
                    agent: agent.into(),
                    model: Some("m".into()),
                    billing: crate::config::Billing::Subscription,
                    subscription: None,
                    api_credit: None,
                    headless: true,
                    command: vec!["true".into()],
                    token: None,
                    token_env: None,
                    env: vec![],
                    set_env: Default::default(),
                    set_env_from_file: Default::default(),
                    max_minutes: None,
                    idle_timeout_minutes: None,
                    result_grace_seconds: None,
                    max_jobs: None,
                    gateway: false,
                    needs_lease: false,
                    notes: None,
                    trajectory_format: Some(format.into()),
                    trajectory_stdout: true,
                    model_name: None,
                    attribution: None,
                    autobahn_mcp_servers: None,
                },
                timeout_ms: 60_000,
                idle_timeout_ms: None,
                result_grace_ms: None,
                server: "http://127.0.0.1:7400".into(),
                machine: None,
                prompt: "p".into(),
                prompt_sources: vec![],
                prompt_template: String::new(),
                prompt_template_version: String::new(),
                program: "true".into(),
                args: vec![],
                stdin_prompt: false,
                repo_root: tmp.path().to_path_buf(),
                job_dir: job_dir.clone(),
                worktree: job_dir.join("worktree"),
                base_rev: "93d4dfc".into(),
                base: "main".into(),
                branch: String::new(),
                remote: String::new(),
                remote_branch: String::new(),
                base_code: None,
                warnings: vec![],
                prior_state: "ready".into(),
                retry_delays_ms: vec![],
                build_dirs: None,
                no_push: true,
                push: Default::default(),
                sweep: Default::default(),
                remote_url: None,
                autobahn_mcp_servers: vec![],
                delivered_memories: vec![],
                memory_arm: None,
                memory_fetch_status: None,
                gateway: None,
                api_credit: None,
                sandbox: None,
                host: Default::default(),
                leads_tmux: None,
            };
            std::fs::write(
                ctl.join(jobfiles::SPEC_FILE),
                serde_json::to_vec(&spec).unwrap(),
            )
            .unwrap();
        };

        setup_job("job-agy", "antigravity", autobahn_types::ANTIGRAVITY_STREAM);
        setup_job("job-claude", "claude-code", autobahn_types::CLAUDE_STREAM);

        // 2 days later: past uploaded_retention (1 day), before job_dir_retention (14 days).
        let opts = Options {
            dry_run: false,
            now_ms: ended + 2 * day_ms,
            worktree_retention: Duration::from_secs(3 * 86_400),
            job_dir_retention: Duration::from_secs(14 * 86_400),
            uploaded_retention: Duration::from_secs(86_400),
            build_dirs: vec![],
            measure_kept: false,
        };
        sweep(&layout, &opts).await;
        assert!(
            layout
                .job_dir("job-agy")
                .join(TRAJECTORY_DIR)
                .join(crate::dispatch::TRAJECTORY_STDOUT_FILE)
                .is_file(),
            "agy stdout.jsonl must stay past uploaded_retention"
        );
        assert!(
            !layout.job_dir("job-claude").exists(),
            "uploaded claude job dir must be removed at uploaded_retention"
        );

        // 15 days later: past job_dir_retention, agy job dir is removed.
        let later = Options {
            now_ms: ended + 15 * day_ms,
            ..opts
        };
        sweep(&layout, &later).await;
        assert!(!layout.job_dir("job-agy").exists());
    }

    /// A `show-ref` error in `remove_worktree` must not be treated as "branch
    /// gone": it must not skip the unpushed-commit check, and must keep the
    /// worktree, the branch (with its unpushed commit) and the record even when
    /// a subsequent `show-ref` would succeed (AB-1108).
    #[tokio::test]
    async fn remove_worktree_keeps_unpushed_branch_and_record_when_show_ref_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let origin = tmp.path().join("origin.git");
        let root = tmp.path().join("repo");
        std::fs::create_dir(&origin).unwrap();
        std::fs::create_dir(&root).unwrap();
        let git_in = |dir: &Path, args: &[&str]| {
            let st = crate::hygiene::git_command(dir, args).status().unwrap();
            assert!(st.success(), "git {args:?} in {}", dir.display());
        };
        git_in(&origin, &["init", "-q", "--bare", "-b", "main"]);
        git_in(&root, &["init", "-q", "-b", "main"]);
        git_in(&root, &["config", "user.name", "t"]);
        git_in(&root, &["config", "user.email", "t@example.com"]);
        git_in(&root, &["commit", "-q", "--allow-empty", "-m", "initial"]);
        git_in(
            &root,
            &["remote", "add", "origin", origin.to_str().unwrap()],
        );
        git_in(&root, &["push", "-q", "origin", "main"]);

        let branch = "task/ab-1108-gc";
        let wt = tmp.path().join("wt");
        git_in(
            &root,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                branch,
                wt.to_str().unwrap(),
                "main",
            ],
        );
        // Make an unpushed commit on the job branch.
        std::fs::write(wt.join("unpushed.txt"), "work\n").unwrap();
        git_in(&wt, &["add", "unpushed.txt"]);
        git_in(&wt, &["commit", "-q", "-m", "unpushed work"]);

        let repo = Repo::open(&root).await.unwrap();
        shared_state::register_job_branch(&repo, branch, "origin", &format!("refs/heads/{branch}"))
            .await
            .unwrap();

        let spec = jobfiles::Spec {
            spec_version: jobfiles::SPEC_VERSION,
            id: "job-gc-show-ref".into(),
            task: "AB-1108".into(),
            worker: "w".into(),
            worker_actor: "alice/w".into(),
            worker_config: crate::config::WorkerConfig {
                agent: "claude-code".into(),
                model: Some("m".into()),
                billing: crate::config::Billing::Subscription,
                subscription: None,
                api_credit: None,
                headless: true,
                command: vec!["true".into()],
                token: None,
                token_env: None,
                env: vec![],
                set_env: Default::default(),
                set_env_from_file: Default::default(),
                max_minutes: None,
                idle_timeout_minutes: None,
                result_grace_seconds: None,
                max_jobs: None,
                gateway: false,
                needs_lease: false,
                notes: None,
                trajectory_format: None,
                trajectory_stdout: false,
                model_name: None,
                attribution: None,
                autobahn_mcp_servers: None,
            },
            timeout_ms: 60_000,
            idle_timeout_ms: None,
            result_grace_ms: None,
            server: "http://127.0.0.1:7400".into(),
            machine: None,
            prompt: "p".into(),
            prompt_sources: vec![],
            prompt_template: String::new(),
            prompt_template_version: String::new(),
            program: "true".into(),
            args: vec![],
            stdin_prompt: false,
            repo_root: root.clone(),
            job_dir: tmp.path().join("job"),
            worktree: wt.clone(),
            base_rev: "HEAD".into(),
            base: "main".into(),
            branch: branch.into(),
            remote: "origin".into(),
            remote_branch: branch.into(),
            base_code: None,
            warnings: vec![],
            prior_state: "ready".into(),
            retry_delays_ms: vec![],
            build_dirs: None,
            no_push: false,
            push: Default::default(),
            sweep: Default::default(),
            remote_url: None,
            autobahn_mcp_servers: vec![],
            delivered_memories: vec![],
            memory_arm: None,
            memory_fetch_status: None,
            gateway: None,
            api_credit: None,
            sandbox: None,
            host: Default::default(),
            leads_tmux: None,
        };

        // Only the first `show-ref` fails; if `remove_worktree` treats that as
        // "branch gone" and skips the unpushed-commit check, `delete_job_branch`
        // runs a second `show-ref` (which succeeds) and deletes the branch.
        crate::git::fail_next_show_ref(&root);
        let err = remove_worktree(&wt, Some(&spec))
            .await
            .expect_err("remove_worktree must fail when show-ref errors");
        assert!(
            format!("{err:#}").contains("show-ref"),
            "unexpected error: {err:#}"
        );
        assert!(wt.exists(), "worktree must be kept when show-ref errors");
        assert!(
            repo.ref_exists(&format!("refs/heads/{branch}"))
                .await
                .unwrap(),
            "branch with unpushed commit must be kept when show-ref errors"
        );
        assert!(
            shared_state::has_job_branch_record(&repo, branch).await,
            "job-branch record must be kept when show-ref errors"
        );
        assert_eq!(
            repo.git(&[
                "rev-list",
                "--count",
                &format!("refs/heads/{branch}"),
                "--not",
                "--remotes",
            ])
            .await
            .unwrap()
            .trim(),
            "1",
            "unpushed commit must still be on the branch"
        );

        // Once show-ref succeeds, the unpushed-commit check runs and still
        // refuses to delete the branch.
        let err2 = remove_worktree(&wt, Some(&spec))
            .await
            .expect_err("unpushed commit must block removal");
        assert!(
            format!("{err2:#}").contains("has 1 commit(s) on no remote"),
            "unexpected error: {err2:#}"
        );
        shared_state::forget_job_branch(&repo, branch).await;
    }
}
