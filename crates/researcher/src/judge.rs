//! Judge papers against research profiles with a language model served
//! over an OpenAI-compatible chat completions API (llama-server,
//! vLLM). One request per (paper, profile): the profile is the system
//! prompt and the paper's title and abstract the user message. The reply is
//! constrained by a JSON schema to, in order, one sentence on what the paper
//! builds and where its mechanism acts, the names of the profile's problems
//! and implementations it bears on, one sentence of reason, and a verdict
//! (`strong`, `weak` or `none`).
//!
//! Each verdict is stored with the model name and a hash of the request
//! template (system prompt, reply schema, user-message template and sampling
//! settings), so verdicts from different models, or from before and after a
//! profile edit, are kept side by side and a changed profile is judged again.

use crate::claims::{self, ClaimPrompt, ClaimsConn, Probe};
use crate::db::Db;
use crate::profile::Profile;
use crate::write::{Target, VerdictRow, Writer};
use anyhow::{Context, Result, bail};
use chrono::Utc;
use md5::{Digest, Md5};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::sleep;
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

/// A run stops after this many consecutive requests that fail (HTTP errors
/// after retries, or replies that do not parse).
const MAX_CONSECUTIVE_FAILURES: usize = 10;

/// The reply budget of a first request. Part of the request template, so
/// part of the prompt hash.
const MAX_TOKENS: u32 = 512;

/// The reply budget of the one in-run retry after a reply cut off at
/// [`MAX_TOKENS`]. Not part of the prompt hash: the budget bounds the
/// reply's length, not its content (temperature 0, schema-constrained), so
/// the retry's verdict is stored under the unchanged template hash.
const RETRY_MAX_TOKENS: u32 = 2048;

/// A run retries at most this many failed pairs (one request each), so a
/// systemic failure (the gateway down, every reply truncated) adds at most
/// this many requests before the consecutive-failure stop ends the run.
/// Policy: kept below [`MAX_CONSECUTIVE_FAILURES`] so an outage stays
/// bounded, and at the tolerated residue ([`FAILED_PAIRS_MAX`]) so a run
/// can retry every pair it could tolerate failing.
pub const RUN_RETRY_CAP: usize = 5;

/// A run exits 0 despite failed pairs when they number at most this many
/// and at most [`FAILED_SHARE_MAX`] of the pairs attempted. Policy: a
/// failed pair has no verdict, so a later run whose window includes the
/// paper tries it again; a handful of them is not worth failing a run of
/// thousands.
pub const FAILED_PAIRS_MAX: usize = 5;

/// See [`FAILED_PAIRS_MAX`]: the tolerated residue's largest share of the
/// pairs attempted, so a small run does not shrug off a failure rate a
/// large run would fail on.
pub const FAILED_SHARE_MAX: f64 = 0.001;

const INSTRUCTIONS: &str = "\
You screen arXiv papers for one engineering project, described below. Decide \
whether the paper could help with one of its open problems, or improves on, \
replaces or contradicts one of the techniques it has built.

Answer with these fields, in this order.
mechanism: one sentence: what the paper builds or \
measures, and the layer or component where its mechanism acts (for example \
the Linux TCP send path, NIC hardware, a GPU kernel, an LLM serving \
scheduler).
matches: the names of the problems or techniques it bears on; empty if none.
reason: one sentence.
verdict: \"strong\" if the paper addresses one of the listed problems or \
techniques directly; \"weak\" if it is in the same area and might be worth a \
look; \"none\" otherwise. Most papers are \"none\". A paper on a topic listed \
under \"would not help\" is \"none\".
";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Verdict {
    Strong,
    Weak,
    None,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Strong => "strong",
            Verdict::Weak => "weak",
            Verdict::None => "none",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "strong" => Some(Verdict::Strong),
            "weak" => Some(Verdict::Weak),
            "none" => Some(Verdict::None),
            _ => None,
        }
    }
}

/// The model's reply, as constrained by [`Prompt::schema`].
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judgement {
    pub mechanism: String,
    pub verdict: Verdict,
    pub matches: Vec<String>,
    pub reason: String,
}

/// The system prompt and reply schema for one profile.
#[derive(Debug, Clone)]
pub struct Prompt {
    pub profile: String,
    pub system: String,
    /// Names a reply may list in `matches`.
    pub names: Vec<String>,
    /// The profile's categories. Not in the request, so not in `hash`.
    pub categories: Vec<String>,
    /// First 16 hex digits of the MD5 of the request body without a model
    /// or paper: the system prompt, the reply schema, the user-message
    /// template and the sampling settings.
    pub hash: String,
}

impl Prompt {
    pub fn new(p: &Profile) -> Self {
        let line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut s = String::from(INSTRUCTIONS);
        s.push_str(&format!(
            "\nProject: {}\n\n{}\n\nOpen problems:\n",
            p.title,
            line(&p.summary)
        ));
        for pr in &p.problems {
            s.push_str(&format!("- {}: {}\n", pr.name, line(&pr.detail)));
        }
        s.push_str(
            "\nTechniques already built (a newer paper could improve on, replace or \
             contradict them):\n",
        );
        for im in &p.implementations {
            s.push_str(&format!("- {}: {}\n", im.name, line(&im.detail)));
        }
        if !p.exclude.is_empty() {
            s.push_str("\nTopics that look related but would not help:\n");
            for e in &p.exclude {
                s.push_str(&format!("- {e}\n"));
            }
        }
        if let Some(c) = &p.criteria {
            s.push_str(
                "\nRules for this project's verdicts, which take precedence over the \
                 general rules above:\n",
            );
            s.push_str(c.trim());
            s.push('\n');
        }
        let names: Vec<String> = p
            .problems
            .iter()
            .map(|x| x.name.clone())
            .chain(p.implementations.iter().map(|x| x.name.clone()))
            .collect();
        let mut prompt = Prompt {
            profile: p.name.clone(),
            system: s,
            names,
            categories: p.categories.clone(),
            hash: String::new(),
        };
        let template = serde_json::to_string(&prompt.request("", "", "")).expect("serializable");
        let digest = Md5::digest(template.as_bytes());
        prompt.hash = digest[..8].iter().map(|b| format!("{b:02x}")).collect();
        prompt
    }

    /// The JSON schema replies must follow.
    pub fn schema(&self) -> serde_json::Value {
        json!({
            "type": "object",
            "additionalProperties": false,
            // The model writes the fields in this order (llama-server
            // follows the order of `properties`): what the paper does and
            // where, then what it bears on and why, then the verdict.
            "required": ["mechanism", "matches", "reason", "verdict"],
            "properties": {
                "mechanism": {"type": "string"},
                "matches": {"type": "array", "items": {"type": "string", "enum": self.names}},
                "reason": {"type": "string"},
                "verdict": {"type": "string", "enum": ["strong", "weak", "none"]}
            }
        })
    }

    /// The chat completions request body for one paper.
    pub fn request(&self, model: &str, title: &str, abstract_: &str) -> serde_json::Value {
        self.request_with(model, title, abstract_, MAX_TOKENS)
    }

    /// [`Prompt::request`] with a reply budget other than [`MAX_TOKENS`]:
    /// the one in-run retry after a cutoff sends [`RETRY_MAX_TOKENS`].
    fn request_with(
        &self,
        model: &str,
        title: &str,
        abstract_: &str,
        max_tokens: u32,
    ) -> serde_json::Value {
        let line = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        json!({
            "model": model,
            "temperature": 0,
            "max_tokens": max_tokens,
            "messages": [
                {"role": "system", "content": self.system},
                {"role": "user", "content": format!("Title: {}\n\nAbstract: {}", line(title), line(abstract_))}
            ],
            "response_format": {
                "type": "json_schema",
                "json_schema": {"name": "verdict", "strict": true, "schema": self.schema()}
            },
            // Qwen chat templates: answer without a reasoning block.
            // llama-server and vLLM accept the key; a server
            // that rejects unknown request fields answers 400.
            "chat_template_kwargs": {"enable_thinking": false}
        })
    }
}

/// The error [`parse_reply`] returns for a reply cut off at the
/// `max_tokens` budget. A type of its own so the in-run retry can tell a
/// cutoff (retried with [`RETRY_MAX_TOKENS`]) from a reply that is wrong
/// at any length.
#[derive(Debug)]
struct Truncated;

impl std::fmt::Display for Truncated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the reply was cut off at max_tokens")
    }
}

impl std::error::Error for Truncated {}

/// Parse a chat completions response body into a judgement, checking that
/// every match is one of `names`.
pub fn parse_reply(body: &str, names: &[String]) -> Result<Judgement> {
    #[derive(Deserialize)]
    struct Resp {
        choices: Vec<Choice>,
    }
    #[derive(Deserialize)]
    struct Choice {
        message: Message,
        finish_reason: Option<String>,
    }
    #[derive(Deserialize)]
    struct Message {
        content: Option<String>,
    }
    let resp: Resp = serde_json::from_str(body).context("parsing the response body")?;
    let Some(choice) = resp.choices.into_iter().next() else {
        bail!("the response has no choices");
    };
    if choice.finish_reason.as_deref() == Some("length") {
        return Err(Truncated.into());
    }
    let content = choice.message.content.unwrap_or_default();
    let j: Judgement = serde_json::from_str(content.trim())
        .with_context(|| format!("parsing the reply {content:?}"))?;
    if let Some(bad) = j.matches.iter().find(|m| !names.contains(m)) {
        bail!("the reply names {bad:?}, which is not in the profile");
    }
    Ok(j)
}

/// An OpenAI-compatible chat completions endpoint.
pub struct Server {
    client: reqwest::blocking::Client,
    /// `<base>/chat/completions`, e.g. `http://127.0.0.1:8081/v1/chat/completions`.
    url: String,
    pub model: String,
    /// Sent as `Authorization: Bearer <token>` when set.
    token: Option<String>,
    max_retries: u32,
    retry_base: Duration,
}

