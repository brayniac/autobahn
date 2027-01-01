//! The git half of `complete`: delete the branches and worktrees a finished
//! task leaves behind, keeping anything whose work is not on the remote's
//! default branch. See docs/design.md, "complete".

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::git::Repo;

/// What the cleanup did and what it kept.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Cleanup {
    /// The remote branch that was deleted, as `<remote>/<branch>`.
    pub deleted_remote_branch: Option<String>,
    /// Remote attempt-group branches that were deleted, as `<remote>/<branch>`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub deleted_remote_group_branches: Vec<String>,
    /// Local branches that were deleted.
    pub deleted_local_branches: Vec<String>,
    /// Job worktrees that were removed.
    pub removed_worktrees: Vec<PathBuf>,
    /// Why something was kept, or why a step did not run. A branch whose
    /// work is not on the default branch is named here with its tip.
    pub warnings: Vec<String>,
}

/// One attempt's pushed branch from an attempt group on the server.
#[derive(Debug, Clone)]
pub struct GroupBranch {
    pub group_id: String,
    pub attempt_id: String,
    pub job_id: Option<String>,
    pub repo: String,
    pub branch: String,
    pub commit: String,
}

/// The chosen attempt of the newest selection across the task's groups.
#[derive(Debug, Clone)]
pub struct ChosenAttempt {
    pub group_id: String,
    pub attempt_id: String,
    pub job_id: Option<String>,
    pub repo: String,
    pub branch: Option<String>,
    pub commit: String,
}

/// What the task's attempt groups tell `complete` to do with group branches.
#[derive(Debug, Clone, Default)]
pub enum GroupPlan {
    /// The task has no counting attempt groups.
    #[default]
    None,
    /// Reading the task's groups from the server failed; keep every group
    /// branch and record this warning.
    Unavailable(String),
    /// The task's newest counting group has no selection yet; keep every
    /// group branch so a later selection can still name any attempt.
    Unselected {
        group_id: String,
        branches: Vec<GroupBranch>,
    },
    /// The task's newest counting group has a selection.
    Selected {
        /// Chosen attempt, or `None` when the selection chose no attempt.
        chosen: Option<ChosenAttempt>,
        /// Every other attempt with a pushed branch across all of the task's
        /// groups.
        not_chosen: Vec<GroupBranch>,
        /// Job ids of other group slots (for example attempts without a pushed
        /// branch) whose clean job worktrees may be removed once the chosen
        /// branch is merged.
        extra_job_ids: Vec<String>,
    },
}

impl GroupPlan {
    /// Repository URL of the task's attempt groups, when one is recorded.
    pub fn preferred_repo(&self) -> Option<&str> {
        match self {
            GroupPlan::None | GroupPlan::Unavailable(_) => None,
            GroupPlan::Unselected { branches, .. } => branches
                .iter()
                .map(|b| b.repo.as_str())
                .find(|r| !r.is_empty()),
            GroupPlan::Selected {
                chosen, not_chosen, ..
            } => chosen
                .as_ref()
                .map(|c| c.repo.as_str())
                .filter(|r| !r.is_empty())
                .or_else(|| {
                    not_chosen
                        .iter()
                        .map(|b| b.repo.as_str())
                        .find(|r| !r.is_empty())
                }),
        }
    }

    fn known_branches(&self) -> HashSet<&str> {
        let mut out = HashSet::new();
        match self {
            GroupPlan::None | GroupPlan::Unavailable(_) => {}
            GroupPlan::Unselected { branches, .. } => {
                for b in branches {
                    out.insert(b.branch.as_str());
                }
            }
            GroupPlan::Selected {
                chosen, not_chosen, ..
            } => {
                if let Some(ch) = chosen
                    && let Some(b) = ch.branch.as_deref()
                {
                    out.insert(b);
                }
                for b in not_chosen {
                    out.insert(b.branch.as_str());
                }
            }
        }
        out
    }
}

/// Branches of a task: `task/<ref>` and `task/<ref>-<job id>`.
fn is_task_branch(branch: &str, task_branch: &str) -> bool {
    branch == task_branch
        || branch
            .strip_prefix(task_branch)
            .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
}

/// Whether `branch` has the form of a group job's branch for `task_branch`:
/// `task/<ref>-<group id>-<job id>`.
pub(crate) fn is_group_branch(branch: &str, task_branch: &str) -> bool {
    let Some(rest) = branch
        .strip_prefix(task_branch)
        .and_then(|r| r.strip_prefix('-'))
    else {
        return false;
    };
    rest.match_indices('-').any(|(i, _)| {
        autobahn_types::is_group_id(&rest[..i]) && autobahn_types::is_job_id(&rest[i + 1..])
    })
}

/// Single-job branches of a task: `task/<ref>` and `task/<ref>-<suffix>`,
/// excluding attempt-group branches (`task/<ref>-<group id>-<job id>`).
fn is_single_task_branch(
    branch: &str,
    task_branch: &str,
    known_group_branches: &HashSet<&str>,
) -> bool {
    !known_group_branches.contains(branch)
        && !is_group_branch(branch, task_branch)
        && is_task_branch(branch, task_branch)
}

