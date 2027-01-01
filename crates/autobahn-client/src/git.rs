//! Git operations, run through the `git` binary in a given directory.
//!
//! Interactive prompts are suppressed where git allows it: the terminal
//! credential prompt is disabled, and unless the user configured their own
//! ssh command, ssh runs with `BatchMode=yes` so a passphrase or host-key
//! prompt fails instead of waiting. Every command also has a timeout, which
//! bounds anything that still blocks (a gpg pinentry for signed commits, a
//! hook).

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use autobahn_types::{redact_repo_url, valid_branch_name, valid_commit_sha};
use tokio::process::Command;

/// Upper bound on any one git command.
const GIT_TIMEOUT: Duration = Duration::from_secs(300);

/// Whether git commands outlive the call that started them. Set by the MCP
/// server process only (`main.rs`); a supervisor leaves it off, so its git
/// commands stay in its process group, where recovery kills them.
static OUTLIVE_CALLER: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Make every later git command in this process run in a process group of
/// its own and keep running if the call that started it is dropped (the
/// client exits with a tool call in flight) or this process's group is
/// killed. A git command killed part-way can leave a lock file such as
/// `index.lock` that refuses every later command until someone removes it
/// (docs/design.md, "Interrupted tool calls"). While the call is alive,
/// [`GIT_TIMEOUT`] still kills the command's group. Once this process has
/// exited, nothing bounds the command: a hook that never returns keeps
/// running, with any lock it holds, until someone kills it.
pub fn outlive_caller() {
    OUTLIVE_CALLER.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// What `git config` prints when another process holds `config.lock`.
/// git does not wait for the lock: two jobs on one repository, one setting
/// its branch's upstream as it starts while another unsets its own as it
/// ends, made the first fail (AB-186). A `git config` that does not get the
/// lock changes nothing, so [`Repo::git`] runs it again, every
/// [`CONFIG_LOCK_GAP`], for up to [`CONFIG_LOCK_WAIT`].
const CONFIG_LOCKED: &str = "could not lock config file";
/// 30 s: after a machine restart, about a dozen recoveries can end their
/// jobs at once in one repository (docs/design.md, "Stage 2", S10). The
/// wait is spent only while another process holds the lock.
const CONFIG_LOCK_WAIT: Duration = Duration::from_secs(30);
const CONFIG_LOCK_GAP: Duration = Duration::from_millis(20);

/// Branches a checkpoint refuses to commit to or push.
const PROTECTED: &[&str] = &["main", "master"];

/// How many untracked paths an error lists before summarizing.
const LIST_LIMIT: usize = 20;

/// A working tree, addressed by its top-level directory.
#[derive(Debug, Clone)]
pub struct Repo {
    pub root: PathBuf,
    /// Set `GIT_SSH_COMMAND` to batch mode (the user has not configured an
    /// ssh command of their own).
    batch_ssh: bool,
    /// Remove billing variables from git's environment. Set when git runs
    /// over a worker's worktree, where hooks are under the worker's control.
    strip_billing_env: bool,
    /// Use this index file instead of the repository's (`GIT_INDEX_FILE`).
    index_file: Option<PathBuf>,
    /// Run git with `core.hooksPath` set to this directory (`-c`).
    hooks_path: Option<PathBuf>,
    /// Run git under the job's sandbox: the Seatbelt profile text
    /// (`sandbox-exec -p`, AB-87) on macOS, `sandbox-run --spec` on Linux
    /// (AB-2518). Every local command in a sandboxed worker's tree runs so.
    /// Commands that talk to a remote run outside it ([`NETWORK_COMMANDS`]).
    sandbox: Option<std::sync::Arc<crate::sandbox::GitSandbox>>,
    /// The tree is a worker's ([`Repo::open_job_tree`]): git runs with
    /// [`JOB_TREE_CONFIG`], so nothing in the tree or in a repository
    /// nested in it runs a program.
    job_tree: bool,
    /// In a job tree, run `status` and `diff` with
    /// `--ignore-submodules=dirty` and `diff.ignoreSubmodules=dirty`
    /// ([`JOB_TREE_SUBMODULE_CONFIG`]). Set by [`Repo::open_job_tree`];
    /// cleared for a job with no sandbox ([`Repo::for_job`]) and by
    /// [`Repo::with_submodule_changes`].
    hide_dirty_submodules: bool,
    /// A bare repository's git directory (`GIT_DIR`), for
    /// [`Repo::open_bare`]; `root` is the same directory.
    git_dir: bool,
    /// A job tree's directories as [`job_tree_git_dir`] checked them: git
    /// runs with `GIT_DIR`, `GIT_WORK_TREE` and, for a linked worktree,
    /// `GIT_COMMON_DIR` set to them, so it does not read the tree's `.git`
    /// or `core.worktree` again ([`Repo::open_checked_job_tree`]).
    pinned: Option<std::sync::Arc<JobTreeDirs>>,
}

/// What [`run_output`] runs git with, besides its arguments.
#[derive(Debug, Clone, Copy, Default)]
struct RunOpts<'a> {
    batch_ssh: bool,
    strip_billing_env: bool,
    index_file: Option<&'a Path>,
    hooks_path: Option<&'a Path>,
    sandbox: Option<&'a crate::sandbox::GitSandbox>,
    job_tree: bool,
    hide_dirty_submodules: bool,
    git_dir: bool,
    pinned: Option<&'a JobTreeDirs>,
}

/// Config every git command in a worker's tree runs with (AB-87): no
/// fsmonitor hook (`core.fsmonitor` runs a program on `status`, read from
/// any repository git enters), and no recursion into submodules, whose
/// config the worker writes. `-c` reaches the git commands git starts in a
/// submodule too.
///
/// Measured on a nested repository whose `core.fsmonitor` names a script:
/// plain `git status` ran it twice; `-c core.fsmonitor=false` alone, or
/// `--ignore-submodules=dirty` alone, ran it never.
pub const JOB_TREE_CONFIG: [&str; 5] = [
    "core.fsmonitor=false",
    "submodule.recurse=false",
    "push.recurseSubmodules=no",
    "fetch.recurseSubmodules=no",
    "status.submoduleSummary=false",
];

/// Config a sandboxed job's tree adds, with `--ignore-submodules=dirty` on
/// `status` and `diff`: `git status` then does not start `git status`
/// inside a submodule, which reads the submodule's config (a filter or a
/// textconv there runs a program). `dirty` (not `all`) still reports a
/// submodule whose commit moved, so the supervisor's commit keeps the new
/// pointer, and a change inside a submodule's own files does not stop that
/// commit.
///
/// Not for a job with no sandbox, whose worker can already run any
/// program: gc must see changes inside a submodule there, or it would
/// remove the worktree with them. gc's status of a sandboxed job's tree
/// keeps it, and gc finds changes inside a submodule there with a check
/// that runs no git in it ([`crate::submodule_stat`], AB-2362).
pub const JOB_TREE_SUBMODULE_CONFIG: &str = "diff.ignoreSubmodules=dirty";

/// git subcommands that reach a remote. In a sandboxed tree they run
/// outside the profile, which denies the ssh keys and agents a push needs;
/// [`JOB_TREE_CONFIG`] still applies.
pub const NETWORK_COMMANDS: [&str; 4] = ["push", "ls-remote", "fetch", "remote-https"];

/// Where a checkpoint pushes: the remote name, its URL with credentials
/// removed, and the remote branch.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PushTarget {
    pub remote: String,
    pub url: String,
    /// Every URL `git push` to `remote` sends the branch to, with credentials
    /// removed ([`Repo::push_urls`]). Empty in a job state file written before
    /// this field existed.
    #[serde(default)]
    pub push_urls: Vec<String>,
    /// The config that runs the program a push talks to, read at spawn
    /// ([`Repo::push_transport`]). Empty in a job state file written before
    /// this field existed.
    #[serde(default)]
    pub transport: PushTransport,
    pub remote_branch: String,
    /// Whether the push should set the upstream (the branch had none).
    pub set_upstream: bool,
}

/// Config that can send a push to another program, or another host, without
/// changing a push URL: `core.sshCommand`, and `remote.<r>.receivepack`.
/// Each is the value git uses and the scope it came from (`local`,
/// `worktree`, `global`, `system` or `command`), or `None` when unset.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PushTransport {
    #[serde(default)]
    pub ssh_command: Option<ScopedValue>,
    #[serde(default)]
    pub receive_pack: Option<ScopedValue>,
}

/// A config value and the scope `git config --show-scope` reports for it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScopedValue {
    pub scope: String,
    pub value: String,
}

impl ScopedValue {
    /// Whether the value comes from the repository's own config
    /// (`.git/config`, `config.worktree`, or a file either includes), which
    /// a worker's plain `git config` writes.
    pub fn in_repository(&self) -> bool {
        self.scope == "local" || self.scope == "worktree"
    }
}

impl Repo {
    /// The repository containing `dir`.
    pub async fn open(dir: &Path) -> Result<Self> {
        Self::open_with(dir, false).await
    }

    /// The repository at the top of a job's worktree, which its worker
    /// could change: every command runs with [`JOB_TREE_CONFIG`], hooks off
    /// (`core.hooksPath=/dev/null`, unless [`Repo::with_hooks_path`] sets
    /// the supervisor's), and no billing variables. `status` and `diff`
    /// skip changes inside submodules until [`Repo::for_job`] says the job
    /// has no sandbox or adds its profile (AB-87).
    pub async fn open_job_tree(dir: &Path) -> Result<Self> {
        Ok(Self::open_with(dir, true)
            .await?
            .without_billing_env()
            .with_hooks_path(PathBuf::from("/dev/null")))
    }

    /// The job tree `dirs` names, which [`job_tree_git_dir`] checked, set up
    /// as [`Repo::open_job_tree`] then [`Repo::for_job`] set one up, with
    /// every command (this open's `core.sshCommand` read too) under the
    /// job's `sandbox` when it has one, and git started with those
    /// directories set (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_COMMON_DIR`), so
    /// that a `.git` or a `core.worktree` the worker wrote after the check,
    /// or that git reads differently from it, is not read (AB-2546).
    pub async fn open_checked_job_tree(
        dirs: JobTreeDirs,
        sandbox: Option<&crate::sandbox::SandboxSpec>,
    ) -> Result<Self> {
        let gs = sandbox.map(|s| s.git_sandbox());
        let opts = RunOpts {
            job_tree: true,
            hooks_path: Some(Path::new("/dev/null")),
            sandbox: gs.as_ref(),
            pinned: Some(&dirs),
            ..Default::default()
        };
        let user_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some()
            || std::env::var_os("GIT_SSH").is_some()
            || run(
                &dirs.work_tree,
                &["config", "--get", "core.sshCommand"],
                opts,
                None,
            )
            .await
            .is_ok_and(|v| !v.is_empty());
        Ok(Self {
            root: dirs.work_tree.clone(),
            batch_ssh: !user_ssh,
            strip_billing_env: true,
            index_file: None,
            hooks_path: Some(PathBuf::from("/dev/null")),
            sandbox: None,
            job_tree: true,
            hide_dirty_submodules: true,
            git_dir: false,
            pinned: Some(std::sync::Arc::new(dirs)),
        }
        .for_job(sandbox))
    }

    /// The directories of this checked job tree
    /// ([`Repo::open_checked_job_tree`]), or None for another repository.
    pub fn job_tree_dirs(&self) -> Option<&JobTreeDirs> {
        self.pinned.as_deref()
    }

    /// Fail unless every loose branch, tag and stash ref of this checked
    /// job tree's repository can be read ([`check_loose_refs`]).
    pub async fn check_loose_refs(&self) -> Result<()> {
        let dirs = self.pinned.as_ref().context("not a checked job tree")?;
        let dir = dirs.common_dir.as_ref().unwrap_or(&dirs.git_dir).clone();
        tokio::task::spawn_blocking(move || check_loose_refs(&dir))
            .await
            .context("checking refs")?
    }

    async fn open_with(dir: &Path, job_tree: bool) -> Result<Self> {
        let opts = RunOpts {
            job_tree,
            hooks_path: job_tree.then_some(Path::new("/dev/null")),
            ..Default::default()
        };
        let root = run(dir, &["rev-parse", "--show-toplevel"], opts, None)
            .await
            .with_context(|| format!("{} is not inside a git repository", dir.display()))?;
        let root = PathBuf::from(root);
        let user_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some()
            || std::env::var_os("GIT_SSH").is_some()
            || run(&root, &["config", "--get", "core.sshCommand"], opts, None)
                .await
                .is_ok_and(|v| !v.is_empty());
        Ok(Self {
            root,
            batch_ssh: !user_ssh,
            strip_billing_env: false,
            index_file: None,
            hooks_path: None,
            sandbox: None,
            job_tree,
            hide_dirty_submodules: job_tree,
            git_dir: false,
            pinned: None,
        })
    }

    /// The bare repository at `dir`, a git directory the supervisor made and
    /// only it writes (the bundle push's, `crate::push_repo`). git runs with
    /// `GIT_DIR` set to it, so `safe.bareRepository=explicit` does not stop
    /// it, and with hooks off.
    pub async fn open_bare(dir: &Path) -> Result<Self> {
        let opts = RunOpts {
            git_dir: true,
            ..Default::default()
        };
        let user_ssh = std::env::var_os("GIT_SSH_COMMAND").is_some()
            || std::env::var_os("GIT_SSH").is_some()
            || run(dir, &["config", "--get", "core.sshCommand"], opts, None)
                .await
                .is_ok_and(|v| !v.is_empty());
        Ok(Self {
            root: dir.to_path_buf(),
            batch_ssh: !user_ssh,
            strip_billing_env: false,
            index_file: None,
            hooks_path: Some(PathBuf::from("/dev/null")),
            sandbox: None,
            job_tree: false,
            hide_dirty_submodules: false,
            git_dir: true,
            pinned: None,
        })
    }