impl Server {
    /// `base` is the API root, e.g. `http://127.0.0.1:8081/v1`.
    pub fn new(base: &str, model: &str) -> Result<Self> {
        let client = reqwest::blocking::Client::builder()
            .user_agent(concat!("researcher/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(600))
            .build()?;
        Ok(Self {
            client,
            url: format!("{}/chat/completions", base.trim_end_matches('/')),
            model: model.to_string(),
            token: None,
            max_retries: 4,
            retry_base: Duration::from_secs(5),
        })
    }

    /// Send `token` as a bearer token with every request, for an endpoint
    /// that requires one (the inference gateway). `None` sends none.
    pub fn with_token(mut self, token: Option<String>) -> Self {
        self.token = token;
        self
    }

    pub fn with_retry_base(mut self, retry_base: Duration) -> Self {
        self.retry_base = retry_base;
        self
    }

    /// API root URL without the `/chat/completions` suffix.
    pub fn base_url(&self) -> &str {
        self.url
            .strip_suffix("/chat/completions")
            .unwrap_or(&self.url)
    }

    /// Judge one paper with at most one more try within the run: a reply
    /// cut off at [`MAX_TOKENS`] is sent again with [`RETRY_MAX_TOKENS`],
    /// and a request that failed in transit, or kept answering 5xx or 429
    /// past its retries, is sent again unchanged. The retry is a single
    /// request, not a new series, so a pair that keeps failing does not
    /// hold its claim for a second series of waits. The retry draws on
    /// `budget`, shared by the run's workers (see
    /// [`RUN_RETRY_CAP`]).
    pub fn judge_pair(
        &self,
        prompt: &Prompt,
        title: &str,
        abstract_: &str,
        budget: &RetryBudget,
    ) -> Result<Judgement> {
        let first = match self.send(prompt, title, abstract_, MAX_TOKENS, self.max_retries) {
            Ok(j) => return Ok(j),
            Err(f) => f,
        };
        let Some(retry) = first.retry else {
            return Err(first.error);
        };
        if !budget.take() {
            return Err(first.error.context(format!(
                "not retried: the run's {RUN_RETRY_CAP} retries are used up"
            )));
        }
        let max_tokens = match retry {
            Retry::LargerBudget => RETRY_MAX_TOKENS,
            Retry::Resend => MAX_TOKENS,
        };
        warn!(
            error = format!("{:#}", first.error),
            max_tokens, "retrying the request once"
        );
        match self.send(prompt, title, abstract_, max_tokens, 1) {
            Ok(j) => Ok(j),
            Err(second) => Err(second.error.context("failed again on the retry")),
        }
    }

    /// One request series of at most `attempts` requests: network errors,
    /// 5xx and 429 are tried again until then; a 4xx or a reply that does
    /// not parse is an error at once. A failure says how [`Server::judge_pair`] may
    /// retry it.
    fn send(
        &self,
        prompt: &Prompt,
        title: &str,
        abstract_: &str,
        max_tokens: u32,
        attempts: u32,
    ) -> std::result::Result<Judgement, RequestFailure> {
        let fail = |error: anyhow::Error, retry| RequestFailure { error, retry };
        let body = prompt.request_with(&self.model, title, abstract_, max_tokens);
        let body = match serde_json::to_vec(&body) {
            Ok(b) => b,
            Err(e) => return Err(fail(e.into(), None)),
        };
        let mut last = String::new();
        for attempt in 1..=attempts {
            let mut req = self
                .client
                .post(&self.url)
                .header("content-type", "application/json")
                .body(body.clone());
            if let Some(token) = &self.token {
                req = req.bearer_auth(token);
            }
            match req.send() {
                Ok(resp) if resp.status().is_success() => {
                    let text = match resp.text() {
                        Ok(t) => t,
                        // The body was lost in transit: as retryable as a
                        // reset before the status line.
                        Err(e) => return Err(fail(e.into(), Some(Retry::Resend))),
                    };
                    return parse_reply(&text, &prompt.names).map_err(|e| {
                        let retry = (e.is::<Truncated>() && max_tokens < RETRY_MAX_TOKENS)
                            .then_some(Retry::LargerBudget);
                        fail(e, retry)
                    });
                }
                Ok(resp)
                    if resp.status().is_server_error()
                        || resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS =>
                {
                    last = format!("HTTP {} from {}", resp.status(), self.url);
                }
                Ok(resp) => {
                    let status = resp.status();
                    let mut text = resp.text().unwrap_or_default();
                    text.truncate(text.floor_char_boundary(300));
                    return Err(fail(
                        anyhow::anyhow!("HTTP {status} from {}: {text}", self.url),
                        None,
                    ));
                }
                Err(e) => last = e.to_string(),
            }
            if attempt < attempts {
                let wait = self.retry_base * attempt;
                warn!(attempt, error = %last, wait_secs = wait.as_secs(), "retrying");
                sleep(wait);
            }
        }
        Err(fail(
            anyhow::anyhow!(
                "giving up after {attempts} attempts; last error: {last}"
            ),
            Some(Retry::Resend),
        ))
    }
}

/// How [`Server::judge_pair`] may retry a failed request, if at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    /// The reply was cut off at [`MAX_TOKENS`]: send again with
    /// [`RETRY_MAX_TOKENS`].
    LargerBudget,
    /// The request failed in transit, or the server kept answering 5xx or
    /// 429: send again unchanged.
    Resend,
}

/// A failed request series and how it may be retried within the run.
struct RequestFailure {
    error: anyhow::Error,
    retry: Option<Retry>,
}

/// The failed pairs a run may still retry; shared by its workers. See
/// [`RUN_RETRY_CAP`].
#[derive(Debug)]
pub struct RetryBudget(std::sync::atomic::AtomicUsize);

impl RetryBudget {
    pub fn new(retries: usize) -> Self {
        Self(std::sync::atomic::AtomicUsize::new(retries))
    }

    /// Take one retry; false once the budget is used up.
    fn take(&self) -> bool {
        self.0
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
            .is_ok()
    }
}

/// Load the named profiles (every *.toml in `dir` if none are named) and
/// build their prompts. Fails if any profile does not pass `profile check`.
pub fn load_prompts(dir: &Path, names: &[String]) -> Result<Vec<Prompt>> {
    let files: Vec<PathBuf> = if names.is_empty() {
        toml_files(dir)?
    } else {
        let mut unique: Vec<&String> = Vec::new();
        for n in names {
            if !unique.contains(&n) {
                unique.push(n);
            }
        }
        unique
            .iter()
            .map(|n| dir.join(format!("{n}.toml")))
            .collect()
    };
    let mut prompts = Vec::new();
    for path in &files {
        let p = crate::profile::load(path).with_context(|| {
            format!(
                "loading profiles from {}; without --instance or --profiles, match commands \
                 read profiles/ in the current directory; name the profiles directory with \
                 --profiles or an instance's profiles key",
                dir.display()
            )
        })?;
        let errors = crate::profile::check(&p, path.file_stem().and_then(|s| s.to_str()));
        if !errors.is_empty() {
            bail!(
                "{} fails profile check: {}",
                path.display(),
                errors.join("; ")
            );
        }
        prompts.push(Prompt::new(&p));
    }
    if prompts.is_empty() {
        bail!("no profiles in {}", dir.display());
    }
    Ok(prompts)
}

/// The autobahn project key of each profile in `dir` that has one. Fails if
/// any profile does not pass `profile check`.
pub fn profile_projects(dir: &Path) -> Result<std::collections::BTreeMap<String, String>> {
    let mut out = std::collections::BTreeMap::new();
    for path in toml_files(dir)? {
        let p = crate::profile::load(&path)?;
        let errors = crate::profile::check(&p, path.file_stem().and_then(|s| s.to_str()));
        if !errors.is_empty() {
            bail!(
                "{} fails profile check: {}",
                path.display(),
                errors.join("; ")
            );
        }
        if let Some(key) = p.autobahn {
            out.insert(p.name, key);
        }
    }
    Ok(out)
}

/// Every *.toml in `dir`, sorted.
pub fn toml_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .with_context(|| {
            format!(
                "reading {}; without --instance or --profiles, profiles are read from \
                 profiles/ in the current directory; name the profiles directory with \
                 --profiles or an instance's profiles key",
                dir.display()
            )
        })?
        .filter_map(|e| e.ok().map(|e| e.path()))
        .filter(|p| p.extension().is_some_and(|x| x == "toml"))
        .collect();
    found.sort();
    Ok(found)
}

/// Which (paper, profile) pairs to judge.
#[derive(Debug, Clone)]
pub enum Scope {
    /// Papers first posted in [since, until). Each bound is a UTC date
    /// `YYYY-MM-DD` or a time in the stored form `YYYY-MM-DDTHH:MM:SSZ`;
    /// bounds are compared with `submitted` as text.
    Window { since: String, until: String },
    /// Exactly these pairs (from a labels file).
    Pairs(Vec<(String, String)>),
}

#[derive(Debug, Clone)]
pub struct JudgePlan {
    pub scope: Scope,
    pub jobs: usize,
    pub limit: Option<usize>,
    /// In a [`Scope::Window`], skip a pair whose paper is in none of the
    /// profile's categories, primary or cross-listed. [`Scope::Pairs`]
    /// judges the pairs it lists either way.
    pub profile_categories: bool,
    /// Where verdicts are written: directly, or through `serve`. Through
    /// `serve`, the run takes claims on its pairs when `serve` answers the
    /// start probe.
    pub writes: Target,
    /// The database whose `<db>.judge-lock` the run holds: shared with
    /// claims, exclusive without. `None` takes no lock, for a database in
    /// memory.
    pub lock: Option<PathBuf>,
    /// How long the run waits for `serve` and for pairs other judges hold.
    pub waits: ClaimWaits,
}

/// How long a judge waits for `serve` and for pairs another judge holds
/// (docs/design-serve-writes.md, "Judge claims"). [`ClaimWaits::default`]
/// is what `match judge` uses; tests shorten them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClaimWaits {
    /// How long the start probe retries a refused connect before the run
    /// counts it as no `serve`.
    pub probe_for: Duration,
    /// The run ends with an error once the pairs it waits for have not
    /// fallen in number for this long.
    pub claim_wait: Duration,
    /// How often the run goes back over the pairs it waits for, logs them
    /// and updates its `runs` row.
    pub recheck_every: Duration,
}

/// The start probe's window for a refused connect.
pub const PROBE_FOR: Duration = Duration::from_secs(60);
/// See [`ClaimWaits::claim_wait`].
pub const CLAIM_WAIT: Duration = Duration::from_secs(60 * 60);
/// See [`ClaimWaits::recheck_every`].
pub const RECHECK_EVERY: Duration = Duration::from_secs(60);

impl Default for ClaimWaits {
    fn default() -> Self {
        Self {
            probe_for: PROBE_FOR,
            claim_wait: CLAIM_WAIT,
            recheck_every: RECHECK_EVERY,
        }
    }
}

/// Most pairs in one slice: claims are taken and released a slice at a
/// time, so another judge waits at most one slice for a pair.
const SLICE_PAIRS: usize = crate::claims::MAX_PAIRS;

/// How long a verdict waits in the buffer before it is written, when
/// writing through `serve`.
const FLUSH_AFTER: Duration = Duration::from_secs(5);

/// Papers read from the database per round of a window: bounds memory to
/// one round's titles and abstracts whatever the window's size. Pairs
/// another judge holds are kept as well, until they are judged.
const CHUNK_PAPERS: usize = 500;

/// A pair whose request failed after its in-run retry, kept so the end of
/// the run can name every unjudged pair without scrolling the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedPair {
    pub paper_id: String,
    pub profile: String,
    pub error: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct JudgeReport {
    pub strong: usize,
    pub weak: usize,
    pub none: usize,
    pub failed: usize,
    /// One entry per failed pair, in the order the failures arrived.
    pub failed_pairs: Vec<FailedPair>,
    /// Pairs whose paper is not in the database or has no abstract.
    pub missing: usize,
    pub stopped: bool,
    /// The most recent failure, for the error a stopped run exits with.
    pub last_error: Option<String>,
    /// Verdicts `serve` wrote.
    pub via_serve: usize,
    /// Verdicts written on the judge's own connection.
    pub direct: usize,
    /// Verdict writes on the judge's own connection: one per verdict with
    /// direct writes, one per batch when a batch for `serve` goes directly.
    pub direct_writes: usize,
    /// Retries of writes through `serve`, verdicts and `runs` row both.
    pub retries: usize,
    /// Writes, verdicts and `runs` row both, that found no `serve`
    /// listening and went directly.
    pub no_serve: usize,
    /// The run took claims, and held the judge lock shared.
    pub claims: bool,
    /// Pairs another judge held when the run first reached them.
    pub deferred: usize,
    /// Pairs another judge still held when the run stopped waiting for
    /// them; not judged.
    pub held: usize,
    /// Slices judged without claims, because `serve` took none.
    pub without_claims: usize,
}

impl JudgeReport {
    /// Pairs the run sent at least one request for.
    pub fn attempted(&self) -> usize {
        self.strong + self.weak + self.none + self.failed
    }

    /// Pairs with a stored verdict.
    pub fn judged(&self) -> usize {
        self.strong + self.weak + self.none
    }

    /// Whether the failed pairs are a residue the run tolerates: at most
    /// [`FAILED_PAIRS_MAX`] of them and at most [`FAILED_SHARE_MAX`] of
    /// the pairs attempted. A run where every pair failed is never
    /// tolerated: its failures are all of `attempted`, far over the share.
    pub fn failures_tolerated(&self) -> bool {
        self.failed <= FAILED_PAIRS_MAX
            && self.failed as f64 <= FAILED_SHARE_MAX * self.attempted() as f64
    }

    /// The one-line summary `match judge` prints last on success (an error
    /// follows it on failure), so the daily log's tail says what happened:
    /// attempted, judged and failed counts.
    pub fn summary(&self) -> String {
        format!(
            "judge summary: {} attempted, {} judged ({} strong, {} weak, {} none), \
             {} failed, {} not in the database",
            self.attempted(),
            self.judged(),
            self.strong,
            self.weak,
            self.none,
            self.failed,
            self.missing
        )
    }

