//! The push of a sandboxed Linux job's work through a verified bundle
//! (AB-2517; AB doc `design/worker-isolation-linux`, section 4, "The
//! push").
//!
//! On macOS the supervisor pushes from the job's clone, whose `.git/config`,
//! hooks and alternates the Seatbelt profile write-denies. Landlock cannot
//! re-deny a file inside a writable tree, so on Linux a worker can rewrite
//! the clone's config (`core.sshCommand`, `url.<x>.pushInsteadOf`,
//! `credential.helper`, `remote.<r>.uploadpack`, the remote's URLs) and
//! hooks, and a push from the clone would run them with the user's
//! credentials. Here no git command outside the sandbox reads the clone's
//! config, hooks, refs or loose objects:
//!
//! 1. At the job's start, before the worker runs, the supervisor makes a
//!    bare repository, `supervisors/<id>/push.git` ([`PUSH_REPO_DIR`]),
//!    which the worker cannot write. Its config is the supervisor's: the
//!    push target's URLs and transport as dispatch recorded them, and
//!    `core.hooksPath=/dev/null`. Its `objects/info/alternates` names the
//!    shared repository's object directory.
//! 2. At the end, under the job's sandbox (git in the clone, like the
//!    supervisor's commit), `git bundle create <job dir>/out.bundle` of the
//!    task branch, less the job's base commit.
//! 3. Outside, the bundle is opened without following a symlink, checked to
//!    be a regular file of at most [`MAX_BUNDLE_BYTES`], and copied to
//!    `supervisors/<id>/push.bundle`. `git fetch` from the copy into the
//!    push repository runs `index-pack`, which hashes every object. The
//!    branch fetched must be at the commit the supervisor made.
//! 4. The handoff-history check, the choice of push and the push itself run
//!    in the push repository.

use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use autobahn_types::redact_repo_url;

use crate::git::{PushTarget, Repo, normalize_url};

/// The push repository's directory in `supervisors/<id>/`.
pub const PUSH_REPO_DIR: &str = "push.git";

/// The bundle the sandboxed git writes, in the job directory.
pub const BUNDLE_FILE: &str = "out.bundle";

/// The supervisor's copy of the bundle, in `supervisors/<id>/`, which is
/// what `git fetch` reads.
pub const BUNDLE_COPY: &str = "push.bundle";

/// The largest bundle the supervisor reads: 2 GiB. The bundle holds only
/// the commits the job added since its base commit, so a real one is far
/// smaller; the cap bounds the copy, not the worker's disk use.
pub const MAX_BUNDLE_BYTES: u64 = 2 << 30;

/// Where a job's bundle push reads and writes.
#[derive(Debug, Clone)]
pub struct BundlePush {
    /// `supervisors/<id>/push.git`.
    pub push_repo: PathBuf,
    /// `<job dir>/out.bundle`.
    pub bundle: PathBuf,
    /// `supervisors/<id>/push.bundle`.
    pub copy: PathBuf,
    /// The shared repository's top-level directory, whose remote-tracking
    /// refs the handoff-history check leaves out.
    pub shared: PathBuf,
    /// The largest bundle read ([`MAX_BUNDLE_BYTES`]).
    pub max_bytes: u64,
    /// A test hook, honoured only in debug builds: after `git bundle
    /// create`, replace the bundle with a symlink (`symlink`), a FIFO
    /// (`fifo`), a file of garbage (`corrupt`) or a file over the cap
    /// (`large`).
    pub swap: Option<String>,
}

impl BundlePush {
    pub fn for_job(ctl: &Path, job_dir: &Path, shared: &Path) -> Self {
        Self {
            push_repo: ctl.join(PUSH_REPO_DIR),
            bundle: job_dir.join(BUNDLE_FILE),
            copy: ctl.join(BUNDLE_COPY),
            shared: shared.to_path_buf(),
            max_bytes: MAX_BUNDLE_BYTES,
            swap: None,
        }
    }
}

