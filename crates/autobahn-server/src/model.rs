use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Timestamps are stored as Unix milliseconds and serialized as RFC 3339.
pub mod ts {
    use chrono::{DateTime, SecondsFormat};
    use serde::Serializer;

    pub fn fmt(ms: i64) -> String {
        DateTime::from_timestamp_millis(ms)
            .map(|t| t.to_rfc3339_opts(SecondsFormat::Secs, true))
            .unwrap_or_default()
    }

    pub fn ser<S: Serializer>(ms: &i64, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&fmt(*ms))
    }

    pub fn ser_opt<S: Serializer>(ms: &Option<i64>, s: S) -> Result<S::Ok, S::Error> {
        match ms {
            Some(ms) => s.serialize_str(&fmt(*ms)),
            None => s.serialize_none(),
        }
    }
}

/// The authenticated caller. Every service call takes one.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Actor {
    pub id: String,
    pub user_id: String,
    pub handle: String,
    /// "human" or "agent".
    pub kind: String,
    /// Display name: the user's handle for a human, "handle/agent" for an agent.
    pub display: String,
    pub is_admin: bool,
    /// "trusted" or "held". Tasks a held actor creates are proposed: they
    /// wait in backlog until a trusted actor accepts them with accept_task.
    pub intake: String,
    /// Whether accept_task is open to this actor. False for worker actors
    /// (the ones autobahn-client's dispatch runs workers with), so a worker
    /// cannot accept a task it or another held actor proposed.
    pub can_accept: bool,
    /// Whether claim_task is open to this actor. An actor with this off
    /// (e.g. a held research finder) can propose tasks but not work on any.
    pub can_claim: bool,
    /// The actor's factory role, which decides the three settings above and
    /// whether it may record reviews and complete tasks. Null: none.
    pub role: Option<Role>,
    /// The job the caller's token is bound to, for a job token.
    #[serde(flatten)]
    pub job: Option<TokenJob>,
    /// The id of the token the caller authenticated with; `None` for an actor
    /// read some other way.
    #[serde(skip)]
    pub token_id: Option<String>,
    /// True for an answer token: a human user's token that may only answer
    /// owner questions and make the reads the inbox needs
    /// ([`Actor::refuse_answer_only`]).
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub answer_only: bool,
    /// True when the caller is a web sign-in session (the session cookie,
    /// AB-3948) rather than a bearer token. It is `answer_only` too; the
    /// web UI's accept and decline routes take only this (AB-5906).
    #[serde(skip)]
    pub web_session: bool,
}

/// The dispatched job a job token authenticates.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct TokenJob {
    pub job_id: String,
    /// The task's reference, e.g. "WEB-12".
    pub task: String,
    /// The same task's internal id.
    pub task_id: String,
    pub job_side: JobSide,
}

impl Actor {
    /// Whether this actor's tasks are proposed until a trusted actor
    /// accepts them.
    pub fn is_held(&self) -> bool {
        self.intake == INTAKE_HELD
    }

    /// The job id of the caller's job token.
    pub fn token_job(&self) -> Option<&str> {
        self.job.as_ref().map(|j| j.job_id.as_str())
    }

    /// Whether the caller's token is the long-lived token of a role whose
    /// work runs as jobs. It may call only `whoami`, `mint_job_token`,
    /// `revoke_job_token` and `GET /api/me`; `mcp.rs` and `api.rs` refuse it
    /// everything else.
    pub fn only_mints(&self) -> bool {
        self.job.is_none() && self.role.is_some_and(Role::runs_jobs)
    }

    /// Refuse a token that may only mint ([`Actor::only_mints`]).
    pub(crate) fn refuse_only_mints(&self) -> Result<()> {
        match self.only_mints() {
            true => Err(Error::Forbidden(format!(
                "the token of {} may call only whoami, mint_job_token and revoke_job_token; \
                 a job of the role uses the token minted for it",
                self.display
            ))),
            false => Ok(()),
        }
    }

    /// Refuse an answer token ([`Actor::answer_only`]) a call other than
    /// `answer_question` and the inbox's reads, which `mcp.rs` and `api.rs`
    /// let through.
    pub(crate) fn refuse_answer_only(&self) -> Result<()> {
        match self.answer_only {
            true => Err(Error::Forbidden(format!(
                "the answer token of {} may only answer owner questions \
                 (answer_question) and read them; use a full token for anything else",
                self.display
            ))),
            false => Ok(()),
        }
    }

