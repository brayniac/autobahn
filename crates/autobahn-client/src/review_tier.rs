//! `review_tier`: how deep the review of a worker's attempt should be,
//! decided from the attempt's diff and the task's review history (AB-149).
//!
//! The rule is deterministic over the diff from the merge base of `base`
//! and `head` to `head`:
//!
//! - T2 (full, every `cs:review` mandate) whenever an always-full rule
//!   matches: a changed path matches a `full_paths` glob, an added or
//!   removed line of a file that is not a doc contains a `full_identifiers`
//!   substring, a test file is deleted, the rules file itself changes, or
//!   an earlier attempt of the task has a `reject` review.
//! - Otherwise T0 (mechanical) when every changed file is a lockfile, a
//!   manifest whose only changed lines are `version` lines, or
//!   `CHANGELOG.md`, and at least one is a lockfile or manifest.
//! - Otherwise T1 (light) when every changed file is a doc or a test file
//!   and none is under a `src/` directory.
//! - Otherwise T2.
//!
//! The rules are the built-in defaults below plus the repository's
//! `.autobahn/review-tiers.toml`, read from the merge base, so a change
//! cannot lower its own tier by editing the file.
//!
//! client.toml's `[review] tiers` decides whether the tier is used:
//! off (the default), `use_tier` is T2 for every attempt and `tier` is only
//! reported.

use std::path::Path;

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::git::Repo;

/// The rules file, relative to the repository root.
pub const RULES_FILE: &str = ".autobahn/review-tiers.toml";

/// Built-in globs for files that count as docs.
pub const DEFAULT_DOC_PATHS: &[&str] = &[
    "*.md",
    "*.markdown",
    "*.rst",
    "*.adoc",
    "docs/**",
    "LICENSE*",
];

/// Built-in globs for files that count as tests.
pub const DEFAULT_TEST_PATHS: &[&str] = &[
    "**/tests/**",
    "**/test/**",
    "*_test.rs",
    "*_tests.rs",
    "*.test.ts",
    "*.test.js",
    "*.spec.ts",
    "*.spec.js",
    "test_*.py",
    "*_test.py",
    "*_test.go",
];

/// Built-in globs whose change always gets a full review.
pub const DEFAULT_FULL_PATHS: &[&str] = &["**/migrations/**", "*.sql"];

/// Built-in substrings that, on a changed line of a file that is not a doc,
/// always get a full review: force-pushes, branch and tree deletion, data
/// removal in SQL.
pub const DEFAULT_FULL_IDENTIFIERS: &[&str] = &[
    "--force",
    "force_push",
    "force-with-lease",
    "git push",
    "branch -D",
    "remove_dir_all",
    "rm -rf",
    "DROP TABLE",
    "DELETE FROM",
    "TRUNCATE",
];

/// Lockfiles: a change to only these (and version lines, and the changelog)
/// is mechanical.
const LOCKFILES: &[&str] = &[
    "Cargo.lock",
    "package-lock.json",
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "uv.lock",
    "go.sum",
    "Gemfile.lock",
    "flake.lock",
];

/// Manifests whose `version` lines may change in a mechanical change.
const MANIFESTS: &[&str] = &["Cargo.toml", "package.json", "pyproject.toml"];

/// Review depth.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, JsonSchema,
)]
pub enum Tier {
    /// Mechanical: a version bump or a lockfile refresh. The review is
    /// waived only with the owner's agreement; without it, review at T1.
    T0,
    /// Light: the handoff's claims against the diff, a mutation check of
    /// every changed or added test, and the merge and gates.
    T1,
    /// Full: every `cs:review` mandate.
    T2,
}

impl Tier {
    /// The `prompt_template` a review at this tier records.
    pub fn template(self) -> &'static str {
        match self {
            Tier::T0 => "cs:review/t0",
            Tier::T1 => "cs:review/t1",
            Tier::T2 => "cs:review/t2",
        }
    }
}

/// The repository's rules file. Each list adds to the built-in defaults.
#[derive(Debug, Clone, Default, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Rules {
    /// Globs of files that count as docs.
    #[serde(default)]
    pub doc_paths: Vec<String>,
    /// Globs of files that count as tests.
    #[serde(default)]
    pub test_paths: Vec<String>,
    /// Globs whose change always gets a full review.
    #[serde(default)]
    pub full_paths: Vec<String>,
    /// Substrings that, on an added or removed line of a file that is not a
    /// doc, always get a full review. Case-sensitive.
    #[serde(default)]
    pub full_identifiers: Vec<String>,
    /// Whether a diff with a doc in it can be T1. Default true. False makes
    /// T1 test files only: a doc, including `CHANGELOG.md`, makes the diff
    /// T2 (the AB-149 calibration found T1 missed blocking findings in
    /// design docs, journal entries and a journal's conclusion).
    pub light_docs: Option<bool>,
}

