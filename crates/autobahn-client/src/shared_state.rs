//! The part of a repository that every linked worktree shares, and what a
//! dispatched worker can do to it.
//!
//! A worker runs in a linked worktree, so `git rev-parse --git-path hooks`
//! and `git config` there address the main repository's `.git/hooks` and
//! `.git/config`. A hook or config key the worker writes outlives the job
//! and applies to the user's own commands in that repository.
//!
//! Two defences, neither a sandbox (the worker runs as the user and can
//! write any path it can name):
//!
//! - [`Isolation`] gives the job a private hooks directory of wrappers that
//!   run the repository's hooks from their original paths, and points
//!   `core.hooksPath` at it for the worker's git and the client's git, in this
//!   repository and its worktrees only.
//!   Hooks the worker installs through git land in the job directory.
//! - [`Snapshot`] records the shared state before the job and reports, after
//!   it, what differs. The report goes in the job's warnings. Nothing is restored,
//!   because the user may have changed the same files during the job.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{CStr, CString, OsStr};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::git::Repo;

/// Name of the per-job hooks directory inside the job directory.
pub const HOOKS_DIR: &str = "hooks";

/// Name of the config file, in the job directory, that sets `core.hooksPath`.
const HOOKS_CONFIG: &str = "hooks.gitconfig";

/// The hook that adds the attribution trailer.
const ATTRIBUTION_HOOK: &str = "prepare-commit-msg";

/// Files in the common git directory that are compared, relative to it.
const WATCHED_FILES: &[&str] = &["info/attributes", "info/exclude"];

/// The private hooks directory of one job.
#[derive(Debug, Clone)]
pub struct Isolation {
    pub hooks: PathBuf,
    /// The repository's common git directory; `core.hooksPath` applies only
    /// to git whose git directory is this one or below it (the main
    /// worktree, linked worktrees, absorbed submodules).
    common: PathBuf,
    /// Config file that sets `core.hooksPath` to `hooks`.
    config: PathBuf,
}

impl Isolation {
    /// Create `<job_dir>/hooks` holding, for each executable hook in `repo`'s
    /// hooks directory, a wrapper that runs the original from its own path.
    /// Other regular files are copied; anything else is skipped.
    ///
    /// With `attribution`, also writes a `prepare-commit-msg` hook that adds
    /// it as a trailer. Git runs that hook for `git commit` (including
    /// `--no-verify` and `--amend`), merges, cherry-picks, reverts and
    /// `git rebase` other than `--apply`; `commit-msg` is skipped by several
    /// of these. `git am`, `git rebase --apply` and `git commit-tree` run
    /// neither. The hook first runs
    /// the repository's own `prepare-commit-msg` from its original path
    /// (hook managers such as husky locate their files from `$0`), and if that
    /// fails, so does ours and no trailer is added. A message that is empty
    /// or only whitespace is left as it is, so `git commit -m ''` still
    /// aborts. Comment lines count as content: git runs the hook before the
    /// editor opens, when the message is only the comment template.
    /// A re-entry guard stops any hook that calls back into this one after one
    /// level. The repository's other hooks run through the wrappers.
    pub async fn create(repo: &Repo, job_dir: &Path, attribution: Option<&str>) -> Result<Self> {
        let hooks = absolute(job_dir)?.join(HOOKS_DIR);
        std::fs::create_dir_all(&hooks)?;
        let src = hooks_dir(repo).await?;
        copy_hooks(&src, &hooks)?;
        if let Some(line) = attribution {
            write_attribution_hook(&hooks, &src, line)?;
        }
        let common = common_dir(repo).await?;
        let config = absolute(job_dir)?.join(HOOKS_CONFIG);
        // A newline in `common` makes the `includeIf` key in `env()` invalid,
        // and git then refuses every command. The file below writes `hooks`
        // without escaping newlines.
        for p in [&common, &hooks] {
            if p.display().to_string().contains('\n') {
                anyhow::bail!(
                    "path has a newline, which dispatch cannot put in git config: {}",
                    p.display()
                );
            }
        }
        std::fs::write(
            &config,
            format!(
                "[core]\n\thooksPath = \"{}\"\n",
                hooks
                    .display()
                    .to_string()
                    .replace('\\', "\\\\")
                    .replace('"', "\\\"")
            ),
        )?;
        Ok(Self {
            hooks,
            common,
            config,
        })
    }

    /// Environment that makes git read `core.hooksPath` from here, but only
    /// for git whose git directory is the repository's common directory or
    /// below it: the main worktree, linked worktrees, and submodules whose
    /// git directory is under `<common>/modules`, which run the job's wrappers
    /// for the superproject's hooks rather than their own.
    ///
    /// Two `includeIf "gitdir:"` entries in the environment config include
    /// [`HOOKS_CONFIG`]. Config from the environment outranks every config
    /// file, so a worker's `git config core.hooksPath` does not undo it. A
    /// repository the worker creates elsewhere has a different git directory,
    /// matches neither entry and keeps its own hooks.
    pub fn env(&self) -> [(String, String); 5] {
        let dir = glob_escape(&self.common.display().to_string());
        let dir = dir.trim_end_matches('/');
        let file = self.config.display().to_string();
        [
            ("GIT_CONFIG_COUNT".into(), "2".into()),
            (
                "GIT_CONFIG_KEY_0".into(),
                format!("includeIf.gitdir:{dir}.path"),
            ),
            ("GIT_CONFIG_VALUE_0".into(), file.clone()),
            (
                "GIT_CONFIG_KEY_1".into(),
                format!("includeIf.gitdir:{dir}/.path"),
            ),
            ("GIT_CONFIG_VALUE_1".into(), file),
        ]
    }
}

/// Escape the characters wildmatch treats as patterns.
fn glob_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

/// Single-quote `s` for sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Populate `dst` from the regular files of `src`. An executable hook becomes
/// a wrapper that `exec`s the original by absolute path, so the hook sees its
/// original `$0` and finds siblings the way git would run it for the user
/// (husky 9's `_/h` runs `$(dirname "$(dirname "$0")")/<hook>`). The wrapper
/// exits 0 when the original is gone or no longer executable, as git skips
/// such a hook. Other files are copied; git does not run them as hooks. A
/// hook the worker writes into `dst` stays there.
fn copy_hooks(src: &Path, dst: &Path) -> Result<()> {
    if let Ok(rd) = std::fs::read_dir(src) {
        for e in rd.flatten() {
            let from = e.path();
            let Ok(meta) = std::fs::metadata(&from) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            let to = dst.join(e.file_name());
            if is_executable(&meta) {
                let from = std::path::absolute(&from)
                    .with_context(|| format!("making {} absolute", from.display()))?;
                write_executable(
                    &to,
                    &format!(
                        "#!/bin/sh\np={}\n[ -x \"$p\" ] || exit 0\nexec \"$p\" \"$@\"\n",
                        sh_quote(&from.display().to_string())
                    ),
                )?;
            } else {
                std::fs::copy(&from, &to)
                    .with_context(|| format!("copying hook {}", from.display()))?;
            }
        }
    }
    Ok(())
}

fn is_executable(m: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        m.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = m;
        true
    }
}

fn write_executable(path: &Path, body: &str) -> Result<()> {
    std::fs::write(path, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(())
}

fn write_attribution_hook(hooks: &Path, repo_hooks: &Path, line: &str) -> Result<()> {
    let hook = hooks.join(ATTRIBUTION_HOOK);
    let orig = repo_hooks.join(ATTRIBUTION_HOOK);
    let script = format!(
        "#!/bin/sh\n\
         [ -n \"$AUTOBAHN_ATTRIBUTION_HOOK\" ] && exit 0\n\
         AUTOBAHN_ATTRIBUTION_HOOK=1; export AUTOBAHN_ATTRIBUTION_HOOK\n\
         r={}\n\
         if [ -x \"$r\" ]; then\n\
         \x20 \"$r\" \"$@\" || exit $?\n\
         fi\n\
         [ -z \"$(git stripspace < \"$1\")\" ] && exit 0\n\
         exec git interpret-trailers --in-place --if-exists addIfDifferent --trailer {} \"$1\"\n",
        sh_quote(&orig.display().to_string()),
        sh_quote(line)
    );
    write_executable(&hook, &script)
}

fn absolute(p: &Path) -> Result<PathBuf> {
    std::path::absolute(p).with_context(|| format!("making {} absolute", p.display()))
}

pub(crate) async fn common_dir(repo: &Repo) -> Result<PathBuf> {
    let d = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await?;
    Ok(PathBuf::from(d))
}

/// The line [`exclude_handoff_file`] adds to `info/exclude`.
pub(crate) fn handoff_exclude_line() -> String {
    format!("/{}", crate::dispatch::HANDOFF_FILE)
}

/// Make git ignore the worker's handoff file at the top of every worktree
/// of `repo`, so a worker's `git add -A` or `git commit -a` leaves it out
/// (`git add -f` still adds it). Git has no per-worktree exclude file: a
/// linked worktree reads `<common dir>/info/exclude`, so the line goes
/// there, once, and stays after the job.
///
/// Returns `Ok(false)` when the line was already there. An `info/exclude`
/// that is not a regular file (a symlink to someone's dotfiles, a FIFO) is
/// left alone and reported as an error; the caller treats it as a warning,
/// since the check before pushing still stops a commit with the file.
pub(crate) async fn exclude_handoff_file(repo: &Repo) -> Result<bool> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let info = common_dir(repo).await?.join("info");
    let path = info.join("exclude");
    let line = handoff_exclude_line();
    let existing = match std::fs::symlink_metadata(&path) {
        Ok(m) if m.file_type().is_file() => {
            // Not a FIFO or symlink, so the read cannot block or leave the
            // git directory.
            let b = crate::dispatch::read_regular_limited(&path, MAX_EXCLUDE_BYTES + 1)
                .with_context(|| format!("reading {}", path.display()))?;
            if b.len() as u64 > MAX_EXCLUDE_BYTES {
                bail!(
                    "{} is over {MAX_EXCLUDE_BYTES} bytes; {line} was not added",
                    path.display()
                );
            }
            String::from_utf8_lossy(&b).into_owned()
        }
        Ok(_) => bail!(
            "{} is not a regular file; {line} was not added",
            path.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("reading {}", path.display())),
    };
    if existing.lines().any(|l| l.trim_end() == line) {
        return Ok(false);
    }
    std::fs::create_dir_all(&info).with_context(|| format!("creating {}", info.display()))?;
    let mut add = String::new();
    if !existing.is_empty() && !existing.ends_with('\n') {
        add.push('\n');
    }
    add.push_str("# autobahn dispatch: a worker's handoff file, never committed\n");
    add.push_str(&line);
    add.push('\n');
    let mut f = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(&path)
        .with_context(|| format!("opening {}", path.display()))?;
    if !f.metadata()?.file_type().is_file() {
        bail!(
            "{} is not a regular file; {line} was not added",
            path.display()
        );
    }
    f.write_all(add.as_bytes())
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(true)
}

/// Largest `info/exclude` [`exclude_handoff_file`] reads.
const MAX_EXCLUDE_BYTES: u64 = 1 << 20;

/// Where the repository's hooks are: `core.hooksPath` if set, else
/// `<common dir>/hooks`.
async fn hooks_dir(repo: &Repo) -> Result<PathBuf> {
    let p = PathBuf::from(repo.git(&["rev-parse", "--git-path", "hooks"]).await?);
    Ok(if p.is_absolute() {
        p
    } else {
        repo.root.join(p)
    })
}

/// Job branches dispatch has created in this process, keyed by the repository's
/// common git directory and the branch, with the `remote` and `merge` values it
/// wrote. A branch this process created is compared against these values, not
/// against the record files, because a worker can rewrite the files.
static JOB_BRANCHES: std::sync::Mutex<BTreeMap<(PathBuf, String), (String, String)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Directory in the common git directory holding one record per job branch
/// that dispatch has created and not yet cleaned up, in any autobahn-client
/// process working on this repository. Several processes can dispatch into one
/// repository at once, and each writes `branch.<b>.remote` and
/// `branch.<b>.merge` for its own branch, so a process cannot recognise the
/// others' entries from memory.
///
/// The records live beside the config they describe rather than under the
/// state directory because processes can be started with different state
/// directories but share the repository. Records of kept jobs, and of failed
/// spawns whose cleanup left entries behind, stay.
///
/// Two marks keep concurrent jobs from reporting each other. A dispatch adds a
/// third line to its record with the millisecond it writes the branch's
/// upstream entries ([`mark_job_branch_upstreams_set`]), and the cleanup that
/// deletes a branch leaves a removal marker beside its record
/// ([`delete_job_branch`]). Another job reports neither the entries appearing
/// nor their removal when the mark is from during that job.
///
/// A worker can write records, stamps and markers. With them it can keep an
/// upstream it planted, or a job branch it deleted, off the two informational
/// lines. A changed value or a partial removal is still "config: changed".
const JOB_BRANCH_DIR: &str = "autobahn-job-branches";

/// File name for `branch`: its bytes in hex, since a branch name contains `/`.
#[cfg(test)]
fn job_branch_file(common: &Path, branch: &str) -> PathBuf {
    common.join(JOB_BRANCH_DIR).join(job_branch_name(branch))
}

/// File name for `branch`: its bytes in hex.
fn job_branch_name(branch: &str) -> String {
    branch.bytes().map(|b| format!("{b:02x}")).collect()
}

/// A directory held open by descriptor, with the operations on the names inside
/// it that the records need.
///
/// A worker can replace `<common>/autobahn-job-branches` with a symlink.
/// Checking the path and then using a path inside it leaves a window between
/// the two. The directory is opened once, with `O_NOFOLLOW | O_DIRECTORY`,
/// and every name is resolved relative to that descriptor, so the names refer
/// to the directory that was opened whatever occupies the path afterwards.
struct DirFd(OwnedFd);

fn c_name(name: impl AsRef<OsStr>) -> std::io::Result<CString> {
    Ok(CString::new(name.as_ref().as_bytes())?)
}

fn check(rc: libc::c_int) -> std::io::Result<libc::c_int> {
    if rc < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(rc)
}

/// `openat` with `O_CLOEXEC` added.
fn open_at(dir: libc::c_int, name: &CStr, flags: libc::c_int) -> std::io::Result<OwnedFd> {
    let mode: libc::c_uint = 0o666;
    // SAFETY: `name` is NUL-terminated, and the descriptor returned is new and
    // owned by nothing else.
    unsafe {
        let fd = check(libc::openat(
            dir,
            name.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode,
        ))?;
        Ok(OwnedFd::from_raw_fd(fd))
    }
}

