//! `review_tier`: how deep the review of a worker's attempt should be,
//! decided from the attempt's diff and the task's review history (AB-149).
//!
//! The rule is deterministic over the diff from `base` to `head`:
//!
//! - T2 (full, every `cs:review` mandate) whenever an always-full rule
//!   matches: `head` does not contain `base`, a changed path matches a
//!   `full_paths` glob, an added or removed line of a file that is not a doc
//!   contains a `full_identifiers` substring, the changed lines of a text
//!   file could not be read, a test file is deleted, the rules file itself
//!   changes, or an earlier attempt of the task has a `reject` review.
//! - Otherwise T0 (mechanical) when every changed file is a lockfile, a
//!   manifest whose only changed lines are `version` lines, or
//!   `CHANGELOG.md`, and at least one is a lockfile or manifest.
//! - Otherwise T1 (light) when every changed file is a doc or a test file
//!   and none is under a `src/` directory.
//! - Otherwise T2.
//!
//! The rules are the built-in defaults below plus the repository's
//! `.autobahn/review-tiers.toml`, read at `base`. A change that edits the
//! file is T2, and its edit does not apply to its own diff. A `base` older
//! than the rules file reads only the defaults, which can give a lower tier
//! than the file would (with this repository's `light_docs = false`, a doc
//! diff is T1 under the defaults); the caller must pass the commit the
//! attempt started from.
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
    /// The file is text and has changed lines, but they were not found in
    /// the patch: the identifier rule could not be applied to it.
    pub unreadable: bool,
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
/// ([`Rules::with_defaults`]). `rejected` is the reasons from the task's
/// review history that make the review full ([`rejections`]), if any.
pub fn classify(rules: &Rules, files: &[FileDiff], rejected: &[String]) -> Classified {
    let mut full = rejected.to_vec();
    let mut classes = Vec::new();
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
        if f.unreadable {
            full.push(format!("changed lines of {} could not be read", f.path));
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

/// Parse `git diff --numstat -z --no-renames` output: each path with its
/// count of added plus removed lines, or `None` for a binary file.
pub fn parse_numstat(out: &str) -> Result<Vec<(Option<usize>, String)>> {
    let mut v = Vec::new();
    for rec in out.split('\0').filter(|s| !s.is_empty()) {
        let mut it = rec.splitn(3, '\t');
        let (Some(a), Some(d), Some(path)) = (it.next(), it.next(), it.next()) else {
            bail!("git diff --numstat: unexpected record {rec:?}");
        };
        let n = match (a, d) {
            ("-", "-") => None,
            _ => Some(
                a.parse::<usize>()
                    .and_then(|a| d.parse::<usize>().map(|d| a + d))
                    .with_context(|| format!("git diff --numstat: bad counts in {rec:?}"))?,
            ),
        };
        v.push((n, path.to_string()));
    }
    Ok(v)
}

/// A path from a `---` or `+++` line: git appends a tab to a name with a
/// space in it and C-quotes a name with a special character.
fn header_path(p: &str) -> String {
    let p = p.strip_suffix('\t').unwrap_or(p);
    match p.strip_prefix('"').and_then(|q| q.strip_suffix('"')) {
        Some(q) => unquote(q),
        None => p.to_string(),
    }
}

/// Undo git's C-style quoting of a path (`quote_c_style` in git's quote.c).
fn unquote(q: &str) -> String {
    let b = q.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] != b'\\' || i + 1 == b.len() {
            out.push(b[i]);
            i += 1;
            continue;
        }
        let c = b[i + 1];
        i += 2;
        out.push(match c {
            b'a' => 0x07,
            b'b' => 0x08,
            b'f' => 0x0c,
            b'n' => b'\n',
            b'r' => b'\r',
            b't' => b'\t',
            b'v' => 0x0b,
            b'0'..=b'3'
                if b.len() >= i + 2 && b[i..i + 2].iter().all(|d| (b'0'..=b'7').contains(d)) =>
            {
                let v = (c - b'0') * 64 + (b[i] - b'0') * 8 + (b[i + 1] - b'0');
                i += 2;
                v
            }
            other => other,
        });
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The changed lines of each file in `git diff --no-renames --text
/// --src-prefix=a/ --dst-prefix=b/` output, keyed by the file's path on the
/// side that has it. Context lines are skipped.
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
                old = header_path(p).strip_prefix("a/").map(str::to_string);
                continue;
            }
            if let Some(p) = line.strip_prefix("+++ ") {
                let path = header_path(p)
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
    /// The commit `base` resolved to: the diff is from it to head.
    pub base: String,
    pub head: String,
    /// Where the repository's rules came from: the rules file at `base`, or
    /// the defaults alone.
    pub rules: String,
}

/// Classify the diff `base..head` in the repository at `dir`. `rejected`
/// lists the task's earlier reject reviews. Returns the classification, the
/// commits `base` and `head` resolved to, and where the rules came from.
pub async fn review_tier(
    dir: &Path,
    base: &str,
    head: &str,
    rejected: &[String],
) -> Result<(Classified, String, String, String)> {
    review_tier_with(dir, base, head, rejected, None).await
}

/// Options for every `git diff` here, so that the patch's paths match the
/// raw paths of `--name-status -z` whatever the user's configuration:
/// `diff.noprefix`, `diff.srcPrefix` and `diff.dstPrefix` are overridden by
/// the explicit prefixes, and external diff drivers and textconv are off.
/// `--text` prints the lines of a file git would treat as binary (a NUL
/// byte, or a `binary` or `-diff` attribute in a `.gitattributes` the
/// change itself adds), so the identifier rule still reads them.
const DIFF_OPTS: &[&str] = &[
    "--no-renames",
    "--text",
    "--no-color",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// [`review_tier`], with `rules` (the rules file's text and a name for it)
/// in place of the file at `base` when given.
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
    let resolve = |c: &str| format!("{c}^{{commit}}");
    let base_sha = repo
        .git(&["rev-parse", "--verify", &resolve(base)])
        .await
        .with_context(|| format!("base {base} is not a commit"))?;
    let head_sha = repo
        .git(&["rev-parse", "--verify", &resolve(head)])
        .await
        .with_context(|| format!("head {head} is not a commit"))?;
    let at_base = match rules {
        Some((text, name)) => Ok((text.to_string(), name.to_string())),
        None => repo
            .git(&["show", &format!("{base_sha}:{RULES_FILE}")])
            .await
            .map(|t| (t, format!("{RULES_FILE} at {base_sha}"))),
    };
    let (rules, source) = match at_base {
        Ok((text, name)) => (Rules::parse(&text)?, format!("{name} plus the defaults")),
        Err(_) => (Rules::default(), "the defaults".to_string()),
    };
    let rules = rules.with_defaults();
    // Both are commits, so a failure here means "not an ancestor".
    let contains = repo
        .git(&["merge-base", "--is-ancestor", &base_sha, &head_sha])
        .await
        .is_ok();
    if !contains {
        let mut reasons = rejected.to_vec();
        reasons.push(format!("head {head_sha} does not contain base {base_sha}"));
        let c = Classified {
            tier: Tier::T2,
            reasons,
            files: Vec::new(),
        };
        return Ok((c, base_sha, head_sha, source));
    }
    let range = format!("{base_sha}..{head_sha}");
    let diff = |extra: &'static [&'static str]| {
        // core.quotePath=false keeps non-ASCII names unquoted; `header_path`
        // also unquotes, so either alone keeps them readable.
        let mut args = vec!["-c", "core.quotePath=false", "diff"];
        args.extend_from_slice(DIFF_OPTS);
        args.extend_from_slice(extra);
        args.push(range.as_str());
        let repo = &repo;
        async move { repo.git(&args).await }
    };
    let names = parse_name_status(&diff(&["--name-status", "-z"]).await?)?;
    let counts = parse_numstat(&diff(&["--numstat", "-z"]).await?)?;
    // Default context, as `--numstat` counts with it: `--unified=0` can
    // align hunks differently and count other lines (998c81f's CHANGELOG).
    let patch = parse_patch(&diff(&[]).await?);
    let files = join(names, &counts, patch);
    Ok((
        classify(&rules, &files, rejected),
        base_sha,
        head_sha,
        source,
    ))
}