/// Whether `branch` is a valid attempt-group branch name safe to pass to git
/// and safe to delete (never the remote's default branch, and always carrying
/// `task/<ref>-<group id>-<job id>`).
fn is_valid_group_branch_for_delete(
    branch: &str,
    default_name: &str,
    task_branch: &str,
    group_id: &str,
    job_id: Option<&str>,
) -> bool {
    if !autobahn_types::valid_branch_name(branch)
        || branch == default_name
        || !autobahn_types::is_group_id(group_id)
    {
        return false;
    }
    if let Some(jid) = job_id {
        if !autobahn_types::is_job_id(jid) {
            return false;
        }
        let suffix = format!("-{group_id}-{jid}");
        let Some(prefix) = branch.strip_suffix(&suffix) else {
            return false;
        };
        // Accept both the current task ref and an earlier project key from
        // before a project rename (`task/<old-ref>-<group id>-<job id>`).
        return prefix == task_branch
            || (prefix.starts_with("task/") && prefix.len() > "task/".len());
    }
    // Without a job_id, require the current task prefix plus this group_id
    // and a valid job_id tail.
    let Some(rest) = branch.strip_prefix(&format!("{task_branch}-{group_id}-")) else {
        return false;
    };
    autobahn_types::is_job_id(rest)
}

/// Whether `tip`'s work is in `default`: `tip` is an ancestor of it, or
/// merging `tip` into it changes nothing (a squash or rebase merge).
async fn in_default(repo: &Repo, tip: &str, default: &str) -> bool {
    if repo
        .git(&["merge-base", "--is-ancestor", tip, default])
        .await
        .is_ok()
    {
        return true;
    }
    let Ok(base) = repo.git(&["merge-base", tip, default]).await else {
        return false;
    };
    // Exits non-zero on a conflict: the branch's changes are not (all) in
    // the default branch.
    let Ok(merged) = repo
        .git(&[
            "merge-tree",
            "--write-tree",
            &format!("--merge-base={base}"),
            default,
            tip,
        ])
        .await
    else {
        return false;
    };
    let tree = merged.lines().next().unwrap_or_default();
    match repo
        .git(&["rev-parse", &format!("{default}^{{tree}}")])
        .await
    {
        Ok(t) => !tree.is_empty() && t == tree,
        Err(_) => false,
    }
}

/// Whether a merged pull request had `tip` as its head, asked of `gh`.
/// False when `gh` is missing, not logged in, or says no.
async fn merged_pr_head(repo: &Repo, remote: &str, branch: &str, base: &str, tip: &str) -> bool {
    // A local path or file: URL has no pull requests; gh would only fail.
    let url = repo
        .git(&["remote", "get-url", remote])
        .await
        .unwrap_or_default();
    if url.is_empty() || url.starts_with('/') || url.starts_with('.') || url.starts_with("file:") {
        return false;
    }
    let Some(slug) = github_slug(&url) else {
        return false;
    };
    let out = tokio::process::Command::new("gh")
        .current_dir(&repo.root)
        .args([
            "pr",
            "list",
            "--repo",
            &slug,
            "--base",
            base,
            "--head",
            branch,
            "--state",
            "merged",
            "--json",
            "headRefOid",
            "--jq",
            ".[].headRefOid",
        ])
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    match tokio::time::timeout(std::time::Duration::from_secs(30), out).await {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout)
            .lines()
            .any(|l| l.trim() == tip),
        _ => false,
    }
}

/// `owner/name` of a GitHub remote URL (`https://github.com/o/n(.git)`,
/// `git@github.com:o/n.git`, `ssh://git@github.com/o/n`), else `None`.
fn github_slug(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("http://github.com/"))?;
    let rest = rest.trim_end_matches('/');
    let rest = rest.strip_suffix(".git").unwrap_or(rest);
    let mut parts = rest.split('/');
    let (o, n) = (parts.next()?, parts.next()?);
    (parts.next().is_none() && !o.is_empty() && !n.is_empty()).then(|| format!("{o}/{n}"))
}

/// Local branches checked out in some worktree, and the worktrees:
/// `(path, branch)` where the branch is `None` for a detached HEAD.
async fn worktrees(repo: &Repo) -> Result<Vec<(PathBuf, Option<String>)>> {
    let listed = repo.git(&["worktree", "list", "--porcelain"]).await?;
    let mut out: Vec<(PathBuf, Option<String>)> = Vec::new();
    for l in listed.lines() {
        if let Some(p) = l.strip_prefix("worktree ") {
            out.push((PathBuf::from(p), None));
        } else if let Some(b) = l.strip_prefix("branch refs/heads/")
            && let Some(last) = out.last_mut()
        {
            last.1 = Some(b.to_string());
        }
    }
    Ok(out)
}

