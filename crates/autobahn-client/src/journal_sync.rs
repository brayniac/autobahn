//! `autobahn-client journal-sync`: copy the `docs/journal` entries of a
//! project's repository to the server, where `search_knowledge` finds them
//! (docs/design.md, "Journal sync").
//!
//! Entries are read from the commit the remote's default branch is at, never
//! from the working tree, the index or a local branch, so nothing unmerged is
//! published.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use autobahn_types::journal::{
    JOURNAL_DIR, JournalState, JournalSync, JournalSyncAck, JournalSynced, MAX_ENTRIES,
    MAX_ENTRY_BYTES, MAX_TOTAL_BYTES, SyncEntry, entry_meta, valid_entry_path,
};
use autobahn_types::redact_repo_url;
use sha2::{Digest, Sha256};

use crate::config::Config;
use crate::git::{Repo, normalize_url};
use crate::tracker::Tracker;

/// What a sync does, or with `--dry-run` would do.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// The project's current key.
    pub project: String,
    /// The remote's default branch and the commit the entries are from.
    pub branch: String,
    pub commit: String,
    /// Paths, each list in order.
    pub added: Vec<String>,
    pub changed: Vec<String>,
    pub removed: Vec<String>,
    pub unchanged: usize,
    /// Files in the directory that are not stored, with the reason. An
    /// earlier copy of one is in `removed`.
    pub skipped: Vec<(String, String)>,
    /// Entries stored without a status or a date, with what is wrong.
    pub problems: Vec<(String, String)>,
    /// Whether a sync was sent to the server. False for a dry run, and when
    /// the server already has the journal at this commit.
    pub sent: bool,
}

/// One entry at the synced commit.
struct Entry {
    path: String,
    sha256: String,
    body: String,
}

/// Sync project `key` from the checkout containing `repo_dir`. `force`
/// allows a commit that does not descend from the one synced before.
pub async fn sync(
    tracker: &Tracker,
    key: &str,
    repo_dir: &Path,
    force: bool,
    dry_run: bool,
) -> Result<Report> {
    // The key becomes part of a URL path.
    if key.is_empty() || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        bail!("{key:?} is not a project key");
    }
    let api = format!("/api/projects/{key}/journal");
    let state: JournalState = tracker.get(&api).await?;
    let Some(url) = state.repo.as_deref() else {
        bail!(
            "project {} has no repo, so there is nothing to check this checkout against; set it \
             with update_project",
            state.project
        );
    };
    let repo = Repo::open(repo_dir).await?;
    let remote = crate::dispatch::find_remote(&repo, url)
        .await
        .with_context(|| {
            format!(
                "project {} records repository {url}, and journal-sync reads only from a remote \
                 that fetches from it",
                state.project
            )
        })?;
    let remote_url = redact_repo_url(&repo.git(&["remote", "get-url", "--", &remote]).await?);
    let (branch, commit) = repo.remote_default_branch_now(&remote).await?;
    if let Some(synced) = &state.synced
        && !force
    {
        check_not_older(&repo, synced, url, &commit).await?;
    }

    let (entries, skipped) = read_entries(&repo, &commit).await?;
    let mut report = Report {
        project: state.project,
        branch,
        commit: commit.clone(),
        skipped,
        ..Default::default()
    };
    let mut stored: HashMap<&str, &str> = state
        .entries
        .iter()
        .map(|e| (e.path.as_str(), e.sha256.as_str()))
        .collect();
    let mut send = Vec::with_capacity(entries.len());
    for e in entries {
        for p in entry_meta(&e.body).problems {
            report.problems.push((e.path.clone(), p));
        }
        let body = match stored.remove(e.path.as_str()) {
            Some(h) if h == e.sha256 => {
                report.unchanged += 1;
                None
            }
            Some(_) => {
                report.changed.push(e.path.clone());
                Some(e.body)
            }
            None => {
                report.added.push(e.path.clone());
                Some(e.body)
            }
        };
        send.push(SyncEntry {
            path: e.path,
            sha256: e.sha256,
            body,
        });
    }
    report.removed = stored.into_keys().map(String::from).collect();
    report.removed.sort();

    let base_commit = state.synced.map(|s| s.commit);
    let same = report.added.is_empty()
        && report.changed.is_empty()
        && report.removed.is_empty()
        && base_commit.as_deref() == Some(commit.as_str());
    // With no change but a newer commit the sync is still sent, with no text:
    // the stored commit is what a later sync from an older one is refused by.
    if !dry_run && !same {
        let _: JournalSyncAck = tracker
            .post(
                &api,
                &JournalSync {
                    repo: remote_url,
                    commit,
                    base_commit,
                    entries: send,
                },
            )
            .await?;
        report.sent = true;
    }
    Ok(report)
}