/// Pair each changed file from `--name-status` with its changed lines from
/// the patch. A text file whose line count from `--numstat` does not match
/// the lines found for it is marked `unreadable`, so a path the patch
/// parser could not match makes the diff T2 instead of hiding its lines.
pub fn join(
    names: Vec<(Change, String)>,
    counts: &[(Option<usize>, String)],
    mut lines: Vec<(String, Vec<String>)>,
) -> Vec<FileDiff> {
    names
        .into_iter()
        .map(|(change, path)| {
            let l = lines
                .iter_mut()
                .find(|(p, _)| *p == path)
                .map(|(_, l)| std::mem::take(l));
            // A text file with changed lines must have them all in the
            // patch; a binary file has none to read.
            let expected = counts
                .iter()
                .find(|(_, p)| *p == path)
                .map(|(n, _)| *n)
                .unwrap_or(Some(1));
            let unreadable = match (expected, &l) {
                (None, _) | (Some(0), None) => false,
                (Some(n), Some(l)) => l.len() != n,
                (Some(_), None) => true,
            };
            FileDiff {
                path,
                change: Some(change),
                lines: l.unwrap_or_default(),
                unreadable,
            }
        })
        .collect()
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
        let (c, base, head, rules) = review_tier(&dir, &a.base, head, &rejected).await?;
        Ok(result(c, cfg, base, head, rules))
    }
}