/// Make the push repository at `dir` for a job whose push goes to `target`,
/// read from `shared` (the shared repository) before the worker starts.
/// The URLs written are those `shared` resolves for `target.remote`; each
/// must match what `target` recorded, or the repository is not made.
/// `core.sshCommand` and `remote.<r>.receivepack` are written only when the
/// target recorded them from the repository's own config, which dispatch's
/// `[push]` check allowed; a value from the user's global config applies
/// here as it does everywhere.
pub async fn create_push_repo(dir: &Path, shared: &Repo, target: &PushTarget) -> Result<()> {
    if std::fs::symlink_metadata(dir).is_ok() {
        std::fs::remove_dir_all(dir)
            .with_context(|| format!("could not remove {}", dir.display()))?;
    }
    let d = dir.to_str().context("push repository path is not UTF-8")?;
    shared
        .git(&["init", "--bare", "--quiet", "--template=", d])
        .await?;
    let common = shared
        .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await?;
    let objects = Path::new(common.trim()).join("objects");
    std::fs::create_dir_all(dir.join("objects/info"))?;
    std::fs::write(
        dir.join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )?;
    let bare = Repo::open_bare(dir).await?;
    let remote = &target.remote;
    let url = shared
        .git(&["remote", "get-url", remote])
        .await
        .with_context(|| format!("no remote named {remote:?}"))?;
    if normalize_url(&redact_repo_url(&url)) != normalize_url(&target.url) {
        bail!(
            "remote {remote} fetches from {} in the shared repository, not from {}, the URL \
             the job's push target recorded; not making the push repository",
            redact_repo_url(&url),
            target.url
        );
    }
    let push_urls: Vec<String> = shared
        .git(&["remote", "get-url", "--push", "--all", remote])
        .await?
        .lines()
        .map(str::to_string)
        .collect();
    let norm = |v: &[String]| {
        v.iter()
            .map(|u| normalize_url(&redact_repo_url(u)))
            .collect::<Vec<_>>()
    };
    let want: Vec<String> = target.push_urls.iter().map(|u| normalize_url(u)).collect();
    if norm(&push_urls) != want {
        bail!(
            "remote {remote} pushes to {} in the shared repository, not to {}, the URLs the \
             job's push target recorded; not making the push repository",
            push_urls
                .iter()
                .map(|u| redact_repo_url(u))
                .collect::<Vec<_>>()
                .join(", "),
            target.push_urls.join(", ")
        );
    }
    let set = |k: String, v: String| {
        let bare = bare.clone();
        async move { bare.git(&["config", &k, &v]).await.map(|_| ()) }
    };
    set("core.hooksPath".into(), "/dev/null".into()).await?;
    set("gc.auto".into(), "0".into()).await?;
    set(format!("remote.{remote}.url"), url.clone()).await?;
    // With no `pushurl`, git pushes to the fetch URL; otherwise to every
    // `pushurl`, so each is written when they are not just the fetch URL.
    if push_urls != [url.clone()] {
        for p in &push_urls {
            bare.git(&["config", "--add", &format!("remote.{remote}.pushurl"), p])
                .await?;
        }
    }
    if let Some(v) = target
        .transport
        .ssh_command
        .as_ref()
        .filter(|v| v.in_repository())
    {
        set("core.sshCommand".into(), v.value.clone()).await?;
    }
    if let Some(v) = target
        .transport
        .receive_pack
        .as_ref()
        .filter(|v| v.in_repository())
    {
        set(format!("remote.{remote}.receivepack"), v.value.clone()).await?;
    }
    refresh_tracking_refs(&bare, &shared.root, remote).await?;
    let pushes = bare.push_urls(remote).await?;
    if norm(&pushes) != want {
        bail!(
            "the push repository pushes to {}, not to {}; not making it",
            pushes.join(", "),
            target.push_urls.join(", ")
        );
    }
    Ok(())
}

/// Copy `remote`'s remote-tracking refs from the shared repository at
/// `shared` into the push repository, so the handoff-history check
/// (`dispatch::refuse_handoff_in_history`) leaves out commits already
/// published. The objects are reachable through the alternates, so nothing
/// is copied but the refs.
async fn refresh_tracking_refs(bare: &Repo, shared: &Path, remote: &str) -> Result<()> {
    if remote.is_empty() {
        return Ok(());
    }
    let src = shared
        .to_str()
        .context("shared repository path is not UTF-8")?;
    bare.git(&[
        "fetch",
        "--quiet",
        "--no-tags",
        "--no-write-fetch-head",
        "--prune",
        "--",
        src,
        &format!("+refs/remotes/{remote}/*:refs/remotes/{remote}/*"),
    ])
    .await
    .context("could not copy the remote-tracking refs into the push repository")?;
    Ok(())
}