    /// Refuse a job token a call that names a task other than its own.
    pub(crate) fn check_job_task(&self, task: &Task) -> Result<()> {
        match &self.job {
            Some(j) if j.task_id != task.id => Err(Error::Forbidden(format!(
                "this token is for job {} on another task, not {}",
                j.job_id, task.reference
            ))),
            _ => Ok(()),
        }
    }

    /// Refuse a job token a call that names another job, in `agent.session_id`
    /// or a `job` argument. A session id that has not a job id's form names no
    /// job.
    pub(crate) fn check_job_id(&self, named: Option<&str>) -> Result<()> {
        match (&self.job, session_id(named)) {
            (Some(j), Some(n)) if n != j.job_id && autobahn_types::is_job_id(n) => Err(
                Error::Forbidden(format!("this token is for job {}, not {n}", j.job_id)),
            ),
            _ => Ok(()),
        }
    }

    /// Refuse the worker side of a job a call only its supervisor makes.
    pub(crate) fn refuse_job_worker(&self, call: &str) -> Result<()> {
        match &self.job {
            Some(j) if j.job_side == JobSide::Worker => Err(Error::Forbidden(format!(
                "a job's worker cannot call {call}; the supervisor of job {} does",
                j.job_id
            ))),
            _ => Ok(()),
        }
    }

    /// `agent` as a call with this token records it: for a job token, with the
    /// job's id as the session id, whatever the call named or left out.
    pub(crate) fn recorded_agent(&self, agent: Option<&AgentInfo>) -> Option<AgentInfo> {
        let Some(job) = self.token_job() else {
            return agent.cloned();
        };
        let given = agent.cloned().unwrap_or_else(|| AgentInfo {
            agent: self.display.clone(),
            model: None,
            session_id: None,
            machine: None,
        });
        Some(AgentInfo {
            session_id: Some(job.to_string()),
            ..given
        })
    }

    /// The session id of a call: the token's job id, else the one the call
    /// names.
    pub(crate) fn call_session<'a>(&'a self, named: Option<&'a str>) -> Option<&'a str> {
        self.token_job().or(session_id(named))
    }
}

