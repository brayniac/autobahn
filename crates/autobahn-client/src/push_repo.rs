//! The bundle push of a sandboxed job on Linux (AB-2517; AB doc
//! `design/worker-isolation-linux`, section 4, "The push").
//!
//! Landlock cannot re-deny a file inside a tree it allows writes to, so a
//! sandboxed Linux worker can rewrite its clone's `.git/config`
//! (`core.sshCommand`, `url.<x>.insteadOf`, `credential.helper`, remote
//! URLs) and hooks. A push from that clone outside the sandbox would run
//! them with the user's credentials. Instead, no git command outside the
//! sandbox reads the clone's config, hooks, refs or loose objects:
//!
//! 1. Before the worker starts, the supervisor makes a bare repository of
//!    its own, `supervisors/<id>/push.git` ([`create`]), whose objects
//!    alternate on the shared repository's and whose config it writes from
//!    the push target it read then: the remote's URLs, the transport the
//!    repository's own config set, and `core.hooksPath=/dev/null`.
//! 2. After the supervisor's commit, git in the clone (under the job's
//!    sandbox) writes the new commits as a bundle ([`BundlePush::load`]).
//! 3. Outside, the bundle is opened without following symlinks, as a
//!    regular file, with a size cap, and copied into the supervisor's
//!    directory. `git bundle unbundle` of the copy into the bare repository
//!    runs `index-pack`, which computes every object's hash, so a corrupt
//!    bundle is refused; `git fetch` from the copy then checks the tip is
//!    connected and names it. The push, its checks and `ls-remote` then run
//!    in the bare repository.
//!
//! macOS keeps pushing from the clone, whose config and hooks the Seatbelt
//! profile write-denies (design open question 6).

use std::io::{Read, Write};
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::git::{PushTarget, Repo};

/// The bare repository's name in the job's supervisor directory.
pub const PUSH_REPO: &str = "push.git";

/// The directory in the job directory where the supervisor's git under
/// the job's sandbox writes: the bundle, and the attempt diff's index copy.
/// On Linux it is one of the job's write trees (AB-2518): Landlock grants
/// nothing on the job directory itself, so git there could not create a
/// file. The worker can write it too; what the supervisor reads from it is
/// checked as the worker's.
pub const OUT_DIR: &str = "out";

/// The bundle's name in [`OUT_DIR`], where git under the sandbox writes it.
pub const BUNDLE_FILE: &str = "out.bundle";

/// The copy of the bundle in the supervisor directory, which the fetch
/// reads: the worker cannot change it between the checks and the fetch.
pub const BUNDLE_COPY: &str = "push.bundle";

/// The largest bundle the supervisor copies: 4 GiB. A job's new commits are
/// far smaller; the cap bounds the copy of a file the worker can grow.
pub const MAX_BUNDLE_BYTES: u64 = 4 << 30;

/// The ref the bundle's tip is fetched into in the bare repository.
const TIP_REF: &str = "refs/job/tip";

/// The ref that names the tip in the job's tree while the bundle is made.
/// Per worktree, so two jobs in linked worktrees of one repository (a test
/// of an unsandboxed job) do not share it.
const JOB_TIP_REF: &str = "refs/worktree/autobahn-push";

/// Where a job's bundle push reads and writes.
#[derive(Debug, Clone)]
pub struct BundlePush {
    /// `<job dir>/out/out.bundle`, written by git under the sandbox.
    pub bundle: PathBuf,
    /// `supervisors/<id>/push.bundle`.
    pub copy: PathBuf,
    /// `supervisors/<id>/push.git`.
    pub bare: PathBuf,
    /// The shared repository's top directory, whose remote-tracking refs
    /// the history check leaves out ([`crate::dispatch::commits_with_handoff`]).
    pub shared: PathBuf,
    /// Debug builds only: replace the bundle after git writes it, as a
    /// worker racing the supervisor could (`symlink`, `fifo`, `corrupt`).
    pub tamper: Option<String>,
}

impl BundlePush {
    /// The paths for job directory `job_dir`, supervisor directory `ctl`
    /// and shared repository `shared`.
    pub fn new(job_dir: &Path, ctl: &Path, shared: &Path) -> Self {
        // Absolute, since git runs with `GIT_DIR` set to the bare
        // repository and `-C` there.
        let abs = |p: PathBuf| std::path::absolute(&p).unwrap_or(p);
        Self {
            bundle: abs(job_dir.join(OUT_DIR).join(BUNDLE_FILE)),
            copy: abs(ctl.join(BUNDLE_COPY)),
            bare: abs(ctl.join(PUSH_REPO)),
            shared: shared.to_path_buf(),
            tamper: None,
        }
    }

