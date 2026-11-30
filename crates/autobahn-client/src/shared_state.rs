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
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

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

async fn common_dir(repo: &Repo) -> Result<PathBuf> {
    let d = repo
        .git(&["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .await?;
    Ok(PathBuf::from(d))
}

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

/// Local branches dispatch has created in this process, with the
/// `branch.<name>.remote` and `.merge` values it wrote for each. Dispatch
/// removes them afterwards, so overlapping jobs in one repository would
/// report each other if those entries were compared. An entry is skipped
/// only when its value is the one dispatch wrote; any other value, and the
/// same keys for any other branch, are compared.
static JOB_BRANCHES: std::sync::Mutex<BTreeMap<String, (String, String)>> =
    std::sync::Mutex::new(BTreeMap::new());

/// Record `branch` as one dispatch creates, with the `remote` and `merge`
/// values it writes for it. Call it before writing that config.
pub fn register_job_branch(branch: &str, remote: &str, merge: &str) {
    if let Ok(mut s) = JOB_BRANCHES.lock() {
        s.insert(branch.to_string(), (remote.to_string(), merge.to_string()));
    }
}

/// Remove `branch` from the branches recorded by [`register_job_branch`].
/// Call it after removing the config dispatch wrote for it.
pub fn forget_job_branch(branch: &str) {
    if let Ok(mut s) = JOB_BRANCHES.lock() {
        s.remove(branch);
    }
}

/// Whether a `git config --list -z` entry (`key\nvalue`) is a job branch's
/// `remote` or `merge` with the value dispatch wrote.
fn is_job_branch_entry(entry: &[u8]) -> bool {
    let entry = String::from_utf8_lossy(entry);
    let (key, value) = entry.split_once('\n').unwrap_or((&entry, ""));
    let Some(rest) = key.strip_prefix("branch.") else {
        return false;
    };
    let Ok(s) = JOB_BRANCHES.lock() else {
        return false;
    };
    if let Some(name) = rest.strip_suffix(".remote") {
        return s.get(name).is_some_and(|(remote, _)| remote == value);
    }
    if let Some(name) = rest.strip_suffix(".merge") {
        return s.get(name).is_some_and(|(_, merge)| merge == value);
    }
    false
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
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    entries: BTreeMap<String, Vec<u8>>,
    config: Option<Vec<Vec<u8>>>,
}

impl Snapshot {
    /// Read the shared state of the repository `repo` belongs to. Missing
    /// files are recorded as absent.
    pub async fn take(repo: &Repo) -> Result<Self> {
        let common = common_dir(repo).await?;
        let mut entries = BTreeMap::new();
        for f in WATCHED_FILES {
            if let Ok(b) = std::fs::read(common.join(f)) {
                entries.insert((*f).to_string(), b);
            }
        }
        let config = config_entries(&common);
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
        Ok(Self { entries, config })
    }

    /// The config entries that are compared: all but the job branches'
    /// `remote` and `merge`.
    fn config_kept(&self) -> Vec<&[u8]> {
        self.config
            .iter()
            .flatten()
            .filter(|e| !is_job_branch_entry(e))
            .map(Vec::as_slice)
            .collect()
    }

    /// What differs from `before`, one line per path; empty if nothing.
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
        if self.config_kept() != before.config_kept() {
            out.push("config: changed".into());
        }
        out
    }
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
        let st = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    }

    async fn repo() -> (tempfile::TempDir, Repo) {
        let t = tempfile::tempdir().unwrap();
        git(t.path(), &["init", "-q", "-b", "main"]);
        git(t.path(), &["config", "user.name", "t"]);
        git(t.path(), &["config", "user.email", "t@example.com"]);
        git(t.path(), &["commit", "-q", "--allow-empty", "-m", "i"]);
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
            let o = std::process::Command::new("git")
                .arg("-C")
                .arg(t.path())
                .args(["rev-parse", "HEAD"])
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
        register_job_branch("task/a", "origin", "refs/heads/task/a");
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
}