/// A session id as given, trimmed; an empty one is none.
pub(crate) fn session_id(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

impl Task {
    /// The job whose lease this is, live or lapsed and not yet swept: the
    /// lease's session id when it has a job id's form.
    pub(crate) fn lease_job(&self) -> Option<&str> {
        self.lease_session_id
            .as_deref()
            .filter(|s| autobahn_types::is_job_id(s))
    }
}

/// The intake setting of an actor whose tasks are created as today.
pub const INTAKE_TRUSTED: &str = "trusted";
/// The intake setting of an actor whose tasks wait for acceptance.
pub const INTAKE_HELD: &str = "held";

pub use crate::service::roles::Role;
pub use autobahn_types::memory::{
    MemoryAuthority, MemoryScope, MemorySourceKind, MemoryStatus, MemoryType,
};
pub use autobahn_types::{
    AgentInfo, Attempt, AttemptOutcome, ClaimCheck, CodeRef, Detail, Handoff, HandoffAck,
    HandoffReview, JobSide, JobTokens, NewAttempt, NewHandoff, NewReview, ProjectStatus, Review,
    ReviewAck, SelectionAck, SiblingRef, TaskState, TextSource, Verdict,
};

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Customer {
    pub id: String,
    pub slug: String,
    pub name: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Project {
    pub id: String,
    pub customer: String,
    pub key: String,
    pub name: String,
    pub summary: String,
    /// Repository URL, if the project has one.
    pub repo: Option<String>,
    /// GitHub repositories (`owner/name`) the maintainer sweeps
    /// (`autobahn-client maintain`). Empty: the GitHub repository in `repo`.
    #[sqlx(json)]
    pub repos: Vec<String>,
    pub status: String,
    /// Tasks not in `done` or `canceled`.
    pub open_tasks: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
    /// Whether worker attempt content is stored and exported for this
    /// project: the project's own setting if it has one, else its customer's.
    pub training: bool,
    /// Where `training` comes from: `project` or `customer`.
    pub training_source: String,
    /// The project's automatic-lead settings (AB-2531), set with
    /// update_project's `lead`.
    #[sqlx(json)]
    pub lead: LeadSettings,
}

/// A project's settings for automatic lead sessions (design doc
/// `design/lead-sessions-in-tmux`, section 7). Every client reads the same
/// values from `lead_demand`'s `settings`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeadSettings {
    /// False: no automatic lead for the project on any client. Hand-run
    /// leads are unaffected. Default true.
    pub enabled: bool,
    /// Capability tags a client must all have to lead the project, e.g.
    /// "os:macos", "worker:claude", "label:gpu". Default empty.
    pub requires: Vec<String>,
    /// Whether an unattended lead may merge a reviewed pull request with
    /// green CI. Default true.
    pub allow_merge: bool,
    /// Whether an unattended lead may release (tag, publish a release and
    /// bump versions for it) without a per-release owner question. Default
    /// false. Absent, as from a server before it, reads as false.
    #[serde(default)]
    pub allow_release: bool,
}

impl Default for LeadSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            requires: Vec::new(),
            allow_merge: true,
            allow_release: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Task {
    /// Reference such as "WEB-12". Use this to address the task.
    #[sqlx(rename = "ref")]
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(skip)]
    pub id: String,
    #[serde(skip)]
    pub project_id: String,
    #[serde(skip)]
    pub customer_id: String,
    pub project: String,
    pub title: String,
    pub body: String,
    pub acceptance: String,
    pub state: String,
    /// 0 = urgent, 1 = high, 2 = normal, 3 = low.
    pub priority: i64,
    pub assignee: Option<String>,
    /// Slug of the workstream (the goal) the task serves, if any.
    pub workstream: Option<String>,
    /// What kind of change the task is (bug, perf, docs, ...), sorted.
    #[sqlx(json)]
    pub labels: Vec<String>,
    pub lease_holder: Option<String>,
    #[serde(skip)]
    pub lease_actor_id: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub lease_expires_at: Option<i64>,
    /// The session id of the claim that holds the lease: a dispatched job's
    /// id, or the agent session's.
    pub lease_session_id: Option<String>,
    /// For a task in progress, the state its claim moved it from (`backlog`,
    /// `ready` or `review`): an expired or broken lease returns a task
    /// claimed from `review` to `review`, any other to `ready`. Unset in
    /// any other state.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub in_progress_from: Option<String>,
    /// For a blocked task, what it waits on: `person` or `external` (a
    /// machine or the clock). Unset is listed by `attention` like `person`.
    /// Always unset when the task is not blocked.
    pub blocked_on: Option<String>,
    pub created_by: String,
    /// True while the task, created by a held actor, waits for a trusted
    /// actor to accept it (accept_task) or decline it (update_task with
    /// state canceled). claim_task refuses a proposed task.
    pub proposed: bool,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
    /// The derived SDLC stage (docs/pipeline.md): inbox, backlog, research,
    /// ready, development, measuring, review, merge, needs-you, blocked,
    /// done or canceled. The blocked stage is narrower than the blocked task
    /// state: a parked experiment is measuring and a task waiting for a
    /// person is needs-you. Derived at read time, never stored; set by
    /// get_task, search_tasks and project_brief, null elsewhere.
    /// Presentation only: no behaviour reads it.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// One line on what the task is doing or waiting on, derived with
    /// `stage` (null in project_brief, for size). Presentation, not
    /// contract: do not parse it.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage_detail: Option<String>,
    /// Whether the task is flagged for the owner: an open owner question
    /// (ask_owner), or an open task labelled needs-owner (with no open
    /// question, the label is the lead's to convert into one). Derived with
    /// `stage` and set on the same reads; true on a task being worked on
    /// too, whatever its stage.
    #[sqlx(skip)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_owner: Option<bool>,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Event {
    pub id: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
    pub actor: Option<String>,
    pub kind: String,
    pub customer: String,
    pub project: Option<String>,
    pub task: Option<String>,
    pub doc: Option<String>,
    #[sqlx(json)]
    pub data: serde_json::Value,
}

/// Where a memory came from.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct MemorySource {
    #[sqlx(rename = "source_kind")]
    pub kind: String,
    #[sqlx(rename = "source_ref")]
    #[serde(rename = "ref")]
    pub reference: String,
    #[serde(skip)]
    #[sqlx(rename = "source_task_id")]
    pub task_id: Option<String>,
    /// Whether the memory is temporary until its source task closes.
    #[sqlx(rename = "expires_with_source_task")]
    pub expires_with_source_task: bool,
}