impl Rules {
    pub fn parse(text: &str) -> Result<Self> {
        let r: Rules = toml::from_str(text).context("parsing the review tier rules")?;
        for (name, list) in [
            ("doc_paths", &r.doc_paths),
            ("test_paths", &r.test_paths),
            ("full_paths", &r.full_paths),
            ("full_identifiers", &r.full_identifiers),
        ] {
            if list.iter().any(|s| s.trim().is_empty()) {
                bail!("{RULES_FILE}: {name} has an empty entry");
            }
        }
        Ok(r)
    }

    /// These rules with the built-in defaults added.
    pub fn with_defaults(mut self) -> Self {
        let add = |v: &mut Vec<String>, d: &[&str]| {
            for s in d {
                if !v.iter().any(|x| x == s) {
                    v.push((*s).to_string());
                }
            }
        };
        add(&mut self.doc_paths, DEFAULT_DOC_PATHS);
        add(&mut self.test_paths, DEFAULT_TEST_PATHS);
        add(&mut self.full_paths, DEFAULT_FULL_PATHS);
        add(&mut self.full_identifiers, DEFAULT_FULL_IDENTIFIERS);
        self
    }
}

/// How a status letter from `git diff --name-status` is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Change {
    Added,
    Modified,
    Deleted,
}

/// What a changed file counts as.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Doc,
    Test,
    Lockfile,
    Manifest,
    Changelog,
    Other,
}

/// One changed file and its changed lines.
#[derive(Debug, Clone, Default)]
pub struct FileDiff {
    pub path: String,
    pub change: Option<Change>,
    /// Added and removed lines, without their `+` or `-`.
    pub lines: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct FileClass {
    pub path: String,
    pub change: Change,
    pub kind: FileKind,
}

/// What [`classify`] decides.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Classified {
    pub tier: Tier,
    /// Why: each always-full rule that matched, or what put the diff in its
    /// tier.
    pub reasons: Vec<String>,
    pub files: Vec<FileClass>,
}

/// Whether glob `pat` matches `path`. `**` matches any number of whole
/// segments, `*` any run of characters within a segment, `?` one character.
/// A pattern with no `/` is matched against the file name only.
pub fn glob_match(pat: &str, path: &str) -> bool {
    if !pat.contains('/') {
        let name = path.rsplit('/').next().unwrap_or(path);
        return segment_match(pat.as_bytes(), name.as_bytes());
    }
    let p: Vec<&str> = pat.split('/').collect();
    let s: Vec<&str> = path.split('/').collect();
    segments_match(&p, &s)
}

fn segments_match(p: &[&str], s: &[&str]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((&"**", rest)) => (0..=s.len()).any(|i| segments_match(rest, &s[i..])),
        Some((first, rest)) => match s.split_first() {
            Some((seg, srest)) => {
                segment_match(first.as_bytes(), seg.as_bytes()) && segments_match(rest, srest)
            }
            None => false,
        },
    }
}

fn segment_match(p: &[u8], s: &[u8]) -> bool {
    match p.split_first() {
        None => s.is_empty(),
        Some((b'*', rest)) => (0..=s.len()).any(|i| segment_match(rest, &s[i..])),
        Some((b'?', rest)) => !s.is_empty() && segment_match(rest, &s[1..]),
        Some((c, rest)) => s.first() == Some(c) && segment_match(rest, &s[1..]),
    }
}

fn any_glob(globs: &[String], path: &str) -> Option<String> {
    globs.iter().find(|g| glob_match(g, path)).cloned()
}

fn under_src(path: &str) -> bool {
    path.split('/').rev().skip(1).any(|seg| seg == "src")
}