fn canon(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn under(path: &Path, dir: &Path) -> bool {
    canon(path).starts_with(canon(dir))
}

async fn is_ancestor(repo: &Repo, tip: &str, ancestor_of: &str) -> bool {
    repo.git(&["merge-base", "--is-ancestor", tip, ancestor_of])
        .await
        .is_ok()
}

async fn default_for_remote(
    repo: &Repo,
    remote: &str,
    cache: &mut HashMap<String, (String, String)>,
) -> Result<(String, String)> {
    if let Some(cached) = cache.get(remote) {
        return Ok(cached.clone());
    }
    let (name, _) = repo
        .remote_default_branch(remote)
        .await
        .with_context(|| format!("reading {remote}'s default branch"))?;
    let r = format!("refs/remotes/{remote}/{name}");
    let pair = (name, r);
    cache.insert(remote.to_string(), pair.clone());
    Ok(pair)
}

async fn resolve_group_remote(repo: &Repo, fallback: &str, url: &str) -> Result<String> {
    if url.is_empty() {
        Ok(fallback.to_string())
    } else {
        repo.remote_for(url).await
    }
}

/// The job tree at `path`, a worktree `git worktree list` in `repo` named,
/// opened once its `.git` is checked to be the one `repo` registered for it
/// ([`crate::git::job_tree_git_dir`]), with git started with the checked
/// directories set, so git here reads the shared repository and the tree's
/// files, not a repository a worker's rewritten `.git` names (AB-2546). The
/// job may be gone, and with it its sandbox, so no git runs in a tree that
/// is not a linked worktree of `repo`: a sandboxed job's own clone is not,
/// and is never listed here unless its path once held another worktree.
/// Its worker could run any program, so its status sees changes inside
/// submodules, as `git status` does (AB-87).
async fn registered_job_tree(repo: &Repo, path: &Path) -> Result<Repo> {
    if crate::dispatch::is_own_clone(path) {
        bail!("it is a job's own clone, not a worktree of this repository");
    }
    let common = crate::shared_state::common_dir(repo).await?;
    let dirs = crate::git::job_tree_git_dir(path, Some(&common), false)?;
    Repo::open_checked_job_tree(dirs, None).await
}

/// Why the checked job tree `wt` must not be removed even when its status
/// is clean: a submodule is checked out in it. `git worktree remove`
/// refuses such a tree without `--force` ("working trees containing
/// submodules cannot be moved or removed"), and with `--force` it removes
/// the submodule's git directory in `modules` with the tree, and any
/// commit of the submodule on no remote with it. As git does, a `modules`
/// directory counts, and so does a submodule in the index whose directory
/// has a `.git`; read from files and from the pinned index.
async fn checked_out_submodule(wt: &Repo) -> Result<Option<String>> {
    let dirs = wt.job_tree_dirs().context("not a checked job tree")?;
    if std::fs::symlink_metadata(dirs.git_dir.join("modules")).is_ok() {
        return Ok(Some(format!(
            "{} has submodule repositories",
            dirs.git_dir.display()
        )));
    }
    for p in wt.gitlinks().await? {
        if std::fs::symlink_metadata(dirs.work_tree.join(&p).join(".git")).is_ok() {
            return Ok(Some(format!(
                "its submodule {} is checked out",
                p.display()
            )));
        }
    }
    Ok(None)
}

async fn remove_clean_worktree(repo: &Repo, path: &Path, branch: Option<&str>, c: &mut Cleanup) {
    let label = match branch {
        Some(b) => format!("worktree {} (branch {b})", path.display()),
        None => format!("worktree {}", path.display()),
    };
    let wt = match registered_job_tree(repo, path).await {
        Ok(wt) => wt,
        Err(e) => {
            return c.warnings.push(format!(
                "{label} was kept: reading its status failed: {e:#}"
            ));
        }
    };
    match checked_out_submodule(&wt).await {
        Ok(None) => {}
        Ok(Some(why)) => {
            return c.warnings.push(format!(
                "{label} was kept: {why}, which removing the worktree would remove"
            ));
        }
        Err(e) => {
            return c.warnings.push(format!(
                "{label} was kept: reading its submodules failed: {e:#}"
            ));
        }
    }
    // The status comes after the submodule check, so that nothing runs
    // between it and the removal.
    // `--no-optional-locks`: this status looks into submodules, where
    // git starts without the pinned directories; a submodule whose
    // `.git` names another clone would otherwise have that clone's
    // index rewritten (AB-4850). Job-tree git sets it for every
    // command (`GIT_OPTIONAL_LOCKS`); it is named here too.
    let dirty = wt
        .git(&[
            "--no-optional-locks",
            "status",
            "--porcelain",
            "--untracked-files=normal",
        ])
        .await
        .map(|s| !s.is_empty());
    match dirty {
        Ok(false) => {}
        Ok(true) => {
            return c
                .warnings
                .push(format!("{label} was kept: it has uncommitted changes"));
        }
        Err(e) => {
            return c.warnings.push(format!(
                "{label} was kept: reading its status failed: {e:#}"
            ));
        }
    }
    let p = path.to_string_lossy().to_string();
    // `--force`: the status above, in the checked directories, is the
    // clean check. Without it `worktree remove` runs a status of its own
    // in the tree, started from the tree's `.git` with none of the
    // checked directories and none of the job-tree config (AB-5865).
    // One `--force` still keeps a locked worktree.
    match repo
        .git(&["--no-optional-locks", "worktree", "remove", "--force", &p])
        .await
    {
        Ok(_) => c.removed_worktrees.push(path.to_path_buf()),
        Err(e) => c
            .warnings
            .push(format!("worktree {p} was kept: removing it failed: {e:#}")),
    }
}

async fn delete_local_branch(repo: &Repo, branch: &str, tip: &str, c: &mut Cleanup) {
    // The removal marker goes in before and after the delete, so a job running
    // at the same time keeps these entries off its informational line.
    match crate::shared_state::delete_job_branch(repo, branch).await {
        Ok(()) => {
            // A record of a deleted branch would make a later branch of the
            // same name look like a job branch (AB-92).
            crate::shared_state::forget_job_branch(repo, branch).await;
            c.deleted_local_branches.push(branch.to_string());
        }
        Err(e) => c.warnings.push(format!(
            "local branch {branch} (tip {tip}) was kept: deleting it failed: {e:#}"
        )),
    }
}

/// Delete what task branch `task_branch` (`task/<ref>`) left in `repo` and
/// on `remote`. `jobs_dir` is where dispatch puts job worktrees.
/// Failures of single steps become warnings; the rest still runs.
pub async fn cleanup(
    repo: &Repo,
    remote: &str,
    task_branch: &str,
    jobs_dir: Option<&Path>,
) -> Result<Cleanup> {
    cleanup_with_groups(repo, remote, task_branch, jobs_dir, &GroupPlan::None).await
}

/// Like [`cleanup`], also deleting attempt-group branches (`task/<ref>-<group
/// id>-<job id>`) according to `groups`.
pub async fn cleanup_with_groups(
    repo: &Repo,
    remote: &str,
    task_branch: &str,
    jobs_dir: Option<&Path>,
    groups: &GroupPlan,
) -> Result<Cleanup> {
    let mut c = Cleanup::default();
    let mut defaults: HashMap<String, (String, String)> = HashMap::new();
    let (default_name, default_ref) = default_for_remote(repo, remote, &mut defaults).await?;
    if task_branch == default_name {
        bail!("{task_branch} is the default branch of {remote}");
    }
    let known_group_branches = groups.known_branches();

    // The remote task branch.
    let remote_tip = remote_tip(repo, remote, task_branch).await?;
    if let Some(tip) = &remote_tip {
        let refspec = format!("+refs/heads/{task_branch}:refs/remotes/{remote}/{task_branch}");
        match repo
            .git(&["fetch", "--quiet", "--", remote, &refspec])
            .await
        {
            Err(e) => c.warnings.push(format!(
                "{remote}/{task_branch} (tip {tip}) was kept: fetching it failed: {e:#}"
            )),
            Ok(_) => {
                let merged = in_default(repo, tip, &default_ref).await
                    || merged_pr_head(repo, remote, task_branch, &default_name, tip).await;
                if merged {
                    let target = format!("refs/heads/{task_branch}");
                    let lease = format!("--force-with-lease={target}:{tip}");
                    match repo
                        .git(&["push", "--quiet", &lease, remote, "--delete", &target])
                        .await
                    {
                        Ok(_) => {
                            c.deleted_remote_branch = Some(format!("{remote}/{task_branch}"));
                            // The local tracking ref goes with it.
                            let _ = repo
                                .git(&[
                                    "update-ref",
                                    "-d",
                                    &format!("refs/remotes/{remote}/{task_branch}"),
                                ])
                                .await;
                        }
                        Err(e) => c.warnings.push(format!(
                            "{remote}/{task_branch} (tip {tip}) is merged but deleting it failed: {e:#}"
                        )),
                    }
                } else {
                    c.warnings.push(format!(
                        "{remote}/{task_branch} (tip {tip}) was kept: its changes are not in \
                         {remote}/{default_name}"
                    ));
                }
            }
        }
    }

    // Single-job worktrees with no uncommitted changes.
    let all = worktrees(repo).await?;
    if let Some(jobs) = jobs_dir {
        for (path, branch) in &all {
            let Some(b) = branch else { continue };
            if !is_single_task_branch(b, task_branch, &known_group_branches) || !under(path, jobs) {
                continue;
            }
            remove_clean_worktree(repo, path, Some(b), &mut c).await;
        }
    }

    // Single-job local branches, after the worktrees are gone.
    let all = worktrees(repo).await?;
    let checked_out: Vec<&str> = all.iter().filter_map(|(_, b)| b.as_deref()).collect();
    let listed = repo
        .git(&[
            "for-each-ref",
            "--format=%(refname:short) %(objectname)",
            "refs/heads/task/",
        ])
        .await?;
    for l in listed.lines() {
        let Some((b, tip)) = l.split_once(' ') else {
            continue;
        };
        if !is_single_task_branch(b, task_branch, &known_group_branches) {
            continue;
        }
        if checked_out.contains(&b) {
            c.warnings.push(format!(
                "local branch {b} (tip {tip}) was kept: it is checked out"
            ));
            continue;
        }
        // On the remote: reachable from the remote task branch (as it was
        // before it was deleted) or from the default branch.
        let on_remote = match &remote_tip {
            Some(rt) => {
                is_ancestor(repo, tip, rt).await
                    && (c.deleted_remote_branch.is_some()
                        || repo
                            .git(&[
                                "rev-parse",
                                "--verify",
                                "-q",
                                &format!("refs/remotes/{remote}/{task_branch}"),
                            ])
                            .await
                            .is_ok())
            }
            None => false,
        };
        if on_remote || in_default(repo, tip, &default_ref).await {
            delete_local_branch(repo, b, tip, &mut c).await;
        } else {
            c.warnings.push(format!(
                "local branch {b} (tip {tip}) was kept: it is not on {remote} and its changes \
                 are not in {remote}/{default_name}"
            ));
        }
    }

    // Attempt-group branches and worktrees.
    let mut ctx = GroupCleanupCtx {
        repo,
        fallback_remote: remote,
        task_branch,
        jobs_dir,
        known_group_branches: &known_group_branches,
        defaults: &mut defaults,
        c: &mut c,
    };
    ctx.run(groups).await?;

    Ok(c)
}

struct GroupCleanupCtx<'a> {
    repo: &'a Repo,
    fallback_remote: &'a str,
    task_branch: &'a str,
    jobs_dir: Option<&'a Path>,
    known_group_branches: &'a HashSet<&'a str>,
    defaults: &'a mut HashMap<String, (String, String)>,
    c: &'a mut Cleanup,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ChosenRemote {
    /// Chosen branch is in the default branch and deleted (or absent) on the
    /// remote, or no attempt was chosen.
    Ready,
    /// Chosen branch's changes are not yet in the remote's default branch.
    NotInDefault,
    /// Reading, fetching, or deleting the chosen branch failed.
    Failed,
}