    fn opts(&self) -> RunOpts<'_> {
        RunOpts {
            batch_ssh: self.batch_ssh,
            strip_billing_env: self.strip_billing_env,
            index_file: self.index_file.as_deref(),
            hooks_path: self.hooks_path.as_deref(),
            sandbox: self.sandbox.as_deref(),
            job_tree: self.job_tree,
            hide_dirty_submodules: self.hide_dirty_submodules,
            git_dir: self.git_dir,
            pinned: self.pinned.as_deref(),
        }
    }

    /// Run git without billing variables in its environment (see
    /// [`crate::config::is_billing_var`]).
    pub fn without_billing_env(mut self) -> Self {
        self.strip_billing_env = true;
        self
    }

    /// Set up a job tree ([`Repo::open_job_tree`]) for its job: under
    /// `sandbox`, the sandbox from the job's spec, when it has one; else
    /// with `status` and `diff` seeing changes inside submodules, as they
    /// do outside a job tree ([`JOB_TREE_SUBMODULE_CONFIG`]).
    pub fn for_job(self, sandbox: Option<&crate::sandbox::SandboxSpec>) -> Self {
        match sandbox {
            Some(p) => self.with_sandbox(p),
            None => self.with_submodule_changes(),
        }
    }

    /// Let `status` and `diff` in a job tree look inside submodules, which
    /// starts git there with the submodule's config. Only for a job with no
    /// sandbox: under the job's profile, a program that config names would
    /// run with the job's access and outlive the command (AB-2357,
    /// AB-2362).
    pub fn with_submodule_changes(mut self) -> Self {
        self.hide_dirty_submodules = false;
        self
    }

    /// The reverse of [`Repo::with_submodule_changes`]: `status` and `diff`
    /// skip changes inside submodules, as [`Repo::open_job_tree`] starts.
    pub(crate) fn without_submodule_changes(mut self) -> Self {
        self.hide_dirty_submodules = true;
        self
    }

    /// Whether `status` and `diff` here skip changes inside submodules
    /// ([`JOB_TREE_SUBMODULE_CONFIG`]).
    fn hides_dirty_submodules(&self) -> bool {
        self.job_tree && self.hide_dirty_submodules
    }

    /// Exclude pathspecs for every submodule in the index, when this tree
    /// skips changes inside submodules; else none. `git add` of a submodule
    /// whose files changed on disk starts `git status` in it, whatever
    /// `--ignore-submodules` or config says, and that git reads the
    /// submodule's config, where a filter can name any program (AB-2357).
    /// Measured with git 2.54: `git add --all` ran a submodule's clean
    /// filter once; with these excludes, never.
    pub(crate) async fn submodule_excludes(&self) -> Result<Vec<String>> {
        if !self.hides_dirty_submodules() {
            return Ok(Vec::new());
        }
        Ok(self
            .gitlinks()
            .await?
            .into_iter()
            .map(|path| format!(":(top,literal,exclude){}", path.to_string_lossy()))
            .collect())
    }

    /// The paths of the submodules (gitlinks) in the index. Reads the
    /// index only; starts no git in a submodule. The bytes are git's: a
    /// path need not be UTF-8, and a caller looks for files at it.
    pub(crate) async fn gitlinks(&self) -> Result<Vec<PathBuf>> {
        use std::os::unix::ffi::OsStrExt;
        let out = self.git_bytes(&["ls-files", "--stage", "-z"], None).await?;
        // `<mode> <oid> <stage>\t<path>\0`, repeated.
        Ok(out
            .split(|b| *b == 0)
            .filter_map(|e| e.strip_prefix(b"160000 "))
            .filter_map(|e| e.splitn(2, |b| *b == b'\t').nth(1))
            .map(|path| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
            .collect())
    }

    /// Submodules in the index whose commit moved or that are gone from
    /// the tree, as literal pathspecs. Staging only these does not start
    /// git in a submodule: git compares the commit first and asks a
    /// submodule for its status only when the commit is unchanged.
    async fn moved_submodules(&self) -> Result<Vec<String>> {
        let out = self
            .git(&["diff-files", "--ignore-submodules=dirty", "--raw", "-z"])
            .await?;
        // `:<mode> <mode> <oid> <oid> <status>\0<path>\0`, repeated.
        let mut fields = out.split('\0');
        let mut paths = Vec::new();
        while let Some(meta) = fields.next() {
            let Some(path) = fields.next() else { break };
            let mut modes = meta.trim_start_matches(':').split(' ');
            if modes.next() == Some("160000") {
                paths.push(format!(":(top,literal){path}"));
            }
        }
        Ok(paths)
    }

    /// Run git with `core.hooksPath` set to `dir`, whatever the repository's
    /// config says.
    pub fn with_hooks_path(mut self, dir: PathBuf) -> Self {
        self.hooks_path = Some(dir);
        self
    }

    /// Run git under the job's sandbox `spec`: on macOS its Seatbelt
    /// profile text (not a file the worker could have replaced), on Linux
    /// `sandbox-run` with its ruleset file, which is in the supervisor's
    /// sandbox directory, where the worker cannot write.
    pub fn with_sandbox(mut self, spec: &crate::sandbox::SandboxSpec) -> Self {
        self.sandbox = Some(std::sync::Arc::new(spec.git_sandbox()));
        self
    }

    /// Run git against `index` instead of the repository's index.
    pub fn with_index_file(mut self, index: PathBuf) -> Self {
        self.index_file = Some(index);
        self
    }

    pub async fn git(&self, args: &[&str]) -> Result<String> {
        self.git_input(args, None).await
    }

    /// Run git with `input` on its standard input.
    pub async fn git_stdin(&self, args: &[&str], input: &str) -> Result<String> {
        self.git_input(args, Some(input)).await
    }

    async fn git_input(&self, args: &[&str], input: Option<&str>) -> Result<String> {
        let start = std::time::Instant::now();
        loop {
            let r = run(&self.root, args, self.opts(), input).await;
            match &r {
                Err(e)
                    if args.first() == Some(&"config")
                        && format!("{e:#}").contains(CONFIG_LOCKED)
                        && start.elapsed() < CONFIG_LOCK_WAIT =>
                {
                    tokio::time::sleep(CONFIG_LOCK_GAP).await;
                }
                _ => return r,
            }
        }
    }

    /// Run git with `input` on its standard input and return its output as it
    /// is, for file contents.
    pub(crate) async fn git_bytes(&self, args: &[&str], input: Option<&str>) -> Result<Vec<u8>> {
        let out = self.output(args, input).await?;
        if !out.status.success() {
            return Err(git_failed(args, &out));
        }
        Ok(out.stdout)
    }

    async fn output(&self, args: &[&str], input: Option<&str>) -> Result<std::process::Output> {
        run_output(&self.root, args, self.opts(), input).await
    }

    async fn git_ok(&self, args: &[&str]) -> bool {
        self.git(args).await.is_ok()
    }

    /// Whether `reference` (a full ref name such as `refs/heads/main`) exists.
    /// `git show-ref --verify --quiet` exits 0 when the ref is present and 1
    /// when it is missing; any other exit status (such as a corrupt config, a
    /// missing repository, or a timeout) is returned as an error rather than
    /// `false`.
    pub(crate) async fn ref_exists(&self, reference: &str) -> Result<bool> {
        let args = ["show-ref", "--verify", "--quiet", reference];
        self.yes_or_no(&args).await
    }

    /// Run a git command that answers with its exit status: 0 is yes, 1 is
    /// no, and anything else is an error.
    async fn yes_or_no(&self, args: &[&str]) -> Result<bool> {
        let out = self.output(args, None).await?;
        match out.status.code() {
            Some(0) => Ok(true),
            Some(1) => Ok(false),
            _ => Err(git_failed(args, &out)),
        }
    }

    /// Whether commit `a` is `d` or an ancestor of it. An error when either
    /// commit is not in this repository. Ignores `refs/replace`, which only
    /// this repository has.
    pub(crate) async fn commit_precedes(&self, a: &str, d: &str) -> Result<bool> {
        let args = ["--no-replace-objects", "merge-base", "--is-ancestor", a, d];
        self.yes_or_no(&args).await
    }

    async fn config(&self, key: &str) -> Option<String> {
        self.git(&["config", "--get", key])
            .await
            .ok()
            .filter(|v| !v.is_empty())
    }

    /// The checked-out branch. Fails on a detached HEAD.
    pub async fn branch(&self) -> Result<String> {
        self.git(&["symbolic-ref", "--short", "-q", "HEAD"])
            .await
            .context("HEAD is detached; switch to a branch first")
    }

    pub async fn head(&self) -> Result<String> {
        self.git(&["rev-parse", "--verify", "HEAD"]).await
    }

    /// Fail if a merge, cherry-pick, revert, rebase or `git am` is in progress,
    /// if a cherry-pick or revert sequence has picks left, or if the index has
    /// unmerged paths. Committing during an operation concludes it with
    /// whatever is in the tree, conflict markers included; committing during
    /// a sequence publishes it half applied.
    async fn ensure_no_operation_in_progress(&self) -> Result<()> {
        // git can leave REBASE_HEAD behind after a rebase has finished (when
        // its last pick stopped on a conflict), so a rebase is detected by
        // its state directories, as git does. --git-path resolves them for a
        // linked worktree.
        for path in ["rebase-merge", "rebase-apply"] {
            let dir = self.git(&["rev-parse", "--git-path", path]).await?;
            let dir = PathBuf::from(dir);
            let dir = if dir.is_absolute() {
                dir
            } else {
                self.root.join(dir)
            };
            if dir.exists() {
                if path == "rebase-apply" && dir.join("applying").exists() {
                    bail!("a git am is in progress; finish or abort it before checkpointing");
                }
                bail!("a rebase is in progress; finish or abort it before checkpointing");
            }
        }
        // A range cherry-pick or revert resolved with `git commit` instead of
        // `--continue` removes CHERRY_PICK_HEAD or REVERT_HEAD but leaves the
        // sequencer directory with picks still to run.
        let seq = self.git(&["rev-parse", "--git-path", "sequencer"]).await?;
        let seq = PathBuf::from(seq);
        let seq = if seq.is_absolute() {
            seq
        } else {
            self.root.join(seq)
        };
        if seq.exists() {
            bail!(
                "a cherry-pick or revert sequence has picks left; run `git cherry-pick \
                 --continue` (or `git revert --continue`), or `--quit` to drop the remaining \
                 picks, before checkpointing"
            );
        }
        for (head, op) in [
            ("MERGE_HEAD", "merge"),
            ("CHERRY_PICK_HEAD", "cherry-pick"),
            ("REVERT_HEAD", "revert"),
        ] {
            if self.git_ok(&["rev-parse", "-q", "--verify", head]).await {
                bail!("a {op} is in progress; finish or abort it before checkpointing");
            }
        }
        if !self
            .git(&["diff", "--name-only", "--diff-filter=U"])
            .await?
            .is_empty()
        {
            bail!("the index has unmerged paths; resolve them before checkpointing");
        }
        Ok(())
    }

    /// Tracked files with changes, and untracked files not ignored.
    pub async fn status(&self) -> Result<Status> {
        // -z: NUL-separated, paths unquoted, so spaces and unusual
        // characters come through as they are.
        let out = self
            .git(&["status", "--porcelain=v1", "-z", "--untracked-files=all"])
            .await?;
        let mut st = Status::default();
        let mut entries = out.split('\0').filter(|e| !e.is_empty());
        while let Some(e) = entries.next() {
            let (code, path) = e.split_at(e.len().min(3));
            if code == "?? " {
                st.untracked.push(path.to_string());
            } else {
                st.tracked_changes = true;
                // A rename or copy is followed by its source path.
                if code.starts_with('R') || code.starts_with('C') {
                    entries.next();
                }
            }
        }
        Ok(st)
    }

    /// Where `branch` pushes, following git's own precedence:
    /// `branch.<b>.pushRemote`, then `remote.pushDefault`, then
    /// `branch.<b>.remote`, then `origin`. When pushing to the branch's
    /// upstream remote, the upstream's branch name is used.
    pub async fn push_target(&self, branch: &str) -> Result<PushTarget> {
        let upstream_remote = self.config(&format!("branch.{branch}.remote")).await;
        let push_remote = match self.config(&format!("branch.{branch}.pushRemote")).await {
            Some(r) => Some(r),
            None => self.config("remote.pushDefault").await,
        };
        let remote = push_remote
            .clone()
            .or_else(|| upstream_remote.clone())
            .unwrap_or_else(|| "origin".to_string());
        if remote == "." {
            bail!("branch {branch} tracks a local branch; set an upstream on a remote first");
        }
        let url = self
            .git(&["remote", "get-url", &remote])
            .await
            .with_context(|| format!("no remote named {remote:?}"))?;
        let push_urls = self
            .push_urls(&remote)
            .await
            .with_context(|| format!("no remote named {remote:?}"))?;
        if PROTECTED.contains(&branch) {
            bail!(
                "refusing to checkpoint on {branch}; call pickup, which puts the tree on the task branch task/<ref>"
            );
        }
        let merge = self
            .config(&format!("branch.{branch}.merge"))
            .await
            .map(|m| m.strip_prefix("refs/heads/").unwrap_or(&m).to_string());
        let to_upstream = upstream_remote.as_deref() == Some(remote.as_str());
        // Push to the upstream's branch when it is a task branch. A branch
        // created from main can inherit main's upstream
        // (branch.autoSetupMerge=inherit); then it gets its own remote
        // branch under its own name instead, and that becomes its upstream.
        let (remote_branch, set_upstream) = match merge {
            Some(m) if to_upstream && !PROTECTED.contains(&m.as_str()) => (m, false),
            Some(_) if to_upstream => (branch.to_string(), true),
            _ => (branch.to_string(), upstream_remote.is_none()),
        };
        if !valid_branch_name(&remote_branch) {
            bail!("upstream branch name {remote_branch:?} is not usable");
        }
        let transport = self.push_transport(&remote).await?;
        Ok(PushTarget {
            remote,
            url: redact_repo_url(&url),
            push_urls,
            transport,
            remote_branch,
            set_upstream,
        })
    }

    /// Every URL `git push <remote>` sends to, with credentials removed.
    /// These follow `remote.<remote>.pushurl` and `url.<base>.pushInsteadOf`,
    /// which plain `git remote get-url` does not print, and a remote can have
    /// several: `--all` lists them, where `--push` alone prints the first.
    pub async fn push_urls(&self, remote: &str) -> Result<Vec<String>> {
        Ok(self
            .git(&["remote", "get-url", "--push", "--all", remote])
            .await?
            .lines()
            .map(redact_repo_url)
            .collect())
    }

    /// `core.sshCommand` and `remote.<remote>.receivepack` as git reads them
    /// here, with their scopes: the last entry for each key in
    /// `git config --show-scope -z --list`, which is the one git uses.
    pub async fn push_transport(&self, remote: &str) -> Result<PushTransport> {
        let listed = self
            .git(&["config", "--show-scope", "-z", "--list"])
            .await?;
        let receive_pack = format!("remote.{remote}.receivepack");
        let mut t = PushTransport::default();
        // Each entry is `<scope>\0<key>\n<value>\0`, or `<scope>\0<key>\0`
        // for a key with no value. git prints the section and variable names
        // in lower case and the subsection (the remote's name) as written.
        let mut fields = listed.split('\0');
        while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
            let (key, value) = entry.split_once('\n').unwrap_or((entry, ""));
            let slot = if key == "core.sshcommand" {
                &mut t.ssh_command
            } else if key == receive_pack {
                &mut t.receive_pack
            } else {
                continue;
            };
            *slot = Some(ScopedValue {
                scope: scope.to_string(),
                value: value.to_string(),
            });
        }
        Ok(t)
    }

    /// Commit everything a checkpoint should include. Returns the new HEAD
    /// if a commit was made, or `None` if there was nothing to commit.
    ///
    /// Refuses protected branches, operations in progress, and untracked
    /// files unless `include_untracked`, so a checkpoint never publishes a
    /// file nobody decided to add. If the commit fails (a hook rejects it),
    /// the untracked files it staged are unstaged again.
    ///
    /// Paths in `exclude` (relative to the top of the tree; a directory
    /// covers everything under it) are left out of staging, and an entry
    /// already in the index or in HEAD is removed from the index, so the
    /// commit deletes it. A pre-commit hook can still stage one; a caller
    /// that must not publish it checks the commit it pushes.
    pub async fn commit_all(
        &self,
        branch: &str,
        message: &str,
        include_untracked: bool,
        exclude: &[&str],
    ) -> Result<Option<String>> {
        if PROTECTED.contains(&branch) {
            bail!(
                "refusing to checkpoint on {branch}; call pickup, which puts the tree on the task branch task/<ref>"
            );
        }
        self.ensure_no_operation_in_progress().await?;
        let mut st = self.status().await?;
        let excluded = |p: &str| {
            exclude
                .iter()
                .any(|x| p == *x || p.strip_prefix(x).is_some_and(|r| r.starts_with('/')))
        };
        st.untracked.retain(|p| !excluded(p));
        if !st.untracked.is_empty() && !include_untracked {
            bail!(
                "untracked files would be left out of the checkpoint: {}. Add them to .gitignore, \
                 or pass include_untracked=true to commit them",
                summarize(&st.untracked)
            );
        }
        let mut unstage = false;
        for x in exclude {
            let spec = format!(":(top,literal){x}");
            if !self
                .git(&["ls-files", "--cached", "--", &spec])
                .await?
                .is_empty()
            {
                unstage = true;
            }
        }
        if !st.tracked_changes && st.untracked.is_empty() && !unstage {
            return Ok(None);
        }
        // `git add` exits 1 when an exclude pathspec names an untracked path
        // that git ignores (dispatch's handoff file is in `info/exclude`),
        // and `--all` skips such a path anyway, so its pathspec is left out.
        let mut excludes = Vec::new();
        for x in exclude {
            // check-ignore takes paths, not pathspecs; git runs at the top
            // of the tree, which `exclude` is relative to.
            if !self.git_ok(&["check-ignore", "--quiet", "--", x]).await {
                excludes.push(format!(":(top,literal,exclude){x}"));
            }
        }
        let mut add = vec!["add".to_string(), "--all".to_string(), "--".to_string()];
        let mut rest = add.clone();
        add.push(":/".to_string());
        add.extend(self.submodule_excludes().await?);
        add.extend(excludes.iter().cloned());
        self.git(&add.iter().map(String::as_str).collect::<Vec<_>>())
            .await?;
        // In a tree that skips changes inside submodules, the add above
        // left them out; a moved or removed one is staged here, which does
        // not look inside it ([`Repo::submodule_excludes`]).
        if self.hides_dirty_submodules() {
            let moved = self.moved_submodules().await?;
            if !moved.is_empty() {
                rest.extend(moved);
                rest.extend(excludes);
                self.git(&rest.iter().map(String::as_str).collect::<Vec<_>>())
                    .await?;
            }
        }
        for x in exclude {
            let spec = format!(":(top,literal){x}");
            self.git(&[
                "rm",
                "-r",
                "-f",
                "--cached",
                "--quiet",
                "--ignore-unmatch",
                "--",
                &spec,
            ])
            .await?;
        }
        if self.git_ok(&["diff", "--cached", "--quiet"]).await {
            // Nothing staged. If the tree matches HEAD outside the excluded
            // paths, only those paths had changes (status counts their own
            // index state), and there is nothing to commit.
            let mut same = vec![
                "diff".to_string(),
                "--quiet".to_string(),
                "HEAD".to_string(),
                "--".to_string(),
                ":/".to_string(),
            ];
            same.extend(exclude.iter().map(|x| format!(":(top,literal,exclude){x}")));
            if st.untracked.is_empty()
                && self
                    .git_ok(&same.iter().map(String::as_str).collect::<Vec<_>>())
                    .await
            {
                return Ok(None);
            }
            // Status showed changes but nothing could be staged: content
            // inside a submodule, which has to be committed there.
            bail!(
                "there are changes git cannot stage from here (usually uncommitted work inside a \
                 submodule); commit them in the submodule first"
            );
        }
        if let Err(e) = self.git(&["commit", "--quiet", "--message", message]).await {
            if !st.untracked.is_empty() {
                let mut args = vec!["reset", "--quiet", "--"];
                args.extend(st.untracked.iter().map(String::as_str));
                let _ = self.git(&args).await;
            }
            return Err(e.context("commit failed"));
        }
        Ok(Some(self.head().await?))
    }

    /// Push `rev` (`HEAD`, or a commit id) to the target, then confirm the
    /// remote has that commit by asking the remote directly (not a
    /// remote-tracking ref, which may not exist). `--set-upstream` takes
    /// effect only when `rev` names a branch (or is `HEAD` on one); with a
    /// commit id the push succeeds and no upstream is set.
    pub async fn push(&self, t: &PushTarget, rev: &str) -> Result<()> {
        self.push_with(t, rev, true, None).await
    }

    /// `push` with `--no-verify`: the repository's pre-push hook does not
    /// run. Dispatch uses this for a worker's WIP commit.
    pub async fn push_no_verify(&self, t: &PushTarget, rev: &str) -> Result<()> {
        self.push_with(t, rev, false, None).await
    }

    /// `push_no_verify` that replaces the remote branch only if it is at
    /// `expected` (`--force-with-lease=refs/heads/<b>:<expected>`). Dispatch
    /// uses this for a worker that rewrote its branch's history.
    pub async fn push_no_verify_lease(
        &self,
        t: &PushTarget,
        rev: &str,
        expected: &str,
    ) -> Result<()> {
        self.push_with(t, rev, false, Some(expected)).await
    }

    /// The commit `<remote>/<branch>` is at, asked of the remote directly,
    /// or `None` if the remote has no such branch.
    pub async fn remote_branch_commit(&self, remote: &str, branch: &str) -> Result<Option<String>> {
        let listed = self
            .git(&["ls-remote", "--", remote, &format!("refs/heads/{branch}")])
            .await?;
        Ok(listed.split_whitespace().next().map(str::to_string))
    }

    async fn push_with(
        &self,
        t: &PushTarget,
        rev: &str,
        verify: bool,
        lease: Option<&str>,
    ) -> Result<()> {
        let commit = self.git(&["rev-parse", "--verify", rev]).await?;
        let commit = commit.trim();
        let refspec = format!("{rev}:refs/heads/{}", t.remote_branch);
        let lease = lease.map(|e| format!("--force-with-lease=refs/heads/{}:{e}", t.remote_branch));
        let mut args = vec!["push", "--quiet"];
        if !verify {
            args.push("--no-verify");
        }
        if let Some(l) = &lease {
            args.push(l);
        }
        if t.set_upstream {
            args.push("--set-upstream");
        }
        args.extend(["--", &t.remote, &refspec]);
        self.git(&args)
            .await
            .with_context(|| format!("push to {}/{} failed", t.remote, t.remote_branch))?;
        let remote_ref = format!("refs/heads/{}", t.remote_branch);
        let listed = self
            .git(&["ls-remote", "--", &t.remote, &remote_ref])
            .await?;
        let pushed = listed.split_whitespace().next().unwrap_or("");
        if pushed != commit {
            bail!(
                "{}/{} is at {pushed:?} after push, not {commit}",
                t.remote,
                t.remote_branch
            );
        }
        Ok(())
    }

    /// Check out `commit` for a pickup. With a branch, the local branch is
    /// created at the commit, or fast-forwarded to it; a local branch that
    /// has diverged from it is an error, so no local commits are lost.
    /// Without a branch, HEAD is detached at the commit. On failure, HEAD is
    /// left where it was.
    pub async fn checkout_handoff(
        &self,
        remote: &str,
        branch: Option<&str>,
        commit: &str,
    ) -> Result<()> {
        if !valid_commit_sha(commit) {
            bail!("handoff commit {commit:?} is not a commit id");
        }
        if let Some(b) = branch
            && !valid_branch_name(b)
        {
            bail!("handoff branch {b:?} is not a valid branch name");
        }
        if self.status().await?.tracked_changes {
            bail!("the working tree has uncommitted changes; commit or stash them before pickup");
        }
        self.fetch_containing(remote, branch, commit).await?;
        let full = self
            .git(&[
                "rev-parse",
                "--verify",
                "--end-of-options",
                &format!("{commit}^{{commit}}"),
            ])
            .await?;
        let Some(b) = branch else {
            self.git(&["switch", "--quiet", "--detach", &full]).await?;
            return Ok(());
        };
        let local = format!("refs/heads/{b}");
        if !self
            .git_ok(&["show-ref", "--verify", "--quiet", &local])
            .await
        {
            self.git(&["switch", "--quiet", "-c", b, &full]).await?;
            let upstream = format!("{remote}/{b}");
            // Tracking is a convenience: the remote branch may have been
            // deleted since the handoff, so its failure is ignored.
            let _ = self
                .git(&["branch", "--quiet", "--set-upstream-to", &upstream, b])
                .await;
            return Ok(());
        }
        if self.is_ancestor(&local, &full).await {
            let before = self.head().await?;
            let prev = self.branch().await.ok();
            self.git(&["switch", "--quiet", b]).await?;
            if let Err(e) = self.git(&["merge", "--quiet", "--ff-only", &full]).await {
                // Put HEAD back where it was before reporting the failure.
                let _ = match prev {
                    Some(p) => self.git(&["switch", "--quiet", &p]).await,
                    None => self.git(&["switch", "--quiet", "--detach", &before]).await,
                };
                return Err(e.context(format!("could not fast-forward {b}")));
            }
        } else if self.is_ancestor(&full, &local).await {
            // The local branch already contains the commit.
            self.git(&["switch", "--quiet", b]).await?;
        } else {
            bail!(
                "local branch {b} has diverged from the handoff commit {commit}; \
                 reconcile it by hand (the handoff commit is fetched)"
            );
        }
        Ok(())
    }

    /// The head commit of `remote`'s default branch, as `git ls-remote`
    /// shows it now. Changes no ref.
    pub async fn remote_head_commit(&self, remote: &str) -> Result<String> {
        let out = self.git(&["ls-remote", "--", remote, "HEAD"]).await?;
        out.lines()
            .filter_map(|l| l.split_once('\t'))
            .find(|(sha, name)| *name == "HEAD" && valid_commit_sha(sha))
            .map(|(sha, _)| sha.to_string())
            .with_context(|| format!("{remote} reports no HEAD"))
    }

    /// The default branch of `remote` and its commit, after fetching it. Uses
    /// `refs/remotes/<remote>/HEAD` when the clone recorded it, else asks the
    /// remote with `ls-remote --symref`.
    pub async fn remote_default_branch(&self, remote: &str) -> Result<(String, String)> {
        let name = match self
            .git(&[
                "symbolic-ref",
                "--short",
                "-q",
                &format!("refs/remotes/{remote}/HEAD"),
            ])
            .await
        {
            Ok(r) if !r.is_empty() => r
                .strip_prefix(&format!("{remote}/"))
                .unwrap_or(&r)
                .to_string(),
            _ => self.ask_default_branch(remote).await?,
        };
        let sha = self.fetch_branch(remote, &name).await?;
        Ok((name, sha))
    }

    /// Like [`Repo::remote_default_branch`], but always asks the remote which
    /// branch is its default. `refs/remotes/<remote>/HEAD` is local: it is set
    /// at clone time, `git remote set-head` changes it, and it stays as it was
    /// when the remote's default changes.
    pub(crate) async fn remote_default_branch_now(&self, remote: &str) -> Result<(String, String)> {
        let name = self.ask_default_branch(remote).await?;
        let sha = self.fetch_branch(remote, &name).await?;
        Ok((name, sha))
    }

    async fn ask_default_branch(&self, remote: &str) -> Result<String> {
        let out = self
            .git(&["ls-remote", "--symref", "--", remote, "HEAD"])
            .await?;
        out.lines()
            .find_map(|l| l.strip_prefix("ref: refs/heads/"))
            .and_then(|l| l.split_whitespace().next())
            .map(String::from)
            .context("the remote reports no default branch")
    }

    /// Fetch branch `name` of `remote` and return its commit.
    async fn fetch_branch(&self, remote: &str, name: &str) -> Result<String> {
        if !valid_branch_name(name) {
            bail!("default branch name {name:?} is not usable");
        }
        let refspec = format!("+refs/heads/{name}:refs/remotes/{remote}/{name}");
        self.git(&["fetch", "--quiet", "--", remote, &refspec])
            .await?;
        self.git(&[
            "rev-parse",
            "--verify",
            &format!("refs/remotes/{remote}/{name}"),
        ])
        .await
    }

    /// The local remote whose URL is `url`, compared after
    /// [`normalize_url`].
    pub async fn remote_for(&self, url: &str) -> Result<String> {
        let want = normalize_url(url);
        for r in self.git(&["remote"]).await?.lines() {
            let u = self.git(&["remote", "get-url", r]).await?;
            if normalize_url(&u) == want {
                return Ok(r.to_string());
            }
        }
        bail!(
            "no remote of {} points at {url}; clone it and run pickup from there",
            self.root.display()
        )
    }

    /// The remote a task with no handoff pushes to: the upstream remote of
    /// the repository's current branch, else its only remote, else `origin`.
    pub async fn default_remote(&self) -> Result<String> {
        if let Ok(b) = self.branch().await
            && let Ok(r) = self
                .git(&["config", "--get", &format!("branch.{b}.remote")])
                .await
            && !r.is_empty()
            && r != "."
        {
            return Ok(r);
        }
        let remotes: Vec<String> = self
            .git(&["remote"])
            .await?
            .lines()
            .map(String::from)
            .collect();
        match remotes.as_slice() {
            [only] => Ok(only.clone()),
            _ if remotes.iter().any(|r| r == "origin") => Ok("origin".into()),
            [] => bail!("{} has no remote to push to", self.root.display()),
            _ => bail!(
                "{} has several remotes and none is origin or the current branch's upstream",
                self.root.display()
            ),
        }
    }

    /// Put the tree on `branch` for a pickup of a task whose latest handoff
    /// has no commit. Refuses, leaving HEAD where it was, when tracked files
    /// have uncommitted changes. Otherwise, from whatever branch or detached
    /// HEAD the tree is on:
    ///
    /// - `branch` exists locally: switch to it as it is;
    /// - else `branch` exists on the remote: create it at the remote's tip;
    /// - else create it at the tip of the remote's default branch, fetched
    ///   first.
    ///
    /// A branch with no upstream gets `branch` on the remote as its upstream
    /// (in config; the remote branch need not exist yet), so `checkpoint`
    /// pushes there.
    pub async fn start_task_branch(
        &self,
        branch: &str,
        remote: Option<&str>,
    ) -> Result<TaskBranch> {
        if !valid_branch_name(branch) || PROTECTED.contains(&branch) {
            bail!("task branch name {branch:?} is not usable");
        }
        // A branch whose name differs only in case is the same file on a
        // case-insensitive filesystem; switching to one would leave HEAD
        // naming a ref git does not list.
        let heads = self
            .git(&["for-each-ref", "--format=%(refname:short)", "refs/heads/"])
            .await?;
        if let Some(other) = heads
            .lines()
            .find(|h| *h != branch && h.eq_ignore_ascii_case(branch))
        {
            bail!(
                "a local branch {other} differs from the task branch {branch} only in case; \
                 rename or delete it, then pickup again"
            );
        }
        let already = self.branch().await.ok().as_deref() == Some(branch);
        if !already && self.status().await?.tracked_changes {
            bail!(
                "the working tree has uncommitted changes, so no task branch was created; \
                 commit or stash them, or create {branch} yourself"
            );
        }
        let remote = match remote {
            Some(r) => r.to_string(),
            None => self.default_remote().await?,
        };
        let url = self
            .git(&["remote", "get-url", &remote])
            .await
            .with_context(|| format!("no remote named {remote:?}"))?;
        let local = format!("refs/heads/{branch}");
        let tracking = format!("refs/remotes/{remote}/{branch}");
        let how = if already {
            format!("already on {branch}")
        } else if self
            .git_ok(&["show-ref", "--verify", "--quiet", &local])
            .await
        {
            self.git(&["switch", "--quiet", branch]).await?;
            format!("switched to the existing local branch {branch}")
        } else if !self
            .git(&["ls-remote", "--heads", "--", &remote, &local])
            .await?
            .is_empty()
        {
            let refspec = format!("+{local}:{tracking}");
            self.git(&["fetch", "--quiet", "--", &remote, &refspec])
                .await?;
            self.git(&["switch", "--quiet", "--no-track", "-c", branch, &tracking])
                .await?;
            format!("created {branch} at {remote}/{branch}")
        } else {
            let (default, sha) = self.remote_default_branch(&remote).await?;
            self.git(&["switch", "--quiet", "--no-track", "-c", branch, &sha])
                .await?;
            format!("created {branch} at {remote}/{default} ({sha})")
        };
        if self
            .config(&format!("branch.{branch}.remote"))
            .await
            .is_none()
        {
            self.git(&["config", &format!("branch.{branch}.remote"), &remote])
                .await?;
            self.git(&["config", &format!("branch.{branch}.merge"), &local])
                .await?;
        }
        Ok(TaskBranch {
            url: redact_repo_url(&url),
            branch: branch.to_string(),
            commit: self.head().await?,
            how,
        })
    }

    async fn is_ancestor(&self, a: &str, d: &str) -> bool {
        self.git_ok(&["merge-base", "--is-ancestor", a, d]).await
    }

    /// Fetch so that `commit` is present and reachable from a ref on
    /// `remote`. Tries the named branch first, then the whole remote (the
    /// branch may have been deleted after the handoff). A commit that is
    /// only present locally is not enough: the next person could not fetch
    /// it either.
    pub(crate) async fn fetch_containing(
        &self,
        remote: &str,
        branch: Option<&str>,
        commit: &str,
    ) -> Result<()> {
        if let Some(b) = branch {
            let refspec = format!("+refs/heads/{b}:refs/remotes/{remote}/{b}");
            if self
                .git_ok(&["fetch", "--quiet", "--", remote, &refspec])
                .await
                && self.on_remote(remote, commit).await
            {
                return Ok(());
            }
        }
        self.git(&["fetch", "--quiet", "--", remote]).await?;
        if !self.on_remote(remote, commit).await {
            bail!("commit {commit} is not on any branch of {remote}; was it pushed?");
        }
        Ok(())
    }

    /// Fetch from `remote` and tell whether a handoff's `commit` was pushed
    /// there, as far as this repository can tell (AB-4705). Only a branch
    /// the remote has now is proof: the handoff's `branch` is fetched
    /// first (one deleted on the remote is no error), then every branch,
    /// into `refs/remotes/<remote>/*` whatever the repository's refspecs
    /// say (`--refmap=` keeps git from also applying them), and
    /// `git ls-remote --heads` tells which of those refs are of a branch
    /// the remote has now.
    /// A remote-tracking ref of a branch deleted since (kept, as the fetch
    /// does not prune) or the reflog of the handoff branch's
    /// remote-tracking ref is not proof: either can come from another
    /// repository the remote pointed at once. They are named in the
    /// warning only when the commit shares history with a live branch.
    pub(crate) async fn pushed_to(
        &self,
        remote: &str,
        branch: Option<&str>,
        commit: &str,
    ) -> Result<HandoffCommit> {
        if let Some(b) = branch {
            let tracking = format!("refs/remotes/{remote}/{b}");
            let refspec = format!("+refs/heads/{b}:{tracking}");
            if self
                .git_ok(&["fetch", "--quiet", "--refmap=", "--", remote, &refspec])
                .await
                && self.is_ancestor(commit, &tracking).await
            {
                return Ok(HandoffCommit::Yes);
            }
        }
        if let Err(e) = self.fetch_every_branch(remote).await {
            let hint = match ref_conflict(&format!("{e:#}")) {
                Some(RefConflict::InTheWay) => format!(
                    ". A remote-tracking ref of a branch deleted on {remote} is in the way of \
                     a new one; run `git remote prune {remote}` in {} and dispatch again",
                    self.root.display()
                ),
                Some(RefConflict::Moved) | None => String::new(),
            };
            return Err(e.context(format!(
                "fetching the branches of {remote}, to check that the handoff's commit \
                 {commit} was pushed there{hint}"
            )));
        }
        let listed = self
            .git(&["ls-remote", "--heads", "--", remote])
            .await
            .with_context(|| format!("listing the branches of {remote}"))?;
        let live: std::collections::HashSet<String> = listed
            .lines()
            .filter_map(|l| {
                let (_, name) = l.split_once('\t')?;
                let b = name.strip_prefix("refs/heads/")?;
                Some(format!("refs/remotes/{remote}/{b}"))
            })
            .collect();
        // The remote-tracking refs of live branches, by name only: the
        // forced fetch has just set each of them to what the remote had.
        // Comparing commits too would drop a branch that moved since the
        // fetch, and could then refuse a commit that is on it. What
        // remains is a stale ref whose branch is made again on the remote
        // between the fetch and the list: it counts as live at its old
        // commit, for this one dispatch.
        let local = self
            .git(&[
                "for-each-ref",
                "--format=%(refname) %(objectname)",
                &format!("refs/remotes/{remote}/"),
            ])
            .await?;
        let live_shas: Vec<&str> = local
            .lines()
            .filter_map(|l| l.split_once(' '))
            .filter(|(r, _)| live.contains(*r))
            .map(|(_, sha)| sha)
            .collect();
        if self
            .git(&["cat-file", "-e", &format!("{commit}^{{commit}}")])
            .await
            .is_err()
        {
            return Ok(HandoffCommit::Missing);
        }
        // The commits that would be new to the remote, and the boundary
        // (`-<sha>`) where the commit's history meets its live branches.
        let not: String = live_shas.iter().map(|s| format!("^{s}\n")).collect();
        let walked = self
            .git_stdin(&["rev-list", "--boundary", commit, "--stdin"], &not)
            .await?;
        let new = walked.lines().filter(|l| !l.starts_with('-')).count();
        if new == 0 {
            return Ok(HandoffCommit::Yes);
        }
        let shared = walked.lines().any(|l| l.starts_with('-'));
        let shallow = self
            .git(&["rev-parse", "--is-shallow-repository"])
            .await?
            .trim()
            == "true";
        if !shared && !live_shas.is_empty() && !shallow {
            return Ok(HandoffCommit::Unrelated);
        }
        let seen = if shared {
            self.seen_on(remote, branch, commit, &live).await?
        } else {
            None
        };
        Ok(HandoffCommit::Unknown { new, seen })
    }

    /// Fetch every branch of `remote` into `refs/remotes/<remote>/*`,
    /// without pruning. Another fetch in this repository can move a ref
    /// while this one runs, and git then refuses to update it. This one is
    /// then run once more, and only once: it reads the ref anew.
    async fn fetch_every_branch(&self, remote: &str) -> Result<()> {
        let all = format!("+refs/heads/*:refs/remotes/{remote}/*");
        let args = [
            "fetch",
            "--quiet",
            "--no-prune",
            "--refmap=",
            "--",
            remote,
            &all,
        ];
        if let Err(e) = self.git(&args).await {
            if ref_conflict(&format!("{e:#}")) != Some(RefConflict::Moved) {
                return Err(e);
            }
            self.git(&args).await?;
        }
        Ok(())
    }

    /// A remote-tracking ref of `remote` that has `commit` but is of no
    /// live branch, or else the reflog of `branch`'s remote-tracking ref
    /// when an entry has it: where this repository saw `commit` on the
    /// remote before (AB-4705).
    async fn seen_on(
        &self,
        remote: &str,
        branch: Option<&str>,
        commit: &str,
        live: &std::collections::HashSet<String>,
    ) -> Result<Option<String>> {
        let head = format!("refs/remotes/{remote}/HEAD");
        let stale = self
            .git(&[
                "for-each-ref",
                "--format=%(refname)",
                "--contains",
                commit,
                &format!("refs/remotes/{remote}/"),
            ])
            .await?;
        if let Some(r) = stale.lines().find(|r| *r != head && !live.contains(*r)) {
            return Ok(Some(format!(
                "it is on {r}, whose branch {remote} no longer has"
            )));
        }
        let Some(b) = branch else {
            return Ok(None);
        };
        let tracking = format!("refs/remotes/{remote}/{b}");
        let logged = self
            .git(&["log", "--walk-reflogs", "--format=%H", &tracking, "--"])
            .await
            .unwrap_or_default();
        let mut tried = std::collections::HashSet::new();
        for entry in logged.lines().filter(|l| tried.insert(*l)) {
            if self.is_ancestor(commit, entry).await {
                return Ok(Some(format!(
                    "the reflog of {tracking} has it, so {b} was moved away from it"
                )));
            }
        }
        Ok(None)
    }

    async fn on_remote(&self, remote: &str, commit: &str) -> bool {
        let pattern = format!("refs/remotes/{remote}/");
        self.git(&[
            "for-each-ref",
            "--count=1",
            "--format=%(refname)",
            "--contains",
            commit,
            &pattern,
        ])
        .await
        .is_ok_and(|out| !out.is_empty())
    }
}

