//! Types shared by `autobahn-server` and `autobahn-client`. Anything both
//! sides serialize belongs here, so a field added on one side cannot drift
//! from the other.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub mod experiment;
pub mod journal;
pub mod lead;
pub mod markdown;
pub mod memory;
pub mod repo;
pub mod served;
pub mod turns;
pub mod usage;

/// The trajectory format autobahn-client records for pi.
pub const PI_SESSION: &str = "pi-session-jsonl";
/// The trajectory format autobahn-client records for Claude Code run with
/// `--output-format stream-json --verbose`.
pub const CLAUDE_STREAM: &str = "claude-stream-json";
/// A Claude Code session or subagent transcript: the `.jsonl` Claude Code
/// writes under its `projects/<cwd>/` directory. Read by autobahn-client for
/// review usage; never uploaded as a trajectory.
pub const CLAUDE_TRANSCRIPT: &str = "claude-transcript-jsonl";
/// The trajectory format autobahn-client records for Antigravity (`agy`)
/// run with `--output-format stream-json`. Usage-only: autobahn-client
/// extracts token and turn counts from the stream and does not upload the
/// transcript content.
pub const ANTIGRAVITY_STREAM: &str = "antigravity-stream-json";

/// Starts the text of a tool error the server returns when a statement
/// failed with SQLITE_BUSY or SQLITE_LOCKED. The statement did not write and
/// its transaction was rolled back, so the call was not applied and may be
/// sent again. The client matches on this prefix (docs/design.md, "Retrying
/// server calls").
pub const BUSY_NOT_APPLIED: &str = "database busy, not applied, retry:";

/// Value of the `Retry-After` header on the 503 the server returns for the
/// same condition. A 503 that carries `Retry-After` was not applied.
pub const BUSY_RETRY_AFTER_SECS: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    Backlog,
    Ready,
    InProgress,
    Review,
    Blocked,
    Done,
    Canceled,
}

impl TaskState {
    pub fn as_str(self) -> &'static str {
        match self {
            TaskState::Backlog => "backlog",
            TaskState::Ready => "ready",
            TaskState::InProgress => "in_progress",
            TaskState::Review => "review",
            TaskState::Blocked => "blocked",
            TaskState::Done => "done",
            TaskState::Canceled => "canceled",
        }
    }

    /// Every state, in the order of the lifecycle. A test checks it against
    /// the serde names, so a state added to the enum and not here fails.
    pub const ALL: [TaskState; 7] = [
        TaskState::Backlog,
        TaskState::Ready,
        TaskState::InProgress,
        TaskState::Review,
        TaskState::Blocked,
        TaskState::Done,
        TaskState::Canceled,
    ];

    /// The state whose name is `s`, or None for a name this build does not
    /// know.
    pub fn parse(s: &str) -> Option<Self> {
        TaskState::ALL.into_iter().find(|t| t.as_str() == s)
    }

    /// Whether a task in this state is closed: nothing more is done on it
    /// until someone reopens it. Every "is this task open" check in the
    /// workspace goes through this or [`task_state_closed`] (AB-5331). The
    /// match names every state, so a new one does not compile until it is
    /// classified here.
    pub fn is_closed(self) -> bool {
        match self {
            TaskState::Done | TaskState::Canceled => true,
            TaskState::Backlog
            | TaskState::Ready
            | TaskState::InProgress
            | TaskState::Review
            | TaskState::Blocked => false,
        }
    }
}

/// Whether the task state named `s`, as the server stores and returns it,
/// is closed ([`TaskState::is_closed`]). A name this build does not know is
/// open, as every such check treated it before AB-5331: a newer server's
/// state is not taken for a closed one, so the caller does not skip work on
/// a task that may still want it.
pub fn task_state_closed(s: &str) -> bool {
    TaskState::parse(s).is_some_and(TaskState::is_closed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Active,
    Paused,
    Done,
}

impl ProjectStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectStatus::Active => "active",
            ProjectStatus::Paused => "paused",
            ProjectStatus::Done => "done",
        }
    }
}