/// Apply the `[review]` setting to a classification.
pub fn result(
    c: Classified,
    cfg: &crate::config::ReviewConfig,
    base: String,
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
        base,
        head,
        rules,
    }
}

/// `autobahn-client review-tier`: print the tier of `base...head` as JSON.
/// Offline: it reads no tracker, so an earlier reject of the task is not
/// counted, and it ignores client.toml.
pub fn main(args: &[String]) -> i32 {
    use clap::Parser;
    /// Print the review tier of the diff from BASE to HEAD, as JSON: tier, reasons and each file's class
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
        /// Read the rules from this file instead of the rules file at BASE:
        /// to classify past changes with today's rules.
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
        let (c, base, head, rules) = review_tier_with(&dir, &a.base, &a.head, &[], given).await?;
        anyhow::Ok(serde_json::json!({
            "tier": c.tier,
            "reasons": c.reasons,
            "files": c.files,
            "base": base,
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

/// The most attempts the server's `list_attempts` returns, newest first
/// (`LIMIT 100` in autobahn-server's `service/training.rs`).
pub const LIST_ATTEMPTS_LIMIT: usize = 100;

/// The reasons the task's review history makes the review full, one line
/// each, from `list_attempts` items: each reject review, and, when the list
/// is as long as `list_attempts` returns, that an older reject cannot be
/// ruled out.
pub fn rejections(attempts: &[autobahn_types::Attempt]) -> Vec<String> {
    let mut v = Vec::new();
    for a in attempts {
        for r in &a.reviews {
            if r.verdict == autobahn_types::Verdict::Reject {
                v.push(format!(
                    "the task was rejected before: attempt {} review {}",
                    a.id, r.id
                ));
            }
        }
    }
    if attempts.len() >= LIST_ATTEMPTS_LIMIT {
        v.push(format!(
            "the task has at least {LIST_ATTEMPTS_LIMIT} attempts, the most list_attempts \
             returns, so a reject of an older attempt cannot be ruled out"
        ));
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
            unreadable: false,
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
        let c = classify(
            &defaults(),
            &files,
            &["the task was rejected before: attempt a1 review r1".into()],
        );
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

    /// Every always-full identifier, in the defaults and in this
    /// repository's rules file, makes an otherwise-T1 test diff T2, and
    /// removing that entry (and any entry it contains) makes it T1 again.
    /// Every always-full path entry is named in the reasons of a diff that
    /// touches a path it matches. Most path entries here name files under
    /// `src/` or files that are neither docs nor tests, which are T2 without
    /// the list; [`the_repository_rules_keep_their_required_entries`] checks
    /// the list itself.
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

    /// The entries this repository's rules file must keep: removing one of
    /// them from `.autobahn/review-tiers.toml` turns this test red.
    #[test]
    fn the_repository_rules_keep_their_required_entries() {
        let text = include_str!("../../../.autobahn/review-tiers.toml");
        let r = Rules::parse(text).unwrap();
        for p in [
            "crates/autobahn-client/src/git.rs",
            "crates/autobahn-client/src/complete.rs",
            "crates/autobahn-client/src/procs.rs",
            "crates/autobahn-client/src/gc.rs",
            "crates/autobahn-server/src/service/auth.rs",
            "crates/autobahn-server/migrations/**",
            ".rack-release.sh",
            ".rack-ci.toml",
        ] {
            assert!(r.full_paths.iter().any(|x| x == p), "full_paths lost {p}");
        }
        for id in [
            "push_no_verify",
            "push_with",
            "push_side_branch",
            "push_target",
            "\"push\"",
            "\"--delete\"",
            "\"-D\"",
            "remove_worktree",
            "remove_job_worktree",
            "remove_path",
            "try_lock",
            "lock_blocking",
            "take_task_lock",
            "task_lock",
            "slot_lock",
            "lock_gc",
            "create_token",
            "revoke_token",
            "hash_token",
            "resolve_token",
            "authenticate",
        ] {
            assert!(
                r.full_identifiers.iter().any(|x| x == id),
                "full_identifiers lost {id}"
            );
        }
        assert_eq!(r.light_docs, Some(false));
    }

    /// Only the rules-file rule can make this diff T2: the rules count
    /// `.autobahn/**` as docs, light docs are allowed and the changed line
    /// holds no identifier.
    #[test]
    fn the_rules_file_rule_alone_gives_t2() {
        let rules = Rules {
            doc_paths: vec![".autobahn/**".into()],
            ..Rules::default()
        }
        .with_defaults();
        let other = f(".autobahn/other.toml", Change::Modified, &["x = 1"]);
        assert_eq!(classify(&rules, &[other], &[]).tier, Tier::T1);
        let c = classify(
            &rules,
            &[f(RULES_FILE, Change::Modified, &["light_docs = true"])],
            &[],
        );
        assert_eq!(c.tier, Tier::T2);
        assert_eq!(c.reasons, vec![format!("{RULES_FILE} changed")]);
    }

    /// A file whose changed lines could not be read is T2 with that reason,
    /// and `join` marks a text file the patch has no entry for, or the wrong
    /// number of lines for, as unreadable.
    #[test]
    fn unreadable_lines_fail_closed() {
        let mut t = f("crates/a/tests/x.rs", Change::Modified, &[]);
        assert_eq!(classify(&defaults(), &[t.clone()], &[]).tier, Tier::T1);
        t.unreadable = true;
        let c = classify(&defaults(), &[t], &[]);
        assert_eq!(c.tier, Tier::T2);
        assert_eq!(
            c.reasons,
            vec!["changed lines of crates/a/tests/x.rs could not be read".to_string()]
        );

        let names = || {
            vec![
                (Change::Modified, "t/a.rs".to_string()),
                (Change::Modified, "t/b.rs".to_string()),
                (Change::Added, "t/c.bin".to_string()),
                (Change::Added, "t/empty.rs".to_string()),
            ]
        };
        let counts = vec![
            (Some(2), "t/a.rs".to_string()),
            (Some(1), "t/b.rs".to_string()),
            (None, "t/c.bin".to_string()),
            (Some(0), "t/empty.rs".to_string()),
        ];
        let patch = |b: &str| {
            vec![
                ("t/a.rs".to_string(), vec!["-x".into(), "+y".into()]),
                (b.to_string(), vec!["z".into()]),
            ]
        };
        let ok = join(names(), &counts, patch("t/b.rs"));
        assert!(ok.iter().all(|f| !f.unreadable), "{ok:?}");
        assert_eq!(ok[1].lines, vec!["z"]);
        let missing = join(names(), &counts, patch("\"t/b.rs\""));
        let flags: Vec<bool> = missing.iter().map(|f| f.unreadable).collect();
        assert_eq!(flags, vec![false, true, false, false]);
        let mut short = patch("t/b.rs");
        short[0].1.pop();
        let flags: Vec<bool> = join(names(), &counts, short)
            .iter()
            .map(|f| f.unreadable)
            .collect();
        assert_eq!(flags, vec![true, false, false, false]);
    }

    #[test]
    fn header_paths_are_unquoted() {
        assert_eq!(header_path("b/with space.rs\t"), "b/with space.rs");
        assert_eq!(header_path("\"b/caf\\303\\251.rs\""), "b/café.rs");
        assert_eq!(header_path("\"b/a\\\"q\\\\t\\tx\""), "b/a\"q\\t\tx");
        assert_eq!(header_path("b/plain.rs"), "b/plain.rs");
        let n = parse_numstat("1\t2\ta b.rs\0-\t-\tbin\0").unwrap();
        assert_eq!(n, vec![(Some(3), "a b.rs".into()), (None, "bin".into())]);
        assert!(parse_numstat("x\t1\ta\0").is_err());
    }

    /// Paths with a space or a non-ASCII character, and a repository with
    /// `diff.noprefix` or other diff prefixes, keep their changed lines: a
    /// test file adding `force_push();` is T2 for that identifier.
    #[tokio::test]
    async fn unusual_paths_keep_their_changed_lines() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        write(d, "README.md", "x\n");
        let base = commit(d);
        for name in ["crates/a/tests/with space.rs", "crates/a/tests/café.rs"] {
            write(d, name, "fn t() { force_push(); }\n");
        }
        commit(d);
        let check = |c: Classified, why: &str| {
            assert_eq!(c.tier, Tier::T2, "{why}: {:?}", c.reasons);
            for name in ["with space.rs", "café.rs"] {
                let want =
                    format!("a changed line of crates/a/tests/{name} contains \"force_push\"");
                assert!(c.reasons.contains(&want), "{why}: {:?}", c.reasons);
            }
            assert!(
                !c.reasons.iter().any(|r| r.contains("could not be read")),
                "{why}: {:?}",
                c.reasons
            );
        };
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        check(c, "plain");
        git(d, &["config", "diff.noprefix", "true"]);
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        check(c, "diff.noprefix");
        git(d, &["config", "--unset", "diff.noprefix"]);
        git(d, &["config", "diff.srcPrefix", "x/"]);
        git(d, &["config", "diff.dstPrefix", "y/"]);
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        check(c, "diff.srcPrefix and diff.dstPrefix");
        git(d, &["config", "core.quotePath", "true"]);
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        check(c, "core.quotePath");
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

    /// A file made binary by a `.gitattributes` the change adds, or by a NUL
    /// byte, still has its changed lines read: `force_push();` in it is T2.
    #[tokio::test]
    async fn binary_marked_files_keep_their_changed_lines() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        write(d, "README.md", "x\n");
        let base = commit(d);
        write(d, "crates/a/tests/.gitattributes", "*.rs binary\n");
        write(d, "crates/a/tests/a.rs", "fn t() { force_push(); }\n");
        write(
            d,
            "crates/a/tests/b.rs",
            "// \0\nfn t() { force_push(); }\n",
        );
        commit(d);
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        assert_eq!(c.tier, Tier::T2, "{:?}", c.reasons);
        for name in ["a.rs", "b.rs"] {
            let want = format!("a changed line of crates/a/tests/{name} contains \"force_push\"");
            assert!(c.reasons.contains(&want), "{:?}", c.reasons);
        }
    }

    /// The changelog of 998c81f (Version 0.1.9): `--numstat` counts 110
    /// changed lines, and a `--unified=0` patch aligns the hunks differently
    /// and finds 108. Read with default context, the counts agree and the
    /// change is not reported unreadable.
    #[tokio::test]
    async fn a_changelog_rewrite_is_read_whole() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        write(
            d,
            "CHANGELOG.md",
            include_str!("../tests/fixtures/review_tier/changelog-before.md"),
        );
        let base = commit(d);
        write(
            d,
            "CHANGELOG.md",
            include_str!("../tests/fixtures/review_tier/changelog-after.md"),
        );
        commit(d);
        let (c, ..) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        assert!(
            !c.reasons.iter().any(|r| r.contains("could not be read")),
            "{:?}",
            c.reasons
        );
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
    }

    /// The rules are read at base: a head that removes an entry and uses it
    /// in the same change is still T2, and a base whose rules lack it gives
    /// T1.
    #[tokio::test]
    async fn rules_are_read_at_base() {
        let t = tempfile::tempdir().unwrap();
        let d = t.path();
        git(d, &["init", "-q", "-b", "main"]);
        write(d, RULES_FILE, "full_identifiers = ['frobnicate']\n");
        write(d, "crates/a/tests/x.rs", "fn t() {}\n");
        let base = commit(d);
        write(d, "crates/a/tests/x.rs", "fn t() { ok(); }\n");
        write(d, "docs/a.md", "text\n");
        let light = commit(d);
        let (c, b, head, rules) = review_tier(d, &base, "HEAD", &[]).await.unwrap();
        assert_eq!(c.tier, Tier::T1, "{:?}", c.reasons);
        assert_eq!((b.as_str(), head.as_str()), (base.as_str(), light.as_str()));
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

        // A base that head does not contain: T2 whatever the diff, since a
        // diff from the merge base could be read with older, looser rules.
        git(d, &["checkout", "-q", "-b", "side", &light]);
        write(d, "docs/b.md", "more\n");
        commit(d);
        git(d, &["checkout", "-q", "main"]);
        write(d, "crates/a/src/lib.rs", "pub fn f() {}\n");
        let main = commit(d);
        let (c, b, ..) = review_tier(d, &main, "side", &[]).await.unwrap();
        assert_eq!(b, main);
        assert_eq!(c.tier, Tier::T2, "{:?}", c.reasons);
        assert!(
            c.reasons
                .iter()
                .any(|r| r.contains("does not contain base")),
            "{:?}",
            c.reasons
        );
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
        assert_eq!(
            rejections(&a),
            vec!["the task was rejected before: attempt a1 review r1".to_string()]
        );
        assert!(rejections(&a[1..]).is_empty());
        // A full page of accepted attempts: an older reject may be cut off.
        let full: Vec<autobahn_types::Attempt> =
            (0..LIST_ATTEMPTS_LIMIT).map(|_| a[1].clone()).collect();
        let r = rejections(&full);
        assert_eq!(r.len(), 1, "{r:?}");
        assert!(r[0].contains("cannot be ruled out"), "{r:?}");
        assert!(rejections(&full[1..]).is_empty());
    }
}