/// Open `p` for reading if it is a regular file of at most `max` bytes. The
/// open does not follow a symlink and does not block on a FIFO, and the
/// type and size are checked on the open handle, so a swap after the check
/// cannot change what is read. The error says why the file was refused.
pub fn open_bundle(p: &Path, max: u64) -> Result<std::fs::File> {
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(p)
        .map_err(|e| {
            if e.raw_os_error() == Some(libc::ELOOP) {
                anyhow!("the bundle {} is a symlink", p.display())
            } else {
                anyhow!("could not open the bundle {}: {e}", p.display())
            }
        })?;
    let m = f
        .metadata()
        .with_context(|| format!("could not stat the bundle {}", p.display()))?;
    let ft = m.file_type();
    if !ft.is_file() {
        use std::os::unix::fs::FileTypeExt;
        let kind = if ft.is_fifo() {
            "a FIFO"
        } else if ft.is_dir() {
            "a directory"
        } else if ft.is_socket() {
            "a socket"
        } else if ft.is_char_device() || ft.is_block_device() {
            "a device"
        } else {
            "not a regular file"
        };
        bail!("the bundle {} is {kind}, not a regular file", p.display());
    }
    if m.len() > max {
        bail!(
            "the bundle {} is {} bytes, over the {max}-byte cap",
            p.display(),
            m.len()
        );
    }
    Ok(f)
}

/// Copy at most `max` bytes of `from` to a new file at `to` (mode 0600),
/// replacing what is there. Fails if `from` holds more than `max`.
fn copy_capped(mut from: std::fs::File, to: &Path, max: u64) -> Result<()> {
    match std::fs::remove_file(to) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(e).with_context(|| format!("could not remove {}", to.display())),
    }
    let mut out = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(to)
        .with_context(|| format!("could not create {}", to.display()))?;
    let n = std::io::copy(&mut (&mut from).take(max + 1), &mut out)
        .with_context(|| format!("could not copy the bundle to {}", to.display()))?;
    if n > max {
        bail!("the bundle grew past the {max}-byte cap while it was copied");
    }
    Ok(())
}

/// Remove the bundle path before git writes it, so nothing a worker left
/// there is read. A directory there is an error.
fn remove_stale(p: &Path) -> Result<()> {
    match std::fs::symlink_metadata(p) {
        Ok(m) if m.is_dir() => bail!("{} is a directory; not making the bundle", p.display()),
        Ok(_) => std::fs::remove_file(p).with_context(|| format!("could not remove {}", p.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("could not stat {}", p.display())),
    }
}

/// The test hook of [`BundlePush::swap`].
fn swap_bundle(p: &Path, how: &str, max: u64) -> Result<()> {
    remove_stale(p)?;
    match how {
        "symlink" => std::os::unix::fs::symlink("/dev/null", p)?,
        "fifo" => {
            let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes())?;
            // SAFETY: `c` is a valid NUL-terminated path.
            if unsafe { libc::mkfifo(c.as_ptr(), 0o600) } != 0 {
                return Err(std::io::Error::last_os_error().into());
            }
        }
        "corrupt" => std::fs::write(p, b"# v2 git bundle\nnot a bundle at all\n")?,
        "large" => {
            let f = std::fs::File::create(p)?;
            f.set_len(max + 1)?;
        }
        other => bail!("unknown bundle swap {other:?}"),
    }
    Ok(())
}