/// Why `git fetch` could not lock a ref, as its message says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RefConflict {
    /// A ref of another name is in the way (`t` of `t/sub`): `cannot
    /// create`. Pruning helps when that ref's branch is deleted.
    InTheWay,
    /// Another process moved the ref since this fetch read it: `is at X
    /// but expected Y`. Another fetch helps.
    Moved,
}

/// The [`RefConflict`] in a failed fetch's message. With both, the ref in
/// the way decides, as another fetch would fail on it again.
fn ref_conflict(message: &str) -> Option<RefConflict> {
    if !message.contains("cannot lock ref") {
        None
    } else if message.contains("cannot create") {
        Some(RefConflict::InTheWay)
    } else if message.contains("but expected") {
        Some(RefConflict::Moved)
    } else {
        None
    }
}

/// What [`Repo::pushed_to`] found about a handoff's commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandoffCommit {
    /// On a branch the remote has now.
    Yes,
    /// Not in this repository even after the fetch.
    Missing,
    /// On no live branch of the remote, which has some, and its history
    /// shares no commit with any of them: it was pushed to another
    /// repository, or to none. A remote-tracking ref or a reflog entry
    /// that has it does not change that.
    Unrelated,
    /// On no live branch, but its history meets one (or the remote has
    /// none, or this repository is shallow), so it may be on a branch
    /// deleted after a squash merge or force-pushed. `new` is the number
    /// of its commits on no live branch; `seen` says where this repository
    /// saw it on the remote before, if it did.
    Unknown { new: usize, seen: Option<String> },
}