    /// Remove the bundle, its copy and the bare repository at the job's
    /// end; the work is on the remote, or in the job's tree, which gc
    /// keeps while it holds unpushed commits. Returns a warning for each
    /// part that could not be removed.
    pub fn cleanup(&self) -> Vec<String> {
        let mut notes = Vec::new();
        for p in [&self.bundle, &self.copy] {
            if let Err(e) = remove_stale(p) {
                notes.push(format!("{e:#}"));
            }
        }
        if std::fs::symlink_metadata(&self.bare).is_ok()
            && let Err(e) = std::fs::remove_dir_all(&self.bare)
        {
            notes.push(format!(
                "could not remove the job's push repository {}: {e}",
                self.bare.display()
            ));
        }
        notes
    }

    /// The bare repository, which [`create`] made.
    pub async fn repo(&self) -> Result<Repo> {
        if !self.bare.join("config").is_file() {
            bail!(
                "the job's push repository {} is missing; not pushing from the job's own \
                 repository",
                self.bare.display()
            );
        }
        Repo::open_bare(&self.bare).await
    }

    /// Take `tip`, the commit the supervisor made in the job's tree, out of
    /// `job` (the job's tree, opened under its sandbox) and into the bare
    /// repository, and return that repository for the push. `base` is the
    /// commit the job started from (empty if unknown), and `remote` the
    /// push target's remote.
    ///
    /// When `tip` is `base` or one of its ancestors, every object is in the
    /// shared repository already and no bundle is made. Otherwise the
    /// bundle holds `tip` less what `base` reaches; the fetch refuses it if
    /// an object's hash does not match, a prerequisite is missing, or the
    /// file is not a regular file under [`MAX_BUNDLE_BYTES`].
    pub async fn load(&self, job: &Repo, tip: &str, base: &str, remote: &str) -> Result<Repo> {
        let bare = self.repo().await?;
        // A ref left by an earlier try (a recovery) is not taken for this
        // one's.
        let _ = bare.git(&["update-ref", "-d", TIP_REF]).await;
        let have = !base.is_empty() && bare.commit_precedes(tip, base).await.unwrap_or(false);
        if have {
            bare.git(&["update-ref", TIP_REF, tip]).await?;
        } else {
            self.fetch_bundle(job, &bare, tip, base).await?;
        }
        let got = bare
            .git(&["rev-parse", "--verify", &format!("{TIP_REF}^{{commit}}")])
            .await
            .context("the bundle's tip is not a commit")?;
        if got != tip {
            bail!("the bundle's branch is at {got}, not at {tip}, the commit made; not pushing");
        }
        if !remote.is_empty() {
            copy_remote_refs(&self.shared, &bare, remote).await?;
        }
        Ok(bare)
    }