    /// The error `match judge` exits with, if any: a run stopped by failed
    /// requests, more failed requests than the run tolerates, or pairs
    /// another judge held.
    pub fn error(&self, url: &str) -> Option<String> {
        let mut errors = Vec::new();
        if self.stopped {
            errors.push(format!(
                "stopped after {MAX_CONSECUTIVE_FAILURES} consecutive failed requests to {url}; \
                 last error: {}",
                self.last_error.as_deref().unwrap_or_default()
            ));
        } else if !self.failures_tolerated() {
            errors.push(format!(
                "{} of {} requests failed, more than the tolerated residue \
                 ({FAILED_PAIRS_MAX} pairs and {}% of pairs attempted)",
                self.failed,
                self.attempted(),
                FAILED_SHARE_MAX * 100.0
            ));
        }
        if self.held > 0 {
            errors.push(format!(
                "{} pairs not judged: another judge run holds them",
                self.held
            ));
        }
        if errors.is_empty() {
            return None;
        }
        if !self.stopped {
            errors.push("run match judge again".into());
        }
        Some(errors.join("; "))
    }
}

#[derive(Debug, Clone)]
struct Job {
    paper_id: Arc<str>,
    prompt: usize,
    title: Arc<str>,
    abstract_: Arc<str>,
}

fn done(db: &Db, paper_id: &str, p: &Prompt, model: &str) -> Result<bool> {
    Ok(db.conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM judgements WHERE paper_id = ?1 AND profile = ?2
                        AND model = ?3 AND prompt = ?4)",
        params![paper_id, p.profile, model, p.hash],
        |r| r.get(0),
    )?)
}

type Paper = (Arc<str>, Arc<str>, Arc<str>);

/// A position in a window: the (submitted, id) of the last paper read.
type Position = (String, String);

/// The profile's categories as a JSON array, for `json_each` in a query.
fn categories_json(p: &Prompt) -> String {
    json!(p.categories).to_string()
}

/// Pairs among `papers` with no verdict from this model and prompt,
/// profile by profile, so consecutive requests share a system prompt the
/// server may have cached. With `profile_categories`, only pairs whose paper
/// is in one of the profile's categories.
fn pending(
    db: &Db,
    prompts: &[Prompt],
    model: &str,
    papers: &[Paper],
    profile_categories: bool,
) -> Result<Vec<Job>> {
    let mut listed = db.conn.prepare(
        "SELECT EXISTS (SELECT 1 FROM paper_categories WHERE paper_id = ?1
                        AND category IN (SELECT value FROM json_each(?2)))",
    )?;
    let mut jobs = Vec::new();
    for (i, p) in prompts.iter().enumerate() {
        let categories = categories_json(p);
        for (id, title, abstract_) in papers {
            if profile_categories
                && !listed.query_row(params![id, categories], |r| r.get::<_, bool>(0))?
            {
                continue;
            }
            if !done(db, id, p, model)? {
                jobs.push(Job {
                    paper_id: id.clone(),
                    prompt: i,
                    title: title.clone(),
                    abstract_: abstract_.clone(),
                });
            }
        }
    }
    Ok(jobs)
}

/// The next `CHUNK_PAPERS` papers of a window after `after` (submitted,
/// id), newest submissions first, and the position to continue from.
fn window_chunk(
    db: &Db,
    since: &str,
    until: &str,
    after: Option<&Position>,
) -> Result<(Vec<Paper>, Option<Position>)> {
    let mut stmt = db.conn.prepare(
        "SELECT id, submitted, title, abstract FROM papers
         WHERE deleted = 0 AND submitted >= ?1 AND submitted < ?2
           AND title IS NOT NULL AND abstract IS NOT NULL
           AND (?3 IS NULL OR (submitted, id) < (?3, ?4))
         ORDER BY submitted DESC, id DESC
         LIMIT ?5",
    )?;
    let (a_sub, a_id) = match after {
        Some((s, i)) => (Some(s.as_str()), Some(i.as_str())),
        None => (None, None),
    };
    let mut last = None;
    let mut papers = Vec::new();
    let rows = stmt.query_map(
        params![since, until, a_sub, a_id, CHUNK_PAPERS as i64],
        |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        },
    )?;
    for row in rows {
        let (id, submitted, title, abstract_) = row?;
        last = Some((submitted, id.clone()));
        papers.push((Arc::from(id), Arc::from(title), Arc::from(abstract_)));
    }
    Ok((papers, last))
}

/// The `judgements` row for one verdict, stamped now.
fn verdict_row(job: &Job, p: &Prompt, model: &str, j: &Judgement, secs: f64) -> Result<VerdictRow> {
    Ok(VerdictRow {
        paper_id: job.paper_id.to_string(),
        profile: p.profile.clone(),
        model: model.to_string(),
        prompt: p.hash.clone(),
        verdict: j.verdict.as_str().to_string(),
        matches: serde_json::to_string(&j.matches)?,
        reason: j.reason.clone(),
        mechanism: Some(j.mechanism.clone()),
        secs,
        judged_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    })
}

/// Judge every pair in `plan.scope` that has no verdict from this model and
/// prompt, `plan.jobs` requests at a time. A window is read
/// [`CHUNK_PAPERS`] papers at a time, newest submissions first.
pub fn run_judge(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    plan: &JudgePlan,
) -> Result<JudgeReport> {
    let mut report = JudgeReport::default();
    let (claims, _lock) = start_claims(plan, &server.model)?;
    report.claims = claims.is_some();
    let mut run = Run {
        id: None,
        consecutive: 0,
        done: 0,
        total: 0,
        started: Instant::now(),
        writer: Writer::new(plan.writes.clone()),
        buffer: Vec::new(),
        claims,
        claim_prompts: prompts
            .iter()
            .map(|p| ClaimPrompt {
                profile: p.profile.clone(),
                prompt: p.hash.clone(),
            })
            .collect(),
        deferred: Vec::new(),
        retry_budget: Arc::new(RetryBudget::new(RUN_RETRY_CAP)),
    };
    let mut left = plan.limit.unwrap_or(usize::MAX);
    let result = judge_scope(db, server, prompts, plan, &mut report, &mut run, &mut left);
    report.via_serve = run.writer.via_serve;
    report.direct = run.writer.direct;
    report.direct_writes = run.writer.direct_writes;
    report.retries = run.writer.retries();
    report.no_serve = run.writer.no_serve();
    report.without_claims = run.claims.as_ref().map_or(0, |c| c.without);
    result?;
    Ok(report)
}

/// Open the claims connection if the run writes through a `serve` that
/// takes claims, and take the judge lock: shared with claims, exclusive
/// without (docs/design-serve-writes.md, "No `serve` listening"). A lock
/// held in the other mode is an error.
fn start_claims(plan: &JudgePlan, model: &str) -> Result<(Option<ClaimsConn>, Option<File>)> {
    let claims = match &plan.writes {
        Target::Direct => None,
        Target::Serve(s) => {
            match claims::probe(&s.socket, model, &s.retry, plan.waits.probe_for)? {
                Probe::Claims(c) => Some(c),
                Probe::None(why) => {
                    info!(
                        reason = why,
                        "no claims from serve; judging with the judge lock held exclusive"
                    );
                    None
                }
            }
        }
    };
    let lock = match &plan.lock {
        None => None,
        Some(path) if claims.is_some() => Some(crate::mirror::lock_runs_shared(path, "judge")?),
        Some(path) => Some(crate::mirror::lock_runs(path, "judge")?),
    };
    Ok((claims, lock))
}

fn judge_scope(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    plan: &JudgePlan,
    report: &mut JudgeReport,
    run: &mut Run,
    left: &mut usize,
) -> Result<()> {
    match &plan.scope {
        Scope::Pairs(pairs) => {
            let mut jobs = Vec::new();
            for (id, profile) in pairs {
                let Some(i) = prompts.iter().position(|p| &p.profile == profile) else {
                    bail!("no profile named {profile:?}");
                };
                let row: Option<(Option<String>, Option<String>)> = db
                    .conn
                    .query_row(
                        "SELECT title, abstract FROM papers WHERE id = ?1 AND deleted = 0",
                        params![id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .ok();
                let Some((Some(title), Some(abstract_))) = row else {
                    report.missing += 1;
                    continue;
                };
                if !done(db, id, &prompts[i], &server.model)? {
                    jobs.push(Job {
                        paper_id: Arc::from(id.as_str()),
                        prompt: i,
                        title: Arc::from(title),
                        abstract_: Arc::from(abstract_),
                    });
                }
            }
            jobs.truncate(*left);
            run.total = jobs.len();
            let run_id = run
                .writer
                .run_start(db, run.total, server.base_url(), Utc::now())?;
            run.id = Some(run_id);
            info!(model = %server.model, profiles = prompts.len(), pairs = run.total, "judging");
            let res = judge_claimed(db, server, prompts, plan.jobs, jobs, report, run)
                .and_then(|_| judge_deferred(db, server, prompts, plan, report, run));
            if let Err(e) = res {
                let _ =
                    run.writer
                        .run_finish(db, run_id, run.done, run.total, "failed", Utc::now());
                return Err(e);
            }
            let status = judge_run_status(report);
            run.writer
                .run_finish(db, run_id, run.done, run.total, status, Utc::now())?;
        }
        Scope::Window { since, until } => {
            if plan.profile_categories {
                for (profile, category) in unused_categories(db, prompts)? {
                    warn!(
                        %profile,
                        %category,
                        "no paper in the database has this category of the profile"
                    );
                }
            }
            run.total = window_todo(
                db,
                since,
                until,
                prompts,
                &server.model,
                plan.profile_categories,
            )?
            .min(*left);
            let run_id = run
                .writer
                .run_start(db, run.total, server.base_url(), Utc::now())?;
            run.id = Some(run_id);
            info!(model = %server.model, profiles = prompts.len(), pairs = run.total, "judging");
            let res: Result<()> = (|| {
                let mut after: Option<Position> = None;
                let (counted, mut read) = (run.total, 0);
                while *left > 0 && !report.stopped {
                    let (papers, last) = window_chunk(db, since, until, after.as_ref())?;
                    if papers.is_empty() {
                        break;
                    }
                    let mut jobs =
                        pending(db, prompts, &server.model, &papers, plan.profile_categories)?;
                    jobs.truncate(*left);
                    *left -= jobs.len();
                    read += jobs.len();
                    judge_claimed(db, server, prompts, plan.jobs, jobs, report, run)?;
                    after = last;
                }
                // Pairs another judge finished before their chunk was read
                // were counted at the start and never reached this run.
                if !report.stopped {
                    run.total = (run.total + read).saturating_sub(counted);
                }
                judge_deferred(db, server, prompts, plan, report, run)
            })();
            if let Err(e) = res {
                let _ =
                    run.writer
                        .run_finish(db, run_id, run.done, run.total, "failed", Utc::now());
                return Err(e);
            }
            let status = judge_run_status(report);
            run.writer
                .run_finish(db, run_id, run.done, run.total, status, Utc::now())?;
        }
    }
    Ok(())
}

fn judge_run_status(report: &JudgeReport) -> &'static str {
    if report.stopped {
        "stopped"
    } else if !report.failures_tolerated() || report.held > 0 {
        "failed"
    } else {
        "ok"
    }
}

/// Judge `jobs` a slice of [`SLICE_PAIRS`] at a time. With claims, take the
/// slice's claims first, keep the pairs another judge holds in
/// `run.deferred`, drop granted pairs judged since `jobs` was read, judge
/// the rest, and release the slice once its verdicts are written
/// (docs/design-serve-writes.md, "Slices"). With claims, returns the jobs of
/// the slices a stop left untried; jobs not sent from the slice it stopped in
/// are in no count.
fn judge_claimed(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    workers: usize,
    jobs: Vec<Job>,
    report: &mut JudgeReport,
    run: &mut Run,
) -> Result<Vec<Job>> {
    if run.claims.is_none() {
        run_jobs(db, server, prompts, workers, jobs, report, run)?;
        return Ok(Vec::new());
    }
    let mut jobs = jobs.into_iter().peekable();
    while jobs.peek().is_some() && !report.stopped {
        let slice: Vec<Job> = jobs.by_ref().take(SLICE_PAIRS).collect();
        let pairs: Vec<(&str, usize)> = slice.iter().map(|j| (&*j.paper_id, j.prompt)).collect();
        let claims = run.claims.as_mut().expect("checked above");
        let taken = claims.take(&run.claim_prompts, &pairs);
        let mut granted = vec![true; slice.len()];
        if let Some(t) = &taken {
            for &i in &t.held {
                granted[i] = false;
            }
        }
        let mut todo = Vec::new();
        for (job, granted) in slice.iter().zip(&granted) {
            if !granted {
                run.deferred.push(job.clone());
            } else if done(db, &job.paper_id, &prompts[job.prompt], &server.model)? {
                // Another judge wrote it, and released it, after `jobs`
                // was read.
                run.total = run.total.saturating_sub(1);
            } else {
                todo.push(job.clone());
            }
        }
        let judged = run_jobs(db, server, prompts, workers, todo, report, run);
        if taken.is_some() {
            let mine: Vec<(&str, usize)> = pairs
                .iter()
                .zip(&granted)
                .filter(|(_, g)| **g)
                .map(|(p, _)| *p)
                .collect();
            let claims = run.claims.as_mut().expect("checked above");
            claims.release(&run.claim_prompts, &mine);
        }
        judged?;
    }
    Ok(jobs.collect())
}

/// Go back over the pairs another judge held, until each is judged here or
/// by another judge (docs/design-serve-writes.md, "Pairs another judge
/// holds"): at most once each `recheck_every`, drop those now judged and
/// take claims for the rest. Stop waiting when their number has not fallen
/// for `claim_wait`, or at once after a stop; those left count as `held`.
fn judge_deferred(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    plan: &JudgePlan,
    report: &mut JudgeReport,
    run: &mut Run,
) -> Result<()> {
    report.deferred = run.deferred.len();
    let mut count = run.deferred.len();
    let mut fell = Instant::now();
    while !run.deferred.is_empty() && !report.stopped {
        let mut left = Vec::new();
        for job in std::mem::take(&mut run.deferred) {
            if done(db, &job.paper_id, &prompts[job.prompt], &server.model)? {
                run.total = run.total.saturating_sub(1);
            } else {
                left.push(job);
            }
        }
        let untried = judge_claimed(db, server, prompts, plan.jobs, left, report, run)?;
        run.deferred.extend(untried);
        let n = run.deferred.len();
        if n == 0 || report.stopped {
            break;
        }
        if n < count {
            count = n;
            fell = Instant::now();
        }
        let waited = fell.elapsed();
        if waited >= plan.waits.claim_wait {
            warn!(
                pairs = n,
                waited_secs = waited.as_secs(),
                "giving up on pairs another judge run holds"
            );
            break;
        }
        info!(pairs = n, "waiting for pairs another judge run holds");
        // Keeps the row's `updated_at` fresh, so the runs page does not show
        // a waiting run abandoned.
        if let Some(id) = run.id
            && let Err(e) = run.writer.run_progress(db, id, run.done, Utc::now())
        {
            warn!(error = format!("{e:#}"), "updating the run's progress");
        }
        sleep(
            plan.waits
                .recheck_every
                .min(plan.waits.claim_wait.saturating_sub(waited)),
        );
    }
    report.held = run.deferred.len();
    Ok(())
}

/// The (profile, category) pairs whose category no paper in the database has:
/// a misspelled one, or one the instance does not fetch. Names are compared
/// exactly, as [`pending`] does.
fn unused_categories(db: &Db, prompts: &[Prompt]) -> Result<Vec<(String, String)>> {
    let mut used = db
        .conn
        .prepare("SELECT EXISTS (SELECT 1 FROM paper_categories WHERE category = ?1)")?;
    let mut unused = Vec::new();
    for p in prompts {
        for c in &p.categories {
            if !used.query_row(params![c], |r| r.get::<_, bool>(0))? {
                unused.push((p.profile.clone(), c.clone()));
            }
        }
    }
    Ok(unused)
}

/// Pairs in [since, until) with no verdict from this model and prompt. With
/// `profile_categories`, only those [`pending`] keeps.
fn window_todo(
    db: &Db,
    since: &str,
    until: &str,
    prompts: &[Prompt],
    model: &str,
    profile_categories: bool,
) -> Result<usize> {
    let mut stmt = db.conn.prepare(
        "SELECT count(*) FROM papers p
         WHERE p.deleted = 0 AND p.submitted >= ?1 AND p.submitted < ?2
           AND p.title IS NOT NULL AND p.abstract IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM judgements j WHERE j.paper_id = p.id
                           AND j.profile = ?3 AND j.model = ?4 AND j.prompt = ?5)
           AND (NOT ?6 OR EXISTS (SELECT 1 FROM paper_categories c
                                  WHERE c.paper_id = p.id AND c.category IN
                                        (SELECT value FROM json_each(?7))))",
    )?;
    let mut total = 0;
    for p in prompts {
        let n: i64 = stmt.query_row(
            params![
                since,
                until,
                p.profile,
                model,
                p.hash,
                profile_categories,
                categories_json(p)
            ],
            |r| r.get(0),
        )?;
        total += n as usize;
    }
    Ok(total)
}