fn file_name(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Whether `line` is a version line of a manifest: `version = "..."`,
/// `version.workspace = true` or `"version": "..."`.
fn is_version_line(line: &str) -> bool {
    let t = line.trim().trim_start_matches('"');
    t.starts_with("version\"") || t.starts_with("version =") || t.starts_with("version.workspace")
}

fn kind_of(rules: &Rules, f: &FileDiff) -> FileKind {
    let name = file_name(&f.path);
    if LOCKFILES.contains(&name) {
        FileKind::Lockfile
    } else if MANIFESTS.contains(&name) {
        FileKind::Manifest
    } else if name == "CHANGELOG.md" {
        FileKind::Changelog
    } else if any_glob(&rules.test_paths, &f.path).is_some() {
        FileKind::Test
    } else if any_glob(&rules.doc_paths, &f.path).is_some() {
        FileKind::Doc
    } else {
        FileKind::Other
    }
}

/// The tier of a diff. `rules` must already include the defaults
/// ([`Rules::with_defaults`]). `rejected` names the earlier reject reviews
/// of the task, if any.
pub fn classify(rules: &Rules, files: &[FileDiff], rejected: &[String]) -> Classified {
    let mut full = Vec::new();
    let mut classes = Vec::new();
    for r in rejected {
        full.push(format!("the task was rejected before: {r}"));
    }
    for f in files {
        let change = f.change.unwrap_or(Change::Modified);
        let kind = kind_of(rules, f);
        classes.push(FileClass {
            path: f.path.clone(),
            change,
            kind,
        });
        if f.path == RULES_FILE {
            full.push(format!("{RULES_FILE} changed"));
        }
        if let Some(g) = any_glob(&rules.full_paths, &f.path) {
            full.push(format!("{} matches full_paths {g:?}", f.path));
        }
        if kind == FileKind::Test && change == Change::Deleted {
            full.push(format!("test file {} deleted", f.path));
        }
        if !matches!(kind, FileKind::Doc | FileKind::Changelog) {
            for id in &rules.full_identifiers {
                if f.lines.iter().any(|l| l.contains(id.as_str())) {
                    full.push(format!("a changed line of {} contains {id:?}", f.path));
                }
            }
        }
    }
    if !full.is_empty() {
        return Classified {
            tier: Tier::T2,
            reasons: full,
            files: classes,
        };
    }
    if files.is_empty() {
        return Classified {
            tier: Tier::T2,
            reasons: vec!["the diff is empty".into()],
            files: classes,
        };
    }
    let mechanical = files.iter().zip(&classes).all(|(f, c)| match c.kind {
        FileKind::Lockfile | FileKind::Changelog => true,
        FileKind::Manifest => f.lines.iter().all(|l| is_version_line(l)),
        _ => false,
    }) && classes
        .iter()
        .any(|c| matches!(c.kind, FileKind::Lockfile | FileKind::Manifest));
    if mechanical {
        return Classified {
            tier: Tier::T0,
            reasons: vec![
                "only lockfiles, manifest version lines and the changelog changed".into(),
            ],
            files: classes,
        };
    }
    let mut t2 = Vec::new();
    for c in &classes {
        if under_src(&c.path) {
            t2.push(format!("{} is under src/", c.path));
        } else if !matches!(c.kind, FileKind::Doc | FileKind::Test | FileKind::Changelog) {
            t2.push(format!("{} is neither a doc nor a test", c.path));
        } else if c.kind != FileKind::Test && rules.light_docs == Some(false) {
            t2.push(format!(
                "{} is a doc, and the rules set light_docs = false",
                c.path
            ));
        }
    }
    if t2.is_empty() {
        let docs = classes.iter().filter(|c| c.kind != FileKind::Test).count();
        let tests = classes.len() - docs;
        Classified {
            tier: Tier::T1,
            reasons: vec![format!(
                "only docs ({docs} files) and tests ({tests} files) outside src/ changed"
            )],
            files: classes,
        }
    } else {
        Classified {
            tier: Tier::T2,
            reasons: t2,
            files: classes,
        }
    }
}

/// Parse `git diff --name-status -z --no-renames` output.
pub fn parse_name_status(out: &str) -> Result<Vec<(Change, String)>> {
    let mut v = Vec::new();
    let mut it = out.split('\0').filter(|s| !s.is_empty());
    while let Some(status) = it.next() {
        let path = it
            .next()
            .with_context(|| format!("git diff --name-status: no path after {status:?}"))?;
        let change = match status.chars().next() {
            Some('A') => Change::Added,
            Some('D') => Change::Deleted,
            Some('M' | 'T') => Change::Modified,
            _ => bail!("git diff --name-status: unexpected status {status:?} for {path}"),
        };
        v.push((change, path.to_string()));
    }
    Ok(v)
}

/// The changed lines of each file in `git diff --unified=0 --no-renames`
/// output, keyed by the file's path on the side that has it.
pub fn parse_patch(out: &str) -> Vec<(String, Vec<String>)> {
    let mut files: Vec<(String, Vec<String>)> = Vec::new();
    let mut old: Option<String> = None;
    let mut in_hunk = false;
    for line in out.lines() {
        if line.starts_with("diff --git ") {
            in_hunk = false;
            old = None;
            continue;
        }
        if !in_hunk {
            if let Some(p) = line.strip_prefix("--- ") {
                old = p.strip_prefix("a/").map(str::to_string);
                continue;
            }
            if let Some(p) = line.strip_prefix("+++ ") {
                let path = p
                    .strip_prefix("b/")
                    .map(str::to_string)
                    .or_else(|| old.clone())
                    .unwrap_or_default();
                files.push((path, Vec::new()));
                continue;
            }
        }
        if line.starts_with("@@") {
            in_hunk = true;
            continue;
        }
        if in_hunk
            && let Some((_, lines)) = files.last_mut()
            && let Some(l) = line.strip_prefix('+').or_else(|| line.strip_prefix('-'))
        {
            lines.push(l.to_string());
        }
    }
    files
}

/// What the `review_tier` tool returns.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TierResult {
    /// The tier the rule gives the diff.
    pub tier: Tier,
    /// The tier to review at: `tier` when client.toml's `[review] tiers` is
    /// on, else T2.
    pub use_tier: Tier,
    /// Whether client.toml's `[review] tiers` is on.
    pub tiers_enabled: bool,
    /// Pass this as `review_attempt`'s `prompt_template` (or pass `tier`
    /// there): the template of `use_tier`. For T0, the template of the T1
    /// review to run when the owner does not waive it.
    pub prompt_template: String,
    /// The model for a T1 review, from `[review] t1_model`; absent means the
    /// session's model.
    pub model: Option<String>,
    pub reasons: Vec<String>,
    pub files: Vec<FileClass>,
    /// The merge base of base and head: the diff is from it to head.
    pub merge_base: String,
    pub head: String,
    /// Where the repository's rules came from: the rules file at the merge
    /// base, or the defaults alone.
    pub rules: String,
}