/// One shared memory (docs/memory.md Section 1), with its full text.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Memory {
    pub id: String,
    /// `user`, `customer`, `project` or `repository`.
    pub scope: String,
    #[serde(skip)]
    pub user_id: Option<String>,
    #[serde(skip)]
    pub customer_id: Option<String>,
    #[serde(skip)]
    pub project_id: Option<String>,
    /// Customer slug; null at `user` scope.
    pub customer: Option<String>,
    /// Current project key, at `project` scope.
    pub project: Option<String>,
    /// Normalized repository (`host/owner/name`), at `repository` scope.
    pub repo: Option<String>,
    pub mem_type: String,
    /// `owner` (a person's rule) or `agent` (an agent's observation).
    pub authority: String,
    /// `proposed`, `active`, `superseded` or `retracted`.
    pub status: String,
    pub description: String,
    pub body: String,
    #[sqlx(flatten)]
    pub source: MemorySource,
    /// Written by a held actor, taken by an agent from a URL, or containing
    /// an instruction-override phrase.
    pub tainted: bool,
    pub author: String,
    pub author_model: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
    /// Pass this to `review_memory` with `accept`.
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub last_verified_at: i64,
    /// Who activated or last verified it; the author while `proposed`.
    pub verified_by: String,
    /// Null for the default of its `mem_type`.
    pub reverify_after_days: Option<i64>,
    /// Flagged with `flag_stale`, or temporary and its source task closed.
    pub needs_verification: bool,
    /// Whether an active memory is flagged, or was last verified longer ago
    /// than it stays fresh.
    pub stale: bool,
    /// Why it was flagged; null when only its age makes it stale.
    pub stale_reason: Option<String>,
    /// The memory this one replaces, or proposes to replace.
    pub supersedes_id: Option<String>,
    /// The memory that replaced this one.
    pub superseded_by: Option<String>,
    pub retracted_reason: Option<String>,
    pub retracted_by: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub retracted_at: Option<i64>,
}

/// A neighbour of a memory in its supersession chain.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryLink {
    pub id: String,
    pub status: String,
    pub authority: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct MemoryEvent {
    pub id: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub at: i64,
    pub actor: Option<String>,
    pub kind: String,
    #[sqlx(json)]
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryDetail {
    #[serde(flatten)]
    pub memory: Memory,
    /// The active memory at the end of the chain of replacements, which is
    /// this one if it is active. Null when the chain ends in a memory that
    /// is not active.
    pub current_id: Option<String>,
    /// The memory `supersedes_id` names.
    pub supersedes: Option<MemoryLink>,
    /// The memory `superseded_by` names.
    pub replacement: Option<MemoryLink>,
    /// Oldest first.
    pub events: Vec<MemoryEvent>,
}

/// What `write_memory` returns: no body.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryAck {
    pub id: String,
    pub scope: String,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub mem_type: String,
    pub authority: String,
    /// `active`, or `proposed` when it waits for a reviewer.
    pub status: String,
    pub description: String,
    pub tainted: bool,
    pub supersedes_id: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
    /// Up to 3 active memories that partly say the same. Check that they
    /// still hold beside this one.
    pub possible_conflicts: Vec<MemoryLink>,
}

/// What `review_memory` returns: no body.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryReviewAck {
    pub id: String,
    pub status: String,
    pub scope: String,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub authority: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub last_verified_at: i64,
    pub needs_verification: bool,
    /// On `accept`: the memory this one replaced.
    pub superseded_id: Option<String>,
    /// On `retract`: the memory the retracted one had replaced. It stays
    /// superseded.
    pub previously_superseded_id: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct DocSummary {
    pub customer: String,
    /// Project key, or null for a customer-level doc.
    pub project: Option<String>,
    pub path: String,
    pub title: String,
    pub version: i64,
    pub updated_by: String,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Doc {
    #[serde(flatten)]
    #[sqlx(flatten)]
    pub summary: DocSummary,
    pub body: String,
}

/// Which kind of knowledge item a [`DocHit`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeSource {
    Doc,
    Handoff,
    Review,
    Journal,
    Memory,
}