/// `secs` as `1h05m`, or `7m` under an hour.
fn hours_minutes(secs: f64) -> String {
    let m = (secs / 60.0).round() as u64;
    if m >= 60 {
        format!("{}h{:02}m", m / 60, m % 60)
    } else {
        format!("{m}m")
    }
}

/// State carried across the rounds of one run.
struct Run {
    id: Option<i64>,
    consecutive: usize,
    done: usize,
    /// Pairs the run expects to judge, counted when it starts.
    total: usize,
    started: Instant,
    /// Where verdicts are written.
    writer: Writer,
    /// Verdicts received and not yet written.
    buffer: Vec<VerdictRow>,
    /// The claims connection, when `serve` takes claims.
    claims: Option<ClaimsConn>,
    /// Every prompt, as `claims.*` names them.
    claim_prompts: Vec<ClaimPrompt>,
    /// Pairs another judge held when this run reached them.
    deferred: Vec<Job>,
    /// The failed pairs the run may still retry (see [`RUN_RETRY_CAP`]).
    /// In an `Arc` so the workers can hold it while the receive loop
    /// borrows the rest of the run mutably.
    retry_budget: Arc<RetryBudget>,
}

fn run_jobs(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    workers: usize,
    jobs: Vec<Job>,
    report: &mut JudgeReport,
    run: &mut Run,
) -> Result<()> {
    if jobs.is_empty() {
        return Ok(());
    }
    let received = receive(db, server, prompts, workers, jobs, report, run);
    // Write what was received on every exit, a stop or an error included;
    // but not again a buffer whose write just used up its retries, since
    // `serve` is stalled and the run is ending. Those verdicts are judged
    // again next run.
    let flushed = if run.writer.retries_used_up() {
        Ok(())
    } else {
        run.writer.write(db, &run.buffer)
    };
    run.buffer.clear();
    received.and(flushed)
}

/// Judge `jobs` on `workers` threads and buffer each verdict in
/// `run.buffer`, writing the buffer through `run.writer` when it is full or
/// its oldest row is [`FLUSH_AFTER`] old. Rows still in the buffer on
/// return are the caller's to write.
fn receive(
    db: &mut Db,
    server: &Server,
    prompts: &[Prompt],
    workers: usize,
    jobs: Vec<Job>,
    report: &mut JudgeReport,
    run: &mut Run,
) -> Result<()> {
    let mut oldest: Option<Instant> = None;
    let queue = Mutex::new(jobs.into_iter());
    let stop = AtomicBool::new(false);
    let budget = run.retry_budget.clone();
    // Bounded, so after a stop at most `workers` finished results wait here
    // beyond the one each worker holds.
    let (tx, rx) = mpsc::sync_channel::<(Job, f64, Result<Judgement>)>(workers.max(1));
    std::thread::scope(|scope| -> Result<()> {
        for _ in 0..workers.max(1) {
            let tx = tx.clone();
            let (queue, stop, budget) = (&queue, &stop, &budget);
            scope.spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let Some(job) = queue.lock().unwrap().next() else {
                        break;
                    };
                    let t = Instant::now();
                    let result =
                        server.judge_pair(&prompts[job.prompt], &job.title, &job.abstract_, budget);
                    if tx.send((job, t.elapsed().as_secs_f64(), result)).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Moved in, so an early return drops it: a worker blocked sending
        // to the bounded channel then gets an error and ends, and the
        // scope can end.
        let rx = rx;
        let stop_on_error = |e: anyhow::Error| {
            stop.store(true, Ordering::Relaxed);
            e
        };
        loop {
            let received = match oldest {
                Some(t) => {
                    rx.recv_timeout((t + FLUSH_AFTER).saturating_duration_since(Instant::now()))
                }
                None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            let (job, secs, result) = match received {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    run.writer.write(db, &run.buffer).map_err(stop_on_error)?;
                    run.buffer.clear();
                    oldest = None;
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            run.done += 1;
            let p = &prompts[job.prompt];
            match result {
                Ok(j) => {
                    run.consecutive = 0;
                    match j.verdict {
                        Verdict::Strong => report.strong += 1,
                        Verdict::Weak => report.weak += 1,
                        Verdict::None => report.none += 1,
                    }
                    if j.verdict != Verdict::None {
                        info!(paper = %job.paper_id, profile = %p.profile, verdict = j.verdict.as_str(),
                              reason = %j.reason, "match");
                    } else {
                        debug!(paper = %job.paper_id, profile = %p.profile, "none");
                    }
                    let row =
                        verdict_row(&job, p, &server.model, &j, secs).map_err(stop_on_error)?;
                    run.buffer.push(row);
                    oldest.get_or_insert_with(Instant::now);
                    if run.buffer.len() >= run.writer.batch_rows() {
                        run.writer.write(db, &run.buffer).map_err(stop_on_error)?;
                        run.buffer.clear();
                        oldest = None;
                    }
                }
                Err(e) => {
                    let error = format!("{e:#}");
                    report.failed += 1;
                    run.consecutive += 1;
                    warn!(paper = %job.paper_id, profile = %p.profile, error = %error,
                          "judging failed");
                    report.failed_pairs.push(FailedPair {
                        paper_id: job.paper_id.to_string(),
                        profile: p.profile.clone(),
                        error: error.clone(),
                    });
                    report.last_error = Some(error);
                    if run.consecutive >= MAX_CONSECUTIVE_FAILURES && !report.stopped {
                        warn!(
                            consecutive = run.consecutive,
                            "stopping after consecutive failures"
                        );
                        report.stopped = true;
                        stop.store(true, Ordering::Relaxed);
                    }
                }
            }
            if run.done.is_multiple_of(100) {
                // A failed update is a warning: the next one, 100 pairs
                // later, carries the count.
                if let Some(id) = run.id
                    && let Err(e) = run.writer.run_progress(db, id, run.done, Utc::now())
                {
                    warn!(error = format!("{e:#}"), "updating the run's progress");
                }
                let per_s = run.done as f64 / run.started.elapsed().as_secs_f64();
                let left = run.total.saturating_sub(run.done);
                info!(
                    done = run.done,
                    total = run.total,
                    per_s = format!("{per_s:.2}"),
                    left = hours_minutes(left as f64 / per_s),
                    "progress"
                );
            }
        }
        Ok(())
    })
}

/// A hand label: whether a paper would help a profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub paper_id: String,
    pub profile: String,
    pub relevant: bool,
}

/// Parse a labels file: one `<paper id> <profile> <yes|no>` per line,
/// separated by whitespace; `#` starts a comment. A (paper, profile) pair
/// may appear once.
pub fn parse_labels(text: &str) -> Result<Vec<Label>> {
    let mut out: Vec<Label> = Vec::new();
    let mut seen = std::collections::HashMap::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        let relevant = match f.as_slice() {
            [_, _, "yes"] => true,
            [_, _, "no"] => false,
            _ => bail!(
                "line {}: expected `<paper id> <profile> <yes|no>`: {raw:?}",
                n + 1
            ),
        };
        if let Some(first) = seen.insert((f[0], f[1]), n + 1) {
            bail!(
                "line {}: {} {} is already labelled on line {first}",
                n + 1,
                f[0],
                f[1]
            );
        }
        out.push(Label {
            paper_id: f[0].to_string(),
            profile: f[1].to_string(),
            relevant,
        });
    }
    Ok(out)
}

/// The labels as a file [`parse_labels`] reads back: one
/// `<paper id> <profile> <yes|no>` line each, after a comment line naming the
/// format. Kept next to the parser so the two cannot drift apart.
pub fn render_labels(labels: &[Label]) -> String {
    let mut out = String::from("# <paper id> <profile> <yes|no>\n");
    for l in labels {
        out.push_str(&format!(
            "{} {} {}\n",
            l.paper_id,
            l.profile,
            if l.relevant { "yes" } else { "no" }
        ));
    }
    out
}

/// Verdicts against hand labels, for one model and the current prompts.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct EvalReport {
    /// Labelled relevant, by verdict.
    pub relevant: [usize; 3],
    /// Labelled not relevant, by verdict.
    pub irrelevant: [usize; 3],
    /// Labels with no verdict from this model and prompt.
    pub unjudged: usize,
    /// Labelled relevant but judged `none`: (paper, profile).
    pub missed: Vec<(String, String)>,
    /// Labelled not relevant but judged `strong`: (paper, profile).
    pub false_strong: Vec<(String, String)>,
}