/// Which agent and model did something. Recorded on claims, completions and
/// handoffs so outcomes can be compared across agents and models later.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct AgentInfo {
    /// Agent program, e.g. "claude-code", "codex", "pi".
    pub agent: String,
    /// Model identifier as the agent reports it, e.g. "claude-opus-5-5".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The agent's own session id, so a same-vendor pickup can resume natively.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// Hostname or other machine label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

/// A pushed commit that a handoff refers to. The server stores the
/// reference only; it never reads the repository.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct CodeRef {
    /// Repository URL as given to `git clone`.
    pub repo: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Full or abbreviated commit SHA (7-64 hex characters). It must be
    /// pushed, or the next person cannot fetch it.
    pub commit: String,
}

/// A handoff as written by the outgoing actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct NewHandoff {
    /// Markdown: goal, what is done, decisions and why, what was ruled out,
    /// what is left, open questions, how to verify.
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
}

/// A stored handoff.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct Handoff {
    pub id: String,
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Display name of the actor who wrote it.
    pub author: String,
    pub body: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
    /// The attempt group whose job wrote it, for a group handoff. A group
    /// handoff is never the task's current handoff.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    /// The factory role of the job that wrote it: its actor's role, for a
    /// handoff written with a job token. None for any other handoff, and from
    /// a server before AB-2258.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// Whether it says on purpose that the task's factory role should go:
    /// a trusted actor that may accept tasks wrote it with no job token, and
    /// it has the line `autobahn-role: none` (AB-4670). False for any other
    /// handoff, and from a server before AB-4670.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drops_role: bool,
    /// RFC 3339.
    pub created_at: String,
    /// The newest trusted review of the attempt this handoff belongs to
    /// (AB-5332). Set only on the task's current handoff as `claim_task` and
    /// `get_task` return it, and only when that attempt has one. None from a
    /// server before AB-5332, which the dispatch prompt treats as no review.
    /// Boxed, so a handoff without one stays small.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub review: Option<Box<HandoffReview>>,
}

/// At most this many findings, and this many unsupported claims, are in a
/// [`HandoffReview`] and in the dispatch prompt (AB-5332).
pub const REVIEW_MAX_ITEMS: usize = 20;
/// A finding, claim or evidence text there is cut at this many characters.
pub const REVIEW_MAX_ITEM_CHARS: usize = 2000;
/// Follows a text that [`cut_review_text`] cut.
pub const REVIEW_CUT_MARK: &str = " [cut; list_attempts has the rest]";

/// `text` trimmed and, if longer than [`REVIEW_MAX_ITEM_CHARS`] characters,
/// cut there with [`REVIEW_CUT_MARK`] after it. Cutting a cut text again
/// changes nothing, so the client can apply it to what a server already cut.
pub fn cut_review_text(text: &str) -> String {
    let text = text.trim();
    match text.char_indices().nth(REVIEW_MAX_ITEM_CHARS) {
        Some((end, _)) => format!("{}{REVIEW_CUT_MARK}", &text[..end]),
        None => text.to_string(),
    }
}

fn is_zero(n: &usize) -> bool {
    *n == 0
}

/// The newest trusted review of the attempt a handoff belongs to (AB-5332):
/// one recorded by a trusted actor that can accept.
///
/// A handoff belongs to the attempt tied to it (the attempt's own handoff,
/// the handoff of its job, or the handoff `select_attempt` wrote for it).
/// One tied to no attempt, such as a lead's send-back handoff, and one of a
/// failed or parked attempt with no trusted review belong to the attempt of
/// the task's handoff before it, and so on back; then `own` is false.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HandoffReview {
    /// The attempt's id.
    pub attempt: String,
    /// The commit the attempt produced, if it recorded one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt_commit: Option<String>,
    /// True when the handoff is the attempt's own; false when it was written
    /// after the attempt by someone else, such as a lead sending it back.
    pub own: bool,
    /// The review's id.
    pub review: String,
    /// Display name of the reviewer's actor.
    pub reviewer: String,
    /// The reviewer's model, if the review gave one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reviewer_model: Option<String>,
    pub verdict: Verdict,
    /// The review's findings, at most 20, each cut at 2,000 characters.
    #[serde(default)]
    pub findings: Vec<String>,
    /// How many more findings the review has.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub findings_omitted: usize,
    /// The handoff claims the review found unsupported, at most 20, each
    /// claim and its evidence cut at 2,000 characters. Supported claims are
    /// left out and not counted.
    #[serde(default)]
    pub claims: Vec<ClaimCheck>,
    /// How many more unsupported claims the review has.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub claims_omitted: usize,
    /// RFC 3339.
    pub created_at: String,
}