enum DetachedTarget<'a> {
    Chosen,
    NotChosen(&'a GroupBranch),
    Extra,
}

impl<'a> GroupCleanupCtx<'a> {
    async fn run(&mut self, groups: &GroupPlan) -> Result<()> {
        match groups {
            GroupPlan::None => Ok(()),
            GroupPlan::Unavailable(msg) => {
                self.c.warnings.push(msg.clone());
                Ok(())
            }
            GroupPlan::Unselected { group_id, branches } => {
                let reason = format!("attempt group {group_id} has no selection");
                self.warn_kept_group_branches(branches, &reason, &HashSet::new())
                    .await
            }
            GroupPlan::Selected {
                chosen,
                not_chosen,
                extra_job_ids,
            } => {
                self.cleanup_selected(chosen.as_ref(), not_chosen, extra_job_ids)
                    .await
            }
        }
    }

    async fn warn_kept_group_branches(
        &mut self,
        branches: &[GroupBranch],
        reason: &str,
        already_seen_remote: &HashSet<(String, String)>,
    ) -> Result<()> {
        let mut seen = already_seen_remote.clone();
        for gb in branches {
            let Ok(r) = resolve_group_remote(self.repo, self.fallback_remote, &gb.repo).await
            else {
                continue;
            };
            let Ok((def_name, _)) = default_for_remote(self.repo, &r, self.defaults).await else {
                continue;
            };
            if !is_valid_group_branch_for_delete(
                &gb.branch,
                &def_name,
                self.task_branch,
                &gb.group_id,
                gb.job_id.as_deref(),
            ) {
                continue;
            }
            if !seen.insert((r.clone(), gb.branch.clone())) {
                continue;
            }
            if let Ok(Some(tip)) = remote_tip(self.repo, &r, &gb.branch).await {
                self.c
                    .warnings
                    .push(format!("{r}/{} (tip {tip}) was kept: {reason}", gb.branch));
            }
        }
        let listed = self
            .repo
            .git(&[
                "for-each-ref",
                "--format=%(refname:short) %(objectname)",
                "refs/heads/task/",
            ])
            .await?;
        for l in listed.lines() {
            let Some((b, tip)) = l.split_once(' ') else {
                continue;
            };
            if self.known_group_branches.contains(b) || is_group_branch(b, self.task_branch) {
                self.c
                    .warnings
                    .push(format!("local branch {b} (tip {tip}) was kept: {reason}"));
            }
        }
        Ok(())
    }