fn verdict_index(v: Verdict) -> usize {
    match v {
        Verdict::Strong => 0,
        Verdict::Weak => 1,
        Verdict::None => 2,
    }
}

pub fn evaluate(db: &Db, prompts: &[Prompt], model: &str, labels: &[Label]) -> Result<EvalReport> {
    let mut r = EvalReport::default();
    for l in labels {
        let Some(p) = prompts.iter().find(|p| p.profile == l.profile) else {
            bail!("no profile named {:?}", l.profile);
        };
        let v: Option<String> = db
            .conn
            .query_row(
                "SELECT verdict FROM judgements WHERE paper_id = ?1 AND profile = ?2
                 AND model = ?3 AND prompt = ?4",
                params![l.paper_id, l.profile, model, p.hash],
                |row| row.get(0),
            )
            .ok();
        let Some(v) = v.as_deref().and_then(Verdict::parse) else {
            r.unjudged += 1;
            continue;
        };
        let pair = (l.paper_id.clone(), l.profile.clone());
        if l.relevant {
            r.relevant[verdict_index(v)] += 1;
            if v == Verdict::None {
                r.missed.push(pair);
            }
        } else {
            r.irrelevant[verdict_index(v)] += 1;
            if v == Verdict::Strong {
                r.false_strong.push(pair);
            }
        }
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    /// Store one verdict directly, as the judge does with `--writes direct`.
    fn record(db: &Db, job: &Job, p: &Prompt, model: &str, j: &Judgement, secs: f64) -> Result<()> {
        crate::write::upsert(&db.conn, &[verdict_row(job, p, model, j, secs)?])
    }

    fn netstack() -> Profile {
        crate::profile::load(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("profiles/examples/netstack.toml"),
        )
        .unwrap()
    }

    /// A chat completions response whose message content is `content`.
    fn completion(content: &str, finish: &str) -> String {
        json!({"choices": [{"message": {"role": "assistant", "content": content},
                            "finish_reason": finish}]})
        .to_string()
    }

    /// A fake chat server. `reply` maps the request body to (status, body).
    /// Returns the base URL and a request counter.
    fn serve(
        reply: impl Fn(&serde_json::Value) -> (u16, String) + Send + 'static,
    ) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let count2 = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                count2.fetch_add(1, Ordering::SeqCst);
                let req: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let (status, body) = reply(&req);
                let head = format!(
                    "HTTP/1.1 {status} X\r\ncontent-length: {}\r\ncontent-type: application/json\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body.as_bytes());
            }
        });
        (format!("http://{addr}/v1"), count)
    }

    /// The paper title in a request.
    fn title_of(req: &serde_json::Value) -> String {
        let user = req["messages"][1]["content"].as_str().unwrap();
        user.lines()
            .next()
            .unwrap()
            .trim_start_matches("Title: ")
            .to_string()
    }

    /// Papers posted one minute apart from 2026-11-10 00:00 UTC, in order.
    fn db_with_papers(titles: &[(&str, &str)]) -> Db {
        let db = Db::open_in_memory().unwrap();
        let base = chrono::DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z").unwrap();
        for (i, (id, title)) in titles.iter().enumerate() {
            let at = (base + chrono::Duration::minutes(i as i64))
                .to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                     VALUES (?1, 'x', ?2, ?3, 'An abstract.', 'x')",
                    params![id, at, title],
                )
                .unwrap();
        }
        db
    }

    /// A reply with this verdict and no matches.
    fn verdict(v: &str) -> (u16, String) {
        (
            200,
            completion(
                &format!(r#"{{"mechanism":"m","verdict":"{v}","matches":[],"reason":"r"}}"#),
                "stop",
            ),
        )
    }

    /// A profile written in the test, so its prompt hash depends only on
    /// this code.
    fn fixed_profile() -> Profile {
        toml::from_str(
            r#"
name = "fixed"
title = "A fixed profile"
sources = ["x"]
summary = "A summary."
categories = ["cs.OS"]
exclude = ["An excluded topic"]
[[problems]]
name = "Problem one"
detail = "Problem detail."
keywords = ["k"]
[[implementations]]
name = "Implementation one"
detail = "Implementation detail."
keywords = ["k"]
"#,
        )
        .unwrap()
    }

    /// The request head of one call to `server`, from a listener that
    /// answers with a `none` verdict.
    fn request_head(server: impl FnOnce(&str) -> Server) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let head = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let (mut head, mut len) = (String::new(), 0);
            loop {
                let mut h = String::new();
                reader.read_line(&mut h).unwrap();
                if h == "\r\n" || h.is_empty() {
                    break;
                }
                if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
                head.push_str(&h);
            }
            reader.read_exact(&mut vec![0; len]).unwrap();
            let body = verdict("none").1;
            let reply = format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(reply.as_bytes()).unwrap();
            head
        });
        let prompt = Prompt::new(&fixed_profile());
        server(&base)
            .judge_pair(&prompt, "T", "A", &RetryBudget::new(0))
            .unwrap();
        head.join().unwrap()
    }

    #[test]
    fn sends_the_token_only_when_set() {
        let with = request_head(|b| server(b).with_token(Some("s3cret".into())));
        assert!(
            with.to_ascii_lowercase()
                .contains("authorization: bearer s3cret\r\n"),
            "{with}"
        );
        let without = request_head(|b| server(b).with_token(None));
        assert!(
            !without.to_ascii_lowercase().contains("authorization"),
            "{without}"
        );
    }

    fn server(base: &str) -> Server {
        Server::new(base, "test-model")
            .unwrap()
            .with_retry_base(Duration::from_millis(1))
    }

    fn window() -> JudgePlan {
        JudgePlan {
            scope: Scope::Window {
                since: "2026-11-01".into(),
                until: "2026-12-01".into(),
            },
            jobs: 2,
            limit: None,
            profile_categories: false,
            writes: crate::write::Target::Direct,
            lock: None,
            waits: ClaimWaits::default(),
        }
    }

    #[test]
    fn prompt_lists_the_profile_and_restricts_matches_to_its_names() {
        let p = netstack();
        let prompt = Prompt::new(&p);
        assert!(prompt.system.starts_with("You screen arXiv papers"));
        for pr in &p.problems {
            assert!(
                prompt.system.contains(&format!("- {}: ", pr.name)),
                "{}",
                pr.name
            );
        }
        for e in &p.exclude {
            assert!(prompt.system.contains(e));
        }
        assert_eq!(
            prompt.names.len(),
            p.problems.len() + p.implementations.len()
        );
        let schema = prompt.schema();
        assert_eq!(
            schema["properties"]["matches"]["items"]["enum"]
                .as_array()
                .unwrap()
                .len(),
            prompt.names.len()
        );
        for im in &p.implementations {
            assert!(
                prompt.system.contains(&format!("- {}: ", im.name)),
                "{}",
                im.name
            );
        }
        let req = prompt.request("m", "A  title\n", "An\nabstract");
        assert_eq!(req["model"], "m");
        assert_eq!(req["response_format"]["type"], "json_schema");
        assert_eq!(req["response_format"]["json_schema"]["schema"], schema);
        assert_eq!(
            req["messages"][1]["content"],
            "Title: A title\n\nAbstract: An abstract"
        );
        assert_eq!(req["messages"][0]["content"], prompt.system.as_str());
        assert_eq!(req["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn hours_minutes_rounds_to_the_minute() {
        assert_eq!(hours_minutes(29.0), "0m");
        assert_eq!(hours_minutes(59.0 * 60.0), "59m");
        assert_eq!(hours_minutes(3600.0), "1h00m");
        assert_eq!(hours_minutes(3900.0), "1h05m");
    }

    #[test]
    fn window_todo_counts_pairs_without_a_verdict_from_this_prompt() {
        let db = db_with_papers(&[
            ("2611.00001", "A"),
            ("2611.00002", "B"),
            ("2611.00003", "C"),
        ]);
        let a = Prompt::new(&fixed_profile());
        let mut other = fixed_profile();
        other.name = "other".into();
        let b = Prompt::new(&other);
        let j = Judgement {
            mechanism: "m".into(),
            verdict: Verdict::None,
            matches: vec![],
            reason: "r".into(),
        };
        let job = |id: &str| Job {
            paper_id: Arc::from(id),
            prompt: 0,
            title: Arc::from("t"),
            abstract_: Arc::from("a"),
        };
        record(&db, &job("2611.00001"), &a, "m", &j, 1.0).unwrap();
        record(&db, &job("2611.00002"), &a, "other-model", &j, 1.0).unwrap();
        let prompts = [a, b];
        // Three papers, two profiles, one pair judged by model m.
        assert_eq!(
            window_todo(&db, "2026-11-10", "2026-11-11", &prompts, "m", false).unwrap(),
            5
        );
        // The third paper is posted at 00:02, outside [00:00, 00:02).
        assert_eq!(
            window_todo(
                &db,
                "2026-11-10",
                "2026-11-10T00:02:00Z",
                &prompts,
                "m",
                false
            )
            .unwrap(),
            3
        );
    }

    #[test]
    fn criteria_follow_the_profile_with_line_breaks_kept() {
        let mut p = fixed_profile();
        let without = Prompt::new(&p);
        assert!(!without.system.contains("Rules for this project"));
        p.criteria = Some("\nStrong when:\n- one\n- two\n".into());
        let with = Prompt::new(&p);
        assert!(
            with.system.ends_with(
                "- An excluded topic\n\nRules for this project's verdicts, which take \
                 precedence over the general rules above:\nStrong when:\n- one\n- two\n"
            ),
            "{}",
            with.system
        );
        assert_ne!(without.hash, with.hash);
    }

    #[test]
    fn the_reply_names_the_mechanism_first_and_must_include_it() {
        let schema = Prompt::new(&fixed_profile()).schema();
        let props: Vec<&String> = schema["properties"].as_object().unwrap().keys().collect();
        assert_eq!(props, ["mechanism", "matches", "reason", "verdict"]);
        assert_eq!(schema["required"][0], "mechanism");
        let names = vec!["A".to_string()];
        let missing = completion(r#"{"verdict":"none","matches":[],"reason":"r"}"#, "stop");
        assert!(parse_reply(&missing, &names).is_err());
    }

    #[test]
    fn editing_a_profile_changes_the_prompt_hash() {
        let p = netstack();
        let a = Prompt::new(&p);
        assert_eq!(a.hash.len(), 16);
        assert_eq!(a.hash, Prompt::new(&p).hash, "stable");
        let mut edited = netstack();
        edited.problems[0].detail.push_str(" One more sentence.");
        assert_ne!(a.hash, Prompt::new(&edited).hash);
        // The golden hash of a profile written here: a change to the
        // request template, or to how serde_json orders keys, changes it.
        assert_eq!(Prompt::new(&fixed_profile()).hash, "2e17081b43bce11d");
        // Keywords are not in the prompt, so editing them changes nothing.
        let mut kw = netstack();
        kw.problems[0].keywords.push("another keyword".into());
        assert_eq!(a.hash, Prompt::new(&kw).hash);
    }

    #[test]
    fn parses_and_checks_replies() {
        let names = vec!["A".to_string(), "B".to_string()];
        let ok = completion(
            r#"{"mechanism":"m","verdict":"weak","matches":["B"],"reason":"r"}"#,
            "stop",
        );
        assert_eq!(
            parse_reply(&ok, &names).unwrap(),
            Judgement {
                mechanism: "m".into(),
                verdict: Verdict::Weak,
                matches: vec!["B".into()],
                reason: "r".into()
            }
        );
        let bad_name = completion(
            r#"{"mechanism":"m","verdict":"weak","matches":["C"],"reason":"r"}"#,
            "stop",
        );
        assert!(
            parse_reply(&bad_name, &names)
                .unwrap_err()
                .to_string()
                .contains("\"C\"")
        );
        let cut = completion(r#"{"mechanism":"m","verdict":"weak","matc"#, "length");
        assert!(
            parse_reply(&cut, &names)
                .unwrap_err()
                .to_string()
                .contains("max_tokens")
        );
        let not_json = completion("I think it is relevant.", "stop");
        assert!(parse_reply(&not_json, &names).is_err());
        let bad_verdict = completion(
            r#"{"mechanism":"m","verdict":"maybe","matches":[],"reason":"r"}"#,
            "stop",
        );
        assert!(parse_reply(&bad_verdict, &names).is_err());
        assert!(parse_reply(r#"{"choices":[]}"#, &names).is_err());
    }

    #[test]
    fn parses_labels() {
        let l = parse_labels("# header\n2611.00001 caching yes\n\n2611.00002  netstack no # why\n")
            .unwrap();
        assert_eq!(
            l,
            [
                Label {
                    paper_id: "2611.00001".into(),
                    profile: "caching".into(),
                    relevant: true
                },
                Label {
                    paper_id: "2611.00002".into(),
                    profile: "netstack".into(),
                    relevant: false
                },
            ]
        );
        let e = parse_labels("2611.00001 caching maybe\n").unwrap_err();
        assert!(e.to_string().contains("line 1"), "{e}");
    }

    /// What `match labels` writes is what `match eval --labels` reads back.
    #[test]
    fn rendered_labels_are_read_back_by_the_parser() {
        let labels = [
            Label {
                paper_id: "2611.00001".into(),
                profile: "caching".into(),
                relevant: true,
            },
            Label {
                paper_id: "2611.00002".into(),
                profile: "netstack".into(),
                relevant: false,
            },
        ];
        assert_eq!(
            render_labels(&labels),
            "# <paper id> <profile> <yes|no>\n2611.00001 caching yes\n2611.00002 netstack no\n"
        );
        assert_eq!(parse_labels(&render_labels(&labels)).unwrap(), labels);
    }

    #[test]
    fn judges_each_pair_once_per_model_and_prompt() {
        let (base, count) = serve(|req| {
            let v = if title_of(req).contains("unikernel") {
                "strong"
            } else {
                "none"
            };
            (
                200,
                completion(
                    &format!(r#"{{"mechanism":"m","verdict":"{v}","matches":[],"reason":"r"}}"#),
                    "stop",
                ),
            )
        });
        let mut db =
            db_with_papers(&[("2611.00001", "A unikernel paper"), ("2611.00002", "Other")]);
        let prompts = vec![Prompt::new(&netstack())];
        let r = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!((r.strong, r.weak, r.none, r.failed), (1, 0, 1, 0));
        let (verdict, model, hash): (String, String, String) = db
            .conn
            .query_row(
                "SELECT verdict, model, prompt FROM judgements WHERE paper_id = '2611.00001'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!((verdict.as_str(), model.as_str()), ("strong", "test-model"));
        assert_eq!(hash, prompts[0].hash);

        // A second run sends nothing.
        let again = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!(again, JudgeReport::default());
        assert_eq!(count.load(Ordering::SeqCst), 2);

        // Another model, or an edited profile, judges again.
        let other = Server::new(&base, "other-model").unwrap();
        assert_eq!(
            run_judge(&mut db, &other, &prompts, &window())
                .unwrap()
                .none,
            1
        );
        let mut edited = netstack();
        edited.summary.push_str(" Edited.");
        let r = run_judge(&mut db, &server(&base), &[Prompt::new(&edited)], &window()).unwrap();
        assert_eq!(r.strong + r.none, 2);
        let rows: i64 = db
            .conn
            .query_row("SELECT count(*) FROM judgements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 6, "earlier verdicts kept");
    }

    #[test]
    fn retries_server_errors_and_stops_on_repeated_failures() {
        // The first request to each title gets a 503, the second succeeds.
        let tries = Arc::new(Mutex::new(HashMap::<String, usize>::new()));
        let t2 = tries.clone();
        let (base, _) = serve(move |req| {
            let mut t = t2.lock().unwrap();
            let n = t.entry(title_of(req)).or_default();
            *n += 1;
            if *n == 1 {
                (503, "busy".into())
            } else {
                (
                    200,
                    completion(
                        r#"{"mechanism":"m","verdict":"none","matches":[],"reason":"r"}"#,
                        "stop",
                    ),
                )
            }
        });
        let mut db = db_with_papers(&[("2611.00001", "One")]);
        let prompts = vec![Prompt::new(&netstack())];
        let r = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!((r.none, r.failed), (1, 0));

        // Every reply unparseable: the run stops near the limit.
        let (base, count) = serve(|_| (200, completion("not json", "stop")));
        let titles: Vec<(String, String)> = (0..40)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert!(r.stopped);
        let max = MAX_CONSECUTIVE_FAILURES + 2 * plan.jobs;
        assert!(
            (MAX_CONSECUTIVE_FAILURES..=max).contains(&r.failed),
            "{r:?}"
        );
        assert_eq!(count.load(Ordering::SeqCst), r.failed);
        let rows: i64 = db
            .conn
            .query_row("SELECT count(*) FROM judgements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "failures are not recorded");
    }

    #[test]
    fn a_max_tokens_cutoff_is_retried_once_with_a_larger_budget() {
        // The first request is cut off at max_tokens; the retry, sent with
        // the larger budget, succeeds, and the run exits 0.
        let budgets = Arc::new(Mutex::new(Vec::new()));
        let b2 = budgets.clone();
        let (base, count) = serve(move |req| {
            let mut b = b2.lock().unwrap();
            b.push(req["max_tokens"].as_u64().unwrap());
            if b.len() == 1 {
                (200, completion(r#"{"mechanism":"m","verdi"#, "length"))
            } else {
                verdict("none")
            }
        });
        let mut db = db_with_papers(&[("2612.35917", "Cut off once")]);
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!((r.none, r.failed), (1, 0), "{r:?}");
        assert_eq!(r.error(&base), None, "exits 0");
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert_eq!(
            *budgets.lock().unwrap(),
            [u64::from(MAX_TOKENS), u64::from(RETRY_MAX_TOKENS)]
        );
    }

    #[test]
    fn a_transient_failure_is_resent_once() {
        // 503s in a row: the request's own series of attempts gives up,
        // and the in-run resend, a single request, succeeds.
        let attempts = server("http://unused").max_retries as usize;
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let (base, count) = serve(move |_| {
            if n2.fetch_add(1, Ordering::SeqCst) < attempts {
                (503, "busy".into())
            } else {
                verdict("none")
            }
        });
        let mut db = db_with_papers(&[("2611.00001", "Flaky")]);
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!((r.none, r.failed), (1, 0), "{r:?}");
        assert_eq!(r.error(&base), None, "exits 0");
        assert_eq!(count.load(Ordering::SeqCst), attempts + 1);
    }

    #[test]
    fn an_outage_adds_at_most_the_retry_cap_in_requests() {
        // Every reply 503, one job: the first RUN_RETRY_CAP failed pairs
        // get one resend each, then the consecutive-failure stop ends the
        // run. The cap is below the stop, so the resends cannot double
        // every request the outage costs.
        let (base, count) = serve(|_| (503, "down".into()));
        let titles: Vec<(String, String)> = (0..3 * MAX_CONSECUTIVE_FAILURES)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let prompts = [Prompt::new(&fixed_profile())];
        let server = server(&base);
        let attempts = server.max_retries as usize;
        let r = run_judge(&mut db, &server, &prompts, &plan).unwrap();
        assert!(r.stopped, "{r:?}");
        // A pair already queued when the stop fires may still be sent, as
        // in `retries_server_errors_and_stops_on_repeated_failures`; the
        // count is exact for the pairs that failed: 10 x 4 + 5 = 45 when
        // the stop is prompt.
        let max = MAX_CONSECUTIVE_FAILURES + 2 * plan.jobs;
        assert!(
            (MAX_CONSECUTIVE_FAILURES..=max).contains(&r.failed),
            "{r:?}"
        );
        const { assert!(RUN_RETRY_CAP < MAX_CONSECUTIVE_FAILURES) };
        assert_eq!(
            count.load(Ordering::SeqCst),
            r.failed * attempts + RUN_RETRY_CAP
        );
    }

    #[test]
    fn a_body_lost_in_transit_is_resent() {
        // The first reply's connection closes partway through the body;
        // the series does not retry a 200, so only the in-run resend
        // recovers the pair.
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let served = std::thread::spawn(move || {
            for i in 0..2 {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut h = String::new();
                    reader.read_line(&mut h).unwrap();
                    if h == "\r\n" || h.is_empty() {
                        break;
                    }
                    if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                reader.read_exact(&mut vec![0; len]).unwrap();
                let body = verdict("none").1;
                let reply = if i == 0 {
                    // Promise the whole body, send half, and close.
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{}",
                        body.len(),
                        &body[..body.len() / 2]
                    )
                } else {
                    format!(
                        "HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\
                         connection: close\r\n\r\n{body}",
                        body.len()
                    )
                };
                stream.write_all(reply.as_bytes()).unwrap();
            }
        });
        let mut db = db_with_papers(&[("2611.00001", "Lost body")]);
        let prompts = [Prompt::new(&fixed_profile())];
        let mut plan = window();
        plan.jobs = 1;
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        // Before the join: without the resend, the server waits for a
        // second connection that never comes.
        assert_eq!((r.none, r.failed), (1, 0), "{r:?}");
        served.join().unwrap();
    }

    #[test]
    fn a_tolerated_residue_lists_the_failed_pairs_and_exits_zero() {
        // One pair of 1000 is cut off at max_tokens on the request and on
        // its retry: within the residue (<= 5 pairs, <= 0.1%), so the run
        // exits 0, names the pair, and its runs row is ok.
        let (base, count) = serve(move |req| {
            if title_of(req) == "Paper 0" {
                (200, completion("cut", "length"))
            } else {
                verdict("none")
            }
        });
        let titles: Vec<(String, String)> = (0..1000)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &window()).unwrap();
        assert_eq!((r.none, r.failed, r.stopped), (999, 1, false), "{r:?}");
        assert_eq!(r.error(&base), None, "exits 0");
        assert_eq!(count.load(Ordering::SeqCst), 1001, "one retry");
        assert_eq!(r.failed_pairs.len(), 1);
        let f = &r.failed_pairs[0];
        assert_eq!(
            (f.paper_id.as_str(), f.profile.as_str()),
            ("2611.00000", "fixed")
        );
        assert!(
            f.error.contains("the reply was cut off at max_tokens"),
            "{}",
            f.error
        );
        assert!(f.error.contains("failed again on the retry"), "{}", f.error);
        let status: String = db
            .conn
            .query_row("SELECT status FROM runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "ok");
    }

    #[test]
    fn failures_above_the_residue_threshold_exit_one() {
        // 6 of 18 pairs get a 400 (never retried, so 18 requests), spread
        // out so the run is not stopped. 6 is above both FAILED_PAIRS_MAX
        // and FAILED_SHARE_MAX of 18, so the run exits 1; the boundaries
        // of each limit are in the next test.
        let (base, count) = serve(|req| {
            let i: usize = title_of(req).trim_start_matches("Paper ").parse().unwrap();
            if i.is_multiple_of(3) {
                (400, "bad request".into())
            } else {
                verdict("none")
            }
        });
        let titles: Vec<(String, String)> = (0..18)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!((r.none, r.failed, r.stopped), (12, 6, false), "{r:?}");
        assert_eq!(count.load(Ordering::SeqCst), 18, "a 4xx is not retried");
        let e = r.error(&base).expect("exits 1");
        assert!(e.contains("6 of 18 requests failed"), "{e}");
        let status: String = db
            .conn
            .query_row("SELECT status FROM runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(status, "failed");
    }

    #[test]
    fn the_tolerated_residue_is_both_few_pairs_and_a_small_share() {
        let mk = |failed: usize, none: usize| JudgeReport {
            failed,
            none,
            ..Default::default()
        };
        assert_eq!(mk(0, 10).error("u"), None);
        let e = mk(1, 10).error("u").expect("1 of 11 is above 0.1%");
        assert!(e.contains("1 of 11 requests failed"), "{e}");
        assert_eq!(mk(5, 9995).error("u"), None, "5 of 10,000 is tolerated");
        assert!(mk(6, 9994).error("u").is_some(), "6 pairs is above the cap");
        assert!(mk(2, 0).error("u").is_some(), "every pair failed");
    }

    #[test]
    fn the_retry_budget_caps_in_run_retries() {
        // Every second pair is always cut off: the first RUN_RETRY_CAP of
        // them are retried (one more request each), the rest fail at once.
        let (base, count) = serve(|req| {
            let i: usize = title_of(req).trim_start_matches("Paper ").parse().unwrap();
            if i.is_multiple_of(2) {
                (200, completion("cut", "length"))
            } else {
                verdict("none")
            }
        });
        let n = 2 * (RUN_RETRY_CAP + 5);
        let titles: Vec<(String, String)> = (0..n)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!((r.failed, r.stopped), (n / 2, false), "{r:?}");
        assert_eq!(count.load(Ordering::SeqCst), n + RUN_RETRY_CAP);
        let unretried = r
            .failed_pairs
            .iter()
            .filter(|f| f.error.contains("retries are used up"))
            .count();
        assert_eq!(unretried, n / 2 - RUN_RETRY_CAP);
    }

    #[test]
    fn the_summary_line_counts_attempted_judged_and_failed() {
        let r = JudgeReport {
            strong: 1,
            weak: 2,
            none: 3,
            failed: 1,
            missing: 4,
            ..Default::default()
        };
        assert_eq!(
            r.summary(),
            "judge summary: 7 attempted, 6 judged (1 strong, 2 weak, 3 none), \
             1 failed, 4 not in the database"
        );
    }

    #[test]
    fn failures_between_successes_do_not_stop_the_run() {
        // Every other paper gets an unparseable reply.
        let (base, _) = serve(|req| {
            let n: usize = title_of(req).trim_start_matches("Paper ").parse().unwrap();
            if n.is_multiple_of(2) {
                (200, completion("not json", "stop"))
            } else {
                (
                    200,
                    completion(
                        r#"{"mechanism":"m","verdict":"none","matches":[],"reason":"r"}"#,
                        "stop",
                    ),
                )
            }
        });
        let n = 3 * MAX_CONSECUTIVE_FAILURES;
        let titles: Vec<(String, String)> = (0..n)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let r = run_judge(&mut db, &server(&base), &[Prompt::new(&netstack())], &plan).unwrap();
        assert!(!r.stopped);
        assert_eq!((r.none, r.failed), (n / 2, n / 2));
    }

    #[test]
    fn window_bounds_order_and_chunks() {
        // Titles the server saw, in order.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (base, _) = serve(move |req| {
            seen2.lock().unwrap().push((
                req["messages"][0]["content"].as_str().unwrap().len(),
                title_of(req),
            ));
            verdict("none")
        });
        let mut db = db_with_papers(&[("2611.00001", "Old"), ("2611.00002", "New")]);
        for (id, at, deleted) in [
            ("2611.00010", "2026-11-01T00:00:00Z", 0), // since: in
            ("2611.00011", "2026-12-01T00:00:00Z", 0), // until: out
            ("2611.00012", "2026-11-20T00:00:00Z", 1), // deleted: out
        ] {
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, title, abstract, deleted,
                                         harvested_at)
                     VALUES (?1, 'x', ?2, ?1, 'An abstract.', ?3, 'x')",
                    params![id, at, deleted],
                )
                .unwrap();
        }
        let prompts = vec![Prompt::new(&netstack()), Prompt::new(&fixed_profile())];
        let mut plan = window();
        plan.jobs = 1;
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!(r.none, 6);
        let seen = seen.lock().unwrap().clone();
        let titles: Vec<&str> = seen.iter().map(|(_, t)| t.as_str()).collect();
        // Profile by profile, newest submissions first within each.
        assert_eq!(
            titles,
            ["New", "Old", "2611.00010", "New", "Old", "2611.00010"]
        );
        assert_eq!(seen[0].0, seen[2].0);
        assert_ne!(seen[0].0, seen[3].0);

        // More papers than one round reads, with a limit that spans rounds.
        let n = CHUNK_PAPERS * 2 + 10;
        let titles: Vec<(String, String)> = (0..n)
            .map(|i| (format!("2611.{i:05}"), format!("Paper {i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let (base, count) = serve(|_| verdict("none"));
        let mut db = db_with_papers(&refs);
        let prompts = vec![Prompt::new(&fixed_profile())];
        let mut plan = window();
        plan.jobs = 4;
        plan.limit = Some(CHUNK_PAPERS + 5);
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!(r.none, CHUNK_PAPERS + 5);
        plan.limit = None;
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!(r.none, n - CHUNK_PAPERS - 5, "the rest, each once");
        assert_eq!(count.load(Ordering::SeqCst), n);
    }

    fn insert(
        db: &Db,
        id: &str,
        submitted: Option<&str>,
        title: Option<&str>,
        abstract_: Option<&str>,
    ) {
        db.conn
            .execute(
                "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                 VALUES (?1, 'x', ?2, ?3, ?4, 'x')",
                params![id, submitted, title, abstract_],
            )
            .unwrap();
    }

    #[test]
    fn ties_across_rounds_and_incomplete_rows() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (base, _) = serve(move |req| {
            seen2.lock().unwrap().push(title_of(req));
            verdict("none")
        });
        let mut db = Db::open_in_memory().unwrap();
        let n = CHUNK_PAPERS * 2 + 7;
        for i in 0..n {
            let id = format!("2611.{i:05}");
            insert(
                &db,
                &id,
                Some("2026-11-10T00:00:00Z"),
                Some(&id),
                Some("A."),
            );
        }
        insert(
            &db,
            "2611.90001",
            Some("2026-11-10T00:00:00Z"),
            None,
            Some("A."),
        );
        insert(
            &db,
            "2611.90002",
            Some("2026-11-10T00:00:00Z"),
            Some("T"),
            None,
        );
        insert(&db, "2611.90003", None, Some("T"), Some("A."));
        let mut plan = window();
        plan.jobs = 4;
        let r = run_judge(
            &mut db,
            &server(&base),
            &[Prompt::new(&fixed_profile())],
            &plan,
        )
        .unwrap();
        assert_eq!((r.none, r.failed), (n, 0));
        let mut seen = seen.lock().unwrap().clone();
        seen.sort();
        seen.dedup();
        assert_eq!(seen.len(), n, "every paper once, none skipped");
    }

    /// Judge one paper per category set, with profiles in cs.OS, cs.DC and
    /// cs.PF ("first") and in cs.LG ("second"). Returns the titles sent, the
    /// report, and the pairs `window_todo` counts before the run. The count
    /// is taken directly because a run that ends corrects its total.
    fn sent_with_categories(plan: &JudgePlan) -> (Vec<String>, JudgeReport, usize) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (base, _) = serve(move |req| {
            seen2.lock().unwrap().push(title_of(req));
            verdict("none")
        });
        let papers = [
            ("2611.00001", "primary", vec![("cs.OS", 1)]),
            ("2611.00002", "cross-list", vec![("cs.CR", 1), ("cs.DC", 0)]),
            (
                "2611.00003",
                "two of its own",
                vec![("cs.OS", 1), ("cs.PF", 0)],
            ),
            ("2611.00004", "the other profile's", vec![("cs.LG", 1)]),
            ("2611.00005", "neither's", vec![("math.CO", 1)]),
            ("2611.00006", "no categories", vec![]),
        ];
        let titles: Vec<(&str, &str)> = papers.iter().map(|(id, t, _)| (*id, *t)).collect();
        let mut db = db_with_papers(&titles);
        for (id, _, cats) in &papers {
            for (c, primary) in cats {
                db.conn
                    .execute(
                        "INSERT INTO paper_categories (paper_id, category, is_primary)
                         VALUES (?1, ?2, ?3)",
                        params![id, c, primary],
                    )
                    .unwrap();
            }
        }
        let mut first = fixed_profile();
        first.name = "first".into();
        first.categories = vec!["cs.OS".into(), "cs.DC".into(), "cs.PF".into()];
        let mut second = fixed_profile();
        second.name = "second".into();
        second.categories = vec!["cs.LG".into()];
        let prompts = [Prompt::new(&first), Prompt::new(&second)];
        let todo = window_todo(
            &db,
            "2026-11-01",
            "2026-12-01",
            &prompts,
            "test-model",
            plan.profile_categories,
        )
        .unwrap();
        let r = run_judge(&mut db, &server(&base), &prompts, plan).unwrap();
        let seen = seen.lock().unwrap().clone();
        (seen, r, todo)
    }

    #[test]
    fn a_window_can_skip_papers_outside_the_profiles_categories() {
        let mut plan = window();
        plan.jobs = 1;
        let (seen, r, todo) = sent_with_categories(&plan);
        assert_eq!((seen.len(), r.none, todo), (12, 12, 12), "off: every pair");

        plan.profile_categories = true;
        let (seen, r, todo) = sent_with_categories(&plan);
        assert_eq!(
            seen,
            [
                "two of its own",
                "cross-list",
                "primary",
                "the other profile's"
            ]
        );
        assert_eq!((r.none, todo), (4, 4), "the count leaves out skipped pairs");

        // The limit counts pairs that are judged, not pairs skipped.
        plan.limit = Some(4);
        assert_eq!(sent_with_categories(&plan).0.len(), 4);

        // Pairs named in a labels file are judged whatever their categories.
        plan.limit = None;
        plan.scope = Scope::Pairs(vec![("2611.00005".into(), "first".into())]);
        assert_eq!(sent_with_categories(&plan).0, ["neither's"]);
    }

    /// A run that stops keeps the total it started with, so this sees the
    /// setting reach `window_todo`.
    #[test]
    fn a_stopped_runs_total_leaves_out_papers_outside_the_categories() {
        let (base, _) = serve(|_| (200, completion("not json", "stop")));
        let ids: Vec<String> = (0..12).map(|i| format!("2611.{i:05}")).collect();
        let papers: Vec<(&str, &str)> = ids.iter().map(|id| (id.as_str(), "T")).collect();
        let mut db = db_with_papers(&papers);
        for (i, id) in ids.iter().enumerate() {
            let category = if i == 0 { "math.CO" } else { "cs.OS" };
            db.conn
                .execute(
                    "INSERT INTO paper_categories (paper_id, category, is_primary)
                     VALUES (?1, ?2, 1)",
                    params![id, category],
                )
                .unwrap();
        }
        let mut plan = window();
        plan.jobs = 1;
        plan.profile_categories = true;
        let prompts = [Prompt::new(&fixed_profile())];
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert!(r.stopped);
        let total: i64 = db
            .conn
            .query_row("SELECT total FROM runs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(total, 11);
    }

    #[test]
    fn names_the_profile_categories_no_paper_has() {
        let db = db_with_papers(&[("2611.00001", "A")]);
        db.conn
            .execute(
                "INSERT INTO paper_categories (paper_id, category, is_primary)
                 VALUES ('2611.00001', 'cs.OS', 1)",
                [],
            )
            .unwrap();
        let mut p = fixed_profile();
        p.categories = vec!["cs.OS".into(), "cs.os".into(), "cs.DB".into()];
        let unused = unused_categories(&db, &[Prompt::new(&p)]).unwrap();
        let names: Vec<&str> = unused.iter().map(|(_, c)| c.as_str()).collect();
        assert_eq!(names, ["cs.os", "cs.DB"]);
        assert_eq!(unused[0].0, "fixed");
    }

    #[test]
    fn categories_do_not_change_the_prompt_hash() {
        let p = fixed_profile();
        let mut q = fixed_profile();
        q.categories = vec!["cs.DB".into()];
        assert_eq!(Prompt::new(&p).hash, Prompt::new(&q).hash);
    }

    #[test]
    fn a_stop_ends_the_window() {
        let (base, count) = serve(|_| (200, completion("not json", "stop")));
        let titles: Vec<(String, String)> = (0..CHUNK_PAPERS * 2)
            .map(|i| (format!("2611.{i:05}"), format!("P{i}")))
            .collect();
        let refs: Vec<(&str, &str)> = titles
            .iter()
            .map(|(a, b)| (a.as_str(), b.as_str()))
            .collect();
        let mut db = db_with_papers(&refs);
        let mut plan = window();
        plan.jobs = 1;
        let r = run_judge(
            &mut db,
            &server(&base),
            &[Prompt::new(&fixed_profile())],
            &plan,
        )
        .unwrap();
        assert!(r.stopped);
        // One worker: at most one result in the channel and one in hand
        // beyond the failure that stopped the run.
        let sent = count.load(Ordering::SeqCst);
        assert!(
            (MAX_CONSECUTIVE_FAILURES..=MAX_CONSECUTIVE_FAILURES + 2).contains(&sent),
            "{sent}"
        );
        assert!(r.last_error.is_some());
    }

    #[test]
    fn time_bounds_include_since_and_exclude_until() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let seen2 = seen.clone();
        let (base, _) = serve(move |req| {
            seen2.lock().unwrap().push(title_of(req));
            verdict("none")
        });
        let mut db = Db::open_in_memory().unwrap();
        insert(
            &db,
            "a",
            Some("2026-11-10T00:00:00Z"),
            Some("AtSince"),
            Some("A."),
        );
        insert(
            &db,
            "b",
            Some("2026-11-10T06:00:00Z"),
            Some("Between"),
            Some("A."),
        );
        insert(
            &db,
            "c",
            Some("2026-11-10T12:00:00Z"),
            Some("AtUntil"),
            Some("A."),
        );
        let plan = JudgePlan {
            scope: Scope::Window {
                since: "2026-11-10T00:00:00Z".into(),
                until: "2026-11-10T12:00:00Z".into(),
            },
            jobs: 1,
            limit: None,
            profile_categories: false,
            writes: crate::write::Target::Direct,
            lock: None,
            waits: ClaimWaits::default(),
        };
        run_judge(
            &mut db,
            &server(&base),
            &[Prompt::new(&fixed_profile())],
            &plan,
        )
        .unwrap();
        assert_eq!(*seen.lock().unwrap(), ["Between", "AtSince"]);
    }

    #[test]
    fn stores_matches_and_times_and_keeps_the_last_error() {
        let p = fixed_profile();
        let (base, _) = serve(|req| {
            if title_of(req) == "Good" {
                (
                    200,
                    completion(
                        r#"{"mechanism":"where","verdict":"strong","matches":["Implementation one"],"reason":"r"}"#,
                        "stop",
                    ),
                )
            } else {
                (400, r#"{"error":"unknown field"}"#.into())
            }
        });
        let mut db = db_with_papers(&[("2611.00001", "Good"), ("2611.00002", "Bad")]);
        let r = run_judge(&mut db, &server(&base), &[Prompt::new(&p)], &window()).unwrap();
        assert_eq!((r.strong, r.failed), (1, 1));
        assert!(r.last_error.unwrap().contains("HTTP 400"));
        let (matches, secs, mechanism): (String, f64, String) = db
            .conn
            .query_row("SELECT matches, secs, mechanism FROM judgements", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap();
        assert_eq!(matches, r#"["Implementation one"]"#);
        assert_eq!(mechanism, "where");
        assert!(secs > 0.0);
    }

    #[test]
    fn rejects_duplicate_labels() {
        let e = parse_labels("2611.00001 caching yes\n2611.00001 caching no\n").unwrap_err();
        assert!(
            e.to_string().contains("line 2") && e.to_string().contains("line 1"),
            "{e}"
        );
        // The same paper for another profile is fine.
        assert_eq!(
            parse_labels("2611.00001 caching yes\n2611.00001 netstack no\n")
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn labels_scope_and_evaluation() {
        let (base, _) = serve(|req| {
            let v = match title_of(req).as_str() {
                "Relevant, found" => "weak",
                "Irrelevant, flagged" => "strong",
                _ => "none",
            };
            (
                200,
                completion(
                    &format!(r#"{{"mechanism":"m","verdict":"{v}","matches":[],"reason":"r"}}"#),
                    "stop",
                ),
            )
        });
        let mut db = db_with_papers(&[
            ("2611.00001", "Relevant, found"),
            ("2611.00002", "Relevant, missed"),
            ("2611.00003", "Irrelevant, flagged"),
            ("2611.00004", "Irrelevant, passed"),
            ("2611.00005", "Not in the labels"),
        ]);
        let labels = parse_labels(
            "2611.00001 netstack yes\n2611.00002 netstack yes\n\
             2611.00003 netstack no\n2611.00004 netstack no\n2601.99999 netstack yes\n",
        )
        .unwrap();
        let prompts = vec![Prompt::new(&netstack())];
        let plan = JudgePlan {
            scope: Scope::Pairs(
                labels
                    .iter()
                    .map(|l| (l.paper_id.clone(), l.profile.clone()))
                    .collect(),
            ),
            jobs: 1,
            limit: None,
            profile_categories: false,
            writes: crate::write::Target::Direct,
            lock: None,
            waits: ClaimWaits::default(),
        };
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!((r.strong + r.weak + r.none, r.missing), (4, 1));
        let again = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!(
            (again.strong + again.weak + again.none, again.missing),
            (0, 1)
        );

        let e = evaluate(&db, &prompts, "test-model", &labels).unwrap();
        assert_eq!(e.relevant, [0, 1, 1]);
        assert_eq!(e.irrelevant, [1, 0, 1]);
        assert_eq!(e.unjudged, 1);
        assert_eq!(
            e.missed,
            [("2611.00002".to_string(), "netstack".to_string())]
        );
        assert_eq!(
            e.false_strong,
            [("2611.00003".to_string(), "netstack".to_string())]
        );
        // Verdicts made before the profile was edited are not counted.
        let mut edited = netstack();
        edited.summary.push_str(" Edited.");
        let e = evaluate(&db, &[Prompt::new(&edited)], "test-model", &labels).unwrap();
        assert_eq!(e.unjudged, 5);
        // Another model's verdicts are not counted.
        assert_eq!(
            evaluate(&db, &prompts, "other", &labels).unwrap().unjudged,
            5
        );
        // A label for an unknown profile is an error.
        let bad = parse_labels("2611.00001 nosuch yes\n").unwrap();
        assert!(evaluate(&db, &prompts, "test-model", &bad).is_err());
    }

    #[test]
    fn judge_run_records_runs_row_with_done_total_and_strips_userinfo() {
        let (base, _) = serve(|_| {
            (
                200,
                completion(
                    r#"{"mechanism":"m","verdict":"none","matches":[],"reason":"r"}"#,
                    "stop",
                ),
            )
        });
        let base_with_creds = base.replace("http://", "http://alice:hunter2@");
        let mut db = db_with_papers(&[
            ("2611.00001", "First"),
            ("2611.00002", "Second"),
            ("2611.00003", "Third"),
        ]);
        let prompts = vec![Prompt::new(&netstack())];
        let plan = JudgePlan {
            scope: Scope::Window {
                since: "2026-11-01".into(),
                until: "2026-11-30".into(),
            },
            jobs: 1,
            limit: None,
            profile_categories: false,
            writes: crate::write::Target::Direct,
            lock: None,
            waits: ClaimWaits::default(),
        };
        let r = run_judge(&mut db, &server(&base_with_creds), &prompts, &plan).unwrap();
        assert_eq!(r.none, 3);

        let data = crate::runs::load_runs_data(&db, Some("judge"), 10, Utc::now()).unwrap();
        assert_eq!(data.judge.current, None);
        let last = data.judge.last.expect("judge run row recorded");
        assert_eq!(last.kind, "judge");
        assert_eq!(last.done, Some(3));
        assert_eq!(last.total, Some(3));
        assert_eq!(last.status, "ok");
        assert!(last.finished_at.is_some());
        assert_eq!(last.url.as_deref(), Some(base.as_str()));

        // Verify the raw stored URL in SQLite also has no credentials.
        let raw = crate::runs::get_raw(&db, last.id).unwrap().unwrap();
        assert_eq!(raw.url.as_deref(), Some(base.as_str()));
        assert!(!raw.url.unwrap().contains("hunter2"));

        // A failing judge run records finished_at and status = "failed".
        let (fail_base, _) = serve(|_| (400, "bad request".into()));
        let mut db2 = db_with_papers(&[("2611.00009", "Will Fail")]);
        let r2 = run_judge(&mut db2, &server(&fail_base), &prompts, &plan).unwrap();
        assert_eq!(r2.failed, 1);
        let data2 = crate::runs::load_runs_data(&db2, Some("judge"), 10, Utc::now()).unwrap();
        let failed = data2.judge.last.expect("failed judge run row recorded");
        assert_eq!(failed.done, Some(1));
        assert_eq!(failed.total, Some(1));
        assert_eq!(failed.status, "failed");
        assert!(failed.finished_at.is_some());
    }

    #[test]
    fn judge_run_updates_runs_progress_every_100_pairs() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("judge_progress.db");
        let mut db = Db::open(&db_path).unwrap();
        let base_time = chrono::DateTime::parse_from_rfc3339("2026-11-10T00:00:00Z").unwrap();
        for i in 0..105 {
            let id = format!("2611.{i:05}");
            let at = (base_time + chrono::Duration::seconds(i as i64))
                .to_utc()
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
            db.conn
                .execute(
                    "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
                     VALUES (?1, 'x', ?2, ?3, 'An abstract.', 'x')",
                    params![id, at, format!("Paper {i}")],
                )
                .unwrap();
        }
        type MidRunSnap = (Option<i64>, Option<String>, String);
        let observed_mid_run: Arc<Mutex<Option<MidRunSnap>>> = Arc::new(Mutex::new(None));
        let obs_clone = Arc::clone(&observed_mid_run);
        let db_path_clone = db_path.clone();
        let req_count = Arc::new(AtomicUsize::new(0));
        let req_count_clone = Arc::clone(&req_count);
        let (base, _) = serve(move |_| {
            let n = req_count_clone.fetch_add(1, Ordering::SeqCst) + 1;
            if n == 101 {
                // The HTTP worker thread is decoupled from the DB-writer thread via a
                // channel, so it can send request #101 before the writer has drained
                // verdict #100 and executed `runs::update_progress(100)`. Blocking on
                // request #101 keeps the run mid-flight, so poll (with a bounded
                // deadline) until the writer's progress row is visible. If
                // `runs::update_progress` never fires the deadline expires and the
                // assertion below still fails.
                let ro = crate::stream::open_read_only(&db_path_clone).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let snap: (Option<i64>, Option<String>, String) = loop {
                    let snap: (Option<i64>, Option<String>, String) = ro
                        .query_row(
                            "SELECT done, finished_at, status FROM runs ORDER BY id DESC LIMIT 1",
                            [],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .unwrap();
                    if snap == (Some(100), None, "running".to_string()) {
                        break snap;
                    }
                    if Instant::now() >= deadline {
                        break snap;
                    }
                    sleep(Duration::from_millis(10));
                };
                *obs_clone.lock().unwrap() = Some(snap);
            }
            (
                200,
                completion(
                    r#"{"mechanism":"m","verdict":"none","matches":[],"reason":"r"}"#,
                    "stop",
                ),
            )
        });
        let prompts = vec![Prompt::new(&netstack())];
        let plan = JudgePlan {
            scope: Scope::Window {
                since: "2026-11-01".into(),
                until: "2026-11-30".into(),
            },
            jobs: 1,
            limit: None,
            profile_categories: false,
            writes: crate::write::Target::Direct,
            lock: None,
            waits: ClaimWaits::default(),
        };
        let r = run_judge(&mut db, &server(&base), &prompts, &plan).unwrap();
        assert_eq!(r.none, 105);
        assert_eq!(
            *observed_mid_run.lock().unwrap(),
            Some((Some(100), None, "running".to_string())),
            "runs.done must be updated at 100 pairs while still running"
        );
        let data = crate::runs::load_runs_data(&db, Some("judge"), 10, Utc::now()).unwrap();
        let last = data.judge.last.unwrap();
        assert_eq!(last.done, Some(105));
        assert_eq!(last.total, Some(105));
        assert_eq!(last.status, "ok");
        assert!(last.finished_at.is_some());
    }
}