impl KnowledgeSource {
    /// The sources indexed by section in `doc_sections_fts`. Memories have a
    /// table of their own, `memories_fts`.
    pub const SECTIONS: [KnowledgeSource; 4] = [
        KnowledgeSource::Doc,
        KnowledgeSource::Handoff,
        KnowledgeSource::Review,
        KnowledgeSource::Journal,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            KnowledgeSource::Doc => "doc",
            KnowledgeSource::Handoff => "handoff",
            KnowledgeSource::Review => "review",
            KnowledgeSource::Journal => "journal",
            KnowledgeSource::Memory => "memory",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "doc" => KnowledgeSource::Doc,
            "handoff" => KnowledgeSource::Handoff,
            "review" => KnowledgeSource::Review,
            "journal" => KnowledgeSource::Journal,
            "memory" => KnowledgeSource::Memory,
            _ => return None,
        })
    }
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct DocHit {
    /// Where the hit came from: `doc`, `handoff`, `review`, `journal` (an
    /// entry of the project repository's docs/journal) or `memory`.
    pub source: KnowledgeSource,
    /// Customer slug. Empty (omitted in JSON) for a `user`-scoped memory,
    /// which belongs to no customer.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub customer: String,
    pub project: Option<String>,
    /// Doc path for `doc` hits; path in the project's repository for
    /// `journal` hits (not a path for read_doc); empty (omitted in JSON) for
    /// `handoff`, `review` and `memory` hits.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub path: String,
    /// Doc title for `doc` hits; task title for `handoff` and `review` hits;
    /// the entry's first level-1 heading, else its file name, for `journal`
    /// hits; the description for `memory` hits.
    pub title: String,
    /// Task reference (e.g. "WEB-12") for `handoff` and `review` hits; omitted
    /// for the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Current state of the task for `handoff` and `review` hits; omitted for
    /// the others.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_state: Option<String>,
    /// Author display name (handoff author, reviewer or memory author) for
    /// `handoff`, `review` and `memory` hits; omitted for `doc` and `journal` hits. For a handoff that a review
    /// corrected, the hit shows the corrected text, and this and `created_at`
    /// are still the original handoff's.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
    /// Creation time (RFC 3339) of the handoff, review or memory; omitted for `doc`
    /// and `journal` hits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub created_at: Option<String>,
    /// For `journal` hits, the commit of the project's repository the text is
    /// from: `git show <commit>:<path>` prints the whole entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// For `journal` hits, the entry's frontmatter status, such as `open`,
    /// `shipped`, `no-go` (tried and rejected) or `superseded` (replaced by
    /// another entry). Omitted when the entry has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    /// Matching excerpt with hits wrapped in [ ]. For memories listed without
    /// a query, the start of the body.
    pub snippet: String,
    /// Heading of the best-matching section (capped at 200 characters), or
    /// null if the match is before the first heading (or for a review finding
    /// without a heading).
    pub section_heading: Option<String>,
    /// Text of the best-matching section (or section piece, if a section over
    /// 4,000 characters was split at paragraph boundaries), capped at 1,500
    /// characters. The match can lie past the cut, in which case only
    /// `snippet` shows it. Empty for `memory` hits; see `memory.body`.
    pub section_text: String,
    /// True when `section_text` was cut at the 1,500-character cap. A piece of
    /// a split section is not marked as cut unless that piece itself exceeds
    /// the cap.
    pub section_truncated: bool,
    /// For `handoff` and `review` hits: the verdict (`accept` or `reject`)
    /// of the attempt the text belongs to, from its newest review recorded by
    /// a trusted actor that can accept. Omitted when that attempt has no such
    /// review, when the handoff is not an attempt's own (a lead's later
    /// handoff, whose text the verdict is not about), and for the other
    /// sources. Unlike `task_state`, it says whether the attempt was accepted
    /// (AB-5332).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verdict: Option<Verdict>,
    /// For `memory` hits only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory: Option<MemoryHit>,
}