    async fn cleanup_selected(
        &mut self,
        chosen: Option<&ChosenAttempt>,
        not_chosen: &[GroupBranch],
        extra_job_ids: &[String],
    ) -> Result<()> {
        let mut seen_remote: HashSet<(String, String)> = HashSet::new();
        let mut chosen_deleted_tip: Option<String> = None;
        let mut chosen_default_ref: Option<String> = None;

        // 1. Check (and delete if merged) the chosen attempt's remote branch.
        let chosen_status = if let Some(ch) = chosen {
            self.check_and_delete_chosen_remote(
                ch,
                &mut seen_remote,
                &mut chosen_deleted_tip,
                &mut chosen_default_ref,
            )
            .await
        } else {
            ChosenRemote::Ready
        };

        // Never delete not-chosen group branches or local group branches before
        // the chosen attempt's branch is in the default branch.
        if chosen_status != ChosenRemote::Ready {
            let what = chosen
                .and_then(|ch| ch.branch.as_deref())
                .unwrap_or("the chosen attempt");
            let reason = match chosen_status {
                ChosenRemote::NotInDefault => format!("{what} is not yet in the default branch"),
                ChosenRemote::Failed => format!("checking or deleting {what} did not complete"),
                ChosenRemote::Ready => unreachable!(),
            };
            self.warn_kept_group_branches(not_chosen, &reason, &seen_remote)
                .await?;
            return Ok(());
        }

        // 2. Delete every not-chosen attempt's remote branch with
        // --force-with-lease against its recorded commit.
        let mut not_chosen_default_refs: HashMap<&str, String> = HashMap::new();
        for nc in not_chosen {
            if !autobahn_types::valid_commit_sha(&nc.commit) {
                self.c.warnings.push(format!(
                    "group branch {} was kept: invalid recorded commit {:?}",
                    nc.branch, nc.commit
                ));
                continue;
            }
            let nc_remote =
                match resolve_group_remote(self.repo, self.fallback_remote, &nc.repo).await {
                    Ok(r) => r,
                    Err(e) => {
                        self.c
                            .warnings
                            .push(format!("group branch {} was kept: {e:#}", nc.branch));
                        continue;
                    }
                };
            let (nc_def_name, nc_def_ref) =
                match default_for_remote(self.repo, &nc_remote, self.defaults).await {
                    Ok(pair) => pair,
                    Err(e) => {
                        self.c
                            .warnings
                            .push(format!("{nc_remote}/{} was kept: {e:#}", nc.branch));
                        continue;
                    }
                };
            not_chosen_default_refs.insert(nc.branch.as_str(), nc_def_ref);
            if !is_valid_group_branch_for_delete(
                &nc.branch,
                &nc_def_name,
                self.task_branch,
                &nc.group_id,
                nc.job_id.as_deref(),
            ) {
                self.c.warnings.push(format!(
                    "{nc_remote}/{} was kept: not a valid group branch name",
                    nc.branch
                ));
                continue;
            }
            if !seen_remote.insert((nc_remote.clone(), nc.branch.clone())) {
                continue;
            }
            match remote_tip(self.repo, &nc_remote, &nc.branch).await {
                Ok(None) => {
                    let _ = self
                        .repo
                        .git(&[
                            "update-ref",
                            "-d",
                            &format!("refs/remotes/{nc_remote}/{}", nc.branch),
                        ])
                        .await;
                }
                Ok(Some(tip)) => {
                    if tip != nc.commit {
                        self.c.warnings.push(format!(
                            "{nc_remote}/{} (tip {tip}) was kept: it moved since attempt {} \
                             recorded {}",
                            nc.branch, nc.attempt_id, nc.commit
                        ));
                        continue;
                    }
                    let target = format!("refs/heads/{}", nc.branch);
                    let lease = format!("--force-with-lease={target}:{}", nc.commit);
                    match self
                        .repo
                        .git(&["push", "--quiet", &lease, &nc_remote, "--delete", &target])
                        .await
                    {
                        Ok(_) => {
                            self.c
                                .deleted_remote_group_branches
                                .push(format!("{nc_remote}/{}", nc.branch));
                            let _ = self
                                .repo
                                .git(&[
                                    "update-ref",
                                    "-d",
                                    &format!("refs/remotes/{nc_remote}/{}", nc.branch),
                                ])
                                .await;
                        }
                        Err(e) => self.c.warnings.push(format!(
                            "{nc_remote}/{} (tip {tip}) was kept: deleting it failed: {e:#}",
                            nc.branch
                        )),
                    }
                }
                Err(e) => self.c.warnings.push(format!(
                    "{nc_remote}/{} was kept: reading its tip failed: {e:#}",
                    nc.branch
                )),
            }
        }

        let (_, fallback_default_ref) =
            default_for_remote(self.repo, self.fallback_remote, self.defaults).await?;

        // 3. Remove clean group job worktrees under jobs_dir, including
        // worktrees whose HEAD was detached by end-of-job cleanup
        // (`forget_group_branch`). For a detached worktree, verify that its
        // HEAD commit does not go beyond the attempt's recorded commit (or is
        // already in the default branch) so unpushed detached commits are not
        // orphaned.
        if let Some(jobs) = self.jobs_dir {
            let mut detached_targets: HashMap<PathBuf, DetachedTarget<'_>> = HashMap::new();
            if let Some(jid) = chosen.and_then(|ch| ch.job_id.as_deref())
                && autobahn_types::is_job_id(jid)
            {
                detached_targets.insert(
                    canon(&jobs.join(jid).join("worktree")),
                    DetachedTarget::Chosen,
                );
            }
            for nc in not_chosen {
                if let Some(jid) = nc.job_id.as_deref()
                    && autobahn_types::is_job_id(jid)
                {
                    detached_targets
                        .entry(canon(&jobs.join(jid).join("worktree")))
                        .or_insert(DetachedTarget::NotChosen(nc));
                }
            }
            for jid in extra_job_ids {
                if autobahn_types::is_job_id(jid) {
                    detached_targets
                        .entry(canon(&jobs.join(jid).join("worktree")))
                        .or_insert(DetachedTarget::Extra);
                }
            }
            let all = worktrees(self.repo).await?;
            for (path, branch) in &all {
                if !under(path, jobs) {
                    continue;
                }
                match branch.as_deref() {
                    Some(b)
                        if self.known_group_branches.contains(b)
                            || is_group_branch(b, self.task_branch) =>
                    {
                        remove_clean_worktree(self.repo, path, Some(b), self.c).await;
                    }
                    Some(_) => {}
                    None => {
                        let Some(target) = detached_targets.get(&canon(path)) else {
                            continue;
                        };
                        let head = match registered_job_tree(self.repo, path).await {
                            Ok(wt) => wt.git(&["rev-parse", "HEAD"]).await,
                            Err(e) => Err(e),
                        };
                        let head = match head {
                            Ok(h) => h.trim().to_string(),
                            Err(e) => {
                                self.c.warnings.push(format!(
                                    "worktree {} was kept: reading detached HEAD failed: {e:#}",
                                    path.display()
                                ));
                                continue;
                            }
                        };
                        let safe = match target {
                            DetachedTarget::Chosen => {
                                let ch = chosen.expect("Chosen target requires chosen attempt");
                                let def_ref = chosen_default_ref
                                    .as_deref()
                                    .unwrap_or(&fallback_default_ref);
                                in_default(self.repo, &head, def_ref).await
                                    || (autobahn_types::valid_commit_sha(&ch.commit)
                                        && (head == ch.commit
                                            || is_ancestor(self.repo, &head, &ch.commit).await))
                                    || match chosen_deleted_tip.as_deref() {
                                        Some(rt) => {
                                            head == rt || is_ancestor(self.repo, &head, rt).await
                                        }
                                        None => false,
                                    }
                            }
                            DetachedTarget::NotChosen(nc) => {
                                let def_ref = not_chosen_default_refs
                                    .get(nc.branch.as_str())
                                    .map(String::as_str)
                                    .unwrap_or(&fallback_default_ref);
                                in_default(self.repo, &head, def_ref).await
                                    || (autobahn_types::valid_commit_sha(&nc.commit)
                                        && (head == nc.commit
                                            || is_ancestor(self.repo, &head, &nc.commit).await))
                            }
                            DetachedTarget::Extra => {
                                in_default(self.repo, &head, &fallback_default_ref).await
                            }
                        };
                        if !safe {
                            let detail = match target {
                                DetachedTarget::NotChosen(nc) => format!(
                                    "it has commits beyond attempt {} ({}) that are not in the \
                                     default branch",
                                    nc.attempt_id, nc.commit
                                ),
                                DetachedTarget::Chosen | DetachedTarget::Extra => {
                                    "it has commits that are not in the default branch".into()
                                }
                            };
                            self.c.warnings.push(format!(
                                "worktree {} (detached HEAD {head}) was kept: {detail}",
                                path.display()
                            ));
                            continue;
                        }
                        remove_clean_worktree(self.repo, path, None, self.c).await;
                    }
                }
            }
        }

        // 4. Delete local group branches after worktrees are gone.
        let all = worktrees(self.repo).await?;
        let checked_out: Vec<&str> = all.iter().filter_map(|(_, b)| b.as_deref()).collect();
        let not_chosen_by_branch: HashMap<&str, &GroupBranch> = not_chosen
            .iter()
            .map(|nc| (nc.branch.as_str(), nc))
            .collect();
        let listed = self
            .repo
            .git(&[
                "for-each-ref",
                "--format=%(refname:short) %(objectname)",
                "refs/heads/task/",
            ])
            .await?;
        for l in listed.lines() {
            let Some((b, tip)) = l.split_once(' ') else {
                continue;
            };
            if !self.known_group_branches.contains(b) && !is_group_branch(b, self.task_branch) {
                continue;
            }
            if checked_out.contains(&b) {
                self.c.warnings.push(format!(
                    "local branch {b} (tip {tip}) was kept: it is checked out"
                ));
                continue;
            }
            if let Some(ch) = chosen
                && ch.branch.as_deref() == Some(b)
            {
                let def_ref = chosen_default_ref
                    .as_deref()
                    .unwrap_or(&fallback_default_ref);
                let safe = in_default(self.repo, tip, def_ref).await
                    || (autobahn_types::valid_commit_sha(&ch.commit)
                        && (tip == ch.commit || is_ancestor(self.repo, tip, &ch.commit).await))
                    || match chosen_deleted_tip.as_deref() {
                        Some(rt) => tip == rt || is_ancestor(self.repo, tip, rt).await,
                        None => false,
                    };
                if safe {
                    delete_local_branch(self.repo, b, tip, self.c).await;
                } else {
                    self.c.warnings.push(format!(
                        "local branch {b} (tip {tip}) was kept: it has commits that are not in \
                         the default branch"
                    ));
                }
            } else if let Some(nc) = not_chosen_by_branch.get(b) {
                let def_ref = not_chosen_default_refs
                    .get(b)
                    .map(String::as_str)
                    .unwrap_or(&fallback_default_ref);
                let safe = (autobahn_types::valid_commit_sha(&nc.commit)
                    && (tip == nc.commit || is_ancestor(self.repo, tip, &nc.commit).await))
                    || in_default(self.repo, tip, def_ref).await;
                if safe {
                    delete_local_branch(self.repo, b, tip, self.c).await;
                } else {
                    self.c.warnings.push(format!(
                        "local branch {b} (tip {tip}) was kept: it has commits beyond attempt {} \
                         ({}) that are not in the default branch",
                        nc.attempt_id, nc.commit
                    ));
                }
            } else if in_default(self.repo, tip, &fallback_default_ref).await {
                delete_local_branch(self.repo, b, tip, self.c).await;
            } else {
                self.c.warnings.push(format!(
                    "local branch {b} (tip {tip}) was kept: its changes are not in the default \
                     branch and no group attempt records it"
                ));
            }
        }
        Ok(())
    }