/// Classify the diff `base...head` in the repository at `dir`. `rejected`
/// lists the task's earlier reject reviews.
pub async fn review_tier(
    dir: &Path,
    base: &str,
    head: &str,
    rejected: &[String],
) -> Result<(Classified, String, String, String)> {
    review_tier_with(dir, base, head, rejected, None).await
}

/// [`review_tier`], with `rules` (the rules file's text) in place of the
/// file at the merge base when given.
pub async fn review_tier_with(
    dir: &Path,
    base: &str,
    head: &str,
    rejected: &[String],
    rules: Option<(&str, &str)>,
) -> Result<(Classified, String, String, String)> {
    for (n, v) in [("base", base), ("head", head)] {
        if v.is_empty() || v.starts_with('-') {
            bail!("{n} must be a commit: {v:?}");
        }
    }
    let repo = Repo::open(dir).await?;
    let mb = repo
        .git(&["merge-base", base, head])
        .await
        .with_context(|| format!("no merge base of {base} and {head}"))?;
    let head_sha = repo
        .git(&["rev-parse", "--verify", &format!("{head}^{{commit}}")])
        .await?;
    let at_base = match rules {
        Some((text, name)) => Ok((text.to_string(), name.to_string())),
        None => repo
            .git(&["show", &format!("{mb}:{RULES_FILE}")])
            .await
            .map(|t| (t, format!("{RULES_FILE} at {mb}"))),
    };
    let (rules, source) = match at_base {
        Ok((text, name)) => (Rules::parse(&text)?, format!("{name} plus the defaults")),
        Err(_) => (Rules::default(), "the defaults".to_string()),
    };
    let rules = rules.with_defaults();
    let names = repo
        .git(&[
            "diff",
            "--name-status",
            "-z",
            "--no-renames",
            &format!("{mb}..{head_sha}"),
        ])
        .await?;
    let patch = repo
        .git(&[
            "diff",
            "--unified=0",
            "--no-renames",
            "--no-color",
            "--no-ext-diff",
            "--no-textconv",
            &format!("{mb}..{head_sha}"),
        ])
        .await?;
    let mut lines = parse_patch(&patch);
    let files: Vec<FileDiff> = parse_name_status(&names)?
        .into_iter()
        .map(|(change, path)| {
            let l = lines
                .iter_mut()
                .find(|(p, _)| *p == path)
                .map(|(_, l)| std::mem::take(l))
                .unwrap_or_default();
            FileDiff {
                path,
                change: Some(change),
                lines: l,
            }
        })
        .collect();
    Ok((classify(&rules, &files, rejected), mb, head_sha, source))
}

/// Arguments of the `review_tier` tool.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct TierArgs {
    /// Task reference, e.g. "WEB-12". Its attempts' reviews are read: an
    /// earlier reject makes the review full.
    pub task: String,
    /// The commit the attempt started from: the job's `base_commit`, or the
    /// previous handoff's commit.
    pub base: String,
    /// The commit to review. Default HEAD.
    pub head: Option<String>,
    /// Repository directory. Default: the directory the server started in.
    pub repo_path: Option<std::path::PathBuf>,
}

