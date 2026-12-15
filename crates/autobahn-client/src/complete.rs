//! The git half of `complete`: delete the branches and worktrees a finished
//! task leaves behind, keeping anything whose work is not on the remote's
//! default branch. See docs/design.md, "complete".

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::git::Repo;

/// What the cleanup did and what it kept.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Cleanup {
    /// The remote branch that was deleted, as `<remote>/<branch>`.
    pub deleted_remote_branch: Option<String>,
    /// Local branches that were deleted.
    pub deleted_local_branches: Vec<String>,
    /// Job worktrees that were removed.
    pub removed_worktrees: Vec<PathBuf>,
    /// Why something was kept, or why a step did not run. A branch whose
    /// work is not on the default branch is named here with its tip.
    pub warnings: Vec<String>,
}

/// Branches of a task: `task/<ref>` and `task/<ref>-<job id>`.
fn is_task_branch(branch: &str, task_branch: &str) -> bool {
    branch == task_branch
        || branch
            .strip_prefix(task_branch)
            .is_some_and(|rest| rest.starts_with('-') && rest.len() > 1)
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

fn under(path: &Path, dir: &Path) -> bool {
    let p = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let d = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    p.starts_with(d)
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
    let mut c = Cleanup::default();
    let (default_name, _) = repo
        .remote_default_branch(remote)
        .await
        .with_context(|| format!("reading {remote}'s default branch"))?;
    let default_ref = format!("refs/remotes/{remote}/{default_name}");
    if task_branch == default_name {
        bail!("{task_branch} is the default branch of {remote}");
    }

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

    // Job worktrees with no uncommitted changes.
    let all = worktrees(repo).await?;
    if let Some(jobs) = jobs_dir {
        for (path, branch) in &all {
            let Some(b) = branch else { continue };
            if !is_task_branch(b, task_branch) || !under(path, jobs) {
                continue;
            }
            let dirty = match Repo::open(path).await {
                Ok(wt) => wt
                    .git(&["status", "--porcelain", "--untracked-files=normal"])
                    .await
                    .map(|s| !s.is_empty()),
                Err(e) => Err(e),
            };
            match dirty {
                Ok(false) => {
                    let p = path.to_string_lossy().to_string();
                    match repo.git(&["worktree", "remove", &p]).await {
                        Ok(_) => c.removed_worktrees.push(path.clone()),
                        Err(e) => c
                            .warnings
                            .push(format!("worktree {p} was kept: removing it failed: {e:#}")),
                    }
                }
                Ok(true) => c.warnings.push(format!(
                    "worktree {} (branch {b}) was kept: it has uncommitted changes",
                    path.display()
                )),
                Err(e) => c.warnings.push(format!(
                    "worktree {} (branch {b}) was kept: reading its status failed: {e:#}",
                    path.display()
                )),
            }
        }
    }

    // Local branches, after the worktrees are gone.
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
        if !is_task_branch(b, task_branch) {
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
                repo.git(&["merge-base", "--is-ancestor", tip, rt])
                    .await
                    .is_ok()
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
            // Before the deletion, so a job whose last snapshot falls between
            // the two still finds the marker (AB-556).
            crate::shared_state::mark_branch_removed(repo, b).await;
            match repo.git(&["branch", "--quiet", "-D", b]).await {
                Ok(_) => {
                    // A record of a deleted branch would make a later branch
                    // of the same name look like a job branch (AB-92).
                    crate::shared_state::forget_job_branch(repo, b).await;
                    c.deleted_local_branches.push(b.to_string());
                }
                Err(e) => {
                    // Nothing was deleted: the marker must not say otherwise.
                    crate::shared_state::unmark_branch_removed(repo, b).await;
                    c.warnings.push(format!(
                        "local branch {b} (tip {tip}) was kept: deleting it failed: {e:#}"
                    ))
                }
            }
        } else {
            c.warnings.push(format!(
                "local branch {b} (tip {tip}) was kept: it is not on {remote} and its changes \
                 are not in {remote}/{default_name}"
            ));
        }
    }
    Ok(c)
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