    async fn check_and_delete_chosen_remote(
        &mut self,
        ch: &ChosenAttempt,
        seen_remote: &mut HashSet<(String, String)>,
        chosen_deleted_tip: &mut Option<String>,
        chosen_default_ref: &mut Option<String>,
    ) -> ChosenRemote {
        if !autobahn_types::valid_commit_sha(&ch.commit) {
            self.c.warnings.push(format!(
                "chosen attempt {} was kept: invalid recorded commit {:?}",
                ch.attempt_id, ch.commit
            ));
            return ChosenRemote::Failed;
        }
        let ch_remote = match resolve_group_remote(self.repo, self.fallback_remote, &ch.repo).await
        {
            Ok(r) => r,
            Err(e) => {
                self.c
                    .warnings
                    .push(format!("chosen attempt {} was kept: {e:#}", ch.attempt_id));
                return ChosenRemote::Failed;
            }
        };
        let (ch_def_name, ch_def_ref) =
            match default_for_remote(self.repo, &ch_remote, self.defaults).await {
                Ok(pair) => pair,
                Err(e) => {
                    self.c
                        .warnings
                        .push(format!("chosen attempt {} was kept: {e:#}", ch.attempt_id));
                    return ChosenRemote::Failed;
                }
            };
        *chosen_default_ref = Some(ch_def_ref.clone());

        let Some(b) = ch.branch.as_deref() else {
            let merged = in_default(self.repo, &ch.commit, &ch_def_ref).await;
            if !merged {
                self.c.warnings.push(format!(
                    "chosen attempt {} ({}) is not in {ch_remote}/{ch_def_name}",
                    ch.attempt_id, ch.commit
                ));
                return ChosenRemote::NotInDefault;
            }
            return ChosenRemote::Ready;
        };

        if !is_valid_group_branch_for_delete(
            b,
            &ch_def_name,
            self.task_branch,
            &ch.group_id,
            ch.job_id.as_deref(),
        ) {
            self.c.warnings.push(format!(
                "{ch_remote}/{b} was kept: not a valid group branch name"
            ));
            return ChosenRemote::Failed;
        }
        seen_remote.insert((ch_remote.clone(), b.to_string()));

        let tip = match remote_tip(self.repo, &ch_remote, b).await {
            Ok(t) => t,
            Err(e) => {
                self.c.warnings.push(format!(
                    "{ch_remote}/{b} was kept: reading its tip failed: {e:#}"
                ));
                return ChosenRemote::Failed;
            }
        };
        let Some(tip) = tip else {
            // Already absent from the remote (for example, deleted on PR merge).
            let merged = in_default(self.repo, &ch.commit, &ch_def_ref).await
                || merged_pr_head(self.repo, &ch_remote, b, &ch_def_name, &ch.commit).await;
            if merged {
                let _ = self
                    .repo
                    .git(&["update-ref", "-d", &format!("refs/remotes/{ch_remote}/{b}")])
                    .await;
                return ChosenRemote::Ready;
            }
            self.c.warnings.push(format!(
                "{ch_remote}/{b} is not on {ch_remote} and chosen attempt {} ({}) is not in \
                 {ch_remote}/{ch_def_name}",
                ch.attempt_id, ch.commit
            ));
            return ChosenRemote::NotInDefault;
        };

        let refspec = format!("+refs/heads/{b}:refs/remotes/{ch_remote}/{b}");
        if let Err(e) = self
            .repo
            .git(&["fetch", "--quiet", "--", &ch_remote, &refspec])
            .await
        {
            self.c.warnings.push(format!(
                "{ch_remote}/{b} (tip {tip}) was kept: fetching it failed: {e:#}"
            ));
            return ChosenRemote::Failed;
        }
        let merged = in_default(self.repo, &tip, &ch_def_ref).await
            || merged_pr_head(self.repo, &ch_remote, b, &ch_def_name, &tip).await;
        if !merged {
            self.c.warnings.push(format!(
                "{ch_remote}/{b} (tip {tip}) was kept: its changes are not in \
                 {ch_remote}/{ch_def_name}"
            ));
            return ChosenRemote::NotInDefault;
        }

        let target = format!("refs/heads/{b}");
        let lease = format!("--force-with-lease={target}:{tip}");
        match self
            .repo
            .git(&["push", "--quiet", &lease, &ch_remote, "--delete", &target])
            .await
        {
            Ok(_) => {
                self.c
                    .deleted_remote_group_branches
                    .push(format!("{ch_remote}/{b}"));
                let _ = self
                    .repo
                    .git(&["update-ref", "-d", &format!("refs/remotes/{ch_remote}/{b}")])
                    .await;
                *chosen_deleted_tip = Some(tip);
                ChosenRemote::Ready
            }
            Err(e) => {
                self.c.warnings.push(format!(
                    "{ch_remote}/{b} (tip {tip}) is merged but deleting it failed: {e:#}"
                ));
                ChosenRemote::Failed
            }
        }
    }
}