/// How much a read tool returns. Each read tool documents its default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Detail {
    /// Identifiers, state and short excerpts; bodies are left out.
    Brief,
    /// Everything the tool returned before `detail` existed.
    #[default]
    Full,
}

/// What `write_handoff` returns: the handoff's identity and code, without the
/// body the caller just sent. Read the body with `list_handoffs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct HandoffAck {
    pub id: String,
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeRef>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
    /// RFC 3339.
    pub created_at: String,
}

impl From<&Handoff> for HandoffAck {
    fn from(h: &Handoff) -> Self {
        HandoffAck {
            id: h.id.clone(),
            task: h.task.clone(),
            author: h.author.clone(),
            code: h.code.clone(),
            agent: h.agent.clone(),
            created_at: h.created_at.clone(),
        }
    }
}

/// What `review_attempt` returns: the review's identity and verdict, without
/// the findings, claims or corrected handoff the caller just sent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct ReviewAck {
    pub id: String,
    pub attempt: String,
    pub reviewer: String,
    pub verdict: Verdict,
    /// How many findings and claim checks were recorded.
    pub findings: usize,
    pub claims: usize,
    pub created_at: String,
}

impl From<&Review> for ReviewAck {
    fn from(r: &Review) -> Self {
        ReviewAck {
            id: r.id.clone(),
            attempt: r.attempt.clone(),
            reviewer: r.reviewer.clone(),
            verdict: r.verdict,
            findings: r.findings.len(),
            claims: r.claims.len(),
            created_at: r.created_at.clone(),
        }
    }
}

/// What `select_attempt` recorded. The reason is not repeated.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SelectionAck {
    pub id: String,
    pub group: String,
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    pub chosen: Option<String>,
    pub ranking: Vec<Vec<String>>,
    /// The task's new current handoff: from the chosen attempt, or, with
    /// none, at the group's base when this group's previous selection wrote
    /// the current one.
    pub handoff_id: Option<String>,
    /// The task's state after the selection.
    pub task_state: String,
    /// RFC 3339.
    pub created_at: String,
}

/// How a headless worker's run ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AttemptOutcome {
    /// The worker exited 0 and its work was pushed.
    Succeeded,
    /// The worker failed, timed out or was canceled, or its push failed.
    Failed,
}

impl AttemptOutcome {
    pub fn as_str(self) -> &'static str {
        match self {
            AttemptOutcome::Succeeded => "succeeded",
            AttemptOutcome::Failed => "failed",
        }
    }

    /// The outcome named `s`, or None for a name this build does not know.
    pub fn parse(s: &str) -> Option<Self> {
        [AttemptOutcome::Succeeded, AttemptOutcome::Failed]
            .into_iter()
            .find(|o| o.as_str() == s)
    }
}