/// Where [`Repo::start_task_branch`] left the tree.
#[derive(Debug, Clone)]
pub struct TaskBranch {
    /// The remote's URL, credentials removed.
    pub url: String,
    pub branch: String,
    pub commit: String,
    /// What was done, e.g. "created task/ab-1 at origin/main (<sha>)".
    pub how: String,
}

#[derive(Debug, Default)]
pub struct Status {
    pub tracked_changes: bool,
    pub untracked: Vec<String>,
}

fn summarize(paths: &[String]) -> String {
    if paths.len() <= LIST_LIMIT {
        paths.join(", ")
    } else {
        format!(
            "{} and {} more",
            paths[..LIST_LIMIT].join(", "),
            paths.len() - LIST_LIMIT
        )
    }
}

#[cfg(test)]
static FAIL_NEXT_SHOW_REF: std::sync::Mutex<std::collections::BTreeSet<PathBuf>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Make the next `git show-ref` invocation in `dir` fail with exit status 128,
/// so tests can exercise a transient `show-ref` error without breaking
/// `Repo::open` or a subsequent `show-ref` call.
#[cfg(test)]
pub(crate) fn fail_next_show_ref(dir: &Path) {
    let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    FAIL_NEXT_SHOW_REF.lock().unwrap().insert(key);
}