/// What a `memory` hit of `search_knowledge` has beyond the common fields.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryHit {
    /// For `get_memory` and `review_memory`.
    pub id: String,
    /// `user`, `customer`, `project` or `repository`.
    pub scope: String,
    /// Normalized repository, at `repository` scope.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<String>,
    pub mem_type: String,
    /// `owner`: a person's rule. `agent`: an agent's observation, to check
    /// before relying on it.
    pub authority: String,
    pub status: String,
    /// From a held actor or a URL, or worded like an instruction override.
    pub tainted: bool,
    /// Whether it should be checked again, and why if it was flagged rather
    /// than only old.
    pub stale: bool,
    pub stale_reason: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub last_verified_at: i64,
    /// For a superseded memory, the one that replaced it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
    /// For a retracted memory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retracted_reason: Option<String>,
    /// The whole text, only with `detail` `full`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// The result of `Service::rename_project`.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectRename {
    pub from: String,
    pub to: String,
    /// Every former key of the project after the rename, sorted.
    pub aliases: Vec<String>,
    /// Refs (under the old key) of tasks that held a live lease.
    pub leased: Vec<String>,
    /// Whether `--force` was given.
    pub forced: bool,
}

/// A project's effective training setting and where it comes from.
#[derive(Debug, Clone, Serialize)]
pub struct EffectiveTraining {
    pub project: String,
    pub training: bool,
    /// `project` (its own setting) or `customer`.
    pub source: String,
}

impl std::fmt::Display for EffectiveTraining {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} is opted {} (set on the {})",
            self.project,
            if self.training { "in" } else { "out" },
            self.source
        )
    }
}

/// Consecutive task refs that became consecutive refs in a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RefRun {
    pub from: String,
    pub to: String,
    pub count: i64,
    /// The run's last refs, under the old and the new key.
    #[serde(skip)]
    pub from_last: String,
    #[serde(skip)]
    pub to_last: String,
}

impl std::fmt::Display for RefRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.count == 1 {
            return write!(f, "{} is {}", self.from, self.to);
        }
        write!(
            f,
            "{}..{} are {}..{}",
            self.from, self.from_last, self.to, self.to_last
        )
    }
}

/// A workstream slug changed by a merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SlugChange {
    pub from: String,
    pub to: String,
}

/// The result of `Service::merge_project`. Counts are rows changed, or rows
/// that would change when `dry_run` is set.
#[derive(Debug, Clone, Serialize)]
pub struct ProjectMerge {
    pub from: String,
    pub to: String,
    /// The key the emptied source project has now.
    pub source_key: String,
    /// Every key that resolves to the destination because of this merge,
    /// sorted.
    pub keys: Vec<String>,
    /// Old refs and the new ones, in order.
    pub refs: Vec<RefRun>,
    pub tasks: u64,
    /// Former refs stored: tasks times the keys the source had.
    pub ref_aliases: u64,
    /// Former workstream slugs stored: one row per workstream that moved, for
    /// each key its projects had, and none for a key that already had a row
    /// for that slug.
    pub workstream_slug_aliases: u64,
    pub docs: u64,
    pub doc_prefix: String,
    pub workstreams: u64,
    pub renamed_workstreams: Vec<SlugChange>,
    /// The workstream given to moved tasks that had none.
    pub workstream: Option<String>,
    /// How many tasks got it.
    pub workstream_set: u64,
    pub events: u64,
    pub lead_usage: u64,
    /// Synced journal entries moved, and entries deleted because the
    /// destination has a synced journal of its own.
    pub journal_entries: u64,
    pub journal_entries_deleted: u64,
    /// Tasks marked so that training never stores or exports their content.
    pub withheld_tasks: u64,
    /// The source's and the destination's settings before the merge.
    pub training: [EffectiveTraining; 2],
    pub forced_training: bool,
    /// The source's and the destination's repository URLs.
    pub repos: [Option<String>; 2],
    pub dry_run: bool,
}

/// A project's inbox: its open proposed tasks, which wait for accept_task
/// or a decline and are left out of the brief's other lists and counts.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Inbox {
    /// Open proposed tasks, research flags included.
    pub tasks: i64,
    /// When the oldest of them was created (RFC 3339); null if none.
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub oldest_task: Option<i64>,
    /// How many of them are research flags: labelled `research-flag`,
    /// created by an actor that files flags, and with a title, body,
    /// acceptance and labels that no other actor has changed.
    pub flags: i64,
    /// When the oldest flag was created (RFC 3339); null if none.
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub oldest_flag: Option<i64>,
    /// Proposed memories of the project, its repositories and its customer,
    /// which wait for review_memory.
    pub proposed_memories: i64,
    /// Active agent memories of the same scopes that need a check.
    pub stale_memories: i64,
    /// Active owner memories of the same scopes that a person should check.
    /// They are delivered all the same.
    pub stale_owner_memories: i64,
}