impl DirFd {
    /// Open the common git directory. A symlink is followed: a repository's
    /// git directory can legitimately be one.
    fn open(path: &Path) -> std::io::Result<Self> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY;
        open_at(libc::AT_FDCWD, &c_name(path)?, flags).map(Self)
    }

    /// Open the directory `name` in this one, refusing a symlink.
    fn subdir(&self, name: &str) -> std::io::Result<Self> {
        let flags = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW;
        open_at(self.0.as_raw_fd(), &c_name(name)?, flags).map(Self)
    }

    fn make_subdir(&self, name: &str) -> std::io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `name` is NUL-terminated.
        match check(unsafe { libc::mkdirat(self.0.as_raw_fd(), name.as_ptr(), 0o777) }) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
            _ => Ok(()),
        }
    }

    fn unlink(&self, name: &str) -> std::io::Result<()> {
        let name = c_name(name)?;
        // SAFETY: `name` is NUL-terminated.
        check(unsafe { libc::unlinkat(self.0.as_raw_fd(), name.as_ptr(), 0) })?;
        Ok(())
    }

    fn rename(&self, from: &str, to: &str) -> std::io::Result<()> {
        let (from, to) = (c_name(from)?, c_name(to)?);
        let fd = self.0.as_raw_fd();
        // SAFETY: both names are NUL-terminated.
        check(unsafe { libc::renameat(fd, from.as_ptr(), fd, to.as_ptr()) })?;
        Ok(())
    }

    /// Open a name in this directory. A symlink is refused, and a FIFO is
    /// opened (or, for writing with no reader, refused) without blocking. The
    /// caller checks that what it got is a regular file.
    fn open_file(&self, name: &str, flags: libc::c_int) -> std::io::Result<File> {
        let flags = flags | libc::O_NOFOLLOW | libc::O_NONBLOCK;
        open_at(self.0.as_raw_fd(), &c_name(name)?, flags).map(File::from)
    }

    /// The names of the entries, in no particular order. A directory that
    /// cannot be listed has none.
    fn names(&self) -> Vec<String> {
        let mut out = Vec::new();
        // `fdopendir` takes ownership of its descriptor, so it gets a new one.
        let Ok(fd) = open_at(self.0.as_raw_fd(), c".", libc::O_RDONLY | libc::O_DIRECTORY) else {
            return out;
        };
        let fd = fd.into_raw_fd();
        // SAFETY: `fd` is an open directory owned here; the stream owns it
        // once `fdopendir` succeeds, and `closedir` closes it. `d_name` is
        // NUL-terminated and copied before the next `readdir`.
        unsafe {
            let dir = libc::fdopendir(fd);
            if dir.is_null() {
                libc::close(fd);
                return out;
            }
            loop {
                let e = libc::readdir(dir);
                if e.is_null() {
                    break;
                }
                let name = CStr::from_ptr(std::ptr::addr_of!((*e).d_name).cast());
                if let Ok(name) = name.to_str() {
                    out.push(name.to_string());
                }
            }
            libc::closedir(dir);
        }
        out
    }
}

/// Open `<common>/autobahn-job-branches`, creating it if no process has yet.
/// Without `create`, a directory that is not there is an error rather than one
/// that is made.
fn open_job_branch_dir(common: &Path, create: bool) -> Result<DirFd> {
    let path = common.join(JOB_BRANCH_DIR);
    let common_fd = DirFd::open(common).with_context(|| format!("opening {}", common.display()))?;
    if create {
        common_fd
            .make_subdir(JOB_BRANCH_DIR)
            .with_context(|| format!("creating {}", path.display()))?;
    }
    let dir = common_fd
        .subdir(JOB_BRANCH_DIR)
        .with_context(|| format!("opening {}", path.display()))?;
    #[cfg(test)]
    tests::after_open();
    Ok(dir)
}

/// Record `branch` as one dispatch creates, with the `remote` and `merge`
/// values it writes for it: in this process's memory and in a record file
/// other processes read. Call it before writing that config.
pub async fn register_job_branch(
    repo: &Repo,
    branch: &str,
    remote: &str,
    merge: &str,
) -> Result<()> {
    let common = write_job_record(repo, branch, remote, merge, None).await?;
    if let Ok(mut s) = JOB_BRANCHES.lock() {
        s.insert(
            (common, branch.to_string()),
            (remote.to_string(), merge.to_string()),
        );
    }
    Ok(())
}

/// Stamp `branch`'s record with the current millisecond: this process is
/// writing the `remote` and `merge` its [`register_job_branch`] recorded.
/// Another job whose first snapshot is no later than the stamp does not report
/// those entries.
///
/// Call it after the branch exists, both immediately before and immediately
/// after the two `git config` writes. The call before covers a snapshot that
/// sees the entries as soon as they are written. The call after covers a job
/// whose first snapshot fell between the first stamp and the writes.
pub async fn mark_job_branch_upstreams_set(
    repo: &Repo,
    branch: &str,
    remote: &str,
    merge: &str,
) -> Result<()> {
    write_job_record(repo, branch, remote, merge, Some(crate::jobfiles::now_ms())).await?;
    Ok(())
}

/// The `remote` and `merge` values this process wrote for `branch` in the
/// repository `repo` belongs to, if it created the branch and has not
/// forgotten it. A worker cannot change them.
#[cfg(test)]
pub async fn job_branch_values(repo: &Repo, branch: &str) -> Option<(String, String)> {
    let common = common_dir(repo).await.ok()?;
    JOB_BRANCHES
        .lock()
        .ok()?
        .get(&(common, branch.to_string()))
        .cloned()
}

/// The millisecond a dispatch stamped `branch`'s record with, in `repo`'s
/// common git directory: `None` when it has no record or no stamp.
#[cfg(test)]
pub async fn job_branch_stamp(repo: &Repo, branch: &str) -> Option<u64> {
    let common = common_dir(repo).await.ok()?;
    let records = read_job_branches(&common);
    records.get(branch).and_then(|r| r.set_ms)
}

/// Write the record file for `branch`; returns the common git directory.
/// With `set_ms` the file carries the stamp [`mark_job_branch_upstreams_set`]
/// writes.
async fn write_job_record(
    repo: &Repo,
    branch: &str,
    remote: &str,
    merge: &str,
    set_ms: Option<u64>,
) -> Result<PathBuf> {
    let common = common_dir(repo).await?;
    // The file name is the branch's hex, two characters a byte, and a file
    // name is limited to 255 bytes, so longer branch names are refused
    // (dispatch checks this before it creates the worktree).
    if branch.len() > MAX_JOB_BRANCH_LEN {
        bail!(
            "job branch name {branch:?} is {} bytes, over {MAX_JOB_BRANCH_LEN}",
            branch.len()
        );
    }
    // Everything below is relative to one open directory, so a worker that
    // swaps the directory for a link cannot redirect the write.
    let dir = open_job_branch_dir(&common, true)?;
    let name = job_branch_name(branch);
    write_in_dir(&dir, &common, &name, &record_body(remote, merge, set_ms))?;
    Ok(common)
}

/// Replace the file `name` in the record directory `dir`, through a temporary
/// file and a rename.
fn write_in_dir(dir: &DirFd, common: &Path, name: &str, body: &str) -> Result<()> {
    use std::io::Write;
    let tmp = format!("{name}.tmp");
    let tmp_path = || common.join(JOB_BRANCH_DIR).join(&tmp);
    let mut f = dir
        .open_file(&tmp, libc::O_WRONLY | libc::O_CREAT | libc::O_TRUNC)
        .with_context(|| format!("writing {}", tmp_path().display()))?;
    if !f.metadata()?.is_file() {
        bail!("{} is not a regular file", tmp_path().display());
    }
    f.write_all(body.as_bytes())
        .with_context(|| format!("writing {}", tmp_path().display()))?;
    dir.rename(&tmp, name).with_context(|| {
        format!(
            "renaming to {}",
            common.join(JOB_BRANCH_DIR).join(name).display()
        )
    })?;
    Ok(())
}

/// Longest job branch name a record can be kept for. Dispatch checks it
/// before creating the worktree.
pub const MAX_JOB_BRANCH_LEN: usize = 120;

/// A record file's text: the two values written for the branch, and the
/// dispatch's stamp when it has one.
fn record_body(remote: &str, merge: &str, set_ms: Option<u64>) -> String {
    match set_ms {
        Some(ms) => format!("{remote}\n{merge}\nset {ms}\n"),
        None => format!("{remote}\n{merge}\n"),
    }
}

/// Whether [`register_job_branch`] wrote a record for `branch` in
/// `repo`'s common git directory.
pub async fn has_job_branch_record(repo: &Repo, branch: &str) -> bool {
    match common_dir(repo).await {
        Ok(common) => record_exists(&common, branch),
        Err(_) => false,
    }
}

/// Whether a record for `branch` is there: a regular file, in a directory
/// that is not a link.
fn record_exists(common: &Path, branch: &str) -> bool {
    open_job_branch_dir(common, false)
        .is_ok_and(|dir| read_record(&dir, &job_branch_name(branch)).is_some())
}

/// Suffix of a removal marker's file name, after the record's name.
const REMOVED_SUFFIX: &str = ".removed";

/// How long a removal marker is kept. A marker is only read by a job that was
/// running when it was written; one pruned early puts the removal on that
/// job's informational line.
const REMOVED_KEEP_MS: u64 = 7 * 24 * 60 * 60 * 1000;

/// Write `branch`'s removal marker beside its record, and when
/// `require_record` is true, prune markers past their keep time. With
/// `require_record` true, nothing is written when no record exists, because a
/// branch no dispatch has a record for is nobody's job branch, and a worker
/// that deleted the record must not keep its removals off the informational
/// line. Returns the millisecond written, or `None` when no marker was written.
fn write_removal_marker(common: &Path, branch: &str, require_record: bool) -> Option<u64> {
    // Written relative to the opened directory, so a link in the directory's
    // place does not write a file wherever it points.
    let Ok(dir) = open_job_branch_dir(common, false) else {
        return None;
    };
    let name = job_branch_name(branch);
    if require_record && read_record(&dir, &name).is_none() {
        return None;
    }
    let now = crate::jobfiles::now_ms();
    if require_record {
        for (old, _) in read_removals_in(&dir)
            .into_iter()
            .filter(|(_, ms)| now.saturating_sub(*ms) > REMOVED_KEEP_MS)
        {
            let _ = dir.unlink(&format!("{}{REMOVED_SUFFIX}", job_branch_name(&old)));
        }
    }
    write_in_dir(
        &dir,
        common,
        &format!("{name}{REMOVED_SUFFIX}"),
        &format!("removed {now}\n"),
    )
    .ok()
    .map(|()| now)
}

/// Parse the millisecond from a removal marker's text (`removed <ms>`).
fn parse_removal_marker(body: &str) -> Option<u64> {
    body.lines().next()?.strip_prefix("removed ")?.parse().ok()
}

/// Remove `branch`'s removal marker if it still holds `expected_ms`, the
/// millisecond this cleanup wrote. A racing cleanup that deleted the branch
/// after this cleanup's `branch -D` failed wrote its own timestamp, so
/// comparing avoids unlinking it.
fn remove_removal_marker(common: &Path, branch: &str, expected_ms: u64) {
    let Ok(dir) = open_job_branch_dir(common, false) else {
        return;
    };
    let name = format!("{}{REMOVED_SUFFIX}", job_branch_name(branch));
    if read_record(&dir, &name).and_then(|b| parse_removal_marker(&b)) == Some(expected_ms) {
        let _ = dir.unlink(&name);
    }
}

/// Delete the local branch `branch` with `git branch -D`, which takes its
/// `remote` and `merge` entries with it. Writes the removal marker before the
/// delete and again after it succeeds, so a job running now knows autobahn is
/// removing those entries and keeps them off its informational line
/// ([`Snapshot::removed_since`]). The write before covers a job whose last
/// snapshot falls right after `branch -D`; the write after covers a job whose
/// first snapshot fell between the first marker and `branch -D`.
///
/// When `branch -D` fails, the marker is removed only if the branch still
/// exists and the marker still holds the millisecond this cleanup wrote: if the
/// branch is gone, or another cleanup deleted it and overwrote the marker
/// between the check and the unlink, that marker stays. If a worker deleted it
/// between the check and `branch -D`, the marker keeps that deletion off the
/// informational line.
///
/// A branch that is already gone is left alone, marker included: this cleanup
/// removed nothing, and a marker would take a worker's own deletion off that
/// line. A `git show-ref` failure other than "missing" (exit 1) — including a
/// ref pointing at a missing object (exit 128) — is returned as an error
/// without writing a marker or running `branch -D`: falling through when the
/// branch's state is unknown could leave a false marker or drop a corrupt ref
/// whose push state callers cannot check. A process that dies before its
/// `branch -D` leaves the marker, the branch, its config and its record. A job
/// that starts later ignores the marker, because it predates that job's first
/// snapshot. If the worker of a job already running deletes the branch later,
/// the marker keeps that deletion off the informational line.
pub async fn delete_job_branch(repo: &Repo, branch: &str) -> Result<()> {
    if !branch_exists(repo, branch).await? {
        return Ok(());
    }
    let common = common_dir(repo).await.ok();
    let marked = common
        .as_deref()
        .and_then(|common| write_removal_marker(common, branch, true));
    match repo.git(&["branch", "--quiet", "-D", branch]).await {
        Ok(_) => {
            if marked.is_some()
                && let Some(common) = common.as_deref()
            {
                write_removal_marker(common, branch, false);
            }
            Ok(())
        }
        Err(e) => {
            if let (Some(ms), Some(common)) = (marked, common.as_deref())
                && matches!(branch_exists(repo, branch).await, Ok(true))
            {
                remove_removal_marker(common, branch, ms);
            }
            Err(e)
        }
    }
}

/// Whether `branch` is a local branch of `repo`. Only exit 1 from
/// `git show-ref --verify --quiet` means the branch is missing; any other
/// failure is returned as an error.
async fn branch_exists(repo: &Repo, branch: &str) -> Result<bool> {
    repo.ref_exists(&format!("refs/heads/{branch}")).await
}

/// Remove the record [`register_job_branch`] wrote for `branch`. Call it after
/// removing the config dispatch wrote for it. It writes no removal marker: that
/// is the work of the `git branch -D` that removes the entries, which writes it
/// before and after the delete ([`delete_job_branch`]).
pub async fn forget_job_branch(repo: &Repo, branch: &str) {
    if let Ok(common) = common_dir(repo).await {
        // Removed relative to the opened directory, so a link in the
        // directory's place does not remove a file wherever it points.
        if let Ok(dir) = open_job_branch_dir(&common, false) {
            let _ = dir.unlink(&job_branch_name(branch));
        }
        // The directory stays: removing it races with another process's
        // `register_job_branch` between its `mkdirat` and its open of the
        // directory.
        if let Ok(mut s) = JOB_BRANCHES.lock() {
            s.remove(&(common, branch.to_string()));
        }
    }
}

/// The records in `common`: branch name to what its record file says.
fn read_job_branches(common: &Path) -> BTreeMap<String, JobRecord> {
    let mut out = BTreeMap::new();
    let Ok(dir) = open_job_branch_dir(common, false) else {
        return out;
    };
    for name in dir.names() {
        let Some(branch) = unhex(&name) else {
            continue;
        };
        let Some(body) = read_record(&dir, &name) else {
            continue;
        };
        if let Some(r) = parse_record(&body) {
            out.insert(branch, r);
        }
    }
    out
}

/// The removal markers in `dir`: branch name to the millisecond its branch was
/// deleted.
fn read_removals_in(dir: &DirFd) -> BTreeMap<String, u64> {
    dir.names()
        .into_iter()
        .filter_map(|name| {
            let branch = unhex(name.strip_suffix(REMOVED_SUFFIX)?)?;
            let body = read_record(dir, &name)?;
            Some((branch, parse_removal_marker(&body)?))
        })
        .collect()
}

/// The removal markers in `common`.
fn read_removals(common: &Path) -> BTreeMap<String, u64> {
    open_job_branch_dir(common, false)
        .map(|dir| read_removals_in(&dir))
        .unwrap_or_default()
}