/// One headless worker run on a task, as autobahn-client records it when
/// the job ends. `prompt`, `trajectory` and `diff` are kept only for
/// projects whose effective training setting is in (the project's own, else
/// its customer's); for others the server drops them.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NewAttempt {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// The worker's agent and model.
    pub agent: AgentInfo,
    /// Worker name from the client config.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worker: Option<String>,
    pub outcome: AttemptOutcome,
    /// Why it failed, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// The commit the worker started from.
    pub base_commit: String,
    /// The pushed commit, if the push succeeded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<CodeRef>,
    /// The handoff the worker wrote, if it wrote one and the job
    /// succeeded. Not set when the task's handoff is text the client wrote.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub handoff_id: Option<String>,
    /// Wall-clock run time of the worker.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// The prompt the worker was started with.
    pub prompt: String,
    /// Who wrote the text the prompt includes, as the client reports it:
    /// the task's creator and the author of the handoff it carries. The
    /// server adds the task's creator and editors from its own records.
    /// Lets an export leave out prompts containing a given model's output.
    #[serde(default)]
    pub prompt_sources: Vec<TextSource>,
    /// Name of the template the prompt was rendered from, e.g.
    /// "autobahn-dispatch".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template: Option<String>,
    /// Version of that template: a sha256 (64 lowercase hex) identifying
    /// it, computed by the dispatch client from sentinel renders (see
    /// docs/design.md). Attempts from the same template share it;
    /// `prompt_sha256` (of the rendered prompt) differs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template_version: Option<String>,
    /// The agent's own session record, as written by the agent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory: Option<String>,
    /// What `trajectory` is, e.g. "pi-session-jsonl".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trajectory_format: Option<String>,
    /// `git diff` from `base_commit` to the worktree's files when the job
    /// ended, uncommitted and untracked files included.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    /// Usage the client read from a trajectory it left out of the request
    /// (over its size limit). The server stores it only when the request
    /// carries no `trajectory`, bounded as its own extraction is; with a
    /// trajectory it reads usage from that and ignores this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<usage::Usage>,
    /// The dispatch job id that produced the attempt, as the dispatching
    /// session named it. None for attempts recorded outside dispatch, and
    /// for attempts from a client that did not record it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub job_id: Option<String>,
    /// The distinct `responseModel` values of the attempt's trajectory,
    /// verbatim as the endpoint returned them, read by the client from the
    /// trajectory files. Capped by [`served::clamp`]. None when the client
    /// did not record them: an older client, a format that does not report
    /// them, or a trajectory file it could not read. An empty list means the
    /// trajectory reported none, i.e. every response named the requested
    /// model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub served_models: Option<Vec<String>>,
    /// The agent's own conversation id (for `agy`, the stream's
    /// `conversation_id`), which `agy --conversation <id>` resumes. The id
    /// alone: no transcript content. Distinct from `agent.session_id`, which
    /// carries the dispatch job id. None when the worker reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    /// For an attempt of a group's job: the other jobs of its group whose ids
    /// its trajectory holds, and where (docs/design.md, "Attempts are not
    /// independent"). An empty list means the search ran and found none; None
    /// means it did not run. The server keeps it only for an attempt in a
    /// group, whether or not the project is opted in to training.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sibling_refs: Option<Vec<SiblingRef>>,
    /// For an attempt of a group's job: the commit at the head of the
    /// remote's default branch when the job started. It differs from
    /// `base_commit` when the branch moved after the group was made, which
    /// can put an earlier slot's merged work in a later slot's reach.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_branch_commit: Option<String>,
    /// The shared memories selected for the prompt. One whose id is unknown
    /// to the server, or hidden from the actor, is left out and noted in
    /// `content_notes`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_memories: Vec<memory::DeliveredMemory>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_arm: Option<memory::MemoryArm>,
    /// None when the client did not ask for memories.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_fetch_status: Option<memory::MemoryFetchStatus>,
    /// Chosen by the client once per attempt and sent unchanged on every
    /// retry. A second request from the same actor with the same key returns
    /// the attempt already stored instead of recording another.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

/// A sibling job's id found in a group attempt's trajectory.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct SiblingRef {
    pub job: String,
    /// Where it appeared: `input` (the input of a tool call that is not to an
    /// autobahn MCP server), `server` (the result of a call to one), `other`
    /// (any other tool result) or `unclassified` (the model's own text with
    /// no earlier tool result holding it, or a format with no parser).
    pub sources: Vec<String>,
}