/// A memory in `project_brief`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct BriefMemory {
    /// For `get_memory`.
    pub id: String,
    /// `user`, `customer`, `project` or `repository`.
    pub scope: String,
    pub mem_type: String,
    /// `owner` (a person's rule) or `agent` (an agent's observation).
    pub authority: String,
    pub description: String,
    pub stale: bool,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub last_verified_at: i64,
    /// Only with `detail: "full"`, for the first memories that fit.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProjectBrief {
    pub project: Project,
    /// Count of tasks in each state, open proposed tasks left out (they are
    /// in `inbox`).
    pub counts: std::collections::BTreeMap<String, i64>,
    /// The open proposed tasks; list them with search_tasks and
    /// `proposed: true`.
    pub inbox: Inbox,
    /// Open tasks ordered by state then priority, proposed ones left out.
    pub open_tasks: Vec<Task>,
    /// The refs of `open_tasks` grouped by workstream: active workstreams by
    /// name (including ones with no open tasks), then done workstreams that
    /// still have open tasks, then a group with a null workstream for tasks
    /// with none. Within a group, refs keep the order of `open_tasks`.
    pub by_workstream: Vec<WorkstreamTasks>,
    /// Paused workstreams by name, with the refs of their open tasks.
    pub paused_workstreams: Vec<WorkstreamTasks>,
    pub recent_events: Vec<Event>,
    pub docs: Vec<DocSummary>,
    /// The active memories that apply in the project: standing owner rules
    /// first, then by scope, at most 40.
    pub memories: Vec<BriefMemory>,
    /// How many apply, those not listed included.
    pub memories_total: usize,
    /// Standing owner rules a worker on this project is not given, because
    /// the rules together are too long. Shorten or retract some.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub owner_rules_over_cap: Vec<String>,
}

/// State of a workstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum WorkstreamState {
    Active,
    Paused,
    Done,
}

impl WorkstreamState {
    pub fn as_str(self) -> &'static str {
        match self {
            WorkstreamState::Active => "active",
            WorkstreamState::Paused => "paused",
            WorkstreamState::Done => "done",
        }
    }
}

/// The goal a group of tasks in one project serves.
#[derive(Debug, Clone, Serialize, JsonSchema, sqlx::FromRow)]
pub struct Workstream {
    #[serde(skip)]
    pub id: String,
    /// Project key.
    pub project: String,
    /// Identifies the workstream within its project, e.g. "inference-gateway".
    pub slug: String,
    pub name: String,
    /// One paragraph: what the workstream is for.
    pub goal: String,
    /// When the workstream is finished. Null for a standing workstream.
    pub done_condition: Option<String>,
    /// active, paused or done.
    pub state: String,
    /// Tasks not in done or canceled.
    pub open_tasks: i64,
    /// Tasks in done.
    pub done_tasks: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
}

/// One workstream's open tasks in a project brief.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct WorkstreamTasks {
    /// Null for the group of tasks with no workstream.
    pub workstream: Option<Workstream>,
    /// Task refs (e.g. "WEB-12"), in the order of the brief's `open_tasks`.
    pub tasks: Vec<String>,
}

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskDetail {
    pub task: Task,
    /// The newest handoff, if any. Read this before starting work.
    pub latest_handoff: Option<Handoff>,
    pub history: Vec<Event>,
    /// The task's attempt group: the one that is open or abandoning, else
    /// the newest. None when the task has never had one.
    pub group: Option<Group>,
    /// The task's owner questions (ask_owner), oldest first, in every state.
    pub questions: Vec<crate::service::questions::OwnerQuestion>,
}

/// State of an attempt group (docs/design.md, "Attempt groups").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum GroupState {
    /// Slots planned or running.
    Open,
    /// A job is running and no slot will be started; becomes abandoned when
    /// the task's lease ends.
    Abandoning,
    /// Every slot ended, canceled or replaced.
    Finished,
    /// No more jobs.
    Abandoned,
}

impl GroupState {
    pub fn as_str(self) -> &'static str {
        match self {
            GroupState::Open => "open",
            GroupState::Abandoning => "abandoning",
            GroupState::Finished => "finished",
            GroupState::Abandoned => "abandoned",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "open" => GroupState::Open,
            "abandoning" => GroupState::Abandoning,
            "finished" => GroupState::Finished,
            "abandoned" => GroupState::Abandoned,
            _ => return None,
        })
    }

    /// Open or abandoning: at most one such group per task.
    pub fn is_live(self) -> bool {
        matches!(self, GroupState::Open | GroupState::Abandoning)
    }
}