impl crate::Client {
    /// The `review_tier` tool: classify `base...head` and apply client.toml's
    /// `[review]` setting.
    pub async fn review_tier(
        &self,
        a: TierArgs,
        cfg: &crate::config::ReviewConfig,
    ) -> Result<TierResult> {
        #[derive(Deserialize)]
        struct Items {
            items: Vec<autobahn_types::Attempt>,
        }
        let attempts: Items = self
            .tracker
            .call("list_attempts", serde_json::json!({ "task": a.task }))
            .await
            .with_context(|| format!("listing the attempts of {}", a.task))?;
        let rejected = rejections(&attempts.items);
        let dir = a
            .repo_path
            .clone()
            .unwrap_or_else(|| self.default_dir.clone());
        let head = a.head.as_deref().unwrap_or("HEAD");
        let (c, merge_base, head, rules) = review_tier(&dir, &a.base, head, &rejected).await?;
        Ok(result(c, cfg, merge_base, head, rules))
    }
}

/// Apply the `[review]` setting to a classification.
pub fn result(
    c: Classified,
    cfg: &crate::config::ReviewConfig,
    merge_base: String,
    head: String,
    rules: String,
) -> TierResult {
    let use_tier = if cfg.tiers { c.tier } else { Tier::T2 };
    let run = if use_tier == Tier::T0 {
        Tier::T1
    } else {
        use_tier
    };
    TierResult {
        tier: c.tier,
        use_tier,
        tiers_enabled: cfg.tiers,
        prompt_template: run.template().to_string(),
        model: (run == Tier::T1).then(|| cfg.t1_model.clone()).flatten(),
        reasons: c.reasons,
        files: c.files,
        merge_base,
        head,
        rules,
    }
}

/// `autobahn-client review-tier`: print the tier of `base...head` as JSON.
/// Offline: it reads no tracker, so an earlier reject of the task is not
/// counted, and it ignores client.toml.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Print the review tier of the diff from the merge base of BASE and
    /// HEAD to HEAD, as JSON: tier, reasons and each file's class
    /// (docs/design.md, "Review tiers"). It reads no tracker, so an earlier
    /// reject of the task, which makes the review_tier tool return T2, is
    /// not counted.
    #[derive(Parser)]
    #[command(name = "autobahn-client review-tier")]
    struct Args {
        /// The commit the change started from.
        base: String,
        /// The commit to classify. Default HEAD.
        #[arg(default_value = "HEAD")]
        head: String,
        /// Repository directory. Default: the current directory.
        #[arg(long)]
        repo: Option<std::path::PathBuf>,
        /// Read the rules from this file instead of the rules file at the
        /// merge base: to classify past changes with today's rules.
        #[arg(long)]
        rules: Option<std::path::PathBuf>,
    }
    let argv = std::iter::once("review-tier".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    let dir = a.repo.unwrap_or_else(|| std::path::PathBuf::from("."));
    let run = async {
        let text = match &a.rules {
            Some(p) => Some((
                std::fs::read_to_string(p).with_context(|| format!("reading {}", p.display()))?,
                p.display().to_string(),
            )),
            None => None,
        };
        let given = text.as_ref().map(|(t, n)| (t.as_str(), n.as_str()));
        let (c, merge_base, head, rules) =
            review_tier_with(&dir, &a.base, &a.head, &[], given).await?;
        anyhow::Ok(serde_json::json!({
            "tier": c.tier,
            "reasons": c.reasons,
            "files": c.files,
            "merge_base": merge_base,
            "head": head,
            "rules": rules,
        }))
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("review-tier: {e}");
            return 1;
        }
    };
    match rt.block_on(run) {
        Ok(v) => {
            println!("{v}");
            0
        }
        Err(e) => {
            eprintln!("review-tier: {e:#}");
            1
        }
    }
}