/// The author of a piece of text: an actor's display name ("alice" for a
/// person, "alice/claude-code" for an agent) and, if known, the model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct TextSource {
    pub author: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// A recorded attempt, without its prompt, trajectory or diff.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Attempt {
    pub id: String,
    pub task: String,
    /// The actor that recorded it (the worker's).
    pub recorded_by: String,
    pub agent: AgentInfo,
    pub worker: Option<String>,
    /// The dispatch job id that produced the attempt; None when the client
    /// that recorded it did not record one.
    #[serde(default)]
    pub job_id: Option<String>,
    /// The distinct `responseModel` values of the attempt's trajectory, as
    /// the endpoint returned them; None when they were not recorded.
    #[serde(default)]
    pub served_models: Option<Vec<String>>,
    /// The agent's own conversation id (for `agy`, the stream's
    /// `conversation_id`), which `agy --conversation <id>` resumes. The id
    /// alone: no transcript content. Distinct from `agent.session_id`, which
    /// carries the dispatch job id. None when the worker reports none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session_id: Option<String>,
    /// The attempt group the job belonged to, from the job id; None outside
    /// a group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    pub outcome: AttemptOutcome,
    pub error: Option<String>,
    pub base_commit: String,
    pub code: Option<CodeRef>,
    pub handoff_id: Option<String>,
    pub duration_ms: Option<u64>,
    /// The worker prompt template's name and version, as the client sent
    /// them. None when the client did not send them, including attempts
    /// recorded before they were kept.
    pub prompt_template: Option<String>,
    pub prompt_template_version: Option<String>,
    /// Whether any of the prompt, trajectory and diff was kept. False when
    /// the project was not opted in to training, or when the prompt was
    /// dropped for size, which drops the other two; `content_notes` says
    /// what was dropped.
    pub content_stored: bool,
    /// Content the server dropped and why, e.g. a trajectory over the size
    /// limit.
    pub content_notes: Vec<String>,
    /// Ids of the shared memories its prompt held, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub delivered_memories: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_arm: Option<memory::MemoryArm>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_fetch_status: Option<memory::MemoryFetchStatus>,
    pub created_at: String,
    /// Reviews of this attempt, oldest first.
    pub reviews: Vec<Review>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The work meets the task's acceptance criteria.
    Accept,
    /// It does not; `findings` say why.
    Reject,
}

impl Verdict {
    pub fn as_str(self) -> &'static str {
        match self {
            Verdict::Accept => "accept",
            Verdict::Reject => "reject",
        }
    }

    /// The verdict named `s`, or None for a name this build does not know.
    pub fn parse(s: &str) -> Option<Self> {
        [Verdict::Accept, Verdict::Reject]
            .into_iter()
            .find(|v| v.as_str() == s)
    }
}

/// One claim from the worker's handoff, checked against the code.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct ClaimCheck {
    /// The claim, quoted or closely paraphrased from the handoff.
    pub claim: String,
    /// Whether the diff, the tests or the repository support it.
    pub supported: bool,
    /// What shows it: a file and line, a command and its output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence: Option<String>,
}

/// A reviewer's judgement of an attempt.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct NewReview {
    pub verdict: Verdict,
    /// Each problem found, one per entry, specific enough to act on.
    #[serde(default)]
    pub findings: Vec<String>,
    /// Each Done and Decisions claim in the worker's handoff, checked.
    #[serde(default)]
    pub claims: Vec<ClaimCheck>,
    /// The worker's handoff rewritten so that every claim in it is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected_handoff: Option<String>,
    /// Who wrote `corrected_handoff`, if not the reviewer (e.g. a local
    /// teacher model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub corrected_by: Option<AgentInfo>,
    /// The reviewer's agent and model. Required, with `model` set: an
    /// export uses it to leave out a model's claim checks and corrections.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<AgentInfo>,
    /// A short name for the reviewer's own prompt (its brief), such as the
    /// skill's name as listed, "cs:review".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template: Option<String>,
    /// Version of that template: the sha256 (64 lowercase hex characters) of
    /// the brief file as committed. The server checks the format only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_template_version: Option<String>,
    /// The reviewer's own token usage, if known. autobahn-client's
    /// `subagent_usage` tool reads it from a Claude Code subagent's
    /// transcript; pass its result here unchanged. Values outside the
    /// accepted bounds are dropped. Cost is notional, not a charge for
    /// subscription use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<usage::Usage>,
    /// The part of a Claude Code subagent's transcript `usage` was read
    /// from. autobahn-client's `review_attempt` sets it with `usage`; it is
    /// not for a caller to fill in. The server keeps the window, so the
    /// agent's next review counts only messages after it, and removes the
    /// lead-usage rows of that agent inside it, so no message counts twice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_window: Option<lead::ReviewUsageWindow>,
    /// Why the review is recorded without usage, when it was. Kept in the
    /// review's event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_omitted: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct Review {
    pub id: String,
    pub attempt: String,
    pub reviewer: String,
    pub agent: Option<AgentInfo>,
    pub verdict: Verdict,
    pub findings: Vec<String>,
    pub claims: Vec<ClaimCheck>,
    pub corrected_handoff: Option<String>,
    pub corrected_by: Option<AgentInfo>,
    /// The reviewer's prompt template name and version, if it gave them.
    pub prompt_template: Option<String>,
    pub prompt_template_version: Option<String>,
    /// The reviewer's usage, if the review was recorded with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage: Option<usage::Usage>,
    pub created_at: String,
}