/// Refuse `commit` unless it is the synced commit or descends from it. The
/// synced commit can be missing here or on another line of history when the
/// default branch was rewritten, when the remote serves an older state, or in
/// a shallow clone, and these cannot be told apart. If the project's `repo`
/// has changed since the last sync, unrelated history is expected, and only a
/// commit known to be older is refused.
async fn check_not_older(
    repo: &Repo,
    synced: &JournalSynced,
    project_repo: &str,
    commit: &str,
) -> Result<()> {
    let descends = repo.commit_precedes(&synced.commit, commit).await;
    if matches!(descends, Ok(true)) {
        return Ok(());
    }
    if matches!(repo.commit_precedes(commit, &synced.commit).await, Ok(true)) {
        bail!(
            "the server has this journal at commit {}, which is newer than {commit}, the \
             remote's default branch now; nothing was synced. If the branch was moved back on \
             purpose, pass --force",
            synced.commit
        );
    }
    if normalize_url(&synced.repo) != normalize_url(project_repo) {
        return Ok(());
    }
    let why = match descends {
        Ok(_) => "is not an ancestor of it",
        Err(_) => "is not in this checkout",
    };
    bail!(
        "cannot tell whether {commit}, the remote's default branch now, is newer than the synced \
         commit {}, which {why}; nothing was synced. In a shallow clone, run `git fetch \
         --unshallow` first. If the branch's history was rewritten, pass --force",
        synced.commit
    )
}

/// The journal entries at `commit`, ordered by path, and the files left out
/// with the reason. When there are too many entries or too much text, the
/// ones with the greatest paths are kept: entry names start with a date, so
/// those are the newest.
async fn read_entries(repo: &Repo, commit: &str) -> Result<(Vec<Entry>, Vec<(String, String)>)> {
    let tree = repo
        .git_bytes(
            &[
                "--no-replace-objects",
                "ls-tree",
                "-z",
                "-l",
                "--full-tree",
                commit,
                "--",
                JOURNAL_DIR,
            ],
            None,
        )
        .await?;
    let mut skipped = Vec::new();
    // (path, object id, size)
    let mut files: Vec<(String, String, usize)> = Vec::new();
    for line in tree.split(|b| *b == 0).filter(|l| !l.is_empty()) {
        // <mode> SP <type> SP <object> SP+ <size> TAB <path>
        let tab = line
            .iter()
            .position(|b| *b == b'\t')
            .context("unexpected git ls-tree output")?;
        let (info, raw_path) = (std::str::from_utf8(&line[..tab])?, &line[tab + 1..]);
        if !raw_path.ends_with(b".md") || raw_path == format!("{JOURNAL_DIR}README.md").as_bytes() {
            continue;
        }
        let path = String::from_utf8_lossy(raw_path).into_owned();
        let mut info = info.split_whitespace();
        let (Some(mode), Some(kind), Some(oid), Some(size)) =
            (info.next(), info.next(), info.next(), info.next())
        else {
            bail!("unexpected git ls-tree output for {path}");
        };
        if std::str::from_utf8(raw_path).is_err() || !valid_entry_path(&path) {
            skipped.push((
                path.escape_debug().to_string(),
                "the file name is too long, or has control or non-UTF-8 characters".to_string(),
            ));
            continue;
        }
        if kind != "blob" || mode == "120000" {
            skipped.push((path, "not a regular file".to_string()));
            continue;
        }
        let size: usize = size
            .parse()
            .with_context(|| format!("unexpected git ls-tree size for {path}"))?;
        if size > MAX_ENTRY_BYTES {
            skipped.push((
                path,
                format!("{size} bytes; the limit is {MAX_ENTRY_BYTES}"),
            ));
            continue;
        }
        files.push((path, oid.to_string(), size));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0));
    let mut total = 0;
    let mut kept = files.len().min(MAX_ENTRIES);
    for (i, f) in files[..kept].iter().enumerate() {
        total += f.2;
        if total > MAX_TOTAL_BYTES {
            kept = i;
            break;
        }
    }
    for (path, _, _) in files.drain(kept..) {
        skipped.push((
            path,
            format!(
                "over the limit of {MAX_ENTRIES} entries and {MAX_TOTAL_BYTES} bytes in all; \
                 later-named entries are kept"
            ),
        ));
    }
    files.reverse();

    let mut entries = Vec::with_capacity(files.len());
    if !files.is_empty() {
        let ids: String = files.iter().map(|f| format!("{}\n", f.1)).collect();
        let out = repo
            .git_bytes(&["--no-replace-objects", "cat-file", "--batch"], Some(&ids))
            .await?;
        let mut rest = out.as_slice();
        for (path, oid, size) in files {
            // <object> SP blob SP <size> LF <contents> LF
            let header = format!("{oid} blob {size}\n");
            let body = rest
                .strip_prefix(header.as_bytes())
                .and_then(|r| r.split_at_checked(size))
                .and_then(|(body, r)| Some((body, r.strip_prefix(b"\n")?)));
            let Some((body, after)) = body else {
                bail!("unexpected git cat-file output for {path}");
            };
            rest = after;
            match std::str::from_utf8(body) {
                Ok(body) => entries.push(Entry {
                    path,
                    sha256: hex(&Sha256::digest(body.as_bytes())),
                    body: body.to_string(),
                }),
                Err(_) => skipped.push((path, "not UTF-8 text".to_string())),
            }
        }
    }
    skipped.sort();
    Ok((entries, skipped))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