/// The tip of `branch` on `remote`, or `None` if the remote has no such
/// branch.
async fn remote_tip(repo: &Repo, remote: &str, branch: &str) -> Result<Option<String>> {
    let out = repo
        .git(&[
            "ls-remote",
            "--heads",
            "--",
            remote,
            &format!("refs/heads/{branch}"),
        ])
        .await?;
    Ok(out
        .lines()
        .find_map(|l| l.split_whitespace().next())
        .map(String::from))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_branch_classifier_separates_group_and_single_job_branches() {
        let gid = "g19a2b3c4-100-1-0a1b2c3d";
        let jid = "19a2b3c4-100-2-deadbeef";
        let group_b = format!("task/web-1-{gid}-{jid}");
        let group_b_short = "task/web-1-g19a2b3c4-100-1-19a2b3c4-100-2";
        let side_b = format!("task/web-1-{jid}");
        let known = HashSet::new();

        assert!(is_group_branch(&group_b, "task/web-1"));
        assert!(is_group_branch(group_b_short, "task/web-1"));
        assert!(!is_group_branch("task/web-1", "task/web-1"));
        assert!(!is_group_branch(&side_b, "task/web-1"));
        assert!(!is_group_branch("task/web-1-dirty", "task/web-1"));
        assert!(!is_group_branch(&group_b, "task/web-10"));

        assert!(!is_single_task_branch(&group_b, "task/web-1", &known));
        assert!(is_single_task_branch("task/web-1", "task/web-1", &known));
        assert!(is_single_task_branch(&side_b, "task/web-1", &known));
        assert!(is_single_task_branch(
            "task/web-1-dirty",
            "task/web-1",
            &known
        ));
    }

    #[test]
    fn group_branch_delete_validator_rejects_default_and_non_group_branches() {
        let gid = "g19a2b3c4-100-1-0a1b2c3d";
        let jid = "19a2b3c4-100-2-deadbeef";
        let group_b = format!("task/web-1-{gid}-{jid}");
        let renamed_b = format!("task/old-1-{gid}-{jid}");

        assert!(is_valid_group_branch_for_delete(
            &group_b,
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(is_valid_group_branch_for_delete(
            &renamed_b,
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(!is_valid_group_branch_for_delete(
            "main",
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(!is_valid_group_branch_for_delete(
            "task/web-1",
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(!is_valid_group_branch_for_delete(
            "--delete",
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(!is_valid_group_branch_for_delete(
            "release/v1",
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        // Mismatched group_id or job_id under the same task_branch must be rejected.
        let other_gid = "g19a2b3c4-100-9-0a1b2c3d";
        let other_jid = "19a2b3c4-100-9-deadbeef";
        assert!(!is_valid_group_branch_for_delete(
            &format!("task/web-1-{other_gid}-{jid}"),
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        assert!(!is_valid_group_branch_for_delete(
            &format!("task/web-1-{gid}-{other_jid}"),
            "main",
            "task/web-1",
            gid,
            Some(jid)
        ));
        // Without a job_id, require matching task_branch and group_id plus a valid job_id tail.
        assert!(is_valid_group_branch_for_delete(
            &group_b,
            "main",
            "task/web-1",
            gid,
            None
        ));
        assert!(!is_valid_group_branch_for_delete(
            &format!("task/web-1-{other_gid}-{jid}"),
            "main",
            "task/web-1",
            gid,
            None
        ));
    }
}