/// Whether `name` is a safe branch name to pass to git. A subset of
/// `git check-ref-format --branch`, plus a ban on a leading `-` so the name
/// can never be read as a command-line option.
pub fn valid_branch_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('-')
        && !name.starts_with('/')
        && !name.ends_with('/')
        && !name.ends_with('.')
        && !name.ends_with(".lock")
        && name != "@"
        && !name.contains("..")
        && !name.contains("//")
        && !name.contains("@{")
        && !name.contains("/.")
        && !name.starts_with('.')
        && !name
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c))
}

/// Whether `sha` is 7-64 hex characters.
pub fn valid_commit_sha(sha: &str) -> bool {
    (7..=64).contains(&sha.len()) && sha.chars().all(|c| c.is_ascii_hexdigit())
}

/// Whether `id` has the form of a dispatch job id (autobahn-client's
/// `new_job_id`): `{unix seconds in hex}-{pid}-{counter}-{8 hex digits}`,
/// or the three-part form without the random part that clients before job
/// supervisors wrote.
pub fn is_job_id(id: &str) -> bool {
    let mut parts = id.split('-');
    let (Some(t), Some(pid), Some(n), rnd, None) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return false;
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    !t.is_empty()
        && hex(t)
        && digits(pid)
        && digits(n)
        && rnd.is_none_or(|r| r.len() == 8 && hex(r))
}

/// Which side of a dispatched job holds a job token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobSide {
    /// The process that holds the lease and records the job's handoff and
    /// attempt.
    Supervisor,
    /// The headless agent.
    Worker,
}

impl JobSide {
    pub fn as_str(self) -> &'static str {
        match self {
            JobSide::Supervisor => "supervisor",
            JobSide::Worker => "worker",
        }
    }

    pub fn parse(s: &str) -> Option<JobSide> {
        [JobSide::Supervisor, JobSide::Worker]
            .into_iter()
            .find(|side| side.as_str() == s)
    }
}

/// What `mint_job_token` returns. A token is shown once: the server keeps
/// only its hash. It has no `Debug`, so a log line cannot print one.
#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub struct JobTokens {
    /// Reference of the task the tokens are bound to.
    pub task: String,
    pub job_id: String,
    pub supervisor_token: String,
    /// Null when the job already had tokens: only the supervisor's is
    /// replaced, and the worker's stays as it is.
    pub worker_token: Option<String>,
    /// When the tokens returned here expire (RFC 3339). Each call that sets
    /// or extends the job's lease moves it.
    pub expires_at: String,
}

/// Whether `id` has the form of an attempt group id: `g` followed by a job
/// id's form (docs/design.md, "Attempt groups"). The `g` keeps a group id
/// apart from a job id, whose first part is hex.
pub fn is_group_id(id: &str) -> bool {
    id.strip_prefix('g').is_some_and(is_job_id)
}