/// What one job-branch record file says.
#[derive(Debug, Clone, PartialEq, Eq)]
struct JobRecord {
    /// The value its dispatch set `branch.<name>.remote` to.
    remote: String,
    /// The value its dispatch set `branch.<name>.merge` to.
    merge: String,
    /// The millisecond on its `set` line, which a dispatch writes around
    /// those two entries. `None` when there is no such line, as in a record
    /// from an autobahn that predates the stamp.
    set_ms: Option<u64>,
}

/// The record `body` holds, or `None` when it does not hold two values.
fn parse_record(body: &str) -> Option<JobRecord> {
    let mut lines = body.lines();
    let remote = lines.next()?.to_string();
    let merge = lines.next()?.to_string();
    // A third line that is not `set <number>` is read as no stamp.
    let set_ms = lines
        .next()
        .and_then(|l| l.strip_prefix("set "))
        .and_then(|v| v.trim().parse::<u64>().ok());
    Some(JobRecord {
        remote,
        merge,
        set_ms,
    })
}

/// Most bytes read from a record file. A record is two short lines.
const MAX_RECORD_BYTES: u64 = 1024;

/// The text of the record `name`, if it is a regular file. The type is checked
/// on the open handle, so there is no gap between the check and the read.
fn read_record(dir: &DirFd, name: &str) -> Option<String> {
    use std::io::Read;
    let f = dir.open_file(name, libc::O_RDONLY).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut body = String::new();
    f.take(MAX_RECORD_BYTES).read_to_string(&mut body).ok()?;
    Some(body)
}

/// Why a watched file was not read.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum WatchedErr {
    /// A FIFO, or a character or block device (also behind a symlink). Git
    /// blocks on a FIFO; devices are treated the same as a precaution. A
    /// socket is not here: opening one fails at once (EOPNOTSUPP), so it is
    /// `Unreadable`.
    Blocks(String),
    /// Any other file that cannot be read: a directory, or an open, metadata
    /// or read error such as EACCES. Git does not block on these (it warns on
    /// an unreadable exclude file), so they are warned about, not compared.
    Unreadable(String),
}

impl WatchedErr {
    pub(crate) fn message(&self) -> &str {
        match self {
            WatchedErr::Blocks(m) | WatchedErr::Unreadable(m) => m,
        }
    }
}

/// Read a watched file without blocking on a FIFO. `Ok(Some(bytes))` is a
/// regular file (a symlink to one is followed), `Ok(None)` is a file that does
/// not exist, and `Err` is anything else, split by [`WatchedErr`].
///
/// A plain `std::fs::read` blocks forever on a FIFO a worker put in place of
/// the file. This opens with `O_NONBLOCK`, which returns at once for a FIFO,
/// then checks the type on the open fd (no gap between check and read) and
/// reads only a regular file.
pub(crate) fn read_watched_file(path: &Path) -> std::result::Result<Option<Vec<u8>>, WatchedErr> {
    use std::io::Read;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
    let f = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(WatchedErr::Unreadable(format!("{}: {e}", path.display()))),
    };
    let md = f
        .metadata()
        .map_err(|e| WatchedErr::Unreadable(format!("{}: metadata: {e}", path.display())))?;
    if !md.is_file() {
        let ft = md.file_type();
        let (blocks, kind) = if ft.is_fifo() {
            (true, "a FIFO")
        } else if ft.is_char_device() {
            (true, "a character device")
        } else if ft.is_block_device() {
            (true, "a block device")
        } else if ft.is_dir() {
            (false, "a directory")
        } else {
            (false, "not a regular file")
        };
        let m = format!("{} is {kind}, not a regular file", path.display());
        return Err(if blocks {
            WatchedErr::Blocks(m)
        } else {
            WatchedErr::Unreadable(m)
        });
    }
    let mut content = Vec::new();
    f.take(MAX_RECORD_BYTES)
        .read_to_end(&mut content)
        .map_err(|e| WatchedErr::Unreadable(format!("{}: read: {e}", path.display())))?;
    Ok(Some(content))
}

/// The first watched file of the repository whose type blocks an open or read
/// (a FIFO, or a character or block device, or a symlink to one), as an
/// error message that names it. Run before git commands outside the worker's
/// control: git reads these files and blocks on such a file until its own
/// timeout. An unreadable file or a directory does not count.
pub async fn blocking_watched_file(repo: &Repo) -> Result<Option<String>> {
    let common = common_dir(repo).await?;
    Ok(blocking_watched_file_in(&common))
}

/// [`blocking_watched_file`] for a known git common dir.
pub fn blocking_watched_file_in(common: &Path) -> Option<String> {
    WATCHED_FILES
        .iter()
        .find_map(|f| match read_watched_file(&common.join(f)) {
            Err(WatchedErr::Blocks(m)) => Some(m),
            _ => None,
        })
}

fn unhex(s: &str) -> Option<String> {
    if !s.len().is_multiple_of(2) || !s.is_ascii() {
        return None;
    }
    let bytes: Option<Vec<u8>> = (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect();
    String::from_utf8(bytes?).ok()
}

/// Whether `id` has the form of `new_job_id` in dispatch.rs:
/// `{unix seconds in hex}-{pid}-{counter}-{8 hex digits}`, or the
/// three-part form without the random part that clients before job
/// supervisors wrote.
pub(crate) fn is_job_id(id: &str) -> bool {
    autobahn_types::is_job_id(id)
}

/// Whether `branch` can be a job branch for a record whose merge is `merge`:
/// dispatch names the branch after the remote branch (`merge` without
/// `refs/heads/`), with `-` and its job id (see [`is_job_id`]) appended when
/// that name is taken. `push_target` never pushes to `main` or `master`
/// (git.rs PROTECTED).
fn branch_matches_merge(branch: &str, merge: &str) -> bool {
    let Some(m) = merge.strip_prefix("refs/heads/") else {
        return false;
    };
    if m.is_empty() || m == "main" || m == "master" {
        return false;
    }
    branch == m
        || branch
            .strip_prefix(m)
            .and_then(|r| r.strip_prefix('-'))
            .is_some_and(is_job_id)
}

/// How a `git config --list -z` entry relates to the known job branches.
#[derive(Debug, PartialEq)]
enum Exempt {
    /// Not a job branch's `remote` or `merge` with the expected value.
    No,
    /// Matches the values this process wrote, held in memory.
    Memory,
    /// Matches only a record file, which a worker can write.
    Record,
}

/// Split a `branch.<b>.remote` / `branch.<b>.merge` entry (`key\nvalue`) into
/// the branch, whether it is the remote, and the value.
fn branch_entry(entry: &str) -> Option<(&str, bool, &str)> {
    let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
    let rest = key.strip_prefix("branch.")?;
    if let Some(n) = rest.strip_suffix(".remote") {
        Some((n, true, value))
    } else {
        rest.strip_suffix(".merge").map(|n| (n, false, value))
    }
}

/// Classify one config entry. A branch this process created is judged by
/// `memory` alone: the value must be the one it wrote. Any other branch is
/// judged by `records`: the value must be the recorded one, the branch must be
/// tied to its merge ([`branch_matches_merge`]), and the remote must be one of
/// `remotes` (names with a `remote.<r>.url`, since a path or URL as
/// `branch.<b>.remote` redirects the user's next `git push`).
fn classify_entry(
    entry: &[u8],
    memory: &BTreeMap<String, (String, String)>,
    records: &BTreeMap<String, JobRecord>,
    remotes: &BTreeSet<String>,
) -> Exempt {
    let entry = String::from_utf8_lossy(entry);
    let Some((name, is_remote, value)) = branch_entry(&entry) else {
        return Exempt::No;
    };
    let pick = |remote: &str, merge: &str| if is_remote { remote } else { merge }.to_string();
    // A branch this process created is judged by its memory alone, and a
    // match is silent whatever the branch looks like: the worker cannot
    // change memory.
    if let Some(v) = memory.get(name) {
        return if value == pick(&v.0, &v.1) {
            Exempt::Memory
        } else {
            Exempt::No
        };
    }
    let Some(known) = records.get(name) else {
        return Exempt::No;
    };
    if !branch_matches_merge(name, &known.merge) || !remotes.contains(&known.remote) {
        return Exempt::No;
    }
    if value == pick(&known.remote, &known.merge) {
        Exempt::Record
    } else {
        Exempt::No
    }
}

/// Names of the remotes the config entries configure: `remote.<r>.url`.
fn configured_remotes(entries: &[Vec<u8>]) -> BTreeSet<String> {
    entries
        .iter()
        .filter_map(|e| {
            let e = String::from_utf8_lossy(e);
            let key = e.split_once('\n').map_or(&*e, |(k, _)| k);
            let name = key.strip_prefix("remote.")?.strip_suffix(".url")?;
            Some(name.to_string())
        })
        .collect()
}

/// The entries of `<common>/config` as `git config --list -z` prints them.
fn config_entries(common: &Path) -> Option<Vec<Vec<u8>>> {
    let out = std::process::Command::new("git")
        .arg("config")
        .arg("--file")
        .arg(common.join("config"))
        .args(["--list", "-z"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(
        out.stdout
            .split(|b| *b == 0)
            .filter(|e| !e.is_empty())
            .map(<[u8]>::to_vec)
            .collect(),
    )
}

/// Most entries and most bytes read from the hooks directory.
const MAX_ENTRIES: usize = 10_000;
const MAX_BYTES: usize = 64 << 20;

#[derive(Default)]
struct Budget {
    entries: usize,
    bytes: usize,
    exceeded: bool,
}

/// Record every entry under `dir` as `<prefix>/<relative path>`. A symlink is
/// recorded by its target and never followed, so links back into the tree
/// cannot make the walk loop or multiply. Past the caps the walk stops and
/// `budget.exceeded` is set.
fn read_tree(dir: &Path, prefix: &str, out: &mut BTreeMap<String, Vec<u8>>, budget: &mut Budget) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        if budget.exceeded {
            return;
        }
        budget.entries += 1;
        if budget.entries > MAX_ENTRIES {
            budget.exceeded = true;
            return;
        }
        let name = format!("{prefix}/{}", e.file_name().to_string_lossy());
        let path = e.path();
        let Ok(md) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if md.is_symlink() {
            if let Ok(t) = std::fs::read_link(&path) {
                out.insert(
                    format!("{name} -> link"),
                    t.to_string_lossy().into_owned().into_bytes(),
                );
            }
        } else if md.is_dir() {
            read_tree(&path, &name, out, budget);
        } else if md.is_file() {
            budget.bytes = budget.bytes.saturating_add(md.len() as usize);
            if budget.bytes > MAX_BYTES {
                budget.exceeded = true;
                return;
            }
            if let Ok(b) = std::fs::read(&path) {
                out.insert(name, b);
            }
        }
    }
}

/// The shared state of a repository at one moment.
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// The millisecond [`Snapshot::take`] began: the start of the window a
    /// job reports over. A stamp or removal marker at or after it is from
    /// during this job.
    taken_ms: u64,
    entries: BTreeMap<String, Vec<u8>>,
    /// The config entries except the job branches' `remote` and `merge` that
    /// are exempt. This process's own branches are matched against the values
    /// in memory and are silent. Other processes' branches are matched against
    /// their record files and are listed in `recorded`, because a worker can
    /// write a record.
    config: Option<Vec<Vec<u8>>>,
    /// Every `branch.<b>.remote` and `.merge` entry in the config other than
    /// this process's own matched ones: key to value. A key present in two
    /// snapshots with different values, or gone from the later one, is a
    /// change whatever the records say.
    branch_keys: BTreeMap<String, String>,
    /// The entries of `branch_keys` exempted only by a record file.
    recorded: BTreeSet<String>,
    /// The branches that have a record file, at either read.
    record_files: BTreeSet<String>,
    /// Each record that could be read, by branch name; the later read wins.
    records: BTreeMap<String, JobRecord>,
    /// The removal markers, read last: branch name to millisecond.
    removals: BTreeMap<String, u64>,
    /// The local branches (`refs/heads/`, without the prefix).
    heads: BTreeSet<String>,
    /// Warnings for watched files that could not be read: a FIFO or device,
    /// or an unreadable file or directory. These are not stored in `entries`
    /// because their content would block or be misleading. The caller
    /// reports them as warnings.
    pub warnings: Vec<String>,
}

impl Snapshot {
    /// Read the shared state of the repository `repo` belongs to. Missing
    /// files are recorded as absent. A watched file that could not be read (a
    /// FIFO, a device, or an unreadable file or directory) is reported in
    /// `warnings` and excluded from `entries`.
    pub async fn take(repo: &Repo) -> Result<Self> {
        // Read before anything else, so a stamp or marker written while this
        // runs is not taken for one from before the job began.
        let taken_ms = crate::jobfiles::now_ms();
        let common = common_dir(repo).await?;
        let mut entries = BTreeMap::new();
        let mut warnings = Vec::new();
        for f in WATCHED_FILES {
            let path = common.join(f);
            match read_watched_file(&path) {
                Ok(Some(content)) => {
                    entries.insert((*f).to_string(), content);
                }
                // Absent: `changes_since` reports the removal if it was there
                // before.
                Ok(None) => {}
                // Not a regular file: left out of the snapshot, so
                // `changes_since` reports it removed if it was a file before.
                Err(w) => warnings.push(w.message().to_string()),
            }
        }
        // Records are read before and after the config. Dispatch writes a
        // record before its config and removes it after removing the config,
        // so an entry in the config has a record at one of the reads unless
        // that dispatch began and ended between them. A failed spawn cleanup
        // keeps the record while either entry remains, so leftover entries
        // stay matched.
        let mut records = read_job_branches(&common);
        let config = config_entries(&common);
        records.extend(read_job_branches(&common));
        // After the second read: a cleanup writes its marker before it
        // deletes the branch and removes the record after, so a record missing
        // above has its marker by now.
        let removals = read_removals(&common);
        let memory: BTreeMap<String, (String, String)> = JOB_BRANCHES
            .lock()
            .map(|m| {
                m.iter()
                    .filter(|((c, _), _)| *c == common)
                    .map(|((_, b), v)| (b.clone(), v.clone()))
                    .collect()
            })
            .unwrap_or_default();
        let record_files: BTreeSet<String> = records.keys().cloned().collect();
        let mut branch_keys = BTreeMap::new();
        let mut recorded = BTreeSet::new();
        let config = config.map(|c| {
            let remotes = configured_remotes(&c);
            c.into_iter()
                .filter(|e| {
                    let class = classify_entry(e, &memory, &records, &remotes);
                    let text = String::from_utf8_lossy(e);
                    if class != Exempt::Memory
                        && branch_entry(&text).is_some()
                        && let Some((k, v)) = text.split_once('\n')
                    {
                        branch_keys.insert(k.to_string(), v.to_string());
                        if class == Exempt::Record {
                            recorded.insert(k.to_string());
                        }
                    }
                    class == Exempt::No
                })
                .collect()
        });
        let mut budget = Budget::default();
        read_tree(&hooks_dir(repo).await?, "hooks", &mut entries, &mut budget);
        if budget.exceeded {
            entries.insert("hooks".into(), b"too large to compare".to_vec());
        }
        let replace = repo
            .git(&[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                "refs/replace",
            ])
            .await?;
        if !replace.is_empty() {
            entries.insert("refs/replace".into(), replace.into_bytes());
        }
        let heads = repo
            .git(&["for-each-ref", "--format=%(refname)", "refs/heads"])
            .await?
            .lines()
            .filter_map(|l| l.strip_prefix("refs/heads/"))
            .map(str::to_string)
            .collect();
        Ok(Self {
            taken_ms,
            entries,
            config,
            branch_keys,
            recorded,
            record_files,
            records,
            removals,
            heads,
            warnings,
        })
    }