/// `args` with `--ignore-submodules=dirty` after the subcommand when it is
/// `status` or `diff` ([`JOB_TREE_SUBMODULE_CONFIG`] says when, and why
/// not `all`).
fn job_tree_args<'a>(args: &[&'a str]) -> Vec<&'a str> {
    let mut out: Vec<&str> = args.to_vec();
    if let Some(i) = args.iter().position(|a| !a.starts_with('-'))
        && matches!(args[i], "status" | "diff")
    {
        out.insert(i + 1, "--ignore-submodules=dirty");
    }
    out
}

/// The subcommand in `args`: the first argument that is not an option.
fn subcommand<'a>(args: &[&'a str]) -> Option<&'a str> {
    args.iter().find(|a| !a.starts_with('-')).copied()
}

async fn run_output(
    dir: &Path,
    args: &[&str],
    opts: RunOpts<'_>,
    input: Option<&str>,
) -> Result<std::process::Output> {
    let RunOpts {
        batch_ssh,
        strip_billing_env,
        index_file,
        hooks_path,
        sandbox,
        job_tree,
        hide_dirty_submodules,
        git_dir,
        pinned,
    } = opts;
    let sandbox =
        sandbox.filter(|_| !subcommand(args).is_some_and(|c| NETWORK_COMMANDS.contains(&c)));
    let hide_dirty = job_tree && hide_dirty_submodules;
    let args_owned;
    let args: &[&str] = if hide_dirty {
        args_owned = job_tree_args(args);
        &args_owned
    } else {
        args
    };
    #[cfg(test)]
    if args.first() == Some(&"show-ref") {
        let key = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        if FAIL_NEXT_SHOW_REF.lock().unwrap().remove(&key) {
            use std::os::unix::process::ExitStatusExt;
            return Ok(std::process::Output {
                status: std::process::ExitStatus::from_raw(128 << 8),
                stdout: Vec::new(),
                stderr: b"fatal: injected show-ref failure\n".to_vec(),
            });
        }
    }
    let mut cmd = match sandbox {
        Some(sb) => sb.command("git"),
        None => Command::new("git"),
    };
    if job_tree {
        for kv in JOB_TREE_CONFIG {
            cmd.arg("-c").arg(kv);
        }
    }
    if hide_dirty {
        cmd.arg("-c").arg(JOB_TREE_SUBMODULE_CONFIG);
    }
    if job_tree {
        // A worker's `refs/replace` would otherwise change which commits
        // and trees the supervisor's checks of its history read.
        cmd.env("GIT_NO_REPLACE_OBJECTS", "1");
        // A clone's promisor remote, which the worker can name in its
        // config, would otherwise start its upload-pack to fetch a missing
        // object.
        cmd.env("GIT_NO_LAZY_FETCH", "1");
        // No opportunistic index refresh, here or in the git a `status`
        // starts in a submodule, which inherits this variable but not the
        // pinned `GIT_DIR`: a submodule whose `.git` names another clone
        // would otherwise have that clone's index rewritten (AB-4850).
        // Commands that write the index (`add`, `commit`) still take its
        // lock.
        cmd.env("GIT_OPTIONAL_LOCKS", "0");
    }
    if let Some(h) = hooks_path {
        let mut kv = std::ffi::OsString::from("core.hooksPath=");
        kv.push(h);
        cmd.arg("-c").arg(kv);
    }
    cmd.arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(if input.is_some() {
            std::process::Stdio::piped()
        } else {
            std::process::Stdio::null()
        })
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let outlive = OUTLIVE_CALLER.load(std::sync::atomic::Ordering::Relaxed);
    if outlive {
        cmd.process_group(0).kill_on_drop(false);
    } else {
        cmd.kill_on_drop(true);
    }
    if args.first() == Some(&"config") {
        // `Repo::git_input` matches `git config`'s stderr against
        // `CONFIG_LOCKED`, which git translates under other locales.
        cmd.env("LC_ALL", "C");
    }
    if batch_ssh {
        cmd.env("GIT_SSH_COMMAND", "ssh -o BatchMode=yes");
    }
    if let Some(i) = index_file {
        cmd.env("GIT_INDEX_FILE", i);
    }
    if git_dir {
        cmd.env("GIT_DIR", dir);
    }
    if let Some(p) = pinned {
        cmd.env("GIT_DIR", &p.git_dir)
            .env("GIT_WORK_TREE", &p.work_tree);
        match &p.common_dir {
            Some(c) => cmd.env("GIT_COMMON_DIR", c),
            None => cmd.env_remove("GIT_COMMON_DIR"),
        };
    }
    if strip_billing_env {
        for (k, _) in std::env::vars_os() {
            if k.to_str().is_some_and(crate::config::is_billing_var) {
                cmd.env_remove(k);
            }
        }
    }
    let mut child = cmd.spawn().context("could not run git")?;
    // With `outlive`, git leads its own group; the timeout kills that group.
    let pgid = child.id().filter(|_| outlive);
    let exec = async move {
        if let (Some(data), Some(mut stdin)) = (input, child.stdin.take()) {
            use tokio::io::AsyncWriteExt;
            // git may exit before reading everything; its status says why.
            let data = data.to_owned();
            let write = tokio::spawn(async move {
                let _ = stdin.write_all(data.as_bytes()).await;
            });
            let out = child.wait_with_output().await;
            let _ = write.await;
            return out;
        }
        child.wait_with_output().await
    };
    match tokio::time::timeout(GIT_TIMEOUT, exec).await {
        Ok(out) => out.context("could not run git"),
        Err(_) => {
            if let Some(pg) = pgid {
                // SAFETY: killpg has no memory-safety preconditions.
                unsafe {
                    libc::killpg(pg as i32, libc::SIGKILL);
                }
            }
            bail!("git {} timed out after {GIT_TIMEOUT:?}", args.join(" "));
        }
    }
}

fn git_failed(args: &[&str], out: &std::process::Output) -> anyhow::Error {
    // Some commands (commit) explain themselves on stdout.
    let mut msg = String::from_utf8_lossy(&out.stderr).trim().to_string();
    if msg.is_empty() {
        msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
    }
    if msg.is_empty() {
        anyhow::anyhow!("git {} failed: {}", args.join(" "), out.status)
    } else {
        anyhow::anyhow!("git {} failed: {msg}", args.join(" "))
    }
}

async fn run(dir: &Path, args: &[&str], opts: RunOpts<'_>, input: Option<&str>) -> Result<String> {
    let out = run_output(dir, args, opts, input).await?;
    if !out.status.success() {
        return Err(git_failed(args, &out));
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim_end().to_string())
}

pub use autobahn_types::repo::normalize_url;

/// The most of a `.git` file or a `gitdir` file [`job_tree_git_dir`] reads;
/// a longer one is refused.
const GITDIR_FILE_CAP: u64 = 4096;

/// The bytes of the regular file at `path`, opened with `O_NOFOLLOW` (a
/// symlink is refused) and without blocking on a FIFO. A file over `cap`
/// bytes is refused.
fn read_capped(path: &Path, cap: u64) -> Result<Vec<u8>> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    if !f.metadata()?.is_file() {
        bail!("{} is not a regular file", path.display());
    }
    let mut bytes = Vec::new();
    f.take(cap + 1)
        .read_to_end(&mut bytes)
        .with_context(|| format!("reading {}", path.display()))?;
    if bytes.len() as u64 > cap {
        bail!("{} is longer than {cap} bytes", path.display());
    }
    Ok(bytes)
}

/// The text of the regular file at `path`, read by [`read_capped`], with
/// the trailing newlines and carriage returns stripped, as git strips them
/// from a `.git` file and nothing else. A file over [`GITDIR_FILE_CAP`]
/// bytes, or one with a newline, carriage return or NUL left in it, is
/// refused.
fn read_gitdir_file(path: &Path) -> Result<String> {
    let mut bytes = read_capped(path, GITDIR_FILE_CAP)?;
    while matches!(bytes.last(), Some(b'\n' | b'\r')) {
        bytes.pop();
    }
    if bytes.iter().any(|b| matches!(b, b'\n' | b'\r' | 0)) {
        bail!("{} has more than one line", path.display());
    }
    String::from_utf8(bytes).with_context(|| format!("{} is not UTF-8", path.display()))
}

/// Fail unless every loose branch, tag and stash ref under the git
/// directory `git_dir` can be read. `git for-each-ref` exits 0 without
/// naming a ref it cannot read: it warns about a truncated ref file and
/// says nothing about a directory it cannot open, so a caller that must
/// not miss a ref checks the files first. A file in `packed-refs` needs no
/// check: git fails on one it cannot read.
///
/// git also skips, with a warning or without one, a file whose ref name it
/// refuses (`a..b`, a name with a part that starts with a dot), so the
/// commit it names is not counted; such a file is refused, and so is
/// anything that is neither a directory nor a regular file. Two names git
/// skips are let through, as git leaves the one there itself and the
/// macOS Finder the other: a name that ends in `.lock`, and `.DS_Store`.
/// A repository with reftable refs is refused, as its `refs/heads` is a
/// file with other text; a job's own clone is made with the files format
/// (AB-5491).
fn check_loose_refs(git_dir: &Path) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let refs = git_dir.join("refs");
    let mut todo = vec![refs.join("heads"), refs.join("tags"), refs.join("stash")];
    while let Some(p) = todo.pop() {
        let ctx = || format!("a ref of the clone cannot be read: {}", p.display());
        let name = p.file_name().map(|n| n.as_bytes()).unwrap_or_default();
        if name.ends_with(b".lock") || name == b".DS_Store" {
            continue;
        }
        let meta = match std::fs::symlink_metadata(&p) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(ctx),
        };
        let rel = p.strip_prefix(git_dir).unwrap_or(&p);
        if !is_ref_name(rel.as_os_str().as_bytes()) {
            bail!("{}: git refuses its name", ctx());
        }
        if meta.is_dir() {
            for e in std::fs::read_dir(&p).with_context(ctx)? {
                todo.push(e.with_context(ctx)?.path());
            }
            continue;
        }
        let text = read_gitdir_file(&p).with_context(ctx)?;
        let object = matches!(text.len(), 40 | 64)
            && text.bytes().all(|b| b.is_ascii_hexdigit())
            && text.bytes().any(|b| b != b'0');
        if !object && !text.starts_with("ref: ") {
            bail!("{}: it names no object", ctx());
        }
    }
    Ok(())
}

/// Whether `name`, a full ref name such as `refs/heads/main`, passes the
/// rules of `git check-ref-format`: no part is empty, starts with a dot or
/// ends in `.lock`; the name has no `..`, no `@{`, no control character,
/// space or any of `~^:?*[\`, and does not end in a dot.
fn is_ref_name(name: &[u8]) -> bool {
    let has = |pair: &[u8]| name.windows(2).any(|w| w == pair);
    !has(b"..")
        && !has(b"@{")
        && !name.ends_with(b".")
        && !name
            .iter()
            .any(|b| *b <= b' ' || *b == 0x7f || b"~^:?*[\\".contains(b))
        && name
            .split(|b| *b == b'/')
            .all(|c| !c.is_empty() && !c.starts_with(b".") && !c.ends_with(b".lock"))
}

/// `p` resolved against `base` when it is relative, then canonicalized.
fn resolve_in(base: &Path, p: &str) -> Result<PathBuf> {
    let p = Path::new(p);
    let p = if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    };
    p.canonicalize()
        .with_context(|| format!("resolving {}", p.display()))
}

/// A job tree's directories, as [`job_tree_git_dir`] found them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobTreeDirs {
    /// The worktree, canonicalized.
    pub work_tree: PathBuf,
    /// Its git directory: `<work_tree>/.git` for an own clone, the
    /// registered `<common_dir>/worktrees/<name>` for a linked worktree.
    pub git_dir: PathBuf,
    /// The shared repository's git directory, for a linked worktree.
    pub common_dir: Option<PathBuf>,
}

/// The directories of the job tree at `worktree`, found by reading files
/// rather than by running git, so that a `.git` the worker rewrote cannot
/// send the supervisor's git, or its file operations, outside the job
/// (AB-2546). Git run afterwards gets them set
/// ([`Repo::open_checked_job_tree`]) and does not resolve them again.
///
/// `worktree` itself must not be a symlink; the directories above it may
/// be. Two layouts are accepted, and anything else is an error:
///
/// - with `own_clone` (the job's spec has a sandbox), a sandboxed job's own
///   clone: `.git` is a directory (not a symlink) with no `commondir`
///   file ([`crate::dispatch::is_own_clone`]);
/// - a linked worktree of the shared repository whose common git
///   directory is `common_dir`: `.git` is a regular file (not a symlink)
///   holding one `gitdir:` line, read as git reads it, that names a
///   directory directly in `<common_dir>/worktrees`, and that directory's
///   `gitdir` file names this `.git` back, as `git worktree add` leaves
///   them; what git follows from that directory is checked too
///   ([`check_registered_dir`]).
///
/// The paths are canonicalized.
pub fn job_tree_git_dir(
    worktree: &Path,
    common_dir: Option<&Path>,
    own_clone: bool,
) -> Result<JobTreeDirs> {
    let m = std::fs::symlink_metadata(worktree)
        .with_context(|| format!("reading {}", worktree.display()))?;
    if !m.is_dir() {
        bail!(
            "{} is not a directory (or is a symlink)",
            worktree.display()
        );
    }
    let (Some(parent), Some(name)) = (worktree.parent(), worktree.file_name()) else {
        bail!("{} has no parent directory", worktree.display());
    };
    let parent = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let wt = parent
        .canonicalize()
        .with_context(|| format!("resolving {}", parent.display()))?
        .join(name);
    let dot = wt.join(".git");
    let m =
        std::fs::symlink_metadata(&dot).with_context(|| format!("reading {}", dot.display()))?;
    if m.is_dir() {
        if !own_clone {
            bail!(
                "{} is a directory, and this job has no own clone",
                dot.display()
            );
        }
        if std::fs::symlink_metadata(dot.join("commondir")).is_ok() {
            bail!(
                "{} has a commondir file, which a job's own clone does not",
                dot.display()
            );
        }
        return Ok(JobTreeDirs {
            work_tree: wt,
            git_dir: dot,
            common_dir: None,
        });
    }
    if !m.is_file() {
        bail!(
            "{} is neither a directory nor a regular file",
            dot.display()
        );
    }
    let line = read_gitdir_file(&dot)?;
    let Some(target) = line.strip_prefix("gitdir: ") else {
        bail!("{} has no gitdir line", dot.display());
    };
    let Some(common) = common_dir else {
        bail!(
            "{} is a linked worktree's, and there is no shared repository to check it against",
            dot.display()
        );
    };
    let gd = resolve_in(&wt, target)?;
    let common = common
        .canonicalize()
        .with_context(|| format!("resolving {}", common.display()))?;
    let registry = common.join("worktrees");
    if gd.parent() != Some(registry.as_path()) {
        bail!(
            "{} points at {}, which is not in {}",
            dot.display(),
            gd.display(),
            registry.display()
        );
    }
    let back = read_gitdir_file(&gd.join("gitdir"))?;
    if resolve_in(&gd, &back).ok().as_deref() != Some(dot.as_path()) {
        bail!(
            "{} points at {}, which is registered for another worktree",
            dot.display(),
            gd.display()
        );
    }
    check_registered_dir(&gd, &common)?;
    Ok(JobTreeDirs {
        work_tree: wt,
        git_dir: gd,
        common_dir: Some(common),
    })
}