    async fn fetch_bundle(&self, job: &Repo, bare: &Repo, tip: &str, base: &str) -> Result<()> {
        remove_stale(&self.bundle)?;
        remove_stale(&self.copy)?;
        // Dispatch makes it for a sandboxed job; a test's job may lack it.
        if let Some(dir) = self.bundle.parent()
            && std::fs::symlink_metadata(dir).is_err()
        {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        let bundle = self.bundle.to_str().context("bundle path is not UTF-8")?;
        // The bundle's one ref names the tip; the commit is the one made,
        // not whatever the branch is at when git reads it.
        job.git(&["update-ref", JOB_TIP_REF, tip])
            .await
            .context("could not name the commit to bundle")?;
        let not_base = format!("^{base}");
        let mut args = vec!["bundle", "create", "--quiet", bundle, JOB_TIP_REF];
        if !base.is_empty() {
            args.push(&not_base);
        }
        let mut made = job.git(&args).await;
        if cfg!(debug_assertions) && made.is_ok() && self.tamper.as_deref() == Some("other-commit")
        {
            // A worker that swaps in a valid bundle of another commit, as
            // it could between git's write and the supervisor's copy.
            made = swap_in_other_commit(job, tip, &args).await;
        }
        let _ = job.git(&["update-ref", "-d", JOB_TIP_REF]).await;
        made.context("git bundle create failed in the job's tree")?;
        if cfg!(debug_assertions)
            && let Some(how) = self.tamper.as_deref().filter(|h| *h != "other-commit")
        {
            tamper(&self.bundle, how)?;
        }
        copy_bundle(&self.bundle, &self.copy)?;
        let copy = self.copy.to_str().context("bundle path is not UTF-8")?;
        // `unbundle` runs `index-pack` on the pack whatever the repository
        // has: a fetch whose wanted commits are already reachable through
        // the alternates reads no pack at all. The fetch then checks the
        // tip is connected and names it.
        let unbundled = bare
            .git(&["bundle", "unbundle", copy])
            .await
            .context("the bundle did not verify (git bundle unbundle failed); not pushing");
        if let Err(e) = unbundled {
            let _ = std::fs::remove_file(&self.copy);
            return Err(e);
        }
        let fetched = bare
            .git(&[
                "fetch",
                "--quiet",
                "--no-tags",
                "--no-write-fetch-head",
                "--",
                copy,
                &format!("+{JOB_TIP_REF}:{TIP_REF}"),
            ])
            .await
            .context("the bundle did not verify (git fetch from it failed); not pushing");
        let _ = std::fs::remove_file(&self.copy);
        fetched.map(|_| ())
    }
}

/// Make the bare repository at `bare` for a job whose tree is `job` (read
/// before the worker starts) and whose shared repository's objects are in
/// `shared_objects`. Its remote `remote` gets the URLs and the transport
/// `target` was read with, as `job` resolves them now; hooks are off. An
/// existing directory at `bare` (an earlier start) is replaced.
pub async fn create(
    job: &Repo,
    shared_objects: &Path,
    bare: &Path,
    remote: &str,
    target: &PushTarget,
) -> Result<()> {
    match std::fs::symlink_metadata(bare) {
        Ok(m) if m.is_dir() => std::fs::remove_dir_all(bare)?,
        Ok(_) => std::fs::remove_file(bare)?,
        Err(_) => {}
    }
    let parent = bare.parent().context("push repository has no parent")?;
    let path = bare.to_str().context("push repository path is not UTF-8")?;
    let out = tokio::process::Command::new("git")
        .args(["init", "--quiet", "--bare", "--template=", path])
        .current_dir(parent)
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()
        .await
        .context("could not run git init")?;
    if !out.status.success() {
        bail!(
            "git init {path} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    std::fs::create_dir_all(bare.join("objects/info"))?;
    std::fs::write(
        bare.join("objects/info/alternates"),
        format!("{}\n", shared_objects.display()),
    )?;
    let repo = Repo::open_bare(bare).await?;
    repo.git(&["config", "core.hooksPath", "/dev/null"]).await?;
    repo.git(&["config", "core.fsmonitor", "false"]).await?;
    repo.git(&["config", "push.recurseSubmodules", "no"])
        .await?;
    if remote.is_empty() {
        return Ok(());
    }
    let url = job.git(&["remote", "get-url", remote]).await?;
    repo.git(&["config", &format!("remote.{remote}.url"), &url])
        .await?;
    for p in job
        .git(&["remote", "get-url", "--push", "--all", remote])
        .await?
        .lines()
        .filter(|p| *p != url)
    {
        repo.git(&["config", "--add", &format!("remote.{remote}.pushurl"), p])
            .await?;
    }
    // The transport the repository's own config set, which the push
    // target recorded (a global or system value applies here by itself).
    if let Some(v) = target
        .transport
        .ssh_command
        .as_ref()
        .filter(|v| v.in_repository())
    {
        repo.git(&["config", "core.sshCommand", &v.value]).await?;
    }
    if let Some(v) = target
        .transport
        .receive_pack
        .as_ref()
        .filter(|v| v.in_repository())
    {
        repo.git(&["config", &format!("remote.{remote}.receivepack"), &v.value])
            .await?;
    }
    Ok(())
}

/// Remove what is at `path` (a file, a symlink, a FIFO) so git writes a new
/// file there. A directory is an error.
fn remove_stale(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => bail!("{} is a directory; not pushing", path.display()),
        Ok(_) => std::fs::remove_file(path)
            .with_context(|| format!("could not remove {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not inspect {}", path.display())),
    }
}

/// Copy the bundle at `from` to `to`: opened without following a symlink
/// and without blocking on a FIFO, refused unless it is a regular file of
/// at most [`MAX_BUNDLE_BYTES`].
pub fn copy_bundle(from: &Path, to: &Path) -> Result<()> {
    copy_bundle_capped(from, to, MAX_BUNDLE_BYTES)
}

fn copy_bundle_capped(from: &Path, to: &Path, cap: u64) -> Result<()> {
    let refuse = |why: String| anyhow::anyhow!("bundle {} {why}; not pushing", from.display());
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(from)
        .map_err(|e| match e.raw_os_error() {
            Some(libc::ELOOP) => refuse("is a symlink".into()),
            _ => refuse(format!("could not be opened: {e}")),
        })?;
    let m = f.metadata().map_err(|e| refuse(format!(": {e}")))?;
    let ft = m.file_type();
    if !ft.is_file() {
        let kind = if ft.is_fifo() {
            "a FIFO"
        } else if ft.is_dir() {
            "a directory"
        } else if ft.is_socket() {
            "a socket"
        } else {
            "a device"
        };
        return Err(refuse(format!("is {kind}, not a regular file")));
    }
    if m.len() > cap {
        return Err(refuse(format!(
            "is {} bytes, over the {cap}-byte cap",
            m.len()
        )));
    }
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(to)
        .with_context(|| format!("could not create {}", to.display()))?;
    // The file can grow after the size check; read one byte past the cap.
    let n = std::io::copy(&mut (&mut f).take(cap + 1), &mut out)
        .with_context(|| format!("could not copy {}", from.display()))?;
    if n > cap {
        drop(out);
        let _ = std::fs::remove_file(to);
        return Err(refuse(format!("grew over the {cap}-byte cap")));
    }
    out.flush()?;
    Ok(())
}

/// Debug builds only: replace the bundle at `path` as a worker could.
/// Debug builds only (the `other-commit` tamper): rewrite the bundle with
/// `args` after pointing [`JOB_TIP_REF`] at a new commit on `tip`, so the
/// bundle verifies and names a commit other than the one made.
async fn swap_in_other_commit(job: &Repo, tip: &str, args: &[&str]) -> Result<String> {
    let tree = format!("{tip}^{{tree}}");
    let other = job
        .git(&["commit-tree", &tree, "-p", tip, "-m", "swapped in"])
        .await?;
    job.git(&["update-ref", JOB_TIP_REF, other.trim()]).await?;
    if let Some(bundle) = args.get(3) {
        let _ = std::fs::remove_file(bundle);
    }
    job.git(args).await
}

fn tamper(path: &Path, how: &str) -> Result<()> {
    match how {
        "symlink" => {
            let real = path.with_extension("real");
            std::fs::rename(path, &real)?;
            std::os::unix::fs::symlink(&real, path)?;
        }
        "fifo" => {
            std::fs::remove_file(path)?;
            let c = std::ffi::CString::new(path.as_os_str().as_encoded_bytes())?;
            // SAFETY: `c` is a valid NUL-terminated path.
            if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        "corrupt" => {
            let mut b = std::fs::read(path)?;
            // Flip a byte near the end, in the pack's object data or its
            // trailing checksum.
            let at = b.len().saturating_sub(30);
            if let Some(x) = b.get_mut(at) {
                *x ^= 0xff;
            }
            std::fs::write(path, b)?;
        }
        other => bail!("unknown bundle tamper {other:?}"),
    }
    Ok(())
}

/// Copy the shared repository's remote-tracking refs of `remote` into the
/// bare repository, so the history check there leaves out what is
/// published, as it does in the job's tree. Their objects are the shared
/// repository's, which the bare repository's alternates reach.
async fn copy_remote_refs(shared: &Path, bare: &Repo, remote: &str) -> Result<()> {
    let shared = Repo::open(shared).await?;
    let prefix = format!("refs/remotes/{remote}/");
    let listed = shared
        .git(&["for-each-ref", "--format=%(objectname) %(refname)", &prefix])
        .await?;
    let mut input = String::new();
    // Old refs from an earlier try go first.
    let old = bare
        .git(&["for-each-ref", "--format=%(refname)", &prefix])
        .await?;
    for r in old.lines().filter(|l| !l.is_empty()) {
        input.push_str(&format!("delete {r}\n"));
    }
    for l in listed.lines() {
        if let Some((sha, name)) = l.split_once(' ')
            && name.starts_with(&prefix)
        {
            input.push_str(&format!("update {name} {sha}\n"));
        }
    }
    if !input.is_empty() {
        bare.git_stdin(&["update-ref", "--stdin"], &input).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_refuses_a_symlink_a_fifo_and_an_oversized_file() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        std::fs::write(&real, b"0123456789").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let e = copy_bundle(&link, &d.path().join("c1")).unwrap_err();
        assert!(format!("{e:#}").contains("is a symlink"), "{e:#}");
        assert!(!d.path().join("c1").exists());

        let fifo = d.path().join("fifo");
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        // SAFETY: `c` is a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let e = copy_bundle(&fifo, &d.path().join("c2")).unwrap_err();
        assert!(format!("{e:#}").contains("is a FIFO"), "{e:#}");
        assert!(!d.path().join("c2").exists());

        let e = copy_bundle_capped(&real, &d.path().join("c3"), 9).unwrap_err();
        assert!(format!("{e:#}").contains("over the 9-byte cap"), "{e:#}");
        assert!(!d.path().join("c3").exists());

        copy_bundle_capped(&real, &d.path().join("c4"), 10).unwrap();
        assert_eq!(std::fs::read(d.path().join("c4")).unwrap(), b"0123456789");
    }
}