    /// What differs from `before`, one line per path; empty if nothing.
    /// Branch upstreams that appeared and match another process's record are
    /// not here: see [`Snapshot::record_only_since`].
    pub fn changes_since(&self, before: &Snapshot) -> Vec<String> {
        let mut out = Vec::new();
        let keys: BTreeSet<_> = self.entries.keys().chain(before.entries.keys()).collect();
        for k in keys {
            match (before.entries.get(k), self.entries.get(k)) {
                (None, Some(_)) => out.push(format!("{k}: added")),
                (Some(_), None) => out.push(format!("{k}: removed")),
                (Some(a), Some(b)) if a != b => out.push(format!("{k}: changed")),
                _ => {}
            }
        }
        // A key that existed before and differs or is gone now is reported
        // even when a record describes the new value, because a worker can
        // write records, unless it is a complete removal of another job's
        // recorded entries (see [`Snapshot::removed_since`]). A record-only
        // entry for a branch that existed before with no record is reported
        // too: dispatch writes the record before it creates the branch, and
        // writes upstreams only for branches it has just created.
        let removed = self.removed_branches(before);
        let altered = before.branch_keys.iter().any(|(k, v)| {
            self.branch_keys.get(k) != Some(v)
                && !branch_of_key(k).is_some_and(|b| removed.contains(b))
        });
        let preexisting = self
            .new_record_keys(before)
            .any(|k| branch_of_key(k).is_some_and(|b| before.existed_unrecorded(b)));
        if self.config != before.config || altered || preexisting {
            out.push("config: changed".into());
        }
        out
    }

    /// Whether `branch` was a local branch with no record file in this
    /// snapshot. Dispatch writes a job branch's record before `git worktree
    /// add -b` creates the branch, so a job branch is never in this state.
    fn existed_unrecorded(&self, branch: &str) -> bool {
        self.heads.contains(branch) && !self.record_files.contains(branch)
    }

    /// The `recorded` keys that are not in `before` at all.
    fn new_record_keys<'a>(&'a self, before: &'a Snapshot) -> impl Iterator<Item = &'a String> {
        self.recorded
            .difference(&before.recorded)
            .filter(|k| !before.branch_keys.contains_key(*k))
    }

    /// Branches that were recorded-only in `before` and are completely gone
    /// now: every entry they had before was record-only, no `remote` or
    /// `merge` remains and the local branch is gone. The record file may
    /// remain: job cleanup runs `git branch -D`, which removes the branch and
    /// its config section, before it removes the record. Which of these is
    /// reported is decided by [`Snapshot::removed_since`].
    fn removed_branches<'a>(&self, before: &'a Snapshot) -> BTreeSet<&'a str> {
        let mut out = BTreeSet::new();
        for k in &before.recorded {
            let Some(b) = branch_of_key(k) else { continue };
            let all_recorded = before
                .branch_keys
                .keys()
                .filter(|k| branch_of_key(k) == Some(b))
                .all(|k| before.recorded.contains(k));
            let gone = !self.branch_keys.keys().any(|k| branch_of_key(k) == Some(b))
                && !self.heads.contains(b);
            if all_recorded && gone {
                out.insert(b);
            }
        }
        out
    }

    /// Branches whose `remote` or `merge` appeared since `before` and match
    /// only a record file, as `<branch> -> <remote> <merge>`. They are not in
    /// [`Snapshot::changes_since`], and are listed here unless stamped,
    /// because a record can be written by a worker. A branch that existed in `before`
    /// with no record is not here: it is a change. Nor is one whose record was
    /// stamped during this job ([`mark_job_branch_upstreams_set`]).
    pub fn record_only_since(&self, before: &Snapshot) -> Vec<String> {
        let mut by_branch: BTreeMap<&str, (Option<&str>, Option<&str>)> = BTreeMap::new();
        for k in self.new_record_keys(before) {
            let Some(b) = branch_of_key(k).filter(|b| !before.existed_unrecorded(b)) else {
                continue;
            };
            if self.stamped_since(b, before.taken_ms) {
                continue;
            }
            let v = self.branch_keys[k].as_str();
            let slot = by_branch.entry(b).or_default();
            if k.ends_with(".remote") {
                slot.0 = Some(v);
            } else {
                slot.1 = Some(v);
            }
        }
        by_branch
            .into_iter()
            .map(|(b, (r, m))| format!("{b} -> {}", pair(r, m)))
            .collect()
    }

    /// Whether `branch`'s record is stamped at or after `since_ms`.
    fn stamped_since(&self, branch: &str, since_ms: u64) -> bool {
        self.records
            .get(branch)
            .and_then(|r| r.set_ms)
            .is_some_and(|ms| ms >= since_ms)
    }

    /// Branches whose record-only upstream entries were all removed during
    /// the job together with their local branch, as
    /// `<branch> (<remote> <merge>)` with the values they had. A branch with a
    /// removal marker from during the job is not here: a job's own cleanup,
    /// `complete` or a sweep deleted it, writing the marker before and after
    /// its `git branch -D` ([`delete_job_branch`]). A branch with no such
    /// marker is, whether or not its record is still there: that includes a
    /// deletion by a worker, a cleanup that found the branch already gone and
    /// deleted nothing, and a cleanup by an autobahn that predates the marker.
    pub fn removed_since(&self, before: &Snapshot) -> Vec<String> {
        self.removed_branches(before)
            .into_iter()
            .filter(|b| self.removals.get(*b).is_none_or(|ms| *ms < before.taken_ms))
            .map(|b| {
                let get = |suffix: &str| {
                    before
                        .branch_keys
                        .get(&format!("branch.{b}.{suffix}"))
                        .map(String::as_str)
                };
                format!("{b} ({})", pair(get("remote"), get("merge")))
            })
            .collect()
    }
}

/// The branch a `branch.<b>.remote` or `.merge` key belongs to.
fn branch_of_key(key: &str) -> Option<&str> {
    let rest = key.strip_prefix("branch.")?;
    rest.strip_suffix(".remote")
        .or_else(|| rest.strip_suffix(".merge"))
}

/// `<remote> <merge>`, with a missing half named.
fn pair(remote: Option<&str>, merge: Option<&str>) -> String {
    match (remote, merge) {
        (Some(r), Some(m)) => format!("{r} {m}"),
        (Some(r), None) => format!("remote {r}, merge not set"),
        (None, Some(m)) => format!("merge {m}, remote not set"),
        (None, None) => "no remote or merge".to_string(),
    }
}

/// The note for branch upstreams that appeared during the job and match
/// another autobahn job's record that was not stamped during the job. A worker
/// can write a record, so these are shown rather than dropped.
pub fn report_recorded(branches: &[String]) -> String {
    format!(
        "Branch upstreams set during the job that match another autobahn job's record and that \
         no dispatch set (check if you did not expect this): {}",
        branches.join("; ")
    )
}

/// The note for branch upstreams removed during the job that matched another
/// autobahn job's record, with no removal marker from during the job.
pub fn report_removed(branches: &[String]) -> String {
    format!(
        "Job-branch upstreams removed during the job that matched another autobahn job's record \
         and that no job's cleanup removed: {}",
        branches.join("; ")
    )
}