/// The most entries [`check_registered_dir`] looks at before it refuses.
const REGISTERED_DIR_CAP: usize = 100_000;

/// The most of a `reftable/tables.list` [`check_registered_dir`] reads; a
/// longer one is refused. git keeps the list to a few lines.
const TABLES_LIST_CAP: u64 = 1 << 20;

/// Fail unless git, given the registered git directory `gd` of a linked
/// worktree of the repository whose common git directory is `common`,
/// reaches only `gd` and `common` through it (AB-5865):
///
/// - `gd/commondir` is a regular file naming `common`, read as git reads
///   it. git's files ref backend reads it even with `GIT_COMMON_DIR` set,
///   so the pinned directories alone do not stop it: a `commondir` naming
///   another repository has the job's branch read, and the finish commit's
///   ref written, there.
/// - Nothing in `gd` is a symlink, a hard link (a regular file with more
///   than one link) or a FIFO or device. git writes through a symlinked
///   `index` (its lock follows the link) and appends to a symlinked or
///   hard-linked reflog (`logs/HEAD`, or `logs` itself). `git worktree add`
///   makes no hard link, and one symlink, accepted here: `HEAD`, when
///   `core.preferSymlinkRefs` is set ([`is_branch_link`]). A Unix socket is
///   accepted too: git's fsmonitor daemon keeps one there.
/// - `gd/reftable/tables.list`, in a repository with the reftable format,
///   names only files beside it: git joins each line to that directory.
///
/// A name ending in `.lock` is not checked: git creates a lock with
/// `O_EXCL`, so one already there, of any kind, holds git off and is not
/// written through; S9 recovery removes a leftover `index.lock` without
/// following it. `gd/modules`, where a submodule's git directory lives, is
/// checked itself and not walked: git reaches it only through a
/// submodule's `.git` file in the work tree, which the worker writes
/// anyway, and its objects can be many.
fn check_registered_dir(gd: &Path, common: &Path) -> Result<()> {
    let cd = gd.join("commondir");
    let text = read_gitdir_file(&cd)?;
    if resolve_in(gd, &text).ok().as_deref() != Some(common) {
        bail!(
            "{} does not name {}, the repository that registered the worktree",
            cd.display(),
            common.display()
        );
    }
    walk_registered_dir(gd, REGISTERED_DIR_CAP, |_| {})?;
    let list = gd.join("reftable/tables.list");
    match read_capped(&list, TABLES_LIST_CAP) {
        Ok(b) if b.contains(&b'/') => {
            bail!("{} names a table outside its directory", list.display())
        }
        Ok(_) => Ok(()),
        Err(e) if is_not_found(&e) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Whether `e` is an I/O error that says a file is not there.
fn is_not_found(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
}

/// The walk of [`check_registered_dir`]: fail on an entry of `gd` it does
/// not accept, or on more than `cap` entries. An entry that is gone when it
/// is read is skipped, since a git command still running there creates and
/// removes files; `gd` itself must be there. `before` is called with each
/// path before it is read, for the tests.
fn walk_registered_dir(gd: &Path, cap: usize, mut before: impl FnMut(&Path)) -> Result<()> {
    use std::io::ErrorKind::NotFound;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    let (modules, head) = (gd.join("modules"), gd.join("HEAD"));
    let mut todo = vec![gd.to_path_buf()];
    let mut seen = 0usize;
    while let Some(dir) = todo.pop() {
        let ctx = || format!("reading {}", dir.display());
        before(&dir);
        let entries = match std::fs::read_dir(&dir) {
            Err(e) if e.kind() == NotFound && dir != gd => continue,
            r => r.with_context(ctx)?,
        };
        for e in entries {
            let p = e.with_context(ctx)?.path();
            seen += 1;
            if seen > cap {
                bail!("{} holds more than {cap} entries", gd.display());
            }
            if p.extension().is_some_and(|x| x == "lock") {
                continue;
            }
            before(&p);
            let m = match std::fs::symlink_metadata(&p) {
                Err(e) if e.kind() == NotFound => continue,
                r => r.with_context(|| format!("reading {}", p.display()))?,
            };
            let t = m.file_type();
            if t.is_symlink() {
                if p != head || !is_branch_link(&p) {
                    bail!("{} is a symlink", p.display());
                }
            } else if t.is_dir() {
                if p != modules {
                    todo.push(p);
                }
            } else if t.is_socket() {
                // `fsmonitor--daemon.ipc`. Job-tree git runs with
                // `core.fsmonitor=false` ([`JOB_TREE_CONFIG`]) and does not
                // connect to it; `git worktree remove --force` reads no
                // index, so it asks no fsmonitor either.
            } else if !t.is_file() {
                bail!("{} is neither a file nor a directory", p.display());
            } else if m.nlink() > 1 {
                bail!("{} is a hard link", p.display());
            }
        }
    }
    Ok(())
}

/// Whether the symlink at `p`, a `HEAD`, is one git makes with
/// `core.preferSymlinkRefs`: its text is the full name of a branch. git
/// then takes the text as the name and does not follow the link. It does
/// follow one whose text is not a valid ref name (a `..` in it, for
/// example), so the text must pass the rules of `git check-ref-format`.
fn is_branch_link(p: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(text) = std::fs::read_link(p) else {
        return false;
    };
    let text = text.as_os_str().as_bytes();
    text.starts_with(b"refs/heads/") && is_ref_name(text)
}

/// The job tree at `worktree` of the shared repository at `repo_root`,
/// checked ([`job_tree_git_dir`]; an own clone only for a job with a
/// `sandbox`) and opened with the checked directories set
/// ([`Repo::open_checked_job_tree`]), under the job's `sandbox` when it has
/// one. The supervisor opens a job's tree with this wherever it runs git
/// there after the worker started, so a `.git` the worker rewrote to name
/// another clone is refused rather than followed (AB-4850). gc
/// (`gc::open_worktree`), `complete` (`registered_job_tree`) and the
/// branch cleanup ([`detach_job_head`]) check the tree with
/// [`job_tree_git_dir`] themselves. The error says the tree failed its
/// check, and why.
pub async fn open_job_tree_of(
    worktree: &Path,
    repo_root: &Path,
    sandbox: Option<&crate::sandbox::SandboxSpec>,
) -> Result<Repo> {
    let shared = Repo::open(repo_root).await?;
    let common = crate::shared_state::common_dir(&shared).await?;
    let dirs = job_tree_git_dir(worktree, Some(&common), sandbox.is_some())
        .with_context(|| format!("the job's tree {} failed its check", worktree.display()))?;
    Repo::open_checked_job_tree(dirs, sandbox).await
}

/// The common git directory a linked worktree at `worktree` names, read
/// from its files: the `.git` file's `gitdir:` path must be a directory
/// directly in a `worktrees` directory, whose parent is returned. Only for
/// gc of a tree whose spec is gone, which does not know the shared
/// repository: it refuses a directory inside the job's own directory, and
/// [`job_tree_git_dir`] then checks that the repository registered the
/// tree. A caller with the job's spec checks against its `repo_root`
/// instead.
pub fn linked_worktree_common_dir(worktree: &Path) -> Result<PathBuf> {
    let dot = worktree.join(".git");
    let line = read_gitdir_file(&dot)?;
    let Some(target) = line.strip_prefix("gitdir: ") else {
        bail!("{} has no gitdir line", dot.display());
    };
    let gd = resolve_in(worktree, target)?;
    match gd.parent() {
        Some(reg) if reg.file_name().is_some_and(|n| n == "worktrees") => reg
            .parent()
            .map(Path::to_path_buf)
            .with_context(|| format!("{} has no parent", reg.display())),
        _ => bail!(
            "{} points at {}, which is not in a worktrees directory",
            dot.display(),
            gd.display()
        ),
    }
}

/// Remove the `index.lock` a dead git process left in the job tree at
/// `worktree`'s git directory, found and checked by [`job_tree_git_dir`]
/// (`common_dir` and `own_clone` as there) rather than asked of git in the
/// tree, whose `.git` the worker could have pointed at another repository
/// (AB-2546). The lock is not followed: a symlink named `index.lock` is
/// removed itself, and holds a commit off as a file does. Returns the
/// job's warning: what was removed, or why nothing was looked for.
pub fn remove_leftover_index_lock(
    worktree: &Path,
    common_dir: Option<&Path>,
    own_clone: bool,
) -> Option<String> {
    match job_tree_git_dir(worktree, common_dir, own_clone) {
        Ok(dirs) => {
            let p = dirs.git_dir.join("index.lock");
            match std::fs::symlink_metadata(&p) {
                Ok(m) if !m.is_dir() => std::fs::remove_file(&p)
                    .ok()
                    .map(|_| format!("recovery removed a leftover {}", p.display())),
                _ => None,
            }
        }
        Err(e) => Some(format!(
            "recovery did not look for a leftover index.lock: {e:#}"
        )),
    }
}

/// Detach the HEAD of the job tree at `worktree` at `tip`, without touching
/// its files, if it is on `branch`. Its directories are checked first
/// ([`job_tree_git_dir`]; an own clone only for a job with a `sandbox`), git
/// runs with them set and does not read the tree's `.git` again
/// ([`Repo::open_checked_job_tree`]), and under the job's `sandbox` when it
/// has one, so a `.git` or a config the worker rewrote cannot make it move
/// another repository's HEAD (AB-2546). Whether it detached.
pub async fn detach_job_head(
    worktree: &Path,
    common_dir: &Path,
    sandbox: Option<&crate::sandbox::SandboxSpec>,
    branch: &str,
    tip: &str,
) -> Result<bool> {
    let dirs = job_tree_git_dir(worktree, Some(common_dir), sandbox.is_some())?;
    let wt = Repo::open_checked_job_tree(dirs, sandbox).await?;
    if wt.branch().await.ok().as_deref() != Some(branch) {
        return Ok(false);
    }
    wt.git(&["update-ref", "--no-deref", "HEAD", tip]).await?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    /// Only a ref in the way gets the advice to prune, and only a ref that
    /// another process moved gets a second fetch (AB-4705). The messages
    /// are git 2.47's.
    #[test]
    fn a_failed_fetch_says_which_ref_conflict_it_met() {
        use super::{RefConflict, ref_conflict};
        let in_the_way = "error: cannot lock ref 'refs/remotes/origin/t/sub': \
                          'refs/remotes/origin/t' exists; cannot create \
                          'refs/remotes/origin/t/sub'";
        let moved = "error: cannot lock ref 'refs/remotes/origin/main': is at \
                     1111111111111111111111111111111111111111 but expected \
                     2222222222222222222222222222222222222222";
        let locked = "error: cannot lock ref 'refs/remotes/origin/main': Unable to create \
                      '/r/.git/refs/remotes/origin/main.lock': File exists.";
        let cases = [
            (in_the_way.to_string(), Some(RefConflict::InTheWay)),
            (moved.to_string(), Some(RefConflict::Moved)),
            (
                format!("{moved}\n{in_the_way}"),
                Some(RefConflict::InTheWay),
            ),
            (locked.to_string(), None),
            ("fatal: cannot create a pipe".to_string(), None),
        ];
        for (message, want) in cases {
            assert_eq!(ref_conflict(&message), want, "{message}");
        }
    }

    /// A `git config` write waits out another process's `config.lock`
    /// (AB-186); one that keeps failing for another reason is not retried.
    #[tokio::test]
    async fn a_config_write_waits_for_the_config_lock() {
        let d = tempfile::tempdir().unwrap();
        let st = std::process::Command::new("git")
            .args(["init", "-q"])
            .current_dir(d.path())
            .status()
            .unwrap();
        assert!(st.success());
        let repo = super::Repo::open(d.path()).await.unwrap();
        let lock = d.path().join(".git/config.lock");
        std::fs::write(&lock, "").unwrap();
        let l = lock.clone();
        let t = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            std::fs::remove_file(l).unwrap();
        });
        repo.git(&["config", "branch.task/a.merge", "refs/heads/task/a"])
            .await
            .unwrap();
        t.join().unwrap();
        assert_eq!(
            repo.git(&["config", "--get", "branch.task/a.merge"])
                .await
                .unwrap(),
            "refs/heads/task/a"
        );
        // Another error returns at once.
        let t0 = std::time::Instant::now();
        assert!(repo.git(&["config", "no-section"]).await.is_err());
        assert!(t0.elapsed() < super::CONFIG_LOCK_WAIT);
    }

    fn sh_git(dir: &std::path::Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .args([
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@example.com",
                "-c",
                "init.defaultBranch=main",
            ])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8_lossy(&out.stdout).trim().to_string()
    }

    /// A shared repository with a commit, a linked worktree on `task/a`
    /// under `jobs/j/worktree`, and a decoy repository outside the job on
    /// `task/a` too. Returns the paths and the common git directory.
    fn layout(
        d: &std::path::Path,
    ) -> (
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
        std::path::PathBuf,
    ) {
        let shared = d.join("shared");
        std::fs::create_dir_all(&shared).unwrap();
        sh_git(&shared, &["init", "-q"]);
        std::fs::write(shared.join("f"), "f").unwrap();
        sh_git(&shared, &["add", "f"]);
        sh_git(&shared, &["commit", "-qm", "one"]);
        let wt = d.join("jobs/j/worktree");
        std::fs::create_dir_all(wt.parent().unwrap()).unwrap();
        sh_git(
            &shared,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "task/a",
                wt.to_str().unwrap(),
            ],
        );
        // A clone, so it has the job's commits and an `update-ref` to one
        // of them would succeed there.
        let decoy = d.join("decoy");
        sh_git(
            d,
            &[
                "clone",
                "-q",
                shared.to_str().unwrap(),
                decoy.to_str().unwrap(),
            ],
        );
        sh_git(&decoy, &["switch", "-q", "-c", "task/a"]);
        std::fs::write(decoy.join("g"), "g").unwrap();
        sh_git(&decoy, &["add", "g"]);
        sh_git(&decoy, &["commit", "-qm", "decoy"]);
        let common = shared.join(".git").canonicalize().unwrap();
        (shared, wt, decoy, common)
    }

    /// The git directory of a linked worktree is its registered one; a
    /// `.git` a worker rewrote to name another repository, or the
    /// registered directory of another worktree, or a symlink, is refused,
    /// and so is a directory `.git` with a `commondir`, or one in a job
    /// with no own clone (AB-2546).
    #[test]
    fn the_job_tree_git_dir_is_the_registered_one_or_none() {
        let d = tempfile::tempdir().unwrap();
        let (shared, wt, decoy, common) = layout(d.path());
        let dirs = super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
        assert_eq!(dirs.git_dir.parent().unwrap(), common.join("worktrees"));
        assert_eq!(dirs.common_dir.as_deref(), Some(common.as_path()));
        assert_eq!(dirs.work_tree, wt.canonicalize().unwrap());
        assert!(super::job_tree_git_dir(&wt, None, false).is_err());
        let dot = wt.join(".git");
        let original = std::fs::read_to_string(&dot).unwrap();
        // Another repository's git directory.
        std::fs::write(&dot, format!("gitdir: {}\n", decoy.join(".git").display())).unwrap();
        let e = super::job_tree_git_dir(&wt, Some(&common), false).unwrap_err();
        assert!(format!("{e:#}").contains("is not in"), "{e:#}");
        // Another worktree's registration.
        let other = d.path().join("other");
        sh_git(
            &shared,
            &["worktree", "add", "-q", "--detach", other.to_str().unwrap()],
        );
        let other_gd = super::job_tree_git_dir(&other, Some(&common), false)
            .unwrap()
            .git_dir;
        std::fs::write(&dot, format!("gitdir: {}\n", other_gd.display())).unwrap();
        let e = super::job_tree_git_dir(&wt, Some(&common), false).unwrap_err();
        assert!(format!("{e:#}").contains("another worktree"), "{e:#}");
        // A symlink to the right file is refused too.
        let real = d.path().join("dotgit");
        std::fs::write(&real, &original).unwrap();
        std::fs::remove_file(&dot).unwrap();
        std::os::unix::fs::symlink(&real, &dot).unwrap();
        assert!(super::job_tree_git_dir(&wt, Some(&common), false).is_err());
        std::fs::remove_file(&dot).unwrap();
        // So is a file over the cap.
        let long = format!("{}\n{}", original.trim_end(), "\n".repeat(5000));
        std::fs::write(&dot, long).unwrap();
        assert!(super::job_tree_git_dir(&wt, Some(&common), false).is_err());
        // Trailing newlines and carriage returns are stripped, as git does.
        std::fs::write(&dot, format!("{}\r\n\n", original.trim_end())).unwrap();
        assert_eq!(
            super::job_tree_git_dir(&wt, Some(&common), false).unwrap(),
            dirs
        );
        std::fs::write(&dot, &original).unwrap();
        // A state directory reached through a symlink still works.
        let via = d.path().join("via");
        std::os::unix::fs::symlink(d.path().join("jobs"), &via).unwrap();
        assert_eq!(
            super::job_tree_git_dir(&via.join("j/worktree"), Some(&common), false).unwrap(),
            dirs
        );
        // An own clone: `.git` is a directory, and needs no shared
        // repository, but only for a job that has one.
        let clone = decoy.canonicalize().unwrap();
        assert!(super::job_tree_git_dir(&clone, None, false).is_err());
        let own = super::job_tree_git_dir(&clone, None, true).unwrap();
        assert_eq!(own.git_dir, clone.join(".git"));
        assert_eq!(own.common_dir, None);
        std::fs::write(clone.join(".git/commondir"), common.display().to_string()).unwrap();
        assert!(super::job_tree_git_dir(&clone, None, true).is_err());
    }

    /// What git follows from a linked worktree's registered git directory
    /// (AB-5865): each rewrite there, made to a tree that passed the check
    /// before it, sends git with the checked directories set into the decoy,
    /// which the test shows first; the check then refuses the tree.
    #[tokio::test]
    async fn the_registered_git_dir_reaches_no_other_repository() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, decoy, common) = layout(d.path());
        let dirs = super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
        let gd = dirs.git_dir.clone();
        let dg = decoy.join(".git");
        let decoy_tip = sh_git(&decoy, &["rev-parse", "task/a"]);
        let commit = ["-c", "user.name=t", "-c", "user.email=t@example.com"];
        let mut accepted = Vec::new();
        for kind in [
            "commondir",
            "index symlink",
            "logs symlink",
            "reflog symlink",
            "reflog hard link",
        ] {
            let saved = d.path().join("saved");
            std::fs::create_dir(&saved).unwrap();
            for f in ["commondir", "index", "logs"] {
                std::fs::rename(gd.join(f), saved.join(f)).unwrap();
            }
            let copy = |f: &str| {
                let st = std::process::Command::new("cp")
                    .arg("-a")
                    .arg(saved.join(f))
                    .arg(gd.join(f))
                    .status()
                    .unwrap();
                assert!(st.success());
            };
            let before = |f: &str| std::fs::read(dg.join(f)).unwrap();
            let (watch, old) = match kind {
                "commondir" => {
                    copy("index");
                    copy("logs");
                    std::fs::write(gd.join("commondir"), format!("{}\n", dg.display())).unwrap();
                    ("", Vec::new())
                }
                "index symlink" => {
                    copy("commondir");
                    copy("logs");
                    std::os::unix::fs::symlink(dg.join("index"), gd.join("index")).unwrap();
                    ("index", before("index"))
                }
                "logs symlink" => {
                    copy("commondir");
                    copy("index");
                    std::os::unix::fs::symlink(dg.join("logs"), gd.join("logs")).unwrap();
                    ("logs/HEAD", before("logs/HEAD"))
                }
                _ => {
                    copy("commondir");
                    copy("index");
                    std::fs::create_dir(gd.join("logs")).unwrap();
                    if kind == "reflog symlink" {
                        std::os::unix::fs::symlink(dg.join("logs/HEAD"), gd.join("logs/HEAD"))
                            .unwrap();
                    } else {
                        std::fs::hard_link(dg.join("logs/HEAD"), gd.join("logs/HEAD")).unwrap();
                    }
                    ("logs/HEAD", before("logs/HEAD"))
                }
            };
            // git with the directories the old check passed reaches the
            // decoy.
            let repo = super::Repo::open_checked_job_tree(dirs.clone(), None)
                .await
                .unwrap();
            if kind == "commondir" {
                let head = repo.git(&["rev-parse", "HEAD"]).await.unwrap();
                assert_eq!(head, decoy_tip, "{kind}: the branch was read in the decoy");
            } else {
                std::fs::write(wt.join(format!("{}.txt", kind.replace(' ', "-"))), "x").unwrap();
                repo.git(&["add", "-A"]).await.unwrap();
                let mut args = commit.to_vec();
                args.extend(["commit", "-qm", "wip"]);
                repo.git(&args).await.unwrap();
                assert_ne!(before(watch), old, "{kind}: git did not write the decoy");
            }
            if super::job_tree_git_dir(&wt, Some(&common), false).is_ok() {
                accepted.push(kind);
            }
            for f in ["commondir", "index", "logs"] {
                let p = gd.join(f);
                match std::fs::symlink_metadata(&p) {
                    Ok(m) if m.is_dir() => std::fs::remove_dir_all(&p).unwrap(),
                    Ok(_) => std::fs::remove_file(&p).unwrap(),
                    Err(_) => {}
                }
                std::fs::rename(saved.join(f), &p).unwrap();
            }
            std::fs::remove_dir(&saved).unwrap();
            assert_eq!(
                super::job_tree_git_dir(&wt, Some(&common), false).unwrap(),
                dirs,
                "{kind}: undone"
            );
        }
        assert!(accepted.is_empty(), "the check accepted {accepted:?}");
        // A `commondir` missing, or naming the repository by another path
        // that resolves to it, as git resolves it.
        let cd = gd.join("commondir");
        let original = std::fs::read_to_string(&cd).unwrap();
        std::fs::remove_file(&cd).unwrap();
        assert!(super::job_tree_git_dir(&wt, Some(&common), false).is_err());
        std::fs::write(&cd, format!("{}\n", common.display())).unwrap();
        super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
        std::fs::write(&cd, original).unwrap();
        // A leftover lock of any kind is not refused: git creates its locks
        // with `O_EXCL`, and recovery removes `index.lock` itself.
        std::os::unix::fs::symlink(dg.join("index"), gd.join("index.lock")).unwrap();
        super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
    }

    /// A linked worktree with a submodule checked out, whose git directory
    /// git keeps in the registered directory's `modules`, passes the check
    /// (AB-5865).
    #[test]
    fn a_worktree_with_a_submodule_passes_the_check() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, decoy, common) = layout(d.path());
        sh_git(
            &wt,
            &[
                "-c",
                "protocol.file.allow=always",
                "submodule",
                "add",
                "-q",
                decoy.to_str().unwrap(),
                "sub",
            ],
        );
        let dirs = super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
        assert!(dirs.git_dir.join("modules/sub/HEAD").is_file());
        assert!(wt.join("sub/g").is_file());
    }

    /// The kinds of file the registered directory may hold besides plain
    /// files and directories (AB-5865): a socket, as git's fsmonitor daemon
    /// binds there, passes, and a FIFO does not.
    #[test]
    fn the_registered_git_dir_may_hold_a_socket_and_no_fifo() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, _decoy, common) = layout(d.path());
        let check = || super::job_tree_git_dir(&wt, Some(&common), false);
        let gd = check().unwrap().git_dir;
        // Bound at a short path, as a socket's path has a length limit.
        let bound = d.path().join("s");
        let _socket = std::os::unix::net::UnixListener::bind(&bound).unwrap();
        std::fs::rename(&bound, gd.join("fsmonitor--daemon.ipc")).unwrap();
        check().unwrap();
        let st = std::process::Command::new("mkfifo")
            .arg(gd.join("fifo"))
            .status()
            .unwrap();
        assert!(st.success());
        let e = check().unwrap_err();
        assert!(format!("{e:#}").contains("neither a file"), "{e:#}");
    }

    /// A file or a directory that is gone by the time the walk reads it is
    /// skipped; the registered directory itself is not. More entries than
    /// the cap are refused (AB-5865).
    #[test]
    fn the_walk_skips_what_is_gone_and_stops_at_its_cap() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, _decoy, common) = layout(d.path());
        let gd = super::job_tree_git_dir(&wt, Some(&common), false)
            .unwrap()
            .git_dir;
        let walk = |cap, gone: &std::path::Path| {
            super::walk_registered_dir(&gd, cap, |p| {
                // A directory goes only once the walk is about to list it:
                // the first call for it is before its `lstat`.
                if p == gone && p.is_file() {
                    std::fs::remove_file(p).unwrap();
                } else if p == gone && !p.join("once").exists() {
                    std::fs::write(p.join("once"), "").unwrap();
                } else if p == gone {
                    std::fs::remove_dir_all(p).unwrap();
                }
            })
        };
        let (file, dir) = (gd.join("MERGE_MSG"), gd.join("cookies"));
        std::fs::write(&file, "x").unwrap();
        walk(1000, &file).unwrap();
        assert!(!file.exists());
        std::fs::create_dir(&dir).unwrap();
        walk(1000, &dir).unwrap();
        assert!(!dir.exists());
        let e = walk(3, &file).unwrap_err();
        assert!(format!("{e:#}").contains("more than 3 entries"), "{e:#}");
        std::fs::remove_dir_all(&gd).unwrap();
        assert!(walk(1000, &file).is_err());
    }

    /// `HEAD` as `core.preferSymlinkRefs` makes it, a symlink whose text is
    /// the branch's name, passes, and job-tree git commits to that branch
    /// (AB-5865). A link whose text git would follow as a path, or that
    /// names no branch, is refused, and so is such a link by another name.
    #[tokio::test]
    async fn a_symlinked_head_passes_only_as_a_branch_name() {
        use std::os::unix::fs::symlink;
        let d = tempfile::tempdir().unwrap();
        let (shared, wt, decoy, common) = layout(d.path());
        let check = || super::job_tree_git_dir(&wt, Some(&common), false);
        let gd = check().unwrap().git_dir;
        let head = gd.join("HEAD");
        let link = |text: &str| {
            std::fs::remove_file(&head).unwrap();
            symlink(text, &head).unwrap();
        };
        // As git makes it with `core.preferSymlinkRefs`.
        link("refs/heads/task/a");
        let repo = super::Repo::open_checked_job_tree(check().unwrap(), None)
            .await
            .unwrap();
        let old = sh_git(&shared, &["rev-parse", "task/a"]);
        repo.git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "wip",
        ])
        .await
        .unwrap();
        let tip = sh_git(&shared, &["rev-parse", "task/a"]);
        assert_ne!(tip, old);
        assert_eq!(repo.git(&["rev-parse", "HEAD"]).await.unwrap(), tip);
        check().unwrap();
        // git follows this one to the decoy's branch.
        std::fs::create_dir_all(gd.join("refs/heads")).unwrap();
        let out = "refs/heads/../../../../../../decoy/.git/refs/heads/task/a";
        link(out);
        assert_eq!(
            repo.git(&["rev-parse", "HEAD"]).await.unwrap(),
            sh_git(&decoy, &["rev-parse", "task/a"])
        );
        let absolute = decoy.join(".git/HEAD");
        for text in [
            out,
            absolute.to_str().unwrap(),
            "refs/heads/",
            "refs/heads/../x",
            "refs/heads//a",
            "refs/heads/a/",
            "refs/heads/a/./b",
            "refs/heads/.a",
            "refs/heads/a.",
            "refs/heads/a.lock",
            "refs/heads/a b",
            "refs/heads/a\\b",
            "refs/heads/a@{1}",
            "refs/tags/a",
            "ORIG_HEAD",
        ] {
            link(text);
            let e = check().expect_err(text);
            assert!(format!("{e:#}").contains("symlink"), "{text}: {e:#}");
        }
        link("refs/heads/task/a");
        check().unwrap();
        symlink("refs/heads/task/a", gd.join("OTHER_HEAD")).unwrap();
        assert!(check().is_err());
    }

    /// A loose ref file that git skips because it refuses its name is
    /// refused, as the commit it names would not be counted; a `.DS_Store`
    /// and a `.lock`, which git skips too, are let through (AB-5491). git
    /// lists none of them and exits 0.
    #[test]
    fn loose_refs_git_skips_are_refused_but_ds_store_and_locks() {
        let d = tempfile::tempdir().unwrap();
        let r = d.path();
        sh_git(r, &["-c", "init.defaultRefFormat=files", "init", "-q"]);
        sh_git(r, &["commit", "-q", "--allow-empty", "-m", "one"]);
        let head = sh_git(r, &["rev-parse", "HEAD"]);
        let gd = r.join(".git");
        let listed = || sh_git(r, &["for-each-ref", "--format=%(refname)"]);
        assert_eq!(listed(), "refs/heads/main");
        super::check_loose_refs(&gd).unwrap();
        let write = |rel: &str, bytes: &[u8]| {
            let p = gd.join("refs").join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, bytes).unwrap();
        };
        let clear = || {
            for dir in ["heads", "tags"] {
                std::fs::remove_dir_all(gd.join("refs").join(dir)).unwrap();
            }
            std::fs::create_dir_all(gd.join("refs/tags")).unwrap();
            write("heads/main", format!("{head}\n").as_bytes());
        };
        // What the Finder writes, and locks, in a file or a directory name.
        for rel in [
            "heads/.DS_Store",
            "tags/.DS_Store",
            "heads/sub/.DS_Store",
            "heads/x.lock",
            "heads/sub.lock/y",
        ] {
            write(rel, b"\0\0\0\x01Bud1\0not a ref");
            assert_eq!(listed(), "refs/heads/main", "{rel}");
            super::check_loose_refs(&gd).unwrap_or_else(|e| panic!("{rel}: {e:#}"));
            clear();
        }
        // Names git refuses, each naming the commit.
        for rel in [
            "heads/a..b",
            "heads/.hidden",
            "heads/.hidden-dir/b",
            "tags/x.",
            "heads/a b",
            "heads/a@{b",
            "heads/a~1",
            "heads/.DS_Store.x",
        ] {
            write(rel, format!("{head}\n").as_bytes());
            assert_eq!(listed(), "refs/heads/main", "{rel}");
            let e = super::check_loose_refs(&gd).expect_err(rel);
            assert!(format!("{e:#}").contains("git refuses its name"), "{e:#}");
            clear();
        }
        // A name git takes is still read.
        write("heads/ok/b", format!("{head}\n").as_bytes());
        assert_eq!(listed(), "refs/heads/main\nrefs/heads/ok/b");
        super::check_loose_refs(&gd).unwrap();
    }

    /// A linked worktree of a repository with the reftable format passes,
    /// and is refused when its `tables.list` names a table outside the
    /// directory, which git would read (AB-5865).
    #[test]
    fn a_reftable_worktree_names_only_its_own_tables() {
        let d = tempfile::tempdir().unwrap();
        let init = |name: &str, branch: &str| {
            let dir = d.path().join(name);
            let out = std::process::Command::new("git")
                .args(["init", "-q", "--ref-format=reftable", "-b", branch])
                .arg(&dir)
                .output()
                .unwrap();
            out.status.success().then(|| {
                sh_git(&dir, &["commit", "-q", "--allow-empty", "-m", "one"]);
                dir
            })
        };
        let Some(shared) = init("shared", "main") else {
            eprintln!("skipped: this git has no reftable format (git 2.45)");
            return;
        };
        let decoy = init("decoy", "elsewhere").unwrap();
        let wt = d.path().join("wt");
        sh_git(
            &shared,
            &["worktree", "add", "-q", "-b", "a", wt.to_str().unwrap()],
        );
        let common = shared.join(".git").canonicalize().unwrap();
        let check = || super::job_tree_git_dir(&wt, Some(&common), false);
        let gd = check().unwrap().git_dir;
        let list = gd.join("reftable/tables.list");
        let original = std::fs::read(&list).unwrap();
        assert!(!original.is_empty());
        let tables = decoy.join(".git/reftable");
        let names = std::fs::read_to_string(tables.join("tables.list")).unwrap();
        let text: String = names
            .lines()
            .map(|n| format!("../../../../../decoy/.git/reftable/{n}\n"))
            .collect();
        std::fs::write(&list, text).unwrap();
        assert_eq!(
            sh_git(&wt, &["symbolic-ref", "HEAD"]),
            "refs/heads/elsewhere",
            "git did not read the decoy's tables"
        );
        let e = check().unwrap_err();
        assert!(format!("{e:#}").contains("names a table"), "{e:#}");
        std::fs::write(&list, original).unwrap();
        check().unwrap();
    }

    /// The four rewrites of a job's tree, made only inside the job
    /// directory, that a check git then read differently would let through
    /// (AB-2546). Each leaves the decoy reachable from the tree. Returns a
    /// function that undoes it.
    fn rewrite(kind: &str, wt: &std::path::Path, decoy: &std::path::Path) -> Box<dyn Fn()> {
        let dot = wt.join(".git");
        let original = std::fs::read_to_string(&dot).unwrap();
        let job = wt.parent().unwrap().to_path_buf();
        let registered = original.trim_end().strip_prefix("gitdir: ").unwrap();
        let registered = std::path::PathBuf::from(registered);
        let decoy_git = decoy.join(".git");
        match kind {
            // `.git` a real directory, whose config sends git's work tree
            // to the decoy.
            "directory" => {
                std::fs::remove_file(&dot).unwrap();
                std::fs::create_dir(&dot).unwrap();
                for f in ["HEAD", "config"] {
                    std::fs::copy(decoy_git.join(f), dot.join(f)).unwrap();
                }
                for d in ["objects", "refs"] {
                    std::os::unix::fs::symlink(decoy_git.join(d), dot.join(d)).unwrap();
                }
                sh_git(wt, &["config", "core.worktree", decoy.to_str().unwrap()]);
            }
            // `gitdir: <job>/l ` with a trailing space: `l` is the
            // registered directory, `l ` the decoy's.
            "space" => {
                std::os::unix::fs::symlink(&registered, job.join("l")).unwrap();
                std::os::unix::fs::symlink(&decoy_git, job.join("l ")).unwrap();
                std::fs::write(&dot, format!("gitdir: {} \n", job.join("l").display())).unwrap();
            }
            // A second line: git reads the path as `l` and the next line.
            "two lines" => {
                std::os::unix::fs::symlink(&registered, job.join("l")).unwrap();
                std::os::unix::fs::symlink(&decoy_git, job.join("l\nx")).unwrap();
                std::fs::write(&dot, format!("gitdir: {}\nx\n", job.join("l").display())).unwrap();
            }
            // The worktree path itself a symlink to the decoy.
            "symlink" => {
                std::fs::rename(wt, job.join("moved")).unwrap();
                std::os::unix::fs::symlink(decoy, wt).unwrap();
            }
            other => panic!("{other}"),
        }
        let (wt, kind) = (wt.to_path_buf(), kind.to_string());
        Box::new(move || {
            let dot = wt.join(".git");
            match kind.as_str() {
                "directory" => std::fs::remove_dir_all(&dot).unwrap(),
                "symlink" => {
                    std::fs::remove_file(&wt).unwrap();
                    std::fs::rename(job.join("moved"), &wt).unwrap();
                }
                _ => {
                    for l in ["l", "l ", "l\nx"] {
                        let _ = std::fs::remove_file(job.join(l));
                    }
                }
            }
            if kind != "symlink" {
                std::fs::write(&dot, &original).unwrap();
            }
        })
    }

    pub(crate) const REWRITES: [&str; 4] = ["directory", "space", "two lines", "symlink"];

    /// Branch cleanup's detach (AB-2546): a worktree whose `.git` names a
    /// decoy repository on the job's branch, by any of the [`REWRITES`],
    /// leaves the decoy's HEAD on its branch; the registered worktree is
    /// detached at the tip.
    #[tokio::test]
    async fn the_detach_moves_only_the_registered_worktrees_head() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, decoy, common) = layout(d.path());
        let tip = sh_git(&wt, &["rev-parse", "HEAD"]);
        let dot = wt.join(".git");
        let original = std::fs::read_to_string(&dot).unwrap();
        std::fs::write(&dot, format!("gitdir: {}\n", decoy.join(".git").display())).unwrap();
        let r = super::detach_job_head(&wt, &common, None, "task/a", &tip).await;
        assert!(r.is_err(), "{r:?}");
        std::fs::write(&dot, &original).unwrap();
        let decoy_tip = sh_git(&decoy, &["rev-parse", "HEAD"]);
        for kind in REWRITES {
            let undo = rewrite(kind, &wt, &decoy);
            // Plain git in the tree reads the decoy.
            assert_eq!(sh_git(&wt, &["rev-parse", "HEAD"]), decoy_tip, "{kind}");
            let r = super::detach_job_head(&wt, &common, None, "task/a", &tip).await;
            undo();
            assert!(r.is_err(), "{kind}: {r:?}");
            assert_eq!(
                sh_git(&decoy, &["symbolic-ref", "HEAD"]),
                "refs/heads/task/a",
                "{kind}"
            );
        }
        assert!(
            super::detach_job_head(&wt, &common, None, "task/a", &tip)
                .await
                .unwrap()
        );
        assert_eq!(sh_git(&wt, &["rev-parse", "HEAD"]), tip);
        let on = std::process::Command::new("git")
            .args(["symbolic-ref", "-q", "HEAD"])
            .current_dir(&wt)
            .status()
            .unwrap();
        assert!(!on.success(), "HEAD is still on a branch");
        // Not on the branch: nothing to do.
        assert!(
            !super::detach_job_head(&wt, &common, None, "task/a", &tip)
                .await
                .unwrap()
        );
    }

    /// git in a checked job tree runs with the checked directories set, so
    /// a `.git` rewritten after the check is not read again (AB-2546).
    #[tokio::test]
    async fn a_checked_job_tree_runs_git_in_the_checked_directories() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, decoy, common) = layout(d.path());
        let dirs = super::job_tree_git_dir(&wt, Some(&common), false).unwrap();
        let repo = super::Repo::open_checked_job_tree(dirs.clone(), None)
            .await
            .unwrap();
        // Written after the check: git does not read it again.
        std::fs::write(
            wt.join(".git"),
            format!("gitdir: {}\n", decoy.join(".git").display()),
        )
        .unwrap();
        let top = repo.git(&["rev-parse", "--show-toplevel"]).await.unwrap();
        assert_eq!(std::path::Path::new(&top), dirs.work_tree);
        let gd = repo
            .git(&["rev-parse", "--path-format=absolute", "--git-dir"])
            .await
            .unwrap();
        assert_eq!(std::path::Path::new(&gd), dirs.git_dir);
        assert_eq!(repo.branch().await.unwrap(), "task/a");
    }

    /// git in a job tree fetches no missing object from a promisor remote
    /// the tree's config names, whose upload-pack program the worker can
    /// choose (`GIT_NO_LAZY_FETCH`, AB-2546). Plain git there starts it.
    #[tokio::test]
    async fn job_tree_git_starts_no_promisor_upload_pack() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, _wt, decoy, _common) = layout(d.path());
        let mark = d.path().join("upload-pack-ran");
        let prog = d.path().join("upload-pack.sh");
        crate::write_exe::write_exe(
            &prog,
            &format!("#!/bin/sh\necho ran >> {}\nexit 1\n", mark.display()),
        );
        // A missing object, and a promisor remote to fetch it from.
        let missing = "1".repeat(40);
        for (k, v) in [
            ("extensions.partialClone", "origin"),
            ("remote.origin.promisor", "true"),
            ("remote.origin.uploadpack", prog.to_str().unwrap()),
        ] {
            sh_git(&decoy, &["config", k, v]);
        }
        let repo = super::Repo::open_job_tree(&decoy).await.unwrap();
        assert!(repo.git(&["rev-list", "--count", &missing]).await.is_err());
        assert!(!mark.exists(), "job-tree git started the upload-pack");
        let _ = std::process::Command::new("git")
            .args(["rev-list", "--count", &missing])
            .current_dir(&decoy)
            .output()
            .unwrap();
        assert!(mark.exists(), "plain git did not start the upload-pack");
    }

    /// S9's leftover lock (AB-2546): an own clone's is removed for a job
    /// with a sandbox and left, with a warning, for one without; a linked
    /// worktree's registered one is removed; a lock in a decoy that a
    /// rewritten tree reaches is left.
    #[test]
    fn a_leftover_index_lock_is_removed_only_in_the_checked_git_dir() {
        let d = tempfile::tempdir().unwrap();
        let (_shared, wt, decoy, common) = layout(d.path());
        let lock = decoy.join(".git/index.lock");
        std::fs::write(&lock, "").unwrap();
        let w = super::remove_leftover_index_lock(&decoy, None, false).unwrap();
        assert!(w.contains("did not look"), "{w}");
        assert!(lock.exists());
        let w = super::remove_leftover_index_lock(&decoy, None, true).unwrap();
        assert!(w.contains("removed a leftover"), "{w}");
        assert!(!lock.exists());
        let gd = super::job_tree_git_dir(&wt, Some(&common), false)
            .unwrap()
            .git_dir;
        std::fs::write(gd.join("index.lock"), "").unwrap();
        let w = super::remove_leftover_index_lock(&wt, Some(&common), false).unwrap();
        assert!(w.contains("removed a leftover"), "{w}");
        assert!(!gd.join("index.lock").exists());
        assert_eq!(
            super::remove_leftover_index_lock(&wt, Some(&common), false),
            None
        );
        for kind in REWRITES {
            std::fs::write(&lock, "").unwrap();
            let undo = rewrite(kind, &wt, &decoy);
            let w = super::remove_leftover_index_lock(&wt, Some(&common), false);
            undo();
            assert!(lock.exists(), "{kind}: {w:?}");
            assert!(w.unwrap().contains("did not look"), "{kind}");
        }
    }
}