/// The task's reject reviews, one line each, from `list_attempts` items.
pub fn rejections(attempts: &[autobahn_types::Attempt]) -> Vec<String> {
    let mut v = Vec::new();
    for a in attempts {
        for r in &a.reviews {
            if r.verdict == autobahn_types::Verdict::Reject {
                v.push(format!("attempt {} review {}", a.id, r.id));
            }
        }
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    fn f(path: &str, change: Change, lines: &[&str]) -> FileDiff {
        FileDiff {
            path: path.into(),
            change: Some(change),
            lines: lines.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn defaults() -> Rules {
        Rules::default().with_defaults()
    }

    /// The rules this repository commits.
    fn repo_rules() -> Rules {
        Rules::parse(include_str!("../../../.autobahn/review-tiers.toml"))
            .unwrap()
            .with_defaults()
    }

    #[test]
    fn globs() {
        assert!(glob_match("*.md", "docs/journal/x.md"));
        assert!(glob_match("docs/**", "docs/journal/x.md"));
        assert!(!glob_match("docs/**", "crates/docs.rs"));
        assert!(glob_match("**/tests/**", "crates/a/tests/fixtures/f.json"));
        assert!(glob_match(
            "**/migrations/**",
            "crates/s/migrations/0001.sql"
        ));
        assert!(glob_match("crates/a/src/git.rs", "crates/a/src/git.rs"));
        assert!(!glob_match(
            "crates/a/src/git.rs",
            "crates/a/src/git.rs.bak"
        ));
        assert!(glob_match("LICENSE*", "LICENSE-MIT"));
        assert!(glob_match("te?t_*.py", "test_x.py"));
        assert!(!glob_match("**/tests/**", "crates/a/src/tests.rs"));
    }

    #[test]
    fn docs_only_is_t1() {
        let c = classify(
            &defaults(),
            &[
                f("docs/design.md", Change::Modified, &["new text"]),
                f(
                    "README.md",
                    Change::Modified,
                    &["git push --force is refused"],
                ),
            ],
            &[],
        );
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
    }

    #[test]
    fn tests_only_is_t1() {
        let c = classify(
            &defaults(),
            &[
                f("crates/a/tests/x.rs", Change::Modified, &["assert!(ok);"]),
                f("crates/a/tests/fixtures/y.json", Change::Added, &["{}"]),
            ],
            &[],
        );
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
    }

    #[test]
    fn a_test_plus_src_is_t2() {
        let c = classify(
            &defaults(),
            &[
                f("crates/a/tests/x.rs", Change::Modified, &["assert!(ok);"]),
                f("crates/a/src/lib.rs", Change::Modified, &["let x = 1;"]),
            ],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
        assert!(
            c.reasons.iter().any(|r| r.contains("under src/")),
            "{:?}",
            c.reasons
        );
    }

    #[test]
    fn a_test_under_src_is_t2() {
        let c = classify(
            &defaults(),
            &[f("web/src/lib/a.test.ts", Change::Modified, &["x"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
    }

    #[test]
    fn other_files_are_t2() {
        let c = classify(
            &defaults(),
            &[f("scripts/x.sh", Change::Modified, &["echo"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
        let c = classify(&defaults(), &[], &[]);
        assert_eq!(c.tier, Tier::T2);
    }

    #[test]
    fn a_resubmission_after_a_rejection_is_t2() {
        let files = [f("docs/a.md", Change::Modified, &["x"])];
        assert_eq!(classify(&defaults(), &files, &[]).tier, Tier::T1);
        let c = classify(&defaults(), &files, &["attempt a1 review r1".into()]);
        assert_eq!(c.tier, Tier::T2);
        assert!(c.reasons[0].contains("rejected before"));
    }

    #[test]
    fn a_deleted_test_is_t2() {
        let c = classify(
            &defaults(),
            &[f("crates/a/tests/x.rs", Change::Deleted, &["fn t() {}"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
    }

    #[test]
    fn the_rules_file_changing_is_t2() {
        let c = classify(
            &defaults(),
            &[f(RULES_FILE, Change::Modified, &["full_paths = []"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
    }

    #[test]
    fn a_version_bump_and_lockfile_is_t0() {
        let c = classify(
            &defaults(),
            &[
                f(
                    "Cargo.toml",
                    Change::Modified,
                    &["version = \"0.1.25\"", "version = \"0.1.26\""],
                ),
                f("Cargo.lock", Change::Modified, &["version = \"0.1.26\""]),
                f("CHANGELOG.md", Change::Modified, &["## 0.1.26"]),
            ],
            &[],
        );
        assert_eq!(c.tier, Tier::T0, "{:?}", c.reasons);
        let c = classify(
            &defaults(),
            &[f("Cargo.toml", Change::Modified, &["serde = \"2\""])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
        let c = classify(
            &defaults(),
            &[f("CHANGELOG.md", Change::Modified, &["x"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T1, "a changelog alone is a doc change");
    }

    /// Every always-full path and identifier, in the defaults and in this
    /// repository's rules file, makes an otherwise-T1 diff T2, and removing
    /// that one entry makes it T1 again: no entry is shadowed by another or
    /// unreachable.
    #[test]
    fn every_always_full_entry_decides_the_tier() {
        let rules = repo_rules();
        assert!(rules.full_paths.len() > DEFAULT_FULL_PATHS.len());
        assert!(rules.full_identifiers.len() > DEFAULT_FULL_IDENTIFIERS.len());
        for id in &rules.full_identifiers {
            let files = [f(
                "crates/a/tests/x.rs",
                Change::Modified,
                &[&format!("call({id})")],
            )];
            let c = classify(&rules, &files, &[]);
            assert_eq!(c.tier, Tier::T2, "identifier {id:?}");
            let mut without = rules.clone();
            without.full_identifiers.retain(|x| x != id);
            // An entry that contains another entry is matched by both; drop
            // those too, then the remaining list must not match.
            without
                .full_identifiers
                .retain(|x| !id.contains(x.as_str()));
            assert_eq!(
                classify(&without, &files, &[]).tier,
                Tier::T1,
                "identifier {id:?} matched by another entry"
            );
        }
        for g in &rules.full_paths {
            let path = example_path(g);
            assert!(glob_match(g, &path), "{g} {path}");
            // A test-file path that only this entry makes T2: put it under
            // tests/ unless the glob pins the directory.
            let files = [f(&path, Change::Modified, &["x"])];
            let c = classify(&rules, &files, &[]);
            assert_eq!(c.tier, Tier::T2, "path {g:?} ({path})");
            assert!(
                c.reasons.iter().any(|r| r.contains(&format!("{g:?}"))),
                "path {g:?} ({path}): {:?}",
                c.reasons
            );
        }
    }

    /// A path a glob matches: `**` and `*` filled in.
    fn example_path(g: &str) -> String {
        let p = g.replace("**", "x/y").replace('*', "z").replace('?', "q");
        if g.contains('/') {
            p
        } else {
            format!("crates/a/tests/{p}")
        }
    }

    #[test]
    fn light_docs_false_makes_a_doc_t2() {
        let mut rules = defaults();
        let docs = [f("docs/a.md", Change::Modified, &["x"])];
        let mixed = [
            f("crates/a/tests/x.rs", Change::Modified, &["assert!(ok);"]),
            f("CHANGELOG.md", Change::Modified, &["x"]),
        ];
        let tests = [f(
            "crates/a/tests/x.rs",
            Change::Modified,
            &["assert!(ok);"],
        )];
        assert_eq!(classify(&rules, &docs, &[]).tier, Tier::T1);
        assert_eq!(classify(&rules, &mixed, &[]).tier, Tier::T1);
        rules.light_docs = Some(false);
        let c = classify(&rules, &docs, &[]);
        assert_eq!(c.tier, Tier::T2);
        assert!(c.reasons[0].contains("light_docs"), "{:?}", c.reasons);
        assert_eq!(classify(&rules, &mixed, &[]).tier, Tier::T2);
        assert_eq!(classify(&rules, &tests, &[]).tier, Tier::T1);
        assert_eq!(repo_rules().light_docs, Some(false));
    }

    #[test]
    fn identifiers_in_docs_do_not_count() {
        let mut rules = repo_rules();
        rules.light_docs = None;
        let c = classify(
            &rules,
            &[f(
                "docs/design.md",
                Change::Modified,
                &["take_task_lock and git push --force"],
            )],
            &[],
        );
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
    }

    #[test]
    fn the_repository_rules_parse_and_unknown_keys_are_refused() {
        repo_rules();
        assert!(Rules::parse("full_path = []").is_err());
        assert!(Rules::parse("full_paths = [\"\"]").is_err());
    }

    #[test]
    fn parses_git_output() {
        let ns = parse_name_status("M\0a.rs\0A\0b c.md\0D\0t/x.rs\0").unwrap();
        assert_eq!(
            ns,
            vec![
                (Change::Modified, "a.rs".into()),
                (Change::Added, "b c.md".into()),
                (Change::Deleted, "t/x.rs".into())
            ]
        );
        assert!(parse_name_status("R100\0a\0b\0").is_err());
        let patch = "diff --git a/a.rs b/a.rs\nindex 1..2 100644\n--- a/a.rs\n+++ b/a.rs\n@@ -1 +1 @@\n-old\n+new\n+--- not a header\ndiff --git a/t/x.rs b/t/x.rs\ndeleted file mode 100644\n--- a/t/x.rs\n+++ /dev/null\n@@ -1 +0,0 @@\n-gone\n";
        let p = parse_patch(patch);
        assert_eq!(p[0].0, "a.rs");
        assert_eq!(p[0].1, vec!["old", "new", "--- not a header"]);
        assert_eq!(p[1].0, "t/x.rs");
        assert_eq!(p[1].1, vec!["gone"]);
    }

    fn git(dir: &Path, args: &[&str]) -> String {
        let out = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@example.com")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@example.com")
            .output()
            .unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let p = dir.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }

    fn commit(dir: &Path) -> String {
        git(dir, &["add", "-A"]);
        git(dir, &["commit", "-q", "-m", "c"]);
        git(dir, &["rev-parse", "HEAD"])
    }

    /// The rules are read at the merge base: a head that removes an entry
    /// and uses it in the same change is still T2, and a base whose rules
    /// lack it gives T1.
    #[tokio::test]
    async fn rules_are_read_at_the_merge_base() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        write(d, RULES_FILE, "full_identifiers = ['frobnicate']\n");
        write(d, "crates/a/tests/x.rs", "fn t() {}\n");
        let base = commit(d);
        write(d, "crates/a/tests/x.rs", "fn t() { ok(); }\n");
        write(d, "docs/a.md", "text\n");
        let light = commit(d);
        let (c, mb, head, rules) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
        assert_eq!(
            (mb.as_str(), head.as_str()),
            (base.as_str(), light.as_str())
        );
        assert!(rules.contains(RULES_FILE), "{rules}");

        write(d, RULES_FILE, "\n");
        write(d, "crates/a/tests/x.rs", "fn t() { frobnicate(); }\n");
        commit(d);
        let (c, ..) = review_tier(d, &light, "HEAD", &[]).await.unwrap();
        assert_eq!(c.tier, Tier::T2);
        assert!(
            c.reasons.iter().any(|r| r.contains("\"frobnicate\"")),
            "{:?}",
            c.reasons
        );
        assert!(
            c.reasons.iter().any(|r| r.contains("changed")),
            "{:?}",
            c.reasons
        );

        // A base on a side branch: the diff is from the merge base, so
        // main's later src/ change is not counted.
        git(d, &["checkout", "-q", "-b", "side", &light]);
        write(d, "docs/b.md", "more\n");
        commit(d);
        git(d, &["checkout", "-q", "main"]);
        write(d, "crates/a/src/lib.rs", "pub fn f() {}\n");
        let main = commit(d);
        let (c, mb, ..) = review_tier(d, &main, "side", &[]).await.unwrap();
        assert_eq!(mb, light);
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
        assert!(review_tier(d, "-x", "HEAD", &[]).await.is_err());
    }

    #[test]
    fn the_setting_decides_the_tier_used() {
        use crate::config::ReviewConfig;
        let c = |tier| Classified {
            tier,
            reasons: vec![],
            files: vec![],
        };
        let off = ReviewConfig::default();
        let on = ReviewConfig {
            tiers: true,
            t1_model: Some("small".into()),
        };
        let r = result(c(Tier::T1), &off, "b".into(), "h".into(), "d".into());
        assert_eq!((r.tier, r.use_tier), (Tier::T1, Tier::T2));
        assert_eq!(r.prompt_template, "cs:review/t2");
        assert_eq!(r.model, None);
        let r = result(c(Tier::T1), &on, "b".into(), "h".into(), "d".into());
        assert_eq!(r.use_tier, Tier::T1);
        assert_eq!(r.prompt_template, "cs:review/t1");
        assert_eq!(r.model.as_deref(), Some("small"));
        let r = result(c(Tier::T0), &on, "b".into(), "h".into(), "d".into());
        assert_eq!(r.use_tier, Tier::T0);
        assert_eq!(r.prompt_template, "cs:review/t1");
        let r = result(c(Tier::T2), &on, "b".into(), "h".into(), "d".into());
        assert_eq!((r.use_tier, r.model), (Tier::T2, None));
    }

    #[test]
    fn rejections_are_listed() {
        let review = |id: &str, verdict: &str| {
            serde_json::json!({
                "id": id, "attempt": "a", "reviewer": "r", "agent": null,
                "verdict": verdict, "findings": [], "claims": [],
                "corrected_handoff": null, "corrected_by": null,
                "prompt_template": null, "prompt_template_version": null,
                "created_at": "2026-12-13T00:00:00Z"
            })
        };
        let attempt = |id: &str, reviews: Vec<serde_json::Value>| {
            serde_json::json!({
                "id": id, "task": "AB-1", "recorded_by": "w",
                "agent": {"agent": "claude-code"}, "worker": null,
                "outcome": "succeeded", "error": null, "base_commit": "b",
                "code": null, "handoff_id": null, "duration_ms": null,
                "prompt_template": null, "prompt_template_version": null,
                "content_stored": false, "content_notes": [],
                "created_at": "2026-12-13T00:00:00Z", "reviews": reviews
            })
        };
        let a: Vec<autobahn_types::Attempt> = serde_json::from_value(serde_json::json!([
            attempt("a1", vec![review("r1", "reject"), review("r2", "accept")]),
            attempt("a2", vec![review("r3", "accept")]),
            attempt("a3", vec![]),
        ]))
        .unwrap();
        assert_eq!(rejections(&a), vec!["attempt a1 review r1".to_string()]);
        assert!(rejections(&a[1..]).is_empty());
    }
}