/// Take the job's work out of `clone` (the job's tree, under its sandbox)
/// as a bundle of `refs/heads/<branch>` less `base`, and fetch it into the
/// push repository, which is returned. `tip` is the commit the supervisor's
/// commit left on the branch; the bundle's branch must be at it. Then
/// refresh the push repository's remote-tracking refs of `remote`.
///
/// With `tip` equal to `base`, there is nothing to bundle (and `git bundle`
/// refuses an empty one): `base` is in the shared repository, so the branch
/// is set to it in the push repository directly.
pub async fn fetch_verified(
    clone: &Repo,
    bp: &BundlePush,
    branch: &str,
    base: &str,
    tip: &str,
    remote: &str,
) -> Result<Repo> {
    let bare = Repo::open_bare(&bp.push_repo).await.with_context(|| {
        format!(
            "the job's push repository {} is missing or unusable; not pushing",
            bp.push_repo.display()
        )
    })?;
    let local = format!("refs/heads/{branch}");
    if !base.is_empty() && tip == base {
        bare.git(&["cat-file", "-e", &format!("{base}^{{commit}}")])
            .await
            .context("the job's base commit is not in the push repository")?;
        bare.git(&["update-ref", &local, base]).await?;
    } else {
        remove_stale(&bp.bundle)?;
        let out = bp.bundle.to_str().context("bundle path is not UTF-8")?;
        let not_base = format!("^{base}");
        let mut args = vec!["bundle", "create", "--quiet", out, &local];
        if !base.is_empty() {
            args.push(&not_base);
        }
        clone
            .git(&args)
            .await
            .context("git bundle create failed in the job's tree")?;
        if cfg!(debug_assertions)
            && let Some(how) = &bp.swap
        {
            swap_bundle(&bp.bundle, how, bp.max_bytes)?;
        }
        let f = open_bundle(&bp.bundle, bp.max_bytes)?;
        copy_capped(f, &bp.copy, bp.max_bytes)?;
        let copy = bp.copy.to_str().context("bundle copy path is not UTF-8")?;
        // `index-pack` hashes every object the bundle carries; a corrupt
        // pack, a missing prerequisite or a broken link fails the fetch.
        bare.git(&[
            "fetch",
            "--quiet",
            "--no-tags",
            "--no-write-fetch-head",
            "--",
            copy,
            &format!("+{local}:{local}"),
        ])
        .await
        .context("the bundle did not verify")?;
        let _ = std::fs::remove_file(&bp.copy);
    }
    let fetched = bare
        .git(&["rev-parse", "--verify", &format!("{local}^{{commit}}")])
        .await?;
    if fetched.trim() != tip {
        bail!(
            "the bundle's {branch} is at {}, not at {tip}, the commit the supervisor made; not \
             pushing",
            fetched.trim()
        );
    }
    refresh_tracking_refs(&bare, &bp.shared, remote).await?;
    Ok(bare)
}

/// The push repository's fetch URL for `target`, with credentials removed,
/// checked against the one `target` recorded: the `code.repo` a pushed
/// handoff names.
pub async fn push_repo_url(bare: &Repo, target: &PushTarget) -> Result<String> {
    let url = bare
        .git(&["remote", "get-url", &target.remote])
        .await
        .map(|u| redact_repo_url(&u))?;
    if normalize_url(&url) != normalize_url(&target.url) {
        bail!(
            "the push repository's remote {} fetches from {url}, not {}; not pushing",
            target.remote,
            target.url
        );
    }
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_bundle_refuses_what_is_not_a_small_regular_file() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real");
        std::fs::write(&real, b"12345").unwrap();
        assert!(open_bundle(&real, 5).is_ok());
        let e = open_bundle(&real, 4).unwrap_err().to_string();
        assert!(e.contains("over the 4-byte cap"), "{e}");
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let e = open_bundle(&link, 10).unwrap_err().to_string();
        assert!(e.contains("is a symlink"), "{e}");
        for how in ["fifo", "symlink", "corrupt", "large"] {
            let p = d.path().join(how);
            swap_bundle(&p, how, 10).unwrap();
            let r = open_bundle(&p, 10);
            match how {
                "fifo" => assert!(r.unwrap_err().to_string().contains("a FIFO")),
                "symlink" => assert!(r.unwrap_err().to_string().contains("symlink")),
                "corrupt" => assert!(r.is_ok()),
                _ => assert!(r.unwrap_err().to_string().contains("cap")),
            }
        }
        let e = open_bundle(d.path(), 10).unwrap_err().to_string();
        assert!(e.contains("a directory"), "{e}");
    }

    #[test]
    fn copy_capped_refuses_a_file_that_grew() {
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src");
        std::fs::write(&src, b"0123456789").unwrap();
        let to = d.path().join("to");
        std::fs::write(&to, b"old").unwrap();
        let f = std::fs::File::open(&src).unwrap();
        copy_capped(f, &to, 10).unwrap();
        assert_eq!(std::fs::read(&to).unwrap(), b"0123456789");
        let f = std::fs::File::open(&src).unwrap();
        assert!(copy_capped(f, &to, 9).is_err());
    }
}