/// Remove credentials from a repository URL: all userinfo from http(s)
/// URLs (a token is often the user name), and the password from other
/// `scheme://user:password@` URLs. scp-style `user@host:path` is unchanged.
pub fn redact_repo_url(url: &str) -> String {
    let url = url.trim();
    let Some((scheme, rest)) = url.split_once("://") else {
        return url.to_string();
    };
    let (authority, path) = match rest.find('/') {
        Some(i) => rest.split_at(i),
        None => (rest, ""),
    };
    let Some((userinfo, host)) = authority.rsplit_once('@') else {
        return url.to_string();
    };
    let http = scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https");
    let kept = if http {
        String::new()
    } else {
        match userinfo.split_once(':') {
            Some((user, _)) => format!("{user}@"),
            None => format!("{userinfo}@"),
        }
    };
    format!("{scheme}://{kept}{host}{path}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// AB-5331: `TaskState::ALL` holds every state the enum has. The
    /// schema's list comes from the derive, so a state added to the enum
    /// and not to `ALL` fails here.
    #[test]
    fn all_task_states_are_listed() {
        let schema = serde_json::to_value(schemars::schema_for!(TaskState)).unwrap();
        let names: Vec<&str> = schema["enum"]
            .as_array()
            .expect("TaskState's schema lists its names")
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        let all: Vec<&str> = TaskState::ALL.iter().map(|s| s.as_str()).collect();
        assert_eq!(all, names);
        for s in TaskState::ALL {
            assert_eq!(
                serde_json::to_value(s).unwrap(),
                serde_json::json!(s.as_str())
            );
            assert_eq!(TaskState::parse(s.as_str()), Some(s));
        }
        assert_eq!(TaskState::parse("archived"), None);
    }

    /// AB-5331: done and canceled are closed and nothing else is; a name
    /// this build does not know counts as open.
    #[test]
    fn closed_task_states() {
        let closed: Vec<&str> = TaskState::ALL
            .into_iter()
            .filter(|s| s.is_closed())
            .map(TaskState::as_str)
            .collect();
        assert_eq!(closed, ["done", "canceled"]);
        for s in TaskState::ALL {
            assert_eq!(task_state_closed(s.as_str()), s.is_closed());
        }
        assert!(!task_state_closed("archived"));
        assert!(!task_state_closed(""));
    }

    /// AB-5332: a text is cut by characters, not bytes, and cutting a cut
    /// text again changes nothing.
    #[test]
    fn a_review_text_is_cut_once_by_characters() {
        let full = "é".repeat(REVIEW_MAX_ITEM_CHARS);
        assert_eq!(cut_review_text(&format!(" {full}\n")), full);
        let cut = cut_review_text(&format!("{full}x"));
        assert_eq!(cut, format!("{full}{REVIEW_CUT_MARK}"));
        assert_eq!(cut_review_text(&cut), cut);
    }

    #[test]
    fn branch_names() {
        for ok in ["login", "feat/login", "wip-1", "a.b", "user/feat_2"] {
            assert!(valid_branch_name(ok), "{ok}");
        }
        for bad in [
            "",
            "--upload-pack=touch x",
            "-b",
            "a..b",
            "a b",
            "a~1",
            "a^",
            "a:b",
            "x.lock",
            "/a",
            "a/",
            "a//b",
            "@",
            "a@{1}",
            ".hidden",
            "a/.b",
            "a.",
            "tab\tname",
        ] {
            assert!(!valid_branch_name(bad), "{bad:?}");
        }
    }

    #[test]
    fn credentials_are_removed() {
        assert_eq!(
            redact_repo_url("https://user:ghp_x@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            redact_repo_url("https://ghp_x@github.com/a/b"),
            "https://github.com/a/b"
        );
        assert_eq!(
            redact_repo_url("ssh://git:pw@host:22/a/b"),
            "ssh://git@host:22/a/b"
        );
        for same in [
            "ssh://git@host/a/b",
            "git@github.com:a/b.git",
            "/srv/git/a.git",
            "https://github.com/a/b",
        ] {
            assert_eq!(redact_repo_url(same), same);
        }
    }
}