impl Report {
    /// One line per added, changed, removed and skipped entry and per
    /// problem, then a summary.
    pub fn render(&self, dry_run: bool) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        for (what, paths) in [
            ("added", &self.added),
            ("changed", &self.changed),
            ("removed", &self.removed),
        ] {
            for p in paths {
                let _ = writeln!(out, "{what}\t{p}");
            }
        }
        for (what, items) in [("skipped", &self.skipped), ("problem", &self.problems)] {
            for (p, why) in items {
                let _ = writeln!(out, "{what}\t{p}\t{why}");
            }
        }
        let with_problems: BTreeSet<&str> = self.problems.iter().map(|p| p.0.as_str()).collect();
        let _ = writeln!(
            out,
            "{}{} journal at {} ({}): {} added, {} changed, {} removed, {} unchanged, {} skipped, \
             {} with frontmatter problems",
            if dry_run {
                "dry run, nothing sent: "
            } else {
                ""
            },
            self.project,
            self.commit,
            self.branch,
            self.added.len(),
            self.changed.len(),
            self.removed.len(),
            self.unchanged,
            self.skipped.len(),
            with_problems.len(),
        );
        out
    }
}

/// `autobahn-client journal-sync`. Exit status 0 when the journal was synced
/// or was already up to date (skipped entries and frontmatter problems
/// included, which are printed), 1 when the sync failed or was refused, 2 for
/// a usage error.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Copy the engineering journal entries (docs/journal/*.md, README.md
    /// left out) of a project's repository to the server, where
    /// search_knowledge finds them as source `journal`.
    ///
    /// Fetches, then reads the entries from the remote's default branch,
    /// never from the working tree. Sends only the entries whose text
    /// changed, and removes those deleted upstream. Refused when no remote of
    /// the checkout fetches from the project's repo, when the server already
    /// has a newer commit, and for a held actor. Run it by hand after journal
    /// entries merge; nothing runs it on a schedule.
    ///
    /// Example: autobahn-client journal-sync --project WEB --repo ~/src/web --dry-run
    ///
    /// Prints one tab-separated line per entry added, changed, removed or
    /// skipped and per frontmatter problem (an entry with no readable status
    /// is stored without one), then a summary.
    #[derive(Parser)]
    #[command(name = "autobahn-client journal-sync", verbatim_doc_comment)]
    struct Args {
        /// Project key, e.g. WEB. The project must have a repo.
        #[arg(long)]
        project: String,
        /// A checkout of the project's repository. Default: the current
        /// directory.
        #[arg(long)]
        repo: Option<PathBuf>,
        /// List what would be added, changed and removed; send nothing.
        #[arg(long)]
        dry_run: bool,
        /// Sync even if the default branch does not descend from the commit
        /// synced before: its history was rewritten or moved back.
        #[arg(long)]
        force: bool,
        /// autobahn-server base URL. Default: the config file's `server`,
        /// else http://127.0.0.1:7400.
        #[arg(long, env = "AUTOBAHN_URL")]
        server: Option<String>,
        /// Bearer token of a trusted actor.
        #[arg(long, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
        token: String,
        /// Client config. Default: $AUTOBAHN_CONFIG, else
        /// ~/.config/autobahn/client.toml.
        #[arg(long)]
        config: Option<PathBuf>,
    }
    let argv = std::iter::once("journal-sync".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let run = async {
        let server = match a.server {
            Some(s) => s,
            None => match a.config.or_else(Config::default_path) {
                Some(p) => Config::load(&p)?.server,
                None => None,
            }
            .unwrap_or_else(|| "http://127.0.0.1:7400".to_string()),
        };
        let dir = match a.repo {
            Some(d) => d,
            None => std::env::current_dir().context("no current directory")?,
        };
        let tracker = Tracker::new(&server, &a.token);
        sync(&tracker, &a.project, &dir, a.force, a.dry_run).await
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("journal-sync: building the runtime: {e}");
            return 1;
        }
    };
    match rt.block_on(run) {
        Ok(report) => {
            print!("{}", report.render(a.dry_run));
            0
        }
        Err(e) => {
            eprintln!("journal-sync: {e:#}");
            1
        }
    }
}