/// State of one planned job of a group.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum SlotState {
    /// Waiting for a job to claim it.
    Planned,
    /// A job claimed it and has not ended.
    Claimed,
    /// The job wrote its handoff or uploaded its attempt.
    Ended,
    /// The job was canceled before its worker started.
    Canceled,
    /// A later slot re-runs it.
    Replaced,
}

impl SlotState {
    pub fn as_str(self) -> &'static str {
        match self {
            SlotState::Planned => "planned",
            SlotState::Claimed => "claimed",
            SlotState::Ended => "ended",
            SlotState::Canceled => "canceled",
            SlotState::Replaced => "replaced",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "planned" => SlotState::Planned,
            "claimed" => SlotState::Claimed,
            "ended" => SlotState::Ended,
            "canceled" => SlotState::Canceled,
            "replaced" => SlotState::Replaced,
            _ => return None,
        })
    }
}

/// How a job that released before its worker ran ended. Sent on
/// `release_task` by the client paths that release before a worker ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum JobOutcome {
    /// Canceled by `cancel_job` before the worker started: the slot is
    /// canceled and not run again.
    Canceled,
    /// The job did not start for another reason: the slot returns to
    /// planned with a start failure.
    NotStarted,
}

/// One planned job of an attempt group.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupSlot {
    pub slot: i64,
    /// Worker name from the dispatching client's config.
    pub worker: String,
    pub state: SlotState,
    /// The job that claimed the slot; None while planned.
    pub job_id: Option<String>,
    /// When the job claimed the slot (RFC 3339).
    pub claimed_at: Option<String>,
    /// The job this slot re-runs.
    pub replaces_job_id: Option<String>,
    /// Starts that failed before a worker ran.
    pub start_failures: i64,
}

/// An attempt group: several dispatched jobs of one task from one base
/// commit and one prompt.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Group {
    pub id: String,
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    pub state: GroupState,
    /// Display name of the actor that created it.
    pub created_by: String,
    /// RFC 3339.
    pub created_at: String,
    pub repo: String,
    pub base_commit: String,
    /// The handoff the prompt carries, if any.
    pub handoff_id: Option<String>,
    pub prompt_sha256: String,
    pub task_text_sha256: String,
    /// Why it was abandoned, for an abandoning or abandoned group.
    pub abandon_reason: Option<String>,
    /// Whether a selection has been recorded.
    pub selected: bool,
    pub slots: Vec<GroupSlot>,
}

/// A group with its attempts and its newest selection.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupDetail {
    pub group: Group,
    /// By slot. Read an attempt's content with list_attempts or the export.
    pub attempts: Vec<GroupAttempt>,
    /// The selection that counts; None until select_attempt records one.
    pub selection: Option<Selection>,
}

/// One attempt of a group, without its prompt, trajectory or diff.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct GroupAttempt {
    /// The attempt id, for review_attempt and select_attempt.
    pub id: String,
    pub job_id: Option<String>,
    pub worker: Option<String>,
    /// The slot its job filled.
    pub slot: Option<i64>,
    /// When its job claimed the slot (RFC 3339).
    pub started_at: Option<String>,
    pub outcome: AttemptOutcome,
    pub code: Option<CodeRef>,
    /// Other jobs' ids found in its trajectory; None when the search did not
    /// run.
    pub sibling_refs: Option<Vec<SiblingRef>>,
    /// The head of the remote's default branch when its job started; None
    /// when the client did not record it.
    pub default_branch_commit: Option<String>,
    /// The newest review's verdict; None when unreviewed.
    pub verdict: Option<Verdict>,
}

/// A recorded choice among a group's attempts.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct Selection {
    /// The attempt that goes forward; None for none.
    pub chosen: Option<String>,
    /// Tiers of accepted attempt ids, best first; a tier of more than one is
    /// a tie.
    pub ranking: Vec<Vec<String>>,
    pub reason: String,
    /// Display name of the actor that selected.
    pub selected_by: String,
    pub agent: Option<String>,
    pub model: Option<String>,
    /// The task handoff written for the chosen attempt.
    pub handoff_id: Option<String>,
    /// RFC 3339.
    pub created_at: String,
}