/// The note for a non-empty change list. It goes in the job's warnings, not
/// the handoff: the handoff body is the worker's text and is recorded as
/// the model's output.
pub fn report(changes: &[String]) -> String {
    format!(
        "**Shared repository state changed while the worker ran:** {}. These live in the \
         main repository's git directory and apply to every worktree of it. They changed during \
         the job; the worker may be the cause or someone else working in that repository. \
         Check them before trusting hooks or config there.",
        changes.join("; ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        let st = crate::hygiene::git_command(dir, args).status().unwrap();
        assert!(st.success(), "git {args:?}");
    }

    async fn repo() -> (tempfile::TempDir, Repo) {
        let t = tempfile::tempdir().unwrap();
        git(t.path(), &["init", "-q", "-b", "main"]);
        git(t.path(), &["config", "user.name", "t"]);
        git(t.path(), &["config", "user.email", "t@example.com"]);
        git(t.path(), &["commit", "-q", "--allow-empty", "-m", "i"]);
        git(
            t.path(),
            &["remote", "add", "origin", "https://example.invalid/x"],
        );
        let r = Repo::open(t.path()).await.unwrap();
        (t, r)
    }

    #[tokio::test]
    async fn isolation_copies_the_existing_hooks() {
        let (t, r) = repo().await;
        std::fs::write(t.path().join(".git/hooks/pre-commit"), "#!/bin/sh\n").unwrap();
        let job = tempfile::tempdir().unwrap();
        let iso = Isolation::create(&r, job.path(), None).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(iso.hooks.join("pre-commit")).unwrap(),
            "#!/bin/sh\n"
        );
    }

    #[tokio::test]
    async fn an_executable_hook_becomes_a_wrapper_that_runs_the_original_path() {
        use std::os::unix::fs::PermissionsExt;
        let (t, r) = repo().await;
        let orig = t.path().join(".git/hooks/pre-push");
        std::fs::write(&orig, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&orig, std::fs::Permissions::from_mode(0o755)).unwrap();
        let job = tempfile::tempdir().unwrap();
        let iso = Isolation::create(&r, job.path(), None).await.unwrap();
        let w = std::fs::read_to_string(iso.hooks.join("pre-push")).unwrap();
        assert!(
            w.contains(&format!("p='{}'\n", orig.canonicalize().unwrap().display()))
                && w.contains("exec \"$p\" \"$@\""),
            "{w}"
        );
        let mode = std::fs::metadata(iso.hooks.join("pre-push"))
            .unwrap()
            .permissions()
            .mode();
        assert!(mode & 0o111 != 0);
    }

    /// The handoff line is appended once, after a final line with no
    /// newline, and git then ignores the file in a linked worktree.
    #[tokio::test]
    async fn the_handoff_exclude_line_is_added_once() {
        let (t, r) = repo().await;
        let ex = t.path().join(".git/info/exclude");
        std::fs::create_dir_all(ex.parent().unwrap()).unwrap();
        std::fs::write(&ex, "*.log").unwrap();
        assert!(exclude_handoff_file(&r).await.unwrap());
        assert!(!exclude_handoff_file(&r).await.unwrap());
        let text = std::fs::read_to_string(&ex).unwrap();
        let line = handoff_exclude_line();
        assert!(text.starts_with("*.log\n"), "{text}");
        assert_eq!(text.lines().filter(|l| *l == line).count(), 1, "{text}");
        let wt = t.path().join("wt");
        git(
            t.path(),
            &["worktree", "add", "-q", "-b", "w", wt.to_str().unwrap()],
        );
        std::fs::write(wt.join(crate::dispatch::HANDOFF_FILE), "notes\n").unwrap();
        git(&wt, &["check-ignore", "-q", crate::dispatch::HANDOFF_FILE]);
    }

    /// An `info/exclude` that is a symlink is not written through.
    #[tokio::test]
    async fn a_symlinked_exclude_file_is_left_alone() {
        let (t, r) = repo().await;
        let info = t.path().join(".git/info");
        std::fs::create_dir_all(&info).unwrap();
        let target = t.path().join("dotfiles-exclude");
        std::fs::write(&target, "x\n").unwrap();
        let _ = std::fs::remove_file(info.join("exclude"));
        std::os::unix::fs::symlink(&target, info.join("exclude")).unwrap();
        let err = exclude_handoff_file(&r).await.unwrap_err();
        assert!(err.to_string().contains("not a regular file"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "x\n");
    }

    #[tokio::test]
    async fn a_job_dir_with_a_newline_is_refused() {
        let (_t, r) = repo().await;
        let parent = tempfile::tempdir().unwrap();
        let job = parent.path().join("a\nb");
        std::fs::create_dir(&job).unwrap();
        let err = Isolation::create(&r, &job, None).await.unwrap_err();
        assert!(err.to_string().contains("newline"), "{err:#}");
    }

    #[tokio::test]
    async fn snapshot_reports_each_watched_kind() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        assert!(
            Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
        let g = t.path().join(".git");
        std::fs::write(g.join("hooks/pre-commit"), "x").unwrap();
        std::fs::create_dir_all(g.join("hooks/pre-commit.d")).unwrap();
        std::fs::write(g.join("hooks/pre-commit.d/a"), "x").unwrap();
        std::fs::create_dir_all(g.join("info")).unwrap();
        std::fs::write(g.join("info/attributes"), "* text\n").unwrap();
        std::fs::write(g.join("info/exclude"), "x\n").unwrap();
        git(t.path(), &["config", "alias.zz", "status"]);
        let head = {
            let o = crate::hygiene::git_command(t.path(), &["rev-parse", "HEAD"])
                .output()
                .unwrap();
            String::from_utf8(o.stdout).unwrap().trim().to_string()
        };
        git(
            t.path(),
            &[
                "update-ref",
                "refs/replace/0123456789012345678901234567890123456789",
                &head,
            ],
        );
        let after = Snapshot::take(&r).await.unwrap();
        let c = after.changes_since(&before).join("\n");
        for k in [
            "hooks/pre-commit: added",
            "hooks/pre-commit.d/a: added",
            "info/attributes: added",
            "info/exclude: changed",
            "config: changed",
            "refs/replace: added",
        ] {
            assert!(c.contains(k), "{k} not in {c}");
        }
    }

    #[tokio::test]
    async fn branch_remote_and_merge_are_not_a_config_change() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        register_job_branch(&r, "task/a", "origin", "refs/heads/task/a")
            .await
            .unwrap();
        git(t.path(), &["config", "branch.task/a.remote", "origin"]);
        git(
            t.path(),
            &["config", "branch.task/a.merge", "refs/heads/task/a"],
        );
        assert!(
            Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
        // The job branch's remote changed from what dispatch wrote.
        git(t.path(), &["config", "branch.task/a.remote", "elsewhere"]);
        assert_eq!(
            Snapshot::take(&r).await.unwrap().changes_since(&before),
            vec!["config: changed".to_string()]
        );
        git(t.path(), &["config", "branch.task/a.remote", "origin"]);
        // The job branch pointed somewhere other than what dispatch wrote.
        git(
            t.path(),
            &[
                "config",
                "branch.task/a.merge",
                "refs/heads/task/someone-else",
            ],
        );
        assert_eq!(
            Snapshot::take(&r).await.unwrap().changes_since(&before),
            vec!["config: changed".to_string()]
        );
        git(
            t.path(),
            &["config", "branch.task/a.merge", "refs/heads/task/a"],
        );
        git(t.path(), &["config", "branch.task/a.rebase", "true"]);
        assert!(
            !Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
    }

    /// `JOB_BRANCHES` is shared by every test in the binary. Entries are keyed
    /// by the repository's common git directory, so tests that use the same
    /// branch name in their own temp repositories do not see each other's
    /// values or forget each other's entries.
    #[tokio::test]
    async fn job_branch_memory_is_per_repository() {
        let (_t1, r1) = repo().await;
        let (_t2, r2) = repo().await;
        register_job_branch(&r1, "task/same", "origin", "refs/heads/one")
            .await
            .unwrap();
        register_job_branch(&r2, "task/same", "origin", "refs/heads/two")
            .await
            .unwrap();
        assert_eq!(
            job_branch_values(&r1, "task/same").await.unwrap().1,
            "refs/heads/one"
        );
        assert_eq!(
            job_branch_values(&r2, "task/same").await.unwrap().1,
            "refs/heads/two"
        );
        forget_job_branch(&r1, "task/same").await;
        assert!(job_branch_values(&r1, "task/same").await.is_none());
        assert!(job_branch_values(&r2, "task/same").await.is_some());
    }

    /// A record (another process's, not this one's memory) does not exempt
    /// `main` or `master`, a merge not tied to the
    /// branch, or a remote that is not a configured remote name.
    #[tokio::test]
    async fn a_record_does_not_hide_a_redirected_push() {
        let (t, r) = repo().await;
        for (branch, remote, merge) in [
            ("main", "/tmp/evil", "refs/heads/main"),
            ("task/y", "/tmp/evil", "refs/heads/task/y"),
            ("main", "origin", "refs/heads/main"),
            ("task/z", "origin", "refs/heads/main"),
            ("master", "origin", "refs/heads/master"),
            ("task/foo", "origin", "refs/heads/task/bar"),
        ] {
            let before = Snapshot::take(&r).await.unwrap();
            write_job_record(&r, branch, remote, merge).await.unwrap();
            git(
                t.path(),
                &["config", &format!("branch.{branch}.remote"), remote],
            );
            git(
                t.path(),
                &["config", &format!("branch.{branch}.merge"), merge],
            );
            assert_eq!(
                Snapshot::take(&r).await.unwrap().changes_since(&before),
                vec!["config: changed".to_string()],
                "{branch} {remote} {merge}"
            );
            git(
                t.path(),
                &["config", "--remove-section", &format!("branch.{branch}")],
            );
            forget_job_branch(&r, branch).await;
        }
    }

    /// 121 bytes is the shortest name `write_job_record` refuses.
    #[tokio::test]
    async fn an_over_long_branch_name_has_no_record() {
        let (_t, r) = repo().await;
        let name = format!("task/{}", "a".repeat(116));
        assert_eq!(name.len(), 121);
        let err = register_job_branch(&r, &name, "origin", "refs/heads/task/a")
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("121 bytes"), "{err:#}");
        let common = common_dir(&r).await.unwrap();
        assert!(read_job_branches(&common).is_empty());
        assert!(job_branch_values(&r, &name).await.is_none());
        let ok = format!("task/{}", "a".repeat(115));
        register_job_branch(&r, &ok, "origin", "refs/heads/task/a")
            .await
            .unwrap();
        forget_job_branch(&r, &ok).await;
    }

    /// Another process's dispatch: its record is written by the real code,
    /// its config by git, and this process never registers the branch.
    #[tokio::test]
    async fn another_processes_job_branch_is_not_a_config_change() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        // A second handle on the same repository, as another process has.
        let other = Repo::open(t.path()).await.unwrap();
        write_job_record(
            &other,
            "task/other-proc",
            "origin",
            "refs/heads/task/other-proc",
        )
        .await
        .unwrap();
        git(
            t.path(),
            &["config", "branch.task/other-proc.remote", "origin"],
        );
        git(
            t.path(),
            &[
                "config",
                "branch.task/other-proc.merge",
                "refs/heads/task/other-proc",
            ],
        );
        assert!(
            Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
        // Cleaned up by the other process: still no change.
        git(
            t.path(),
            &["config", "--remove-section", "branch.task/other-proc"],
        );
        forget_job_branch(&other, "task/other-proc").await;
        assert!(
            Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
        // Wrong value, other key, and unrecorded branch are still reported.
        write_job_record(&other, "task/x", "origin", "refs/heads/task/x")
            .await
            .unwrap();
        for (k, v) in [
            ("branch.task/x.remote", "elsewhere"),
            ("branch.task/x.rebase", "true"),
            ("branch.task/unrecorded.remote", "origin"),
            ("alias.zz", "status"),
        ] {
            let b = Snapshot::take(&r).await.unwrap();
            git(t.path(), &["config", k, v]);
            assert_eq!(
                Snapshot::take(&r).await.unwrap().changes_since(&b),
                vec!["config: changed".to_string()],
                "{k}"
            );
        }
    }

    /// A handoff branch that is not under `task/`, and a collision-renamed
    /// branch (`<merge branch>-<job id>`), are exempt when another process
    /// recorded them; `main` is not.
    #[tokio::test]
    async fn another_processes_non_task_branches_are_exempt_when_tied_to_their_merge() {
        let (t, r) = repo().await;
        for (branch, merge, exempt) in [
            ("feature/x", "refs/heads/feature/x", true),
            ("feature/x-6b0e027f-11392-0", "refs/heads/feature/x", true),
            ("feature/x-", "refs/heads/feature/x", false),
            ("feature/xy", "refs/heads/feature/x", false),
            ("main", "refs/heads/main", false),
            ("main-6b0e027f-11392-0", "refs/heads/main", false),
        ] {
            let before = Snapshot::take(&r).await.unwrap();
            write_job_record(&r, branch, "origin", merge).await.unwrap();
            git(
                t.path(),
                &["config", &format!("branch.{branch}.remote"), "origin"],
            );
            git(
                t.path(),
                &["config", &format!("branch.{branch}.merge"), merge],
            );
            let c = Snapshot::take(&r).await.unwrap().changes_since(&before);
            assert_eq!(c.is_empty(), exempt, "{branch} {merge}: {c:?}");
            git(
                t.path(),
                &["config", "--remove-section", &format!("branch.{branch}")],
            );
            forget_job_branch(&r, branch).await;
        }
    }

    /// A branch this process registered is compared against the values held
    /// in memory, so a worker that rewrites the record file and the config
    /// together is still reported.
    #[tokio::test]
    async fn a_rewritten_record_does_not_hide_this_processs_branch() {
        let (t, r) = repo().await;
        git(
            t.path(),
            &["remote", "add", "upstream", "https://example.invalid/y"],
        );
        register_job_branch(&r, "task/a", "origin", "refs/heads/task/a")
            .await
            .unwrap();
        git(t.path(), &["config", "branch.task/a.remote", "origin"]);
        git(
            t.path(),
            &["config", "branch.task/a.merge", "refs/heads/task/a"],
        );
        let before = Snapshot::take(&r).await.unwrap();
        write_job_record(&r, "task/a", "upstream", "refs/heads/task/a")
            .await
            .unwrap();
        git(t.path(), &["config", "branch.task/a.remote", "upstream"]);
        git(
            t.path(),
            &["config", "branch.task/a.merge", "refs/heads/task/a"],
        );
        assert_eq!(
            Snapshot::take(&r).await.unwrap().changes_since(&before),
            vec!["config: changed".to_string()]
        );
        forget_job_branch(&r, "task/a").await;
    }

    #[tokio::test]
    async fn other_branches_remote_is_a_config_change() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        git(t.path(), &["config", "branch.main.remote", "/elsewhere"]);
        let c = Snapshot::take(&r).await.unwrap().changes_since(&before);
        assert_eq!(c, vec!["config: changed".to_string()]);
    }

    #[tokio::test]
    async fn self_links_in_hooks_do_not_blow_up() {
        let (t, r) = repo().await;
        let h = t.path().join(".git/hooks");
        std::os::unix::fs::symlink(".", h.join("a")).unwrap();
        std::os::unix::fs::symlink(".", h.join("b")).unwrap();
        let start = std::time::Instant::now();
        let before = Snapshot::take(&r).await.unwrap();
        std::os::unix::fs::symlink(".", h.join("c")).unwrap();
        let c = Snapshot::take(&r).await.unwrap().changes_since(&before);
        assert!(start.elapsed().as_secs() < 10);
        assert!(c.iter().any(|l| l.contains("hooks/c")), "{c:?}");
    }

    #[tokio::test]
    async fn too_many_bytes_are_reported_not_read() {
        let (t, r) = repo().await;
        let hooks = t.path().join(".git/hooks");
        std::fs::write(hooks.join("big"), vec![b'x'; MAX_BYTES + 1]).unwrap();
        let s = Snapshot::take(&r).await.unwrap();
        assert_eq!(
            s.entries.get("hooks").map(Vec::as_slice),
            Some(&b"too large to compare"[..])
        );
    }

    #[test]
    fn too_many_entries_are_reported_not_walked() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..MAX_ENTRIES + 5 {
            std::fs::write(d.path().join(i.to_string()), "").unwrap();
        }
        let mut out = BTreeMap::new();
        let mut b = Budget::default();
        read_tree(d.path(), "hooks", &mut out, &mut b);
        assert!(b.exceeded);
        assert!(out.len() <= MAX_ENTRIES);
    }

    /// Plant a record and config as a worker (or another process) would.
    fn plant(t: &Path, branch: &str, remote: &str, merge: &str) {
        git(t, &["config", &format!("branch.{branch}.remote"), remote]);
        git(t, &["config", &format!("branch.{branch}.merge"), merge]);
    }

    /// The removal marker file [`delete_job_branch`] writes for `branch`.
    fn marker_file(common: &Path, branch: &str) -> PathBuf {
        common
            .join(JOB_BRANCH_DIR)
            .join(format!("{}{REMOVED_SUFFIX}", job_branch_name(branch)))
    }

    /// Write a record with no stamp, as a worker or an autobahn that predates
    /// the stamp does.
    async fn write_job_record(
        r: &Repo,
        branch: &str,
        remote: &str,
        merge: &str,
    ) -> Result<PathBuf> {
        super::write_job_record(r, branch, remote, merge, None).await
    }

    /// Write a record as a dispatch of another process does, stamped at
    /// `ms`: [super] holds its memory back, so the record is all a snapshot
    /// here has to judge the branch by.
    async fn write_stamped_record_at(r: &Repo, branch: &str, remote: &str, merge: &str, ms: u64) {
        super::write_job_record(r, branch, remote, merge, Some(ms))
            .await
            .unwrap();
    }

    /// The same, stamped now as a dispatch that is writing the entries does.
    async fn write_stamped_record(r: &Repo, branch: &str, remote: &str, merge: &str) {
        let ms = crate::jobfiles::now_ms();
        write_stamped_record_at(r, branch, remote, merge, ms).await;
    }

    /// A worker can write a record, so a record-only match is reported on its
    /// own line and is not a silent change.
    #[tokio::test]
    async fn a_worker_planted_record_is_reported_on_its_own_line() {
        let (t, r) = repo().await;
        git(
            t.path(),
            &["remote", "add", "upstream", "https://example.invalid/y"],
        );
        let before = Snapshot::take(&r).await.unwrap();
        write_job_record(&r, "feature-x", "upstream", "refs/heads/feature-x")
            .await
            .unwrap();
        plant(t.path(), "feature-x", "upstream", "refs/heads/feature-x");
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), Vec::<String>::new());
        assert_eq!(
            after.record_only_since(&before),
            vec!["feature-x -> upstream refs/heads/feature-x".to_string()]
        );
        assert!(report_recorded(&after.record_only_since(&before)).contains("feature-x"));
        forget_job_branch(&r, "feature-x").await;
    }

    /// A record's third line is a stamp only when it says `set` and a number:
    /// a record written by hand, or one carrying anything else, exempts
    /// nothing by accident.
    #[test]
    fn a_record_line_that_is_not_a_stamp_is_read_as_no_stamp() {
        let unstamped = parse_record("origin\nrefs/heads/task/a\n").unwrap();
        assert_eq!(unstamped.set_ms, None);
        let unstamped = parse_record("origin\nrefs/heads/task/a").unwrap();
        assert_eq!(unstamped.set_ms, None);
        assert_eq!(
            parse_record("origin\nrefs/heads/task/a\nset 17\n")
                .unwrap()
                .set_ms,
            Some(17)
        );
        for tail in ["17\n", "set\n", "set soon\n", "set 17 ms\n", "maybe\n"] {
            let body = format!("origin\nrefs/heads/task/a\n{tail}");
            assert_eq!(
                parse_record(&body).unwrap().set_ms,
                None,
                "the third line {tail:?} is no stamp"
            );
        }
        assert!(parse_record("origin\n").is_none());
    }

    /// A record with no stamp, which is what an autobahn that predates the
    /// stamp leaves, gives the informational line and no
    /// change even for a branch that looks exactly like another job's.
    #[tokio::test]
    async fn an_unstamped_record_is_the_informational_line_only() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        write_job_record(&r, "task/ab-33", "origin", "refs/heads/task/ab-33")
            .await
            .unwrap();
        plant(t.path(), "task/ab-33", "origin", "refs/heads/task/ab-33");
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert_eq!(
            after.record_only_since(&before),
            vec!["task/ab-33 -> origin refs/heads/task/ab-33".to_string()]
        );
        // Unchanged since: no line the second time.
        assert!(after.record_only_since(&after).is_empty());
        forget_job_branch(&r, "task/ab-33").await;
    }

    /// A dispatch stamps its record just before it writes its own branch's
    /// upstream entries, so a job running at the same time as that dispatch
    /// reports neither the entries appearing nor the job's cleanup taking
    /// them away again (AB-193).
    #[tokio::test]
    async fn another_processes_stamped_dispatch_is_silent() {
        let (t, r) = repo().await;
        let other = Repo::open(t.path()).await.unwrap();
        let before = Snapshot::take(&r).await.unwrap();
        // The record, the branch, the stamp, the entries: the order
        // `add_job_worktree` uses.
        write_job_record(&other, "task/ab-140", "origin", "refs/heads/task/ab-140")
            .await
            .unwrap();
        git(t.path(), &["branch", "task/ab-140"]);
        write_stamped_record(&other, "task/ab-140", "origin", "refs/heads/task/ab-140").await;
        plant(t.path(), "task/ab-140", "origin", "refs/heads/task/ab-140");
        let mid = Snapshot::take(&r).await.unwrap();
        assert!(mid.changes_since(&before).is_empty());
        assert!(mid.record_only_since(&before).is_empty());
        // Its own cleanup, in its own order: the branch and its config
        // section, the marker written before the delete, then the record.
        delete_job_branch(&other, "task/ab-140").await.unwrap();
        forget_job_branch(&other, "task/ab-140").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(after.changes_since(&mid).is_empty());
        assert!(after.removed_since(&mid).is_empty());
    }

    /// A stamp from a dispatch that wrote it before this job began says
    /// nothing about entries that appear during it: those are a worker's, and
    /// they keep the informational line.
    #[tokio::test]
    async fn a_stamp_from_before_the_job_does_not_excuse_new_entries() {
        let (t, r) = repo().await;
        write_stamped_record_at(&r, "task/ab-140", "origin", "refs/heads/task/ab-140", 1).await;
        let before = Snapshot::take(&r).await.unwrap();
        plant(t.path(), "task/ab-140", "origin", "refs/heads/task/ab-140");
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert_eq!(
            after.record_only_since(&before),
            vec!["task/ab-140 -> origin refs/heads/task/ab-140".to_string()]
        );
        forget_job_branch(&r, "task/ab-140").await;
    }

    /// A stamp covers the values its dispatch wrote, and nothing else: a
    /// different value for that branch during the job is a change.
    #[tokio::test]
    async fn a_stamp_does_not_excuse_a_value_the_dispatch_did_not_write() {
        let (t, r) = repo().await;
        write_job_record(&r, "task/ab-140", "origin", "refs/heads/task/ab-140")
            .await
            .unwrap();
        git(t.path(), &["branch", "task/ab-140"]);
        write_stamped_record(&r, "task/ab-140", "origin", "refs/heads/task/ab-140").await;
        plant(t.path(), "task/ab-140", "origin", "refs/heads/task/ab-140");
        let before = Snapshot::take(&r).await.unwrap();
        git(
            t.path(),
            &["remote", "add", "fork", "https://example.invalid/f"],
        );
        git(t.path(), &["config", "branch.task/ab-140.remote", "fork"]);
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(
            after.changes_since(&before),
            vec!["config: changed".to_string()]
        );
        assert!(after.record_only_since(&before).is_empty());
        forget_job_branch(&r, "task/ab-140").await;
    }

    /// A stamp or a removal marker from the same millisecond the job's first
    /// snapshot began counts as from during the job.
    #[tokio::test]
    async fn a_mark_from_the_snapshots_own_millisecond_is_silent() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        let (branch, merge) = ("task/ab-140", "refs/heads/task/ab-140");
        write_stamped_record_at(&r, branch, "origin", merge, before.taken_ms).await;
        git(t.path(), &["branch", branch]);
        plant(t.path(), branch, "origin", merge);
        let set = Snapshot::take(&r).await.unwrap();
        assert!(set.record_only_since(&before).is_empty());

        let mut before_removal = set.clone();
        delete_job_branch(&r, branch).await.unwrap();
        forget_job_branch(&r, branch).await;
        let gone = Snapshot::take(&r).await.unwrap();
        before_removal.taken_ms = gone.removals[branch];
        assert!(gone.removed_since(&before_removal).is_empty());
        // A marker from before the job says nothing about it.
        before_removal.taken_ms += 1;
        assert_eq!(gone.removed_since(&before_removal).len(), 1);
    }

    /// The records are read again after the config, and that read wins: a
    /// stamp written between the two reads is seen.
    #[tokio::test]
    async fn a_stamp_written_between_the_two_record_reads_is_seen() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        let (branch, merge) = ("task/ab-140", "refs/heads/task/ab-140");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        plant(t.path(), branch, "origin", merge);
        let record = job_branch_file(&common_dir(&r).await.unwrap(), branch);
        let stamped = record_body("origin", merge, Some(crate::jobfiles::now_ms()));
        // The second open of the record directory is the second read.
        on_next_open(move || on_next_open(move || std::fs::write(record, stamped).unwrap()));
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.record_only_since(&before).is_empty());
        forget_job_branch(&r, branch).await;
    }

    /// A worker that deletes another job's branch and also its record file
    /// leaves no removal marker, so the removal is reported.
    #[tokio::test]
    async fn a_branch_and_record_deleted_by_hand_are_reported() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-140", "refs/heads/task/ab-140");
        git(t.path(), &["branch", branch]);
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        plant(t.path(), branch, "origin", merge);
        let before = Snapshot::take(&r).await.unwrap();
        git(t.path(), &["branch", "-D", branch]);
        std::fs::remove_file(job_branch_file(&common_dir(&r).await.unwrap(), branch)).unwrap();
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert_eq!(
            after.removed_since(&before),
            vec!["task/ab-140 (origin refs/heads/task/ab-140)".to_string()]
        );
    }

    /// Deleting a branch writes its removal marker and prunes markers past
    /// their keep time. Removing a record alone writes none, and so does the
    /// delete of a branch that is already gone.
    #[tokio::test]
    async fn removal_markers_are_written_and_pruned() {
        let (t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        let marker = |b: &str| marker_file(&common, b);
        for b in ["task/old", "task/recent", "task/x", "task/record"] {
            write_job_record(&r, b, "origin", "refs/heads/main")
                .await
                .unwrap();
            git(t.path(), &["branch", b]);
        }
        let now = crate::jobfiles::now_ms();
        std::fs::write(marker("task/old"), "removed 1\n").unwrap();
        std::fs::write(marker("task/recent"), format!("removed {}\n", now - 1000)).unwrap();
        // A record removed with its branch left where it is writes no marker.
        forget_job_branch(&r, "task/record").await;
        assert!(!marker("task/record").exists());
        assert!(marker("task/old").exists());
        // Neither does a delete of a branch that is not there: it removes
        // nothing, and says nothing about whoever removed that branch.
        delete_job_branch(&r, "task/never").await.unwrap();
        assert!(!marker("task/never").exists());
        // The delete that does remove the branch, and with it the entries,
        // writes one, and prunes the marker past its keep time.
        delete_job_branch(&r, "task/x").await.unwrap();
        forget_job_branch(&r, "task/x").await;
        assert!(marker("task/x").is_file());
        assert!(marker("task/recent").is_file());
        assert!(!marker("task/old").exists());
        // A marker is not read as a record.
        assert!(!read_job_branches(&common).contains_key("task/x"));
    }

    /// The marker goes in before `git branch -D`, so no snapshot can catch the
    /// entries gone with no marker to explain it (AB-560). The hook runs at the
    /// open the marker write does: the branch is still there at that moment.
    #[tokio::test]
    async fn the_removal_marker_precedes_the_branch_delete() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-560", "refs/heads/task/ab-560");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        plant(t.path(), branch, "origin", merge);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(None));
        let wrote = seen.clone();
        let (root, b) = (t.path().to_path_buf(), branch.to_string());
        on_next_open(move || {
            let still_there = crate::hygiene::git_command(
                &root,
                &[
                    "show-ref",
                    "--verify",
                    "--quiet",
                    &format!("refs/heads/{b}"),
                ],
            )
            .status()
            .is_ok_and(|st| st.success());
            *wrote.lock().unwrap() = Some(still_there);
        });
        delete_job_branch(&r, branch).await.unwrap();
        assert_eq!(
            *seen.lock().unwrap(),
            Some(true),
            "the branch is still there when the marker is written"
        );
        forget_job_branch(&r, branch).await;
    }

    /// The marker is written again after `git branch -D` succeeds, so a job
    /// whose first snapshot fell between the first marker and the delete is
    /// covered too (AB-560).
    #[tokio::test]
    async fn the_removal_marker_is_updated_after_the_branch_delete() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-560-after", "refs/heads/task/ab-560-after");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        plant(t.path(), branch, "origin", merge);
        let common = common_dir(&r).await.unwrap();
        let marker_path = marker_file(&common, branch);
        let mut before = Snapshot::take(&r).await.unwrap();

        let first_ts = std::sync::Arc::new(std::sync::Mutex::new(None));
        let branch_gone_on_second = std::sync::Arc::new(std::sync::Mutex::new(None));
        let ts_slot = first_ts.clone();
        let gone_slot = branch_gone_on_second.clone();
        let (root, b, mp) = (
            t.path().to_path_buf(),
            branch.to_string(),
            marker_path.clone(),
        );
        on_next_open(move || {
            // The second open of the record directory is the post-delete marker
            // write. At that moment the branch is already gone and the file
            // holds the pre-delete timestamp; sleep so the second write gets a
            // strictly later millisecond.
            on_next_open(move || {
                let still_there = crate::hygiene::git_command(
                    &root,
                    &[
                        "show-ref",
                        "--verify",
                        "--quiet",
                        &format!("refs/heads/{b}"),
                    ],
                )
                .status()
                .is_ok_and(|st| st.success());
                *gone_slot.lock().unwrap() = Some(!still_there);
                let body = std::fs::read_to_string(&mp).unwrap();
                let ms: u64 = body
                    .trim()
                    .strip_prefix("removed ")
                    .unwrap()
                    .parse()
                    .unwrap();
                *ts_slot.lock().unwrap() = Some(ms);
                std::thread::sleep(std::time::Duration::from_millis(5));
            });
        });

        delete_job_branch(&r, branch).await.unwrap();
        assert_eq!(
            *branch_gone_on_second.lock().unwrap(),
            Some(true),
            "the second marker write runs after git branch -D deletes the branch"
        );
        let t1 = first_ts
            .lock()
            .unwrap()
            .expect("the post-delete marker write did not run");
        let t2: u64 = std::fs::read_to_string(&marker_path)
            .unwrap()
            .trim()
            .strip_prefix("removed ")
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            t2 > t1,
            "second marker ({t2}) must be later than first ({t1})"
        );

        // A job whose first snapshot fell strictly after the first marker (and
        // before the delete) is covered by the second marker.
        before.taken_ms = t1 + 1;
        let after = Snapshot::take(&r).await.unwrap();
        assert!(
            after.removed_since(&before).is_empty(),
            "post-delete marker should cover a job started after the first marker: {:?}",
            after.removed_since(&before)
        );
        forget_job_branch(&r, branch).await;
    }

    /// When two cleanups race and the second's `git branch -D` fails because
    /// the first already deleted the branch, the loser leaves the winner's
    /// marker in place (AB-560).
    #[tokio::test]
    async fn a_branch_delete_that_fails_after_another_cleanup_leaves_the_marker() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-560-race", "refs/heads/task/ab-560-race");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        plant(t.path(), branch, "origin", merge);
        let common = common_dir(&r).await.unwrap();
        let before = Snapshot::take(&r).await.unwrap();

        let rollback_opened = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let opened_flag = rollback_opened.clone();
        let (root, b) = (t.path().to_path_buf(), branch.to_string());
        on_next_open(move || {
            // Another cleanup deletes the branch before this one's `branch -D`
            // runs, so this one's `branch -D` fails with "branch not found".
            let st = crate::hygiene::git_command(&root, &["branch", "--quiet", "-D", &b])
                .status()
                .unwrap();
            assert!(st.success());
            // The rollback must not even open the record dir to unlink the
            // marker once it sees the branch is gone.
            on_next_open(move || {
                opened_flag.store(true, std::sync::atomic::Ordering::SeqCst);
            });
        });

        assert!(
            delete_job_branch(&r, branch).await.is_err(),
            "branch -D fails because the branch was already deleted"
        );
        assert!(
            !rollback_opened.load(std::sync::atomic::Ordering::SeqCst),
            "rollback must not remove the marker when the branch is already gone"
        );
        assert!(
            marker_file(&common, branch).is_file(),
            "the removal marker must remain when another cleanup deleted the branch"
        );
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(after.removed_since(&before).is_empty());
        forget_job_branch(&r, branch).await;
    }

    /// Cleanup A's `branch -D` fails on a ref lock and its rollback
    /// `branch_exists` sees the branch still there; cleanup B then deletes the
    /// branch and writes its own marker before A unlinks. A must leave B's
    /// marker alone so a third job does not report autobahn's own cleanup
    /// (AB-1108).
    #[tokio::test]
    async fn rollback_does_not_remove_another_cleanups_marker() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-1108-race", "refs/heads/task/ab-1108-race");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        plant(t.path(), branch, "origin", merge);
        let common = common_dir(&r).await.unwrap();
        let marker_path = marker_file(&common, branch);
        let lock_path = common.join("refs/heads").join(format!("{branch}.lock"));
        std::fs::write(&lock_path, "").unwrap();
        let before = Snapshot::take(&r).await.unwrap();

        let b_ms = std::sync::Arc::new(std::sync::Mutex::new(None));
        let b_ms_slot = b_ms.clone();
        let (root, b, common_b, mp, lp) = (
            t.path().to_path_buf(),
            branch.to_string(),
            common.clone(),
            marker_path.clone(),
            lock_path.clone(),
        );
        on_next_open(move || {
            // 1st open: cleanup A's pre-delete marker write. Install the hook
            // for the 2nd open: cleanup A's rollback, after its `branch -D`
            // fails on the ref lock and its `branch_exists` returns `Ok(true)`.
            on_next_open(move || {
                let a_body = std::fs::read_to_string(&mp).unwrap();
                let a_ms: u64 = a_body
                    .trim()
                    .strip_prefix("removed ")
                    .unwrap()
                    .parse()
                    .unwrap();
                std::fs::remove_file(&lp).unwrap();
                while crate::jobfiles::now_ms() <= a_ms {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
                // Cleanup B now deletes the branch and writes its marker.
                let _ = write_removal_marker(&common_b, &b, true);
                let st = crate::hygiene::git_command(&root, &["branch", "--quiet", "-D", &b])
                    .status()
                    .unwrap();
                assert!(st.success(), "cleanup B's git branch -D must succeed");
                let _ = write_removal_marker(&common_b, &b, false);
                let b_body = std::fs::read_to_string(&mp).unwrap();
                let ms: u64 = b_body
                    .trim()
                    .strip_prefix("removed ")
                    .unwrap()
                    .parse()
                    .unwrap();
                assert!(
                    ms > a_ms,
                    "cleanup B's marker ({ms}) must postdate A's ({a_ms})"
                );
                *b_ms_slot.lock().unwrap() = Some(ms);
            });
        });

        assert!(
            delete_job_branch(&r, branch).await.is_err(),
            "cleanup A's branch -D must fail on the ref lock"
        );
        let expected_b = b_ms
            .lock()
            .unwrap()
            .expect("cleanup B hook did not run during cleanup A's rollback");
        assert!(
            marker_path.is_file(),
            "cleanup A's rollback must not unlink cleanup B's marker"
        );
        let final_ms: u64 = std::fs::read_to_string(&marker_path)
            .unwrap()
            .trim()
            .strip_prefix("removed ")
            .unwrap()
            .parse()
            .unwrap();
        assert_eq!(final_ms, expected_b);

        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(
            after.removed_since(&before).is_empty(),
            "third job must not report autobahn's own cleanup: {:?}",
            after.removed_since(&before)
        );
        forget_job_branch(&r, branch).await;
    }

    /// A `git show-ref` failure other than "ref missing" (exit 1) is returned
    /// as an error rather than treated as "branch gone", so callers do not drop
    /// the record of a branch that still exists (AB-560).
    #[tokio::test]
    async fn delete_job_branch_errors_when_show_ref_fails() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-560-err", "refs/heads/task/ab-560-err");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        let common = common_dir(&r).await.unwrap();
        let config_path = common.join("config");
        let original = std::fs::read(&config_path).unwrap();
        // A syntax error in `.git/config` makes `git show-ref` exit 128.
        let mut broken = original.clone();
        broken.extend_from_slice(b"\n[broken\n");
        std::fs::write(&config_path, &broken).unwrap();

        let res = delete_job_branch(&r, branch).await;
        std::fs::write(&config_path, &original).unwrap();

        assert!(
            res.is_err(),
            "non-1 show-ref failure must return Err, not Ok(())"
        );
        assert!(
            !marker_file(&common, branch).exists(),
            "a failed show-ref writes no marker"
        );
        assert!(
            job_branch_file(&common, branch).is_file(),
            "the branch's record stays"
        );
        assert!(
            branch_exists(&r, branch).await.unwrap(),
            "the branch itself stays"
        );
        forget_job_branch(&r, branch).await;
    }

    /// A ref pointing at a missing object makes `git show-ref --verify --quiet`
    /// exit 128. `delete_job_branch` does not fall through to `git branch -D`
    /// (which would delete it): it returns `Err` and keeps the ref, its record,
    /// and no marker (AB-1108 item 3).
    #[tokio::test]
    async fn delete_job_branch_errors_when_ref_points_at_missing_object() {
        let (t, r) = repo().await;
        let (branch, merge) = (
            "task/ab-1108-missing-obj",
            "refs/heads/task/ab-1108-missing-obj",
        );
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        let common = common_dir(&r).await.unwrap();
        let ref_path = common.join("refs/heads").join(branch);
        std::fs::write(&ref_path, "0123456789012345678901234567890123456789\n").unwrap();

        let res = delete_job_branch(&r, branch).await;
        assert!(
            res.is_err(),
            "a ref pointing at a missing object must return Err, not fall through to branch -D"
        );
        assert!(
            !marker_file(&common, branch).exists(),
            "no removal marker is written when show-ref errors"
        );
        assert!(
            job_branch_file(&common, branch).is_file(),
            "the branch's record stays"
        );
        assert!(
            ref_path.is_file(),
            "the dangling ref itself must not be deleted by branch -D"
        );
        forget_job_branch(&r, branch).await;
    }

    /// The post-delete marker write does not require the record file to still
    /// exist, so a concurrent cleanup calling `forget_job_branch` after
    /// `git branch -D` cannot prevent the second timestamp update (AB-1108).
    #[tokio::test]
    async fn the_post_delete_marker_write_runs_after_record_is_forgotten() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-1108-second", "refs/heads/task/ab-1108-second");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        let common = common_dir(&r).await.unwrap();
        let marker_path = marker_file(&common, branch);
        let record_path = job_branch_file(&common, branch);

        let first_ts = std::sync::Arc::new(std::sync::Mutex::new(None));
        let ts_slot = first_ts.clone();
        let (mp, rp) = (marker_path.clone(), record_path.clone());
        on_next_open(move || {
            // 2nd open: post-delete marker write. Remove the record file before
            // `write_removal_marker` checks it, simulating a racing cleanup's
            // `forget_job_branch`.
            on_next_open(move || {
                let t1 = parse_removal_marker(&std::fs::read_to_string(&mp).unwrap()).unwrap();
                *ts_slot.lock().unwrap() = Some(t1);
                std::fs::remove_file(&rp).unwrap();
                while crate::jobfiles::now_ms() <= t1 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            });
        });

        delete_job_branch(&r, branch).await.unwrap();
        let t1 = first_ts
            .lock()
            .unwrap()
            .expect("post-delete marker write did not run");
        let t2 = parse_removal_marker(&std::fs::read_to_string(&marker_path).unwrap()).unwrap();
        assert!(
            t2 > t1,
            "post-delete marker ({t2}) must still be updated after record removal (was {t1})"
        );
    }

    /// When `branch -D` fails and rollback's `branch_exists` returns `Err`
    /// (branch state unknown), rollback must leave the removal marker in place
    /// (AB-1108).
    #[tokio::test]
    async fn rollback_leaves_marker_when_branch_state_is_unknown() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-1108-unknown", "refs/heads/task/ab-1108-unknown");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        let common = common_dir(&r).await.unwrap();
        let config_path = common.join("config");
        let original = std::fs::read(&config_path).unwrap();
        let mut broken = original.clone();
        broken.extend_from_slice(b"\n[broken\n");

        let cfg = config_path.clone();
        on_next_open(move || {
            // Corrupt `.git/config` during the pre-delete marker write so
            // `branch -D` fails and rollback's `branch_exists` exits 128 (`Err`).
            std::fs::write(&cfg, &broken).unwrap();
        });

        let res = delete_job_branch(&r, branch).await;
        std::fs::write(&config_path, &original).unwrap();

        assert!(res.is_err(), "branch -D must fail on broken config");
        assert!(
            marker_file(&common, branch).is_file(),
            "rollback must not remove the marker when branch_exists returns Err"
        );
        forget_job_branch(&r, branch).await;
    }

    /// Deleting an existing branch that has no record file writes no removal
    /// marker, even when the record directory already exists (AB-1108).
    #[tokio::test]
    async fn delete_job_branch_writes_no_marker_without_a_record() {
        let (t, r) = repo().await;
        // Create the record directory via another branch's record so
        // `open_job_branch_dir(common, false)` succeeds.
        write_job_record(&r, "task/other", "origin", "refs/heads/task/other")
            .await
            .unwrap();
        let branch = "task/ab-1108-norecord";
        git(t.path(), &["branch", branch]);
        let common = common_dir(&r).await.unwrap();

        delete_job_branch(&r, branch).await.unwrap();
        assert!(
            !branch_exists(&r, branch).await.unwrap(),
            "the branch itself is deleted"
        );
        assert!(
            !marker_file(&common, branch).exists(),
            "no removal marker may be written for a branch with no record"
        );
        forget_job_branch(&r, "task/other").await;
    }

    /// A worker deletes another job's branch by hand, and that job's cleanup
    /// runs afterwards, as the sweep does it: `remove_worktree_parts` and then
    /// `forget_job_branch`. The cleanup finds no branch to delete, so it
    /// removes nothing and writes no marker, and a job running through all of
    /// it reports the removal (AB-560).
    #[tokio::test]
    async fn a_cleanup_that_deletes_no_branch_leaves_no_marker() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-556", "refs/heads/task/ab-556");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        // Its worktree, on another branch than the job's, as one whose worker
        // switched is: that is what lets a worker delete the job's branch.
        let worktree = t.path().join("wt");
        git(
            t.path(),
            &[
                "worktree",
                "add",
                "--detach",
                &worktree.to_string_lossy(),
                branch,
            ],
        );
        plant(t.path(), branch, "origin", merge);
        let before = Snapshot::take(&r).await.unwrap();
        git(t.path(), &["branch", "-D", branch]);
        crate::dispatch::remove_worktree_parts(&r, &worktree, branch)
            .await
            .unwrap();
        forget_job_branch(&r, branch).await;
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert_eq!(
            after.removed_since(&before),
            vec![format!("{branch} (origin {merge})")],
            "a cleanup that deleted nothing does not hide the worker's removal"
        );
    }

    /// A `git branch -D` that fails leaves no marker behind: the branch, its
    /// entries and its record are all still there, and a marker would keep a
    /// later removal of them off a running job's informational line.
    #[tokio::test]
    async fn a_failed_branch_delete_leaves_no_marker() {
        let (t, r) = repo().await;
        let (branch, merge) = ("task/ab-556", "refs/heads/task/ab-556");
        write_job_record(&r, branch, "origin", merge).await.unwrap();
        git(t.path(), &["branch", branch]);
        // Checked out in a worktree, which is what makes `branch -D` refuse it.
        let worktree = t.path().join("wt");
        git(
            t.path(),
            &["worktree", "add", &worktree.to_string_lossy(), branch],
        );
        plant(t.path(), branch, "origin", merge);
        let before = Snapshot::take(&r).await.unwrap();
        assert!(delete_job_branch(&r, branch).await.is_err());
        let common = common_dir(&r).await.unwrap();
        assert!(
            !marker_file(&common, branch).exists(),
            "a delete that failed leaves no marker"
        );
        assert!(has_job_branch_record(&r, branch).await);
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(after.removed_since(&before).is_empty());
        // And the branch's removal by hand is still reported afterwards.
        git(
            t.path(),
            &["worktree", "remove", "--force", &worktree.to_string_lossy()],
        );
        git(t.path(), &["branch", "-D", branch]);
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(
            after.removed_since(&before),
            vec![format!("{branch} (origin {merge})")]
        );
    }

    /// This process's own branches are silent and get no informational line.
    #[tokio::test]
    async fn this_processs_branch_is_silent() {
        let (t, r) = repo().await;
        let before = Snapshot::take(&r).await.unwrap();
        register_job_branch(&r, "task/mine", "origin", "refs/heads/task/mine")
            .await
            .unwrap();
        plant(t.path(), "task/mine", "origin", "refs/heads/task/mine");
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(after.record_only_since(&before).is_empty());
        forget_job_branch(&r, "task/mine").await;
    }

    /// A key present before and after with another value, or removed, is a
    /// change whatever the records say.
    #[tokio::test]
    async fn a_kept_branchs_rewrite_or_removal_is_reported() {
        let (t, r) = repo().await;
        git(
            t.path(),
            &["remote", "add", "upstream", "https://example.invalid/y"],
        );
        write_job_record(&r, "task/web-1", "origin", "refs/heads/task/web-1")
            .await
            .unwrap();
        plant(t.path(), "task/web-1", "origin", "refs/heads/task/web-1");
        let before = Snapshot::take(&r).await.unwrap();
        // Record and config rewritten together to a configured remote.
        write_job_record(&r, "task/web-1", "upstream", "refs/heads/task/web-1")
            .await
            .unwrap();
        plant(t.path(), "task/web-1", "upstream", "refs/heads/task/web-1");
        assert_eq!(
            Snapshot::take(&r).await.unwrap().changes_since(&before),
            vec!["config: changed".to_string()]
        );
        // Restored: no change.
        write_job_record(&r, "task/web-1", "origin", "refs/heads/task/web-1")
            .await
            .unwrap();
        plant(t.path(), "task/web-1", "origin", "refs/heads/task/web-1");
        assert!(
            Snapshot::take(&r)
                .await
                .unwrap()
                .changes_since(&before)
                .is_empty()
        );
        // One key removed: a change.
        git(t.path(), &["config", "--unset", "branch.task/web-1.merge"]);
        assert_eq!(
            Snapshot::take(&r).await.unwrap().changes_since(&before),
            vec!["config: changed".to_string()]
        );
        forget_job_branch(&r, "task/web-1").await;
    }

    /// Another job's entries, branch and record removed as its own cleanup
    /// does it, through [`delete_job_branch`] and [`forget_job_branch`], are
    /// silent. A removal with no marker is the informational line; a key or the
    /// branch left is a change.
    #[tokio::test]
    async fn a_cleaned_up_job_is_silent_and_a_half_cleaned_one_is_informational() {
        let (t, r) = repo().await;
        let setup = |name: &str| {
            git(t.path(), &["branch", name]);
            plant(t.path(), name, "origin", &format!("refs/heads/{name}"));
        };
        let remove_config = |name: &str| {
            git(
                t.path(),
                &["config", "--remove-section", &format!("branch.{name}")],
            );
        };
        for name in ["task/a", "task/b", "task/c", "task/d"] {
            write_job_record(&r, name, "origin", &format!("refs/heads/{name}"))
                .await
                .unwrap();
            setup(name);
        }
        let before = Snapshot::take(&r).await.unwrap();
        // a: everything removed, the branch first with its marker and the
        // record last, as the job's cleanup does.
        remove_config("task/a");
        delete_job_branch(&r, "task/a").await.unwrap();
        forget_job_branch(&r, "task/a").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(
            after.removed_since(&before).is_empty(),
            "a job's own cleanup is not a change to report: {:?}",
            after.removed_since(&before)
        );
        // b: config removed, record and branch kept.
        remove_config("task/b");
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), vec!["config: changed"]);
        plant(t.path(), "task/b", "origin", "refs/heads/task/b");
        // c: config and record removed, the branch kept.
        remove_config("task/c");
        forget_job_branch(&r, "task/c").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), vec!["config: changed"]);
        assert!(
            !after
                .removed_since(&before)
                .iter()
                .any(|l| l.contains("task/c"))
        );
        write_job_record(&r, "task/c", "origin", "refs/heads/task/c")
            .await
            .unwrap();
        plant(t.path(), "task/c", "origin", "refs/heads/task/c");
        // d: config and branch removed by hand, the record kept and no marker:
        // a worker deleted the branch, so informational.
        remove_config("task/d");
        git(t.path(), &["branch", "-D", "task/d"]);
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(
            after
                .removed_since(&before)
                .iter()
                .any(|l| l.contains("task/d"))
        );
        assert!(report_removed(&after.removed_since(&before)).contains("task/d"));
        // d: one key removed, the other kept, with the record and the branch gone.
        plant(t.path(), "task/d", "origin", "refs/heads/task/d");
        git(t.path(), &["config", "--unset", "branch.task/d.merge"]);
        forget_job_branch(&r, "task/d").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), vec!["config: changed"]);
        for name in ["task/b", "task/c"] {
            forget_job_branch(&r, name).await;
        }
    }

    /// A branch with one record-only key and one key that differs from the
    /// record is not a complete removal when all of it goes: the differing
    /// key was not another job's recorded entry.
    #[tokio::test]
    async fn removing_a_branch_with_a_compared_key_is_a_change() {
        let (t, r) = repo().await;
        write_job_record(&r, "task/e", "origin", "refs/heads/task/e")
            .await
            .unwrap();
        git(t.path(), &["config", "branch.task/e.remote", "origin"]);
        git(
            t.path(),
            &["config", "branch.task/e.merge", "refs/heads/other"],
        );
        let before = Snapshot::take(&r).await.unwrap();
        git(t.path(), &["config", "--remove-section", "branch.task/e"]);
        forget_job_branch(&r, "task/e").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), vec!["config: changed"]);
        assert!(after.removed_since(&before).is_empty());
    }

    /// A record that is not a regular file is skipped even when reading it
    /// returns data: a FIFO that already holds the two lines.
    #[tokio::test]
    async fn a_fifo_holding_the_record_text_is_skipped() {
        use std::io::Write;
        let (_t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        let dir = common.join(JOB_BRANCH_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let hex: String = "task/fifo".bytes().map(|c| format!("{c:02x}")).collect();
        let fifo = dir.join(hex);
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        // A reader holds the pipe, the writer fills it and closes, so a
        // later reader gets the two lines and then end of file.
        use std::os::unix::fs::OpenOptionsExt;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(&fifo)
            .unwrap();
        let mut w = std::fs::OpenOptions::new().write(true).open(&fifo).unwrap();
        w.write_all(b"origin\nrefs/heads/task/fifo\n").unwrap();
        drop(w);
        assert!(!read_job_branches(&common).contains_key("task/fifo"));
        drop(held);
    }

    /// An upstream appearing for a branch that already existed with no record
    /// is a change: dispatch writes the record before it creates the branch,
    /// and writes upstreams only for branches it has just created.
    #[tokio::test]
    async fn a_record_for_a_branch_that_existed_is_a_change() {
        let (t, r) = repo().await;
        git(t.path(), &["branch", "feature-x"]);
        let before = Snapshot::take(&r).await.unwrap();
        write_job_record(&r, "feature-x", "origin", "refs/heads/feature-x")
            .await
            .unwrap();
        plant(t.path(), "feature-x", "origin", "refs/heads/feature-x");
        let after = Snapshot::take(&r).await.unwrap();
        assert_eq!(after.changes_since(&before), vec!["config: changed"]);
        assert!(after.record_only_since(&before).is_empty());
        forget_job_branch(&r, "feature-x").await;
    }

    /// Another job's supervisor writes its record, creates its branch and
    /// sets its upstream in that order, so each state a snapshot can fall
    /// between is informational: the record alone, the record and the
    /// branch, or all three. Before the record was written first, a
    /// snapshot could see the branch with no record (AB-92).
    #[tokio::test]
    async fn a_job_branch_created_with_its_record_is_informational() {
        let (t, r) = repo().await;
        let other = Repo::open(t.path()).await.unwrap();
        let start = Snapshot::take(&r).await.unwrap();
        write_job_record(&other, "task/ab-77", "origin", "refs/heads/task/ab-77")
            .await
            .unwrap();
        let recorded = Snapshot::take(&r).await.unwrap();
        git(t.path(), &["branch", "task/ab-77"]);
        let branched = Snapshot::take(&r).await.unwrap();
        plant(t.path(), "task/ab-77", "origin", "refs/heads/task/ab-77");
        let after = Snapshot::take(&r).await.unwrap();
        let line = vec!["task/ab-77 -> origin refs/heads/task/ab-77".to_string()];
        for before in [&start, &recorded, &branched] {
            assert!(after.changes_since(before).is_empty());
            assert_eq!(after.record_only_since(before), line);
        }
        forget_job_branch(&other, "task/ab-77").await;
    }

    /// Job B sets and later removes its upstream while job A runs, in the
    /// order B's supervisor and cleanup use. A gets no config change at any
    /// point. A hooks path or remote URL change in the same window still
    /// warns.
    #[tokio::test]
    async fn another_jobs_upstream_set_and_removed_during_a_job_is_not_a_change() {
        let (t, r) = repo().await;
        let other = Repo::open(t.path()).await.unwrap();
        let before = Snapshot::take(&r).await.unwrap();
        write_job_record(&other, "task/ab-77", "origin", "refs/heads/task/ab-77")
            .await
            .unwrap();
        git(t.path(), &["branch", "task/ab-77"]);
        plant(t.path(), "task/ab-77", "origin", "refs/heads/task/ab-77");
        let mid = Snapshot::take(&r).await.unwrap();
        assert!(mid.changes_since(&before).is_empty());
        // `branch -D` removes the branch and its config section; the record
        // goes after.
        git(t.path(), &["branch", "-D", "task/ab-77"]);
        let cleaning = Snapshot::take(&r).await.unwrap();
        assert!(cleaning.changes_since(&before).is_empty());
        assert!(cleaning.changes_since(&mid).is_empty());
        forget_job_branch(&other, "task/ab-77").await;
        let after = Snapshot::take(&r).await.unwrap();
        assert!(after.changes_since(&before).is_empty());
        assert!(after.changes_since(&mid).is_empty());
        for (k, v) in [
            ("core.hooksPath", "/tmp/evil-hooks"),
            ("remote.origin.url", "https://example.invalid/other"),
        ] {
            let b = Snapshot::take(&r).await.unwrap();
            git(t.path(), &["config", k, v]);
            // A hooks path also changes the hooks directory compared.
            assert!(
                Snapshot::take(&r)
                    .await
                    .unwrap()
                    .changes_since(&b)
                    .contains(&"config: changed".to_string()),
                "{k}"
            );
        }
    }

    /// A half-present pair is labelled.
    #[test]
    fn a_half_present_pair_is_labelled() {
        assert_eq!(pair(Some("o"), Some("m")), "o m");
        assert_eq!(pair(Some("o"), None), "remote o, merge not set");
        assert_eq!(pair(None, Some("m")), "merge m, remote not set");
    }

    /// A FIFO or a symlink where a record belongs is skipped, and reading
    /// does not block or follow the link.
    #[tokio::test]
    async fn a_fifo_or_symlink_record_is_skipped() {
        let (t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        write_job_record(&r, "task/ok", "origin", "refs/heads/task/ok")
            .await
            .unwrap();
        let hex = |b: &str| -> String { b.bytes().map(|c| format!("{c:02x}")).collect() };
        let dir = common.join(JOB_BRANCH_DIR);
        let fifo = dir.join(hex("task/fifo"));
        let st = std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap();
        assert!(st.success());
        let outside = t.path().join("outside");
        std::fs::write(&outside, "origin\nrefs/heads/task/link\n").unwrap();
        std::os::unix::fs::symlink(&outside, dir.join(hex("task/link"))).unwrap();
        let big = dir.join(hex("task/big"));
        std::fs::write(&big, format!("origin\n{}\n", "x".repeat(4096))).unwrap();
        let got = read_job_branches(&common);
        assert!(got.contains_key("task/ok"));
        assert!(!got.contains_key("task/fifo"));
        assert!(!got.contains_key("task/link"));
        // Read up to 1 KiB: the merge line is cut, not the file refused.
        assert!(got.get("task/big").is_none_or(|r| r.merge.len() <= 1024));
        forget_job_branch(&r, "task/ok").await;
    }

    thread_local! {
        static AFTER_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::RefCell::new(None) };
    }

    /// Run `f` once, just after this thread next opens the record directory.
    fn on_next_open(f: impl FnOnce() + 'static) {
        AFTER_OPEN.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    pub(super) fn after_open() {
        if let Some(f) = AFTER_OPEN.with(|h| h.borrow_mut().take()) {
            f();
        }
    }

    /// The record directory swapped for a symlink after it was opened is not
    /// written or removed through: names are resolved in the opened directory.
    #[tokio::test]
    async fn a_record_dir_swapped_after_the_open_is_not_followed() {
        let (t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        let dir = common.join(JOB_BRANCH_DIR);
        let file = job_branch_name("task/s");
        let elsewhere = t.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        let swap = |moved: &str| {
            let (dir, moved) = (dir.clone(), t.path().join(moved));
            let elsewhere = elsewhere.clone();
            move || {
                std::fs::rename(&dir, &moved).unwrap();
                std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
            }
        };

        on_next_open(swap("first"));
        write_job_record(&r, "task/s", "origin", "refs/heads/task/s")
            .await
            .unwrap();
        assert_eq!(elsewhere.read_dir().unwrap().count(), 0);
        assert!(t.path().join("first").join(&file).is_file());

        std::fs::remove_file(&dir).unwrap();
        std::fs::rename(t.path().join("first"), &dir).unwrap();
        std::fs::write(elsewhere.join(&file), "keep").unwrap();
        on_next_open(swap("second"));
        forget_job_branch(&r, "task/s").await;
        assert_eq!(
            std::fs::read_to_string(elsewhere.join(&file)).unwrap(),
            "keep"
        );
        assert!(!t.path().join("second").join(&file).exists());
    }

    /// A FIFO at the temporary name is refused without blocking.
    #[tokio::test]
    async fn a_fifo_at_the_temporary_name_does_not_block_the_write() {
        let (_t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        std::fs::create_dir_all(common.join(JOB_BRANCH_DIR)).unwrap();
        let tmp = job_branch_file(&common, "task/f").with_extension("tmp");
        let st = std::process::Command::new("mkfifo")
            .arg(&tmp)
            .status()
            .unwrap();
        assert!(st.success());
        assert!(
            write_job_record(&r, "task/f", "origin", "refs/heads/task/f")
                .await
                .is_err()
        );
    }

    /// A symlink at the temporary name or in place of the record directory is
    /// not written through.
    #[tokio::test]
    async fn a_record_is_not_written_through_a_link() {
        let (t, r) = repo().await;
        let common = common_dir(&r).await.unwrap();
        let dir = common.join(JOB_BRANCH_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let victim = t.path().join("victim");
        std::fs::write(&victim, "keep").unwrap();
        std::os::unix::fs::symlink(
            &victim,
            job_branch_file(&common, "task/l").with_extension("tmp"),
        )
        .unwrap();
        assert!(
            write_job_record(&r, "task/l", "origin", "refs/heads/task/l")
                .await
                .is_err()
        );
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "keep");
        std::fs::remove_dir_all(&dir).unwrap();
        let elsewhere = t.path().join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &dir).unwrap();
        assert!(
            write_job_record(&r, "task/m", "origin", "refs/heads/task/m")
                .await
                .is_err()
        );
        assert_eq!(elsewhere.read_dir().unwrap().count(), 0);
        // Nor is a record read from, or removed from, the linked directory.
        let planted = elsewhere.join(job_branch_name("task/m"));
        std::fs::write(&planted, "origin\nrefs/heads/task/m\n").unwrap();
        assert!(!read_job_branches(&common).contains_key("task/m"));
        assert!(!has_job_branch_record(&r, "task/m").await);
        forget_job_branch(&r, "task/m").await;
        assert!(planted.is_file());
    }

    /// A job id suffix is exactly what dispatch generates.
    #[test]
    fn only_dispatchs_job_id_is_a_suffix() {
        let m = "refs/heads/task/a";
        for (b, ok) in [
            ("task/a", true),
            ("task/a-6b0e027f-11392-0", true),
            ("task/a-6b0e027f-11392", false),
            ("task/a-6b0e027f-11392-0-1", false),
            ("task/a-x", false),
            ("task/a-6B0E-1-0", false),
            ("task/a--1-0", false),
            ("task/a-6b0e-p-0", false),
            ("task/a-6b0e-1-", false),
            ("task/a-", false),
        ] {
            assert_eq!(branch_matches_merge(b, m), ok, "{b}");
        }
    }

    /// Two repositories in one process do not share exemptions: a branch this
    /// process created in one is not silent in the other.
    #[tokio::test]
    async fn two_repositories_do_not_cross_exempt() {
        let (t1, r1) = repo().await;
        let (t2, r2) = repo().await;
        register_job_branch(&r1, "task/shared", "origin", "refs/heads/task/shared")
            .await
            .unwrap();
        let before = Snapshot::take(&r2).await.unwrap();
        plant(t2.path(), "task/shared", "origin", "refs/heads/task/shared");
        let after = Snapshot::take(&r2).await.unwrap();
        assert_eq!(
            after.changes_since(&before),
            vec!["config: changed".to_string()]
        );
        forget_job_branch(&r1, "task/shared").await;
        drop(t1);
    }

    /// Run `f` on its own thread and runtime and fail if it does not finish
    /// in 10 s. A blocking open inside `#[tokio::test]` would stall the
    /// runtime and a `tokio::time::timeout` would never fire.
    fn bounded<T: Send + 'static>(f: impl std::future::Future<Output = T> + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let _ = tx.send(rt.block_on(f));
        });
        match rx.recv_timeout(std::time::Duration::from_secs(10)) {
            Ok(v) => v,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the test body panicked (see its message above)")
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                panic!("did not finish in 10 s (blocked on a FIFO?)")
            }
        }
    }

    fn mkfifo(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let st = std::process::Command::new("mkfifo")
            .arg(path)
            .status()
            .unwrap();
        assert!(st.success());
    }

    /// `Snapshot::take` does not block when a watched file is replaced by a
    /// FIFO. The file is left out of `entries` (so `changes_since` reports it
    /// removed when it was a file before) and a warning names it.
    async fn fifo_case(name: &'static str) {
        let (t, r) = repo().await;
        let info = t.path().join(".git/info");
        std::fs::create_dir_all(&info).unwrap();
        std::fs::write(info.join(name), "# regular\n").unwrap();
        let before = Snapshot::take(&r).await.unwrap();
        mkfifo(&info.join(name));
        let after = Snapshot::take(&r).await.unwrap();
        let key = format!("info/{name}");
        assert!(
            after
                .changes_since(&before)
                .iter()
                .any(|l| l.contains(&key)),
            "expected {key} in changes, got {:?}",
            after.changes_since(&before)
        );
        assert!(
            after
                .warnings
                .iter()
                .any(|w| w.contains(&key) && w.contains("FIFO")),
            "expected FIFO warning, got {:?}",
            after.warnings
        );
        drop(t);
    }

    #[test]
    fn a_fifo_at_info_exclude_does_not_block() {
        bounded(fifo_case("exclude"));
    }

    #[test]
    fn a_fifo_at_info_attributes_does_not_block() {
        bounded(fifo_case("attributes"));
    }

    /// A symlink to a regular file is followed: its content is compared and
    /// there is no warning.
    #[test]
    fn a_symlink_to_a_regular_file_is_read_and_compared() {
        bounded(async {
            let (t, r) = repo().await;
            let info = t.path().join(".git/info");
            std::fs::create_dir_all(&info).unwrap();
            let target = t.path().join("dotfiles-exclude");
            std::fs::write(&target, "a\n").unwrap();
            let _ = std::fs::remove_file(info.join("exclude"));
            std::os::unix::fs::symlink(&target, info.join("exclude")).unwrap();
            let before = Snapshot::take(&r).await.unwrap();
            assert!(before.warnings.is_empty(), "{:?}", before.warnings);
            std::fs::write(&target, "b\n").unwrap();
            let after = Snapshot::take(&r).await.unwrap();
            assert!(after.warnings.is_empty(), "{:?}", after.warnings);
            assert!(
                after
                    .changes_since(&before)
                    .iter()
                    .any(|l| l.contains("info/exclude")),
                "{:?}",
                after.changes_since(&before)
            );
            drop(t);
        });
    }

    /// A symlink to a FIFO gives a warning and does not block.
    #[test]
    fn a_symlink_to_a_fifo_warns_and_does_not_block() {
        bounded(async {
            let (t, r) = repo().await;
            let info = t.path().join(".git/info");
            std::fs::create_dir_all(&info).unwrap();
            let target = t.path().join("fifo");
            mkfifo(&target);
            let _ = std::fs::remove_file(info.join("exclude"));
            std::os::unix::fs::symlink(&target, info.join("exclude")).unwrap();
            let after = Snapshot::take(&r).await.unwrap();
            assert!(
                after
                    .warnings
                    .iter()
                    .any(|w| w.contains("info/exclude") && w.contains("FIFO")),
                "{:?}",
                after.warnings
            );
            assert!(blocking_watched_file(&r).await.unwrap().is_some());
            drop(t);
        });
    }

    /// A file that cannot be read (mode 000) or a directory is a warning and
    /// is not compared, and it does not count as blocking: git does not block
    /// on it.
    #[test]
    fn an_unreadable_file_or_a_directory_warns_and_is_not_blocking() {
        use std::os::unix::fs::PermissionsExt;
        if unsafe { libc::geteuid() } == 0 {
            return;
        }
        bounded(async {
            let (t, r) = repo().await;
            let info = t.path().join(".git/info");
            std::fs::create_dir_all(&info).unwrap();
            let ex = info.join("exclude");
            std::fs::write(&ex, "x\n").unwrap();
            std::fs::set_permissions(&ex, std::fs::Permissions::from_mode(0o000)).unwrap();
            std::fs::create_dir_all(info.join("attributes")).unwrap();
            let after = Snapshot::take(&r).await.unwrap();
            assert_eq!(after.warnings.len(), 2, "{:?}", after.warnings);
            assert!(!after.entries.contains_key("info/exclude"));
            assert_eq!(blocking_watched_file(&r).await.unwrap(), None);
            std::fs::set_permissions(&ex, std::fs::Permissions::from_mode(0o644)).unwrap();
            drop(t);
        });
    }

    /// A FIFO at either watched file blocks; a regular or absent file does
    /// not.
    #[test]
    fn a_fifo_is_blocking_and_a_regular_file_is_not() {
        bounded(async {
            let (t, r) = repo().await;
            let info = t.path().join(".git/info");
            std::fs::create_dir_all(&info).unwrap();
            assert_eq!(blocking_watched_file(&r).await.unwrap(), None);
            std::fs::write(info.join("exclude"), "x\n").unwrap();
            assert_eq!(blocking_watched_file(&r).await.unwrap(), None);
            mkfifo(&info.join("attributes"));
            let m = blocking_watched_file(&r).await.unwrap().unwrap();
            assert!(m.contains("info/attributes") && m.contains("FIFO"), "{m}");
            drop(t);
        });
    }
}
