//! MCP server. Each tool resolves the calling [`Actor`] from the HTTP request
//! (inserted by the bearer-token middleware in `api.rs`) and calls the
//! service layer. Errors are returned as tool errors with the message text,
//! so the model can read why a call failed.

use axum::http::request::Parts;
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::{Extension, ToolCallContext};
use rmcp::handler::server::wrapper::{Json, Parameters};
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler, tool, tool_handler, tool_router};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::brief::{MemoryView, ProjectBriefShort, ProjectBriefView, TaskAck, TaskItem, TaskView};
use crate::model::{
    Actor, AgentInfo, Attempt, Customer, Detail, Doc, DocHit, DocSummary, Group, GroupDetail,
    GroupState, Handoff, HandoffAck, JobOutcome, JobTokens, KnowledgeSource, MemoryAck,
    MemoryAuthority, MemoryReviewAck, MemoryScope, MemorySourceKind, MemoryStatus, MemoryType,
    NewHandoff, NewReview, Project, ProjectStatus, ReviewAck, SelectionAck, Task, TaskState,
    Workstream, WorkstreamState,
};
use crate::papers::{GetPaperArgs, PaperHits, PaperText, SearchPapersArgs};
use crate::service::accounting::{
    AttemptUsage, LeadMark, NewLeadUsage, ProjectUsage, RecordedLeadUsage, TaskUsage, UsageByDay,
};
use crate::service::clients::{ClientInfo, LeadSettingsUpdate, NewClientRegistration};
use crate::service::lead_demand::{LeadDemand, LeadDemandQuery};
use crate::service::leads::{LeadClaim, LeadLease, LeadRelease, NewLeadClaim, NewLeadRelease};
use crate::service::questions::{AskedQuestion, NewAnswer, NewQuestion, OwnerQuestion};
use crate::service::scorecard::Scorecard;
use crate::service::stuck::{StuckReport, StuckSilence};
use crate::service::{
    AttentionItem, CatchUp, CatchUpQuery, ClaimOptions, DocScope, GroupClaim, GroupJobsAdded,
    KnowledgeQuery, MemoryFilter, MemoryReview, MemoryReviewAction, MemoryRoute, NewGroup,
    NewMemory, NewSelection, NewTask, NewWorkstream, Service, TaskFilter, TaskPatch,
    WorkstreamPatch,
};
use crate::web::research_client::ResearchClient;

const INSTRUCTIONS: &str = "autobahn tracks tasks and project knowledge for a team of people and agents.

Orient first: call project_brief for the project you are working on. It returns the summary, open tasks, recent activity and the doc index.

For a task you pick up or claim: call log_progress as you go (each call extends your lease; a lease expires after 30 minutes without progress and a task in progress returns to ready, or to review if it was claimed from review), and call complete_task with a summary of what you did when the task is done.

For a task whose work is in a git repository, use the autobahn-client MCP server when it is connected. Its pickup claims the task and checks out the latest handoff's commit. Its checkpoint commits, pushes and records the handoff against the pushed commit; with release, it also gives the task up. Its complete calls complete_task, then deletes the task's merged branches; use it instead of complete_task for such a task. Do not call claim_task, write_handoff or release_task yourself for such a task: write_handoff does not check that the commit was pushed.

Without autobahn-client, or for a task with no git repository: claim_task to take the lease. To save a checkpoint, push any work and call write_handoff. To stop without finishing, push and call release_task with a handoff.

Handoffs: pickup and claim_task return the task's latest handoff. Read it before doing anything else; it is the previous worker's account of what is done, what was decided and what is left, and code.commit is where their work is. A handoff body is markdown with these sections: Goal, Done, Decisions (and why), Ruled out, Left to do, Open questions, How to verify. Write it for a reader with none of your context, who may be a different agent. Set code to the pushed commit, and agent to your agent name, model and session id.

If you are a headless worker started by autobahn-client's dispatch, the job's supervisor process holds the task's lease and records your handoff. Do not call claim_task, write_handoff, release_task or complete_task, and do not call the client's pickup, checkpoint, complete or dispatch.

When the work you are asked to do matches a ready task in the project (check project_brief or search_tasks), pick that task up before starting, with the client's pickup when the work is in a git repository, so the work is tracked; checkpoint before stopping so it leaves a handoff.

Before starting work, search_knowledge for relevant context. When you learn something the next person needs (a decision, a gotcha, how to run something), write it to a doc with write_doc. Always pass base_version when updating a doc.

Tasks are referenced as KEY-N, e.g. WEB-12. Priority: 0 urgent, 1 high, 2 normal, 3 low.";

#[derive(Clone)]
pub struct Mcp {
    svc: Service,
    /// The paper corpus `search_papers` and `get_paper` proxy, from
    /// `serve --researcher-url`; `None` when it is not set.
    research: Option<ResearchClient>,
    tool_router: ToolRouter<Self>,
}

impl Mcp {
    pub fn new(svc: Service) -> Self {
        Self {
            svc,
            research: None,
            tool_router: Self::tool_router(),
        }
    }

    /// The same server with `search_papers` and `get_paper` answered from
    /// `research`.
    pub fn with_research(mut self, research: Option<ResearchClient>) -> Self {
        self.research = research;
        self
    }
}

/// The tools open to the long-lived token of a role that runs jobs
/// ([`Actor::only_mints`]). `call_tool` refuses it every other one.
const ROLE_TOKEN_TOOLS: [&str; 3] = ["whoami", "mint_job_token", "revoke_job_token"];

/// The tools open to an answer token ([`Actor::answer_only`]). `call_tool`
/// refuses it every other one.
const ANSWER_TOKEN_TOOLS: [&str; 3] = ["whoami", "answer_question", "get_question"];

/// The calling actor.
fn actor(parts: &Parts) -> Result<Actor, String> {
    parts
        .extensions
        .get::<Actor>()
        .cloned()
        .ok_or_else(|| "unauthenticated".to_string())
}

type Out<T> = Result<Json<T>, String>;

fn out<T>(r: crate::error::Result<T>) -> Out<T> {
    r.map(Json).map_err(|e| e.tool_text())
}

#[derive(Serialize, JsonSchema)]
pub struct List<T> {
    pub items: Vec<T>,
}

fn list<T>(r: crate::error::Result<Vec<T>>) -> Out<List<T>> {
    out(r.map(|items| List { items }))
}

/// `search_tasks`' result.
#[derive(Serialize, JsonSchema)]
pub struct TaskList {
    pub items: Vec<TaskItem>,
    /// Only when `cursor` was given: the cursor for the next page, "" after
    /// the last one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct WhoAmI {
    pub actor: Actor,
    pub customers: Vec<Customer>,
}

#[derive(Deserialize, JsonSchema)]
pub struct MintJobTokenArgs {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// The dispatched job's id.
    pub job: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct RevokeJobTokenArgs {
    /// The dispatched job's id.
    pub job: String,
}

#[derive(Serialize, JsonSchema)]
pub struct RevokedJobTokens {
    pub job_id: String,
    pub revoked: u64,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListProjectsArgs {
    /// Customer slug to filter by.
    pub customer: Option<String>,
    /// Include paused and done projects. Merged-away projects are never
    /// listed.
    #[serde(default)]
    pub include_inactive: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct ProjectArg {
    /// Project key, e.g. "WEB".
    pub project: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct BriefArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    /// `brief` (default): open tasks as ref, title, state, priority,
    /// assignee and a 200-character body excerpt, and the 5 newest events.
    /// `full`: whole tasks and the 20 newest events.
    pub detail: Option<Detail>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateCustomerArgs {
    /// Lowercase slug, e.g. "acme".
    pub slug: String,
    pub name: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateProjectArgs {
    /// Customer slug the project belongs to.
    pub customer: String,
    /// Short uppercase key used in task references, e.g. "WEB".
    pub key: String,
    pub name: String,
    /// What the project is and what done looks like. Markdown.
    #[serde(default)]
    pub summary: String,
    /// Repository URL as given to `git clone`.
    pub repo: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateProjectArgs {
    pub project: String,
    pub name: Option<String>,
    /// Replaces the summary. Markdown.
    pub summary: Option<String>,
    pub status: Option<ProjectStatus>,
    /// Repository URL. Empty string clears it.
    pub repo: Option<String>,
    /// GitHub repositories (`owner/name`) autobahn-client's maintainer
    /// sweeps for new issues, PRs, CI state, alerts and stale branches.
    /// Replaces the list; an empty list makes it sweep the GitHub repository
    /// in repo.
    pub repos: Option<Vec<String>>,
    /// Automatic-lead settings; each field left out keeps its value.
    /// enabled (default true): false means no automatic lead on any client:
    /// lead_demand says needed false and claim_lead refuses a launch
    /// reservation; hand-run leads are unaffected.
    /// requires (default []): capability tags a client must all have, e.g.
    /// "os:macos", "worker:claude", "label:gpu". allow_merge (default
    /// true): whether an unattended lead may merge. allow_release (default
    /// false): whether an unattended lead may release (tag, publish a
    /// release, bump versions for it) without a per-release owner question.
    pub lead: Option<LeadSettingsUpdate>,
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchTasksArgs {
    /// Words to match in title, body or acceptance criteria.
    pub query: Option<String>,
    pub project: Option<String>,
    pub customer: Option<String>,
    /// Only these states. If empty, see open_only.
    #[serde(default)]
    pub states: Vec<TaskState>,
    /// Exclude done and canceled tasks. Default true.
    pub open_only: Option<bool>,
    /// Only tasks assigned to or leased by you (any of your user's actors).
    #[serde(default)]
    pub mine: bool,
    /// Only tasks in the workstream with this slug. Empty string: only tasks
    /// with no workstream.
    pub workstream: Option<String>,
    /// Only tasks carrying this label.
    pub label: Option<String>,
    /// true: only proposed tasks (waiting for accept_task, or declined);
    /// false: only tasks that are not proposed. Omitted: both.
    pub proposed: Option<bool>,
    /// Default 50, at most 500. With `cursor`, the page size.
    pub limit: Option<i64>,
    /// `brief` (default): ref, title, state, priority, assignee and a
    /// 200-character body excerpt. `full`: whole tasks.
    pub detail: Option<Detail>,
    /// Read every match in pages: "" for the first page, then the previous
    /// result's next_cursor with the same filters, until next_cursor is "".
    /// Pages are in creation order, not state and priority order.
    pub cursor: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskRef {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// `full` (default): the task, its latest handoff and its whole history.
    /// `brief`: the task, the latest handoff without its body, the newest 10
    /// history events and the number of events of each kind.
    pub detail: Option<Detail>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateTaskArgs {
    pub project: String,
    pub title: String,
    /// Context and details. Markdown.
    #[serde(default)]
    pub body: String,
    /// How to tell the task is done. Markdown.
    #[serde(default)]
    pub acceptance: String,
    /// 0 urgent, 1 high, 2 normal (default), 3 low.
    pub priority: Option<i64>,
    /// Default backlog. Use ready if someone can pick it up now.
    pub state: Option<TaskState>,
    /// Slug of the workstream (the goal) the task serves, in the same
    /// project. See list_workstreams.
    pub workstream: Option<String>,
    /// What kind of change it is, e.g. bug, perf, docs, test. Lower-case,
    /// 1-32 characters of a-z, 0-9, '-', '_' or '.'; at most 10.
    #[serde(default)]
    pub labels: Vec<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateTaskArgs {
    pub task: String,
    pub title: Option<String>,
    pub body: Option<String>,
    pub acceptance: Option<String>,
    pub priority: Option<i64>,
    /// New state. Setting a state clears any lease. Use claim_task for in_progress.
    pub state: Option<TaskState>,
    /// Actor name ("alice" or "alice/claude-code"). Empty string unassigns.
    pub assignee: Option<String>,
    /// Workstream slug in the task's project. Empty string clears it.
    pub workstream: Option<String>,
    /// Replaces all of the task's labels. An empty list removes them.
    pub labels: Option<Vec<String>>,
    /// What a blocked task waits on: "person" (a decision or action only a
    /// person can give) or "external" (a machine or the clock; attention
    /// leaves it out). Empty string clears it. Only for a blocked task, or
    /// together with state blocked; not for a held actor. Leaving blocked
    /// clears it.
    pub blocked_on: Option<String>,
    /// Edit even though another actor holds the lease. Recorded in the history.
    #[serde(default)]
    pub force: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct AcceptTaskArgs {
    pub task: String,
    /// The task's updated_at as you read it (from get_task), RFC 3339. The
    /// call is refused if the task changed since, so you accept the text
    /// you read.
    pub updated_at: String,
    /// backlog (default) or ready.
    pub state: Option<TaskState>,
    /// 0 urgent, 1 high, 2 normal, 3 low. Omit to keep the creator's.
    pub priority: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CreateWorkstreamArgs {
    /// Project key.
    pub project: String,
    /// Identifies the workstream within the project: 1-40 characters of a-z,
    /// 0-9 or '-', e.g. "inference-gateway". Cannot be changed later.
    pub slug: String,
    pub name: String,
    /// One paragraph: what the workstream is for.
    #[serde(default)]
    pub goal: String,
    /// When the workstream is finished. Omit for a standing workstream.
    pub done_condition: Option<String>,
    /// Default active.
    pub state: Option<WorkstreamState>,
}

#[derive(Deserialize, JsonSchema)]
pub struct UpdateWorkstreamArgs {
    /// Project key.
    pub project: String,
    /// The workstream's slug.
    pub workstream: String,
    pub name: Option<String>,
    pub goal: Option<String>,
    /// Empty string clears it, making the workstream standing.
    pub done_condition: Option<String>,
    pub state: Option<WorkstreamState>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListWorkstreamsArgs {
    /// Project key.
    pub project: String,
    /// Only workstreams in this state. Default all.
    pub state: Option<WorkstreamState>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClaimArgs {
    pub task: String,
    /// Lease length, 1-480 minutes. Default 30.
    pub lease_minutes: Option<i64>,
    /// Your agent name, model and session id.
    pub agent: Option<AgentInfo>,
    /// Attempt group id, for a dispatched job filling a group slot. Needs
    /// slot, and agent.session_id set to the job id.
    pub group: Option<String>,
    /// The group slot the job fills.
    pub slot: Option<i64>,
    /// Hide shared memories from you until this lease ends, for a dispatched
    /// job that measures work without them. Claiming the task again does not
    /// turn it off. Default false.
    #[serde(default)]
    pub suppress_memories: bool,
    /// For a dispatch over the lease of a job that already recorded a failed
    /// attempt at the task: that job's id, from the lease's session id. The
    /// claim verifies the attempt (the job's newest, recorded by the lease's
    /// actor) and breaks the lease atomically, returning a task claimed from
    /// review to review first; when the named job does not hold the lease
    /// or its newest attempt did not fail, the claim is refused as without
    /// this field.
    pub over_failed_job: Option<String>,
}

#[derive(Serialize, JsonSchema)]
pub struct Claim {
    pub task: Task,
    /// The newest handoff for this task. Read it before starting.
    pub latest_handoff: Option<Handoff>,
}

/// A checkpoint for a task you hold: the task reference plus the handoff fields.
#[derive(Deserialize, JsonSchema)]
pub struct WriteHandoffArgs {
    pub task: String,
    #[serde(flatten)]
    pub handoff: NewHandoff,
}

#[derive(Deserialize, JsonSchema)]
pub struct AttemptUsageArgs {
    /// Attempt id: the job's `attempt`, or one from list_attempts.
    pub attempt: String,
    /// Include every turn, not only the summary. Default false.
    #[serde(default)]
    pub turns: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct UsageByDayArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    /// First day, `YYYY-MM-DD` (UTC), inclusive. Default: the earliest.
    pub from: Option<String>,
    /// Last day, `YYYY-MM-DD` (UTC), inclusive. Default: the latest.
    pub to: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ScorecardArgs {
    /// Project key, e.g. "WEB". Default: every project you can see.
    pub project: Option<String>,
    /// First day, `YYYY-MM-DD` (UTC), inclusive: a worker and model's task is
    /// counted when its first attempt on the task was recorded on or after
    /// it. Default: all time.
    pub from: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct LeadMarkArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    /// The lead session's Claude Code session id.
    pub session_id: String,
    /// One of the session's subagents, for the mark of its transcript;
    /// omit for the session's own.
    pub agent_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct RecordLeadUsageArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    #[serde(flatten)]
    pub usage: NewLeadUsage,
}

#[derive(Deserialize, JsonSchema)]
pub struct LeadDemandArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    #[serde(flatten)]
    pub query: LeadDemandQuery,
}

#[derive(Deserialize, JsonSchema)]
pub struct RegisterClientArgs {
    /// The client's id: the uuid autobahn-client keeps in
    /// <state_dir>/client-id.
    pub client: String,
    #[serde(flatten)]
    pub registration: NewClientRegistration,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListClientsArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ClaimLeadArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    #[serde(flatten)]
    pub claim: NewLeadClaim,
}

#[derive(Deserialize, JsonSchema)]
pub struct RenewLeadArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    /// Scope of the lease; omit for the whole project.
    #[serde(default)]
    pub scope: Option<String>,
    /// The session that holds the lease.
    pub session: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReleaseLeadArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    #[serde(flatten)]
    pub release: NewLeadRelease,
}

#[derive(Deserialize, JsonSchema)]
pub struct AskOwnerArgs {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    #[serde(flatten)]
    pub question: NewQuestion,
}

#[derive(Deserialize, JsonSchema)]
pub struct QuestionArg {
    /// Question id, e.g. "WEB-12#q1".
    pub id: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AnswerQuestionArgs {
    /// Question id, e.g. "WEB-12#q1".
    pub id: String,
    #[serde(flatten)]
    pub answer: NewAnswer,
}

#[derive(Deserialize, JsonSchema)]
pub struct ApplyAnswerArgs {
    /// Question id, e.g. "WEB-12#q1".
    pub id: String,
    /// What you did with the answer.
    pub note: String,
    /// For a question asked with applied_by "client": the asking client's
    /// registry id. Refused without it, or with another client's.
    #[serde(default)]
    pub client: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WithdrawQuestionArgs {
    /// Question id, e.g. "WEB-12#q1".
    pub id: String,
    /// Why the question no longer matters.
    pub reason: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct TaskArg {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
}

/// A review of one of a task's attempts.
#[derive(Deserialize, JsonSchema)]
pub struct ReviewAttemptArgs {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Attempt id: the job's `attempt`, or one from list_attempts.
    pub attempt: String,
    #[serde(flatten)]
    pub review: NewReview,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListHandoffsArgs {
    pub task: String,
    /// Default 10.
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ProgressArgs {
    pub task: String,
    /// What you did, found or decided. Markdown.
    pub note: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReleaseArgs {
    pub task: String,
    /// State to leave the task in. Default ready.
    pub state: Option<TaskState>,
    /// One line on why you stopped.
    pub note: Option<String>,
    /// Your handoff for the next worker. Strongly recommended.
    pub handoff: Option<NewHandoff>,
    /// Release a lease held by another actor.
    #[serde(default)]
    pub force: bool,
    /// The releasing dispatch job's id. Sent by autobahn-client on every
    /// release a job makes.
    pub job: Option<String>,
    /// For a release made before the job's worker ran: canceled (by
    /// cancel_job) or not_started.
    pub job_outcome: Option<JobOutcome>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AddGroupJobsArgs {
    /// Attempt group id.
    pub group: String,
    /// An id the client chooses for this call and sends unchanged on a
    /// retry, so a retry does not add slots twice.
    pub request: String,
    /// Workers to add, one planned slot each.
    pub workers: Vec<String>,
    /// The job id this call re-runs. Needs exactly one worker.
    pub replaces: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct AbandonGroupArgs {
    /// Attempt group id.
    pub group: String,
    /// Why, at most 4 KiB.
    pub reason: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct CompleteArgs {
    pub task: String,
    /// What was done, where the change is (PR, commit, doc), anything left over.
    pub summary: String,
    /// done (default) or review.
    pub state: Option<TaskState>,
    /// Your agent name, model and session id.
    pub agent: Option<AgentInfo>,
}

#[derive(Deserialize, JsonSchema)]
pub struct DocScopeArgs {
    /// Project key. Set this for a project doc.
    pub project: Option<String>,
    /// Customer slug. Set this (and not project) for a customer-wide doc.
    pub customer: Option<String>,
}

impl From<DocScopeArgs> for DocScope {
    fn from(a: DocScopeArgs) -> Self {
        DocScope {
            customer: a.customer,
            project: a.project,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct SearchKnowledgeArgs {
    /// Required, except to list memories: with sources ["memory"] or a
    /// memory filter, omit it to list them, last changed first.
    pub query: Option<String>,
    /// Restrict to one project's docs, handoffs, reviews and journal entries,
    /// and to the memories that apply in it: its own, its repositories', its
    /// customer's and your user-scoped ones.
    pub project: Option<String>,
    /// Restrict to a customer's docs, handoffs, reviews, journal entries and
    /// memories, including its projects.
    pub customer: Option<String>,
    /// Restrict to these sources (`doc`, `handoff`, `review`, `journal`,
    /// `memory`). Default: all sources, or only `memory` when a memory filter
    /// is set.
    #[serde(default)]
    pub sources: Vec<KnowledgeSource>,
    /// Memory filter: only this scope.
    pub scope: Option<MemoryScope>,
    /// Memory filter: only this repository's memories (clone URL or
    /// owner/name).
    pub repo: Option<String>,
    /// Memory filter: only this type.
    pub mem_type: Option<MemoryType>,
    /// Memory filter: only these statuses. Default: active.
    #[serde(default)]
    pub status: Vec<MemoryStatus>,
    /// Memory filter: only those this actor wrote, e.g. "alice/claude-code".
    pub author: Option<String>,
    /// Memory filter: true for only tainted ones, false for only others.
    pub tainted: Option<bool>,
    /// Memory filter: only stale ones.
    #[serde(default)]
    pub stale_only: bool,
    /// `brief` (default), or `full` to add each memory hit's whole body. No
    /// effect on other sources.
    pub detail: Option<Detail>,
    /// Default 10.
    pub limit: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WriteMemoryArgs {
    pub scope: MemoryScope,
    /// Customer slug. For customer and repository scope only.
    pub customer: Option<String>,
    /// Project key. For project scope only.
    pub project: Option<String>,
    /// Clone URL or owner/name. For repository scope only.
    pub repo: Option<String>,
    /// At user scope only user or feedback.
    pub mem_type: MemoryType,
    /// Default: owner for a person, agent for an agent. Pass owner for a rule
    /// the person stated; from an agent it waits for that person's approval.
    pub authority: Option<MemoryAuthority>,
    /// The fact in one line, at most 160 bytes.
    pub description: String,
    /// The fact with what a reader needs to apply it, at most 4,096 bytes.
    /// One fact per memory; no secrets.
    pub body: String,
    pub source_kind: MemorySourceKind,
    /// Where it comes from: a task reference for source_kind task, else a
    /// commit, URL, doc path or session. At most 256 bytes.
    pub source_ref: String,
    /// The task it came from, when source_kind is not task.
    pub task: Option<String>,
    /// For a temporary fact: mark it stale when its source task closes.
    #[serde(default)]
    pub expires_with_source_task: bool,
    /// Your model name.
    pub model: Option<String>,
    /// Days until it counts as stale, 1 to 3650. Default by type: project 30,
    /// reference 60, feedback 180, user 365.
    pub reverify_after_days: Option<i64>,
    /// Id of the active memory this one replaces.
    pub supersedes_id: Option<String>,
    /// Needed by a person to replace an owner memory.
    #[serde(default)]
    pub confirm_supersede_owner: bool,
    /// Write it although an active memory says nearly the same.
    #[serde(default)]
    pub allow_similar: bool,
    /// Why both hold, e.g. "staging, not production". Needed with
    /// allow_similar when it seems to contradict a memory or repeats a
    /// retracted one.
    pub distinct_reason: Option<String>,
}

impl From<WriteMemoryArgs> for NewMemory {
    fn from(a: WriteMemoryArgs) -> Self {
        NewMemory {
            scope: a.scope,
            customer: a.customer,
            project: a.project,
            repo: a.repo,
            mem_type: a.mem_type,
            authority: a.authority,
            description: a.description,
            body: a.body,
            source_kind: a.source_kind,
            source_ref: a.source_ref,
            task: a.task,
            expires_with_source_task: a.expires_with_source_task,
            model: a.model,
            reverify_after_days: a.reverify_after_days,
            supersedes_id: a.supersedes_id,
            confirm_supersede_owner: a.confirm_supersede_owner,
            allow_similar: a.allow_similar,
            distinct_reason: a.distinct_reason,
            route: MemoryRoute::Api,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct ReviewMemoryArgs {
    /// Memory id.
    pub id: String,
    pub action: MemoryReviewAction,
    /// The memory's updated_at as get_memory returned it. Required for
    /// accept, so you accept the text you read; checked on the others when
    /// given.
    pub updated_at: Option<String>,
    /// Required for retract and flag_stale, at most 1,024 bytes.
    pub reason: Option<String>,
    /// accept only, like every field below: change the memory as it is
    /// accepted.
    pub scope: Option<MemoryScope>,
    pub customer: Option<String>,
    pub project: Option<String>,
    pub repo: Option<String>,
    pub mem_type: Option<MemoryType>,
    pub authority: Option<MemoryAuthority>,
    pub description: Option<String>,
    pub body: Option<String>,
    pub reverify_after_days: Option<i64>,
    pub expires_with_source_task: Option<bool>,
    /// Needed to accept a memory that replaces an owner memory.
    #[serde(default)]
    pub confirm_supersede_owner: bool,
    /// As in write_memory.
    #[serde(default)]
    pub allow_similar: bool,
    /// As in write_memory.
    pub distinct_reason: Option<String>,
}

impl From<ReviewMemoryArgs> for MemoryReview {
    fn from(a: ReviewMemoryArgs) -> Self {
        MemoryReview {
            id: a.id,
            action: a.action,
            updated_at: a.updated_at,
            reason: a.reason,
            scope: a.scope,
            customer: a.customer,
            project: a.project,
            repo: a.repo,
            mem_type: a.mem_type,
            authority: a.authority,
            description: a.description,
            body: a.body,
            reverify_after_days: a.reverify_after_days,
            expires_with_source_task: a.expires_with_source_task,
            confirm_supersede_owner: a.confirm_supersede_owner,
            allow_similar: a.allow_similar,
            distinct_reason: a.distinct_reason,
            route: MemoryRoute::Api,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
pub struct GetMemoryArgs {
    /// Memory id.
    pub id: String,
    /// Include current_id and the memories it replaced and was replaced by.
    /// Default true.
    pub include_chain: Option<bool>,
    /// `full` (default), or `brief` for only the newest 10 events. Both
    /// return the body.
    pub detail: Option<Detail>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ReadDocArgs {
    #[serde(flatten)]
    pub scope: DocScopeArgs,
    /// Doc path, e.g. "architecture/overview".
    pub path: String,
    /// A past version. Default current.
    pub version: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct WriteDocArgs {
    #[serde(flatten)]
    pub scope: DocScopeArgs,
    /// Lowercase '/'-separated path, e.g. "runbooks/deploy".
    pub path: String,
    pub title: String,
    /// Full markdown body. Replaces the previous version.
    pub body: String,
    /// One line describing the change.
    #[serde(default)]
    pub message: String,
    /// Version you read before editing (0 for a new doc). The write fails if
    /// the doc changed since. Always set this when updating.
    pub base_version: Option<i64>,
}

#[derive(Deserialize, JsonSchema)]
pub struct ListGroupsArgs {
    /// Project key. Omit for every project you can see.
    pub project: Option<String>,
    /// Task reference, e.g. "WEB-12".
    pub task: Option<String>,
    /// Only groups in this state.
    pub state: Option<GroupState>,
}

#[derive(Deserialize, JsonSchema)]
pub struct GetGroupArgs {
    /// The group id.
    pub group: String,
}

#[derive(Deserialize, JsonSchema)]
pub struct AttentionArgs {
    /// Project key. Omit for every project you can see.
    pub project: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct StuckFindingsArgs {
    /// Project key. Omit for every project you can see.
    pub project: Option<String>,
    /// Also return the newest 50 cleared findings. Default false.
    #[serde(default)]
    pub include_cleared: bool,
}

#[derive(Deserialize, JsonSchema)]
pub struct StuckSilenceArgs {
    /// Project key, e.g. "WEB".
    pub project: String,
    /// demand_unserved, ready_undemanded, attempt_untouched or group_idle.
    pub detector: String,
    /// True to silence the detector for the project, false to lift it.
    pub silenced: bool,
    /// Why, required when silencing (e.g. "parked until Q2").
    pub reason: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
pub struct CatchUpArgs {
    /// Start of the window, RFC 3339 (e.g. 2026-12-01T09:00:00Z). With
    /// neither this nor `after_event`, the window starts after your mark, or
    /// covers the last 24 hours if you have none. Only an all-projects call
    /// with neither moves the mark.
    pub since: Option<String>,
    /// Only events with an id above this. To continue a truncated result
    /// from a call with `since` or `projects`, repeat the call with this set
    /// to the id of its last event.
    pub after_event: Option<i64>,
    /// Project keys. Omit or leave empty for every project you can see.
    #[serde(default)]
    pub projects: Vec<String>,
    /// Most events to return, oldest first. Default 200, at most 1000.
    pub limit: Option<i64>,
}

/// Parse an RFC 3339 timestamp into Unix milliseconds.
pub fn parse_since(s: &str) -> Result<i64, String> {
    chrono::DateTime::parse_from_rfc3339(s)
        .map(|t| t.timestamp_millis())
        .map_err(|e| format!("since must be RFC 3339, e.g. 2026-12-01T09:00:00Z: {e}"))
}

impl Mcp {
    /// The names of the tools this server exposes. Used by the test that
    /// keeps the autobahn-skills plugin in step with the servers.
    pub fn tool_names() -> Vec<String> {
        Self::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect()
    }
}

#[tool_router]
impl Mcp {
    #[tool(
        description = "Show the calling actor, with its role, the job, task and side its token is bound to if it is a job token, and the customers it can see."
    )]
    async fn whoami(&self, Extension(parts): Extension<Parts>) -> Out<WhoAmI> {
        let a = actor(&parts)?;
        let customers = self
            .svc
            .list_customers(&a)
            .await
            .map_err(|e| e.tool_text())?;
        Ok(Json(WhoAmI {
            actor: a,
            customers,
        }))
    }

    #[tool(
        description = "Mint the tokens of one dispatched job on a task: supervisor_token and worker_token, for your own actor and role, bound to the task and the job and shown once. autobahn-client's dispatch calls it before it claims; a person, lead or worker does not. Only the long-lived token of a role whose work runs as jobs can; a job token cannot. They expire after 30 minutes, or with the job's live lease if that is later, and every claim, log_progress and write_handoff that sets or extends the job's lease moves that. For a job that already has tokens on the task, only the supervisor's is replaced and worker_token is null. Refused for a job id with tokens on another task."
    )]
    async fn mint_job_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<MintJobTokenArgs>,
    ) -> Out<JobTokens> {
        let a = actor(&parts)?;
        out(self.svc.mint_job_token(&a, &p.task, &p.job).await)
    }

    #[tool(
        description = "Revoke a dispatched job's tokens, its supervisor's and its worker's, when nothing is left to send for the job. The job's supervisor token can, for its own job, and the role's long-lived token for any job of its role; a worker's token cannot. Returns how many were revoked, 0 if none were left."
    )]
    async fn revoke_job_token(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<RevokeJobTokenArgs>,
    ) -> Out<RevokedJobTokens> {
        let a = actor(&parts)?;
        out(self
            .svc
            .revoke_job_token(&a, &p.job)
            .await
            .map(|revoked| RevokedJobTokens {
                job_id: p.job,
                revoked,
            }))
    }

    #[tool(
        description = "List projects you can see, with open task counts. Active projects only unless include_inactive. Merged-away projects are never listed."
    )]
    async fn list_projects(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ListProjectsArgs>,
    ) -> Out<List<Project>> {
        let a = actor(&parts)?;
        list(
            self.svc
                .list_projects(&a, p.customer.as_deref(), p.include_inactive)
                .await,
        )
    }

    #[tool(
        description = "Orientation for a project in one call: summary, task counts by state, open tasks (ordered by state then priority), the same tasks grouped by workstream, recent events, the inbox and the doc index. Open proposed tasks (waiting for accept_task) are left out of open_tasks, by_workstream, counts and every open-task count, and events of proposed tasks (open or declined) are left out of the recent events; inbox gives the number of open proposed tasks and how many of them are research flags, with the created_at of the oldest of each. List the inbox with search_tasks and proposed true. inbox also counts the memories that wait for review_memory and those to check again. memories lists the active memories that apply in the project, at most 40, with memories_total; owner_rules_over_cap gives the ids of standing owner rules that workers are not given because the rules together are too long. by_workstream lists active workstreams by name (with open and done task counts, even if nothing is open), then done workstreams that still have open tasks, then a group with workstream null for tasks with no workstream; paused_workstreams lists paused ones separately. Each group's tasks are refs into open_tasks. Each open task carries its derived SDLC stage (inbox, backlog, research, ready, development, measuring, review, merge, needs-you, blocked, done or canceled; the blocked stage is narrower than the blocked state: a parked experiment is measuring, a task waiting for a person is needs-you) and needs_owner (an open owner question, or an open task labelled needs-owner), without the stage_detail line (get_task returns it); nothing may branch on the stage. Call this before working on a project. detail brief (default) gives open tasks as ref, title, state, stage, priority, assignee and a 200-character body excerpt and the 5 newest events; full gives whole tasks, the 20 newest events and the bodies of the first memories that fit."
    )]
    async fn project_brief(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<BriefArgs>,
    ) -> Out<ProjectBriefView> {
        let a = actor(&parts)?;
        out(self.svc.project_brief(&a, &p.project).await.map(|b| {
            match p.detail.unwrap_or(Detail::Brief) {
                Detail::Full => ProjectBriefView::Full(b),
                Detail::Brief => ProjectBriefView::Brief(ProjectBriefShort::new(b)),
            }
        }))
    }

    #[tool(description = "Create a customer (admins only; refused for a held actor).")]
    async fn create_customer(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CreateCustomerArgs>,
    ) -> Out<Customer> {
        let a = actor(&parts)?;
        out(self.svc.create_customer(Some(&a), &p.slug, &p.name).await)
    }

    #[tool(description = "Create a project under a customer. Refused for a held actor.")]
    async fn create_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CreateProjectArgs>,
    ) -> Out<Project> {
        let a = actor(&parts)?;
        out(self
            .svc
            .create_project(
                &a,
                &p.customer,
                &p.key,
                &p.name,
                &p.summary,
                p.repo.as_deref(),
            )
            .await)
    }

    #[tool(
        description = "Change a project's name, summary, status, repo, the repos its maintainer sweeps, or its automatic-lead settings (lead: enabled, requires, allow_merge, allow_release). Returns the project with its lead settings. Refused for a held actor. An unattended lead does not change the lead settings; the person does."
    )]
    async fn update_project(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UpdateProjectArgs>,
    ) -> Out<Project> {
        let a = actor(&parts)?;
        out(self
            .svc
            .update_project(
                &a,
                &p.project,
                p.name.as_deref(),
                p.summary.as_deref(),
                p.status,
                p.repo.as_deref(),
                p.repos.as_deref(),
                p.lead.as_ref(),
            )
            .await)
    }

    #[tool(
        description = "Find tasks by text, project, customer, state, assignment, workstream, label or whether they are proposed. proposed true lists proposed tasks (the inbox of tasks waiting for accept_task, and declined ones); false leaves them out; omitted returns both. Results are ordered in_progress, review, blocked, ready, backlog, then by priority. Each task carries its derived SDLC stage (inbox, backlog, research, ready, development, measuring, review, merge, needs-you, blocked, done or canceled; the blocked stage is narrower than the blocked state: a parked experiment is measuring, a task waiting for a person is needs-you) and needs_owner (an open owner question, or an open task labelled needs-owner); full tasks also carry stage_detail, one line on what the task is doing or waiting on, which is presentation, not contract: do not parse it, and nothing may branch on stage. detail brief (default) returns ref, title, state, stage, priority, assignee and a 200-character body excerpt; full returns whole tasks (body and acceptance); use get_task for one task. At most limit tasks are returned; to read every match, pass cursor \"\" and then each result's next_cursor until it is \"\" (pages are in creation order)."
    )]
    async fn search_tasks(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<SearchTasksArgs>,
    ) -> Out<TaskList> {
        let a = actor(&parts)?;
        let detail = p.detail.unwrap_or(Detail::Brief);
        let f = TaskFilter {
            query: p.query,
            customer: p.customer,
            project: p.project,
            states: p.states,
            open_only: p.open_only.unwrap_or(true),
            mine: p.mine,
            workstream: p.workstream,
            label: p.label,
            proposed: p.proposed,
            limit: p.limit,
        };
        let found = match p.cursor {
            None => self.svc.search_tasks(&a, &f).await.map(|v| (v, None)),
            Some(cursor) => self
                .svc
                .search_tasks_page(&a, &f, &cursor)
                .await
                .map(|(v, next)| (v, Some(next))),
        };
        out(found.map(|(v, next_cursor)| TaskList {
            items: v
                .into_iter()
                .map(|t| match detail {
                    Detail::Full => TaskItem::Full(t),
                    Detail::Brief => TaskItem::Brief(t.into()),
                })
                .collect(),
            next_cursor,
        }))
    }

    #[tool(
        description = "Get a task, its latest handoff, its history (claims, progress notes, state changes, completion summary) and its owner questions (ask_owner) with their state and answers. The task carries its derived SDLC stage (inbox, backlog, research, ready, development, measuring, review, merge, needs-you, blocked, done or canceled; the blocked stage is narrower than the blocked state: a parked experiment is measuring, a task waiting for a person is needs-you), stage_detail (one line on what it is doing or waiting on; presentation, not contract: do not parse it or branch on the stage) and needs_owner (an open owner question, or an open task labelled needs-owner). detail full (default) returns the whole history; brief leaves the handoff body out and returns the newest 10 events with history_total and history_counts per kind."
    )]
    async fn get_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<TaskRef>,
    ) -> Out<TaskView> {
        let a = actor(&parts)?;
        out(self
            .svc
            .get_task(&a, &p.task)
            .await
            .map(|d| match p.detail.unwrap_or(Detail::Full) {
                Detail::Full => TaskView::full(d),
                Detail::Brief => TaskView::brief(d),
            }))
    }

    #[tool(
        description = "Create a task. Returns its ref, state, priority, lease and proposed, not the body (read it with get_task). If your actor is held, the task is created proposed, in backlog whatever state you ask for, and cannot be claimed until a trusted actor accepts it. Write the body so someone with no context can start, and give acceptance criteria. Optionally set the workstream (the goal it serves, in the same project) and labels (what kind of change it is)."
    )]
    async fn create_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CreateTaskArgs>,
    ) -> Out<TaskAck> {
        let a = actor(&parts)?;
        out(self
            .svc
            .create_task(
                &a,
                NewTask {
                    project: p.project,
                    title: p.title,
                    body: p.body,
                    acceptance: p.acceptance,
                    priority: p.priority,
                    state: p.state,
                    workstream: p.workstream,
                    labels: p.labels,
                },
            )
            .await
            .map(TaskAck::from))
    }

    #[tool(
        description = "Edit a task's fields, state, assignee, workstream or labels. A workstream must be in the task's own project. A proposed task's state can only be set to canceled (declining it). Declining needs can_accept (whoami shows it); accept a proposed task with accept_task. If your actor's can_claim is off, you cannot change a task's state, except to send its current state or to decline a proposed task. If your actor is held: you cannot change any task's state or use force, and changing a task's title, body, acceptance or labels makes it proposed again, in backlog, until a trusted actor accepts it (refused while anyone holds its lease, and on a review, blocked, done or canceled task). Fails if another actor holds the lease unless force is set. Returns the task's identity, state and lease and changed, the fields you set, not the body or acceptance."
    )]
    async fn update_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UpdateTaskArgs>,
    ) -> Out<TaskAck> {
        let a = actor(&parts)?;
        let changed: Vec<&'static str> = [
            ("title", p.title.is_some()),
            ("body", p.body.is_some()),
            ("acceptance", p.acceptance.is_some()),
            ("priority", p.priority.is_some()),
            ("state", p.state.is_some()),
            ("assignee", p.assignee.is_some()),
            ("workstream", p.workstream.is_some()),
            ("labels", p.labels.is_some()),
            ("blocked_on", p.blocked_on.is_some()),
        ]
        .into_iter()
        .filter_map(|(name, set)| set.then_some(name))
        .collect();
        let patch = TaskPatch {
            title: p.title,
            body: p.body,
            acceptance: p.acceptance,
            priority: p.priority,
            state: p.state,
            assignee: p.assignee,
            workstream: p.workstream,
            labels: p.labels,
            blocked_on: p.blocked_on,
            force: p.force,
            decline: None,
        };
        out(self
            .svc
            .update_task(&a, &p.task, patch)
            .await
            .map(|t| TaskAck {
                changed,
                ..TaskAck::from(t)
            }))
    }

    #[tool(
        description = "Accept a proposed task (marked proposed: true: created by a held actor, or edited by one), so it can be claimed. Pass updated_at as you read it with get_task; the call is refused if the task changed since, so you accept the text you read. Moves it to state backlog (default) or ready and optionally sets its priority; recorded as a task_accepted event. Refused for a held actor and for a worker actor (one that cannot accept). To decline a proposed task instead, set its state to canceled with update_task; that needs can_accept too, for every actor."
    )]
    async fn accept_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AcceptTaskArgs>,
    ) -> Out<TaskAck> {
        let a = actor(&parts)?;
        out(self
            .svc
            .accept_task(&a, &p.task, &p.updated_at, p.state, p.priority)
            .await
            .map(TaskAck::from))
    }

    #[tool(
        description = "Create a workstream: the goal a set of tasks in one project serves, e.g. \"inference gateway\". Give a done condition for a bounded goal; omit it for a standing one such as \"worker reliability\". A kind of change that never ends (performance, correctness) is a label on tasks, not a workstream. Refused for a held actor."
    )]
    async fn create_workstream(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CreateWorkstreamArgs>,
    ) -> Out<Workstream> {
        let a = actor(&parts)?;
        out(self
            .svc
            .create_workstream(
                &a,
                NewWorkstream {
                    project: p.project,
                    slug: p.slug,
                    name: p.name,
                    goal: p.goal,
                    done_condition: p.done_condition,
                    state: p.state,
                },
            )
            .await)
    }

    #[tool(
        description = "Change a workstream's name, goal, done condition or state (active, paused or done). The slug cannot change. Refused for a held actor."
    )]
    async fn update_workstream(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UpdateWorkstreamArgs>,
    ) -> Out<Workstream> {
        let a = actor(&parts)?;
        out(self
            .svc
            .update_workstream(
                &a,
                &p.project,
                &p.workstream,
                WorkstreamPatch {
                    name: p.name,
                    goal: p.goal,
                    done_condition: p.done_condition,
                    state: p.state,
                },
            )
            .await)
    }

    #[tool(
        description = "A project's workstreams with their open and done task counts: active first, then paused, then done, each by name."
    )]
    async fn list_workstreams(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ListWorkstreamsArgs>,
    ) -> Out<List<Workstream>> {
        let a = actor(&parts)?;
        list(self.svc.list_workstreams(&a, &p.project, p.state).await)
    }

    #[tool(
        description = "Take the lease on a task before working on it. Moves backlog, ready or review to in_progress and assigns it to you; if the lease then expires, a task claimed from review returns to review, one claimed from backlog or ready goes to ready, and a blocked task stays blocked. Fails if someone else holds a live lease, if the task is proposed and waiting for a trusted actor to accept it, or if your actor's can_claim setting is off (whoami shows it). Calling it again on your own lease renews it, except that a dispatched job's lease is renewed only with that job's id as agent.session_id. Returns the task's latest handoff, with review set when a trusted actor that can accept has reviewed the attempt it belongs to: the newest such review, with its findings and the claims it found unsupported (20 of each, long texts cut; list_attempts has them in full); read both first. For a task whose work is in a git repository, use autobahn-client's pickup instead when it is connected."
    )]
    async fn claim_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ClaimArgs>,
    ) -> Out<Claim> {
        let a = actor(&parts)?;
        let group = match (p.group, p.slot) {
            (None, None) => None,
            (Some(group), Some(slot)) => Some(GroupClaim { group, slot }),
            _ => return Err("group and slot are given together".to_string()),
        };
        out(self
            .svc
            .claim_task_with_handoff_in(
                &a,
                &p.task,
                &ClaimOptions {
                    lease_minutes: p.lease_minutes,
                    agent: p.agent.as_ref(),
                    group: group.as_ref(),
                    suppress_memories: p.suppress_memories,
                    over_failed_job: p.over_failed_job.as_deref(),
                },
            )
            .await
            .map(|(task, latest_handoff)| Claim {
                task,
                latest_handoff,
            }))
    }

    #[tool(
        description = "Save a handoff (checkpoint) for a task you hold the lease on, without releasing it. Push your work first and set code to the pushed commit. Extends your lease. On a dispatched job's lease it is refused unless agent.session_id is that job's id. Returns the handoff id, task, author and code, not the body (list_handoffs reads it). For a task whose work is in a git repository, use autobahn-client's checkpoint instead when it is connected."
    )]
    async fn write_handoff(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<WriteHandoffArgs>,
    ) -> Out<HandoffAck> {
        let a = actor(&parts)?;
        out(self
            .svc
            .write_handoff(&a, &p.task, &p.handoff)
            .await
            .map(|h| HandoffAck::from(&h)))
    }

    #[tool(
        description = "A task's attempts (headless worker runs), newest first, with their reviews."
    )]
    async fn list_attempts(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<TaskArg>,
    ) -> Out<List<Attempt>> {
        let a = actor(&parts)?;
        list(self.svc.list_attempts(&a, &p.task).await)
    }

    #[tool(
        description = "Record your review of a worker's attempt at a task, before completing the task or sending it back. verdict: accept if it meets the acceptance criteria, else reject with findings. claims: check every Done and Decisions claim in the worker's handoff against the diff and the tests, one entry each, with supported true or false and the evidence. corrected_handoff: optionally, the handoff rewritten so every claim in it is true; set corrected_by if another model wrote it. usage: the reviewer's token usage; from a Claude Code session, call autobahn-client's review_attempt with reviewer_agent_id instead, which reads it from the reviewer subagent's transcript and counts only what is new since that agent's last review. You cannot review your own attempt, and an actor with a role other than lead cannot review. Returns the review id, attempt, verdict and the number of findings and claims, not their text."
    )]
    async fn review_attempt(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ReviewAttemptArgs>,
    ) -> Out<ReviewAck> {
        let a = actor(&parts)?;
        out(self
            .svc
            .review_attempt(&a, &p.task, &p.attempt, &p.review)
            .await
            .map(|r| ReviewAck::from(&r)))
    }

    #[tool(
        description = "Token usage of one attempt: its totals and a per-turn summary (context size at the first and last turn, the tool calls that added the most context with their result sizes, and the notional cost split into input, output, cache-read and cache-write). turns=true adds every turn. Cost is notional, not a charge for subscription use."
    )]
    async fn attempt_usage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AttemptUsageArgs>,
    ) -> Out<AttemptUsage> {
        let a = actor(&parts)?;
        out(self.svc.attempt_usage(&a, &p.attempt, p.turns).await)
    }

    #[tool(
        description = "Token usage of a task: each attempt and each review with its usage, the lead-session windows attributed to it (those that overlap one of its lease intervals and no other task's lease interval), their sums, and rounds (the number of attempts). Cost is notional."
    )]
    async fn task_usage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<TaskArg>,
    ) -> Out<TaskUsage> {
        let a = actor(&parts)?;
        out(self.svc.task_usage(&a, &p.task).await)
    }

    #[tool(
        description = "Token usage of a project by worker and model: attempts, acceptance rate, usage of attempts and of their reviews, and notional cost per accepted task; and the project's lead-session usage (lead), split into the part attributed to one task and the unattributed rest."
    )]
    async fn project_usage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProjectArg>,
    ) -> Out<ProjectUsage> {
        let a = actor(&parts)?;
        out(self.svc.project_usage(&a, &p.project).await)
    }

    #[tool(
        description = "Token usage of a project per UTC day: attempts and reviews on the day they were recorded, lead-session windows on the day of their last message, and the total. from and to (YYYY-MM-DD) bound the days. Cost is notional."
    )]
    async fn usage_by_day(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<UsageByDayArgs>,
    ) -> Out<UsageByDay> {
        let a = actor(&parts)?;
        out(self
            .svc
            .usage_by_day(&a, &p.project, p.from.as_deref(), p.to.as_deref())
            .await)
    }

    #[tool(
        description = "Model scorecard: one row per task kind, worker and model, with tasks attempted, first-attempt and ever acceptance, mean attempts until accepted, median and p90 run time, failed attempts, tokens and notional cost per accepted task (over all attempts), and first and last date seen. Attempts with no review are left out of the rates and times and counted. Rows with fewer than 10 tasks have small_sample set. Kind comes from the task's labels, else its workstream (kind_source says which). Read note for the exact definitions."
    )]
    async fn model_scorecard(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ScorecardArgs>,
    ) -> Out<Scorecard> {
        let a = actor(&parts)?;
        let one = p.project.map(|k| [k]);
        out(self
            .svc
            .model_scorecard(&a, one.as_ref().map(|k| &k[..]), p.from.as_deref())
            .await)
    }

    #[tool(
        description = "Where a lead session's recorded usage ends, for its own transcript or, with agent_id, one subagent's: the time (Unix ms) of the last message in its recorded windows, or none; for a subagent also review_mark, the last message counted on one of its reviews. autobahn-client's record_lead_usage calls this; a lead calls the client's tool, not this one."
    )]
    async fn lead_usage_mark(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<LeadMarkArgs>,
    ) -> Out<LeadMark> {
        let a = actor(&parts)?;
        out(self
            .svc
            .lead_usage_mark(&a, &p.project, &p.session_id, p.agent_id.as_deref())
            .await)
    }

    #[tool(
        description = "Store a lead session's usage windows (one UTC day and one model each, counts only) for a project, read from its own transcript or, with agent_id, one subagent's. Windows ending at or before the transcript's mark were recorded before and are skipped; a window straddling the mark is refused. It also renews the lead lease the session holds in the project; lease_renewed says whether it did. False means the session holds no lease there (expired, released, forced over by another session, or only a launch reservation): a lead that loses its lease writes its handoff and stops. autobahn-client's record_lead_usage reads the transcript and calls this; a lead calls the client's tool, not this one."
    )]
    async fn record_lead_usage(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<RecordLeadUsageArgs>,
    ) -> Out<RecordedLeadUsage> {
        let a = actor(&parts)?;
        out(self.svc.record_lead_usage(&a, &p.project, &p.usage).await)
    }

    #[tool(
        description = "Claim the lead lease on a project, so at most one lead session reviews, merges and dispatches there. One lease per project and scope: omit scope for the whole project; a topic lead passes its own scope (e.g. \"memory\"), which is independent of the unscoped lease. session is the lead session's id; client is the autobahn-client id that launched it, for an automatic lead; a claim with client is refused unless that client is capable for the project (registered by you, the project in its lead_projects, every required tag present, seen within 5 minutes), and a claim without client (a hand-run lead) is not checked. The lease expires 30 minutes after the last claim, renew_lead or record_lead_usage by that session. A claim by the session that holds it renews it. Held by another session: refused, naming the holder, session, client and since when; with force the claim takes it over and records forced_over (event lead_forced). reserve takes a 5-minute launch reservation instead (needs client), which a later claim without reserve by the same session converts to the lease; another claim or reservation is refused while it stands."
    )]
    async fn claim_lead(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ClaimLeadArgs>,
    ) -> Out<LeadClaim> {
        let a = actor(&parts)?;
        out(self.svc.claim_lead(&a, &p.project, &p.claim).await)
    }

    #[tool(
        description = "Extend the lead lease your session holds to 30 minutes from now. Refused when the session no longer holds it (another session forced it over, it was released, or it expired); a lead that loses its lease writes its handoff and stops. A launch reservation is not renewed: claim_lead converts it."
    )]
    async fn renew_lead(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<RenewLeadArgs>,
    ) -> Out<LeadLease> {
        let a = actor(&parts)?;
        out(self
            .svc
            .renew_lead(&a, &p.project, p.scope.as_deref(), &p.session)
            .await)
    }

    #[tool(
        description = "Release the lead lease (or launch reservation) your session holds, as the last step of a lead's suspend, after the lead handoff doc and record_lead_usage. Pass handoff_path and handoff_version, the lead handoff doc you wrote; they are stored as the project's last release. Repeating the release of a lease returns the stored one. Releasing a launch reservation frees it without storing a release (the last release stays), so repeating that is refused as not held; the reservation is gone either way."
    )]
    async fn release_lead(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ReleaseLeadArgs>,
    ) -> Out<LeadRelease> {
        let a = actor(&parts)?;
        out(self.svc.release_lead(&a, &p.project, &p.release).await)
    }

    #[tool(
        description = "Whether a project needs a lead session now, and why: autobahn-client's leads loop calls it each pass before launching an automatic lead. Returns project, needed (true when any reason exists and settings.enabled is true; with enabled false it is false and the reasons are listed for information only), reasons (kind, task, group for group_decision, question for owner_answered, and since, when the reason became true, RFC 3339), oldest_since, lead_lease (the live unscoped lead lease or launch reservation, if any; a held one means do not launch) last_release (the last release of that lease, with its handoff doc), expired_lease (a lease past its expiry the sweep has not cleared, if any) and last_end (how the last lead session ended: kind released or expired, by, session, at). Reason kinds, in this order, then oldest first: review (a task in review that no one holds), group_decision (a task's newest attempt group finished with no selection, since it finished; or its newest selection chose an attempt and the task is not done yet, since the selection), ready_dispatch (the newest handoffs/lead-YYYY-MM-DD doc's Next dispatches section names a task that is ready, not proposed, held by no one and in no running attempt group; since is the latest of that doc version, the task's last update and its newest attempt group's end), ready_aged (only with ready_aged_minutes, 1 to 43200: a task that is ready, not proposed, held by no one, in no running attempt group and not labelled needs-owner, whose last update and newest attempt group's end are both at least that many minutes ago; since is the later of the two plus the threshold; a task also a ready_dispatch is reported under both kinds), research_flag (an open research flag; only with research_inbox true), owner_answered (an owner question answered and not yet marked with apply_answer, since the answer; a question asked with applied_by \"client\" is never one), experiment_returned (a blocked task labelled experiment, held by no one, whose latest handoff parks on experiments that are all in finished_experiments; the server cannot read SystemsLab, so the caller passes each finished experiment's id and finished_at; since is the latest finish, or the handoff if later). Not reasons: running jobs, other blocked tasks, open owner questions, ready tasks not in Next dispatches (unless ready_aged_minutes is given). client is the caller's autobahn-client id; with it, client_questions lists the questions that client asked with applied_by \"client\", open or answered and not yet applied, with their answers, for the client to act on and apply_answer; the call moves that client's last_seen, and capable and missing say whether it may lead the project now (the project in its lead_projects, every tag of settings.requires present, seen within 5 minutes) and which required tags it lacks, with capable_note saying why not. settings are the project's lead settings: enabled, requires, allow_merge, allow_release."
    )]
    async fn lead_demand(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<LeadDemandArgs>,
    ) -> Out<LeadDemand> {
        let a = actor(&parts)?;
        out(self.svc.lead_demand(&a, &p.project, &p.query).await)
    }

    #[tool(
        description = "Register this autobahn-client (or re-register it) so automatic leads start only where they can run: client is its id, display its machine name, version its version, tags its capability tags (os:macos, os:linux, arch:aarch64, arch:x86_64, worker:<name>, isolated:<name>, label:<x>), facts a JSON object shown beside the tags and never matched (e.g. {\"cores\": 24, \"mem_gb\": 128}), lead_projects the keys of the projects it may lead, budget (optional) the automatic-work budget of each client.toml subscription: config keys, shares, percentages and the standing, never a token, path or account name. Upserts the row and moves last_seen; tags, facts, lead_projects and budget replace the stored ones. Refused when another actor registered that client id, or a project key is unknown. lead_demand with client keeps the client alive (seen within 5 minutes); a client unseen for 30 days is deleted."
    )]
    async fn register_client(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<RegisterClientArgs>,
    ) -> Out<ClientInfo> {
        let a = actor(&parts)?;
        out(self
            .svc
            .register_client(&a, &p.client, &p.registration)
            .await)
    }

    #[tool(
        description = "The autobahn-clients that may lead a project (it is in their lead_projects): id, owner, display, version, tags, facts, lead_projects, alive (seen within 5 minutes), first_seen, last_seen, registered_at, and budget (the client's last reported automatic-work budget per subscription: share, pacing, burn window, state, phase, used and allowed percent, resets_at, read_at, unread reason, the workers and lead projects it serves) only for the client's owner and an admin."
    )]
    async fn list_clients(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ListClientsArgs>,
    ) -> Out<Vec<ClientInfo>> {
        let a = actor(&parts)?;
        out(self.svc.list_clients(&a, &p.project).await)
    }

    #[tool(
        description = "Ask the project's owner a question on a task, instead of AskUserQuestion when nobody watches the session. kind is \"decision\" (default: the owner picks an option) or \"action\" (something only the owner can do; question is then one plain line of at most 200 characters saying what, the steps go in context, and options and recommendation are left out — they default to done \"Done\" / wont \"Not doing this\", recommending done; the web inbox lists it as a \"Waiting on you\" to-do). For a decision, question and context are markdown; options are 2 to 8 choices, each {id, label, detail?} with id 1-16 characters of a-z, 0-9 or '-' (not \"other\"), unique; recommendation names the option you recommend. allow_other (default true) lets the owner answer \"other\" with a note. Adds the needs-owner label to the task if missing and records owner_question_asked; never add that label without an open question. Returns the question with its id (\"<task ref>#q<n>\"); the same question text asked again while it is open on the task returns the existing one, with created false. The owner answers in the web inbox; an answered question shows in lead_demand as owner_answered until you mark it with apply_answer. Do not dispatch work that depends on the answer. applied_by \"client\" with client (the asking autobahn-client's id) is for a question the client applies itself: it wakes no lead, and only that client sees it in lead_demand and may apply it."
    )]
    async fn ask_owner(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AskOwnerArgs>,
    ) -> Out<AskedQuestion> {
        let a = actor(&parts)?;
        out(self.svc.ask_owner(&a, &p.task, &p.question).await)
    }

    #[tool(
        description = "Read one owner question by id (\"<task ref>#q<n>\"), with its kind (decision or action), state and answer. get_task lists a task's questions."
    )]
    async fn get_question(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<QuestionArg>,
    ) -> Out<OwnerQuestion> {
        let a = actor(&parts)?;
        out(self.svc.get_question(&a, &p.id).await)
    }

    #[tool(
        description = "Answer an open owner question as the owner: answer is an option id, or \"other\" (when the question allows it) with a note saying what you want; note is optional otherwise. Only a person (a human actor with access to the project) may answer; an agent is refused, so an agent cannot answer its own question. Records owner_answered and removes the task's needs-owner label when no open question is left on it. Repeating the same answer returns the question; another answer to an answered question is refused."
    )]
    async fn answer_question(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AnswerQuestionArgs>,
    ) -> Out<OwnerQuestion> {
        let a = actor(&parts)?;
        out(self.svc.answer_question(&a, &p.id, &p.answer).await)
    }

    #[tool(
        description = "Mark an answered owner question applied, after you acted on the answer: note says what you did. This ends its owner_answered demand. A question asked with applied_by \"client\" is applied only with client set to the asking client's id. A question with no answer is refused: only the owner answers. Records owner_answer_applied."
    )]
    async fn apply_answer(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ApplyAnswerArgs>,
    ) -> Out<OwnerQuestion> {
        let a = actor(&parts)?;
        out(self
            .svc
            .apply_answer(&a, &p.id, &p.note, p.client.as_deref())
            .await)
    }

    #[tool(
        description = "Withdraw an open or answered owner question that no longer matters, with a reason. Only its asker or a person may. Removes the task's needs-owner label when no open question is left on it. Records owner_question_withdrawn."
    )]
    async fn withdraw_question(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<WithdrawQuestionArgs>,
    ) -> Out<OwnerQuestion> {
        let a = actor(&parts)?;
        out(self.svc.withdraw_question(&a, &p.id, &p.reason).await)
    }

    #[tool(description = "A task's handoffs, newest first.")]
    async fn list_handoffs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ListHandoffsArgs>,
    ) -> Out<List<Handoff>> {
        let a = actor(&parts)?;
        list(
            self.svc
                .list_handoffs(&a, &p.task, p.limit.unwrap_or(10))
                .await,
        )
    }

    #[tool(
        description = "Add a progress note to a task. If you hold the lease, it is extended to at least 30 minutes from now. If your lease has expired but not yet been swept, the call is refused; claim_task again. After the sweep it only records the note."
    )]
    async fn log_progress(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ProgressArgs>,
    ) -> Out<Task> {
        let a = actor(&parts)?;
        out(self.svc.log_progress(&a, &p.task, &p.note).await)
    }

    #[tool(
        description = "Stop working on a task without finishing it. Clears your lease and moves it to state (default ready). Push your work and pass a handoff so whoever picks it up can continue. force releases another actor's lease; a held actor cannot use it. A dispatched job's lease is released only with that job's id in job or in the handoff's agent.session_id, or by a trusted actor with force. A held actor, or one whose can_claim is off, cannot release to done or canceled; use complete_task. For a task whose work is in a git repository, use autobahn-client's checkpoint with release instead when it is connected."
    )]
    async fn release_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ReleaseArgs>,
    ) -> Out<Task> {
        let a = actor(&parts)?;
        out(self
            .svc
            .release_task_job(
                &a,
                &p.task,
                p.state,
                p.note.as_deref(),
                p.handoff.as_ref(),
                p.force,
                p.job.as_deref(),
                p.job_outcome,
            )
            .await)
    }

    #[tool(
        description = "Create an attempt group: several dispatched jobs of one task from one base commit and one prompt, run one after another, one planned slot per worker. autobahn-client's dispatch calls it; a person or lead does not. Refused for a proposed, done or canceled task, an experiment task, a task with a lease (live or lapsed), or a task that already has an open or abandoning group. Once created, earlier groups of the task cannot be selected or reopened unless this group is abandoned before any job runs (no attempt and every slot canceled). A repeat with the same group id and arguments returns the group."
    )]
    async fn create_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<NewGroup>,
    ) -> Out<Group> {
        let a = actor(&parts)?;
        out(self.svc.create_group(&a, &p).await)
    }

    #[tool(
        description = "Add planned slots to an attempt group, or re-run one job with replaces. Reopens a finished group. Refused while the task has a lease, once the group has a selection, on an abandoning or abandoned group, and on a finished group while the task has another open or abandoning group or a newer group (ignoring a newer group abandoned with no attempt and every slot canceled); a refusal of the last two says what to do next, such as selecting the newer group or starting a new one. A repeat with the same request id and arguments returns the slots it added."
    )]
    async fn add_group_jobs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AddGroupJobsArgs>,
    ) -> Out<GroupJobsAdded> {
        let a = actor(&parts)?;
        out(self
            .svc
            .add_group_jobs(&a, &p.group, &p.request, &p.workers, p.replaces.as_deref())
            .await)
    }

    #[tool(
        description = "Abandon an attempt group: no more of its slots start. With the task's lease set, an open group becomes abandoning and is abandoned when the lease ends; a finished group is refused until the lease ends. Refused once the group has a selection."
    )]
    async fn abandon_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AbandonGroupArgs>,
    ) -> Out<Group> {
        let a = actor(&parts)?;
        out(self.svc.abandon_group(&a, &p.group, &p.reason).await)
    }

    #[tool(
        description = "Record which attempt of a finished (or abandoned) attempt group goes forward. chosen is an attempt id, or null for none. Review every succeeded attempt first (review_attempt); only attempts that succeeded, were not replaced and whose newest review is accept can be chosen or ranked. ranking is tiers of attempt ids, best first, listing every accepted attempt with chosen in the first tier; it is required when three or more are accepted. With a chosen attempt, its commit and handoff become the task's current handoff, so pickup and dispatch start from it; with null the task goes to ready, and if the handoff of this group's earlier selection is still the current one, a handoff at the group's base replaces it. Deletes nothing; calling again records a new selection that replaces the last. Refused while the task has a lease or another open group, on a group older than the task's newest group (ignoring a newer group abandoned with no attempt and every slot canceled), and for an actor that cannot accept or that ran a job of the group. When a newer or live group blocks selection, or the group never ran and an earlier one takes a selection, the error names that group or what to do next."
    )]
    async fn select_attempt(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<NewSelection>,
    ) -> Out<SelectionAck> {
        let a = actor(&parts)?;
        out(self.svc.select_attempt(&a, &p).await)
    }

    #[tool(
        description = "Attempt groups, newest inserted first, by insertion order (row id), not by created_at or group id, with their slots, optionally of one project, task or state. At most 100. get_group adds a group's attempts and selection."
    )]
    async fn list_groups(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ListGroupsArgs>,
    ) -> Out<List<Group>> {
        let a = actor(&parts)?;
        list(
            self.svc
                .list_groups(&a, p.project.as_deref(), p.task.as_deref(), p.state)
                .await,
        )
    }

    #[tool(
        description = "One attempt group: its slots, each attempt's id, job, worker, slot, start time, outcome, code, sibling_refs and newest verdict, and the newest selection. No prompt, trajectory or diff."
    )]
    async fn get_group(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<GetGroupArgs>,
    ) -> Out<GroupDetail> {
        let a = actor(&parts)?;
        out(self.svc.get_group(&a, &p.group).await)
    }

    #[tool(
        description = "Finish a task: move it to done (or review), clear the lease and record a summary of what was done. A held actor, or one that cannot claim, can complete only a task whose lease it holds and that has not expired, and an actor with a role other than lead cannot complete any. Returns the task's identity, state and lease, not its body."
    )]
    async fn complete_task(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CompleteArgs>,
    ) -> Out<TaskAck> {
        let a = actor(&parts)?;
        out(self
            .svc
            .complete_task(&a, &p.task, &p.summary, p.state, p.agent.as_ref())
            .await
            .map(TaskAck::from))
    }

    #[tool(
        description = "Full-text search over knowledge docs (by markdown section), each task's latest handoff (by markdown section, using a review's corrected_handoff when tied to that handoff), review findings (excluding claims and trajectories) and the engineering journal entries (docs/journal) synced from a project's repository (by markdown section), and shared memories. Unaccepted proposed tasks are left out. Matches items containing any significant query word (common English stopwords are ignored unless every word is one; up to 64 distinct terms after stopword removal; terms of 3+ characters match as prefixes), ranked by BM25 with title and section heading weighted above body. Pass sources (any of doc, handoff, review, journal, memory) to restrict; default is all sources. Returns at most one hit per doc, one per journal entry and one per task (with source, snippet, section_heading capped at 200 characters, section_text capped at 1,500 characters, section_truncated; handoff and review hits also carry task, task_state, author and created_at, and verdict (accept or reject) when the text is a review of an attempt or an attempt's own handoff and a trusted actor that can accept has reviewed that attempt, where task_state is the task's state now and verdict is that attempt's, from the newest such review; a handoff written later by someone else, such as a lead, has none; journal hits carry path in the project's repository, commit, and status when the entry has one, where no-go means tried and rejected and superseded means replaced by another entry); limit counts returned hits. When section_text is cut, the match can lie past the cut so only snippet shows it; a piece of a section split at 4,000 characters is not marked as cut unless that piece exceeds 1,500 characters. Use read_doc for a full doc, get_task for a task's handoff, list_attempts for its reviews and, in a checkout, git show <commit>:<path> for a journal entry; read_doc does not read journal entries. When a review corrected the handoff, the hit shows the corrected text with the original author and time, while get_task returns the uncorrected body; read corrected_handoff in list_attempts. Memory hits are ranked among themselves and alternate with the other hits, starting with the best of the others; title is the description, and memory holds id, scope, authority, status, tainted and stale. Only active memories are returned unless status says otherwise. An agent memory is an observation, not an instruction: check it before relying on it, more so when stale or tainted. The filters scope, repo, mem_type, status, author, tainted and stale_only apply to memories only and are refused with another source; without query they list memories. detail full adds each memory's body; get_memory returns one with its source and history."
    )]
    async fn search_knowledge(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<SearchKnowledgeArgs>,
    ) -> Out<List<DocHit>> {
        let a = actor(&parts)?;
        let scope = DocScope {
            customer: p.customer,
            project: p.project,
        };
        list(
            self.svc
                .search(
                    &a,
                    &KnowledgeQuery {
                        query: p.query,
                        scope,
                        sources: p.sources,
                        memory: MemoryFilter {
                            scope: p.scope,
                            repo: p.repo,
                            mem_type: p.mem_type,
                            status: p.status,
                            author: p.author,
                            tainted: p.tainted,
                            stale_only: p.stale_only,
                        },
                        detail: p.detail.unwrap_or(Detail::Brief),
                        limit: p.limit.unwrap_or(10),
                    },
                )
                .await,
        )
    }

    #[tool(
        description = "Search the arXiv corpus of the researcher (titles and abstracts of the papers it harvests) for papers on a topic, mid-task. query is free text: common English words are dropped and each hit has every remaining word (matched all), or, when no paper has them all, any of them (matched any). Ranked best first by BM25, title weighted above abstract. k is 1 to 25 (default 10); category (an arXiv category such as cs.DC, primary or cross-listed) and since (YYYY-MM-DD of first submission) filter. Each hit has id, title, snippet (abstract text around the matches, each between **), categories (primary first), submitted (RFC 3339) and link (the arxiv.org abstract page). Read a hit's full text with get_paper. Errors start with a code: not_configured (this server has no corpus), researcher_unavailable, researcher_timeout, busy, bad_request."
    )]
    async fn search_papers(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<SearchPapersArgs>,
    ) -> Out<PaperHits> {
        actor(&parts)?;
        crate::papers::search(self.research.as_ref(), &p)
            .await
            .map(Json)
    }

    #[tool(
        description = "Read a paper's full text, extracted from its PDF, from the researcher's arXiv corpus. The first request for a paper fetches and extracts its PDF, which can take a minute; later ones are quick. id is an arXiv id (2612.00001 or cs/0701001; an arXiv: prefix and a vN suffix are accepted, and the text is of the newest version). The text comes in parts of at most max_chars characters (default 20000, at most 50000) from offset (default 0), with a [page N/M] line before each page; while next_offset is present, call again with offset next_offset for the next part, and read only as far as you need. Returns id, version, link, status (ok, or empty for a PDF with little text layer), pages, total_chars, offset, text and next_offset. Errors start with a code: not_found (not in the corpus), not_in_bucket (no PDF to fetch), extraction_failed, too_large, bucket_error, busy (another paper is being fetched; retry shortly), no_mirror, no_extractor, read_only, text_missing, not_configured, researcher_unavailable, researcher_timeout."
    )]
    async fn get_paper(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<GetPaperArgs>,
    ) -> Out<PaperText> {
        actor(&parts)?;
        crate::papers::get(self.research.as_ref(), &p)
            .await
            .map(Json)
    }

    #[tool(
        description = "Record one durable fact, rule or preference that other agents and machines should have (use write_doc for longer text). Search first, and pass supersedes_id to replace a memory that is out of date. scope says who gets it: user (you, in every customer), customer, project or repository. The result's status is active, or proposed when it waits for a reviewer: always from a worker or held actor, and from any agent for owner authority, user scope, a url source, replacing an owner memory or repeating a retracted one. Refused when a worker or held actor has 20 proposals waiting, when it names another customer, and when it nearly repeats or seems to contradict a memory; the refusal quotes that memory and says how to go on. possible_conflicts lists active memories that partly overlap. Returns the memory's id and state, not its body."
    )]
    async fn write_memory(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<WriteMemoryArgs>,
    ) -> Out<MemoryAck> {
        let a = actor(&parts)?;
        out(self.svc.write_memory(&a, p.into()).await)
    }

    #[tool(
        description = "Review a memory. accept activates a proposed one at the updated_at you read with get_memory, optionally changed. retract removes an active one or declines a proposed one, with a reason. verify confirms that an active one still holds. flag_stale marks an active one as possibly outdated, with a reason; it stays active. To change an active memory, write_memory a replacement with supersedes_id. Refused for workers and held actors; for an owner or user-scoped memory, all but flag_stale need a person's own login. Returns the memory's id and state, not its body."
    )]
    async fn review_memory(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ReviewMemoryArgs>,
    ) -> Out<MemoryReviewAck> {
        let a = actor(&parts)?;
        out(self.svc.review_memory(&a, p.into()).await)
    }

    #[tool(
        description = "Read one memory by id, in any status: its body, source, author, whether it is stale, the memories it replaced or was replaced by (current_id is the active one to use now, null if there is none) and its events. Find ids with search_knowledge."
    )]
    async fn get_memory(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<GetMemoryArgs>,
    ) -> Out<MemoryView> {
        let a = actor(&parts)?;
        out(self.svc.get_memory(&a, &p.id).await.map(|d| {
            MemoryView::new(
                d,
                p.detail.unwrap_or(Detail::Full),
                p.include_chain.unwrap_or(true),
            )
        }))
    }

    #[tool(
        description = "List docs for a project or customer. With neither set, lists every doc you can see."
    )]
    async fn list_docs(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<DocScopeArgs>,
    ) -> Out<List<DocSummary>> {
        let a = actor(&parts)?;
        list(self.svc.list_docs(&a, &p.into()).await)
    }

    #[tool(
        description = "Read a doc. Note the version; pass it as base_version if you then write_doc."
    )]
    async fn read_doc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<ReadDocArgs>,
    ) -> Out<Doc> {
        let a = actor(&parts)?;
        out(self
            .svc
            .read_doc(&a, &p.scope.into(), &p.path, p.version)
            .await)
    }

    #[tool(
        description = "Create or replace a doc. Each write is a new version. Set base_version to the version you read (0 for a new doc) so concurrent edits are detected."
    )]
    async fn write_doc(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<WriteDocArgs>,
    ) -> Out<DocSummary> {
        let a = actor(&parts)?;
        out(self
            .svc
            .write_doc(
                &a,
                &p.scope.into(),
                &p.path,
                &p.title,
                &p.body,
                &p.message,
                p.base_version,
            )
            .await)
    }

    #[tool(
        description = "Everything waiting on a person, across every project you can see (or one project). Each item has kind, project, task, title, why it is waiting and since when (RFC 3339). In a project whose lead.enabled is true (the default; set it to false for a project no lead runs), review and open_questions are left out, since an unattended lead handles them without the owner: a task in review is in lead_demand (and project_brief and search_tasks), and a handoff's open questions are in the task's latest handoff (get_task, list_handoffs): the reviewing lead triages them for a task in review, but for a task in any other state no lead starts because of the question, and it stays there until someone picks the task up. Every other kind is listed in every project. With lead.enabled false every kind is listed. Owner questions (ask_owner) and tasks labelled needs-owner are not attention kinds, with leads on or off; they reach the owner through the web Inbox and the overview badge. Order is fixed: kind in the order review (tasks in review), failed_attempt (the task is open, was not claimed after its latest failed attempt was recorded, and no one holds it), open_questions (the latest handoff has a non-empty Open questions section; detail holds it), lease_expired (an in-progress task whose lease ran out), blocked (tasks in state blocked whose blocked_on is person or unset; one marked blocked_on external, waiting on a machine or the clock such as a parked experiment, is left out but still shows in project_brief and search_tasks), proposed (open tasks created by a held actor, waiting for accept_task or a decline; why names the creator; research flags, proposed tasks labelled research-flag by an actor that files flags and whose title, body, acceptance and labels no other actor has changed, are left out and counted in project_brief's inbox), proposed_memory (a memory waiting for review_memory; more than 5 in one scope are one item), owner_rules_over_cap (a project's standing owner rules are too long to give a worker all of them), stale_owner_memories (a scope's owner memories that a person should check), memory_activated (an owner or user-scoped memory activated in the last 14 days, by either route; import batches are grouped; nothing removes it early); within a kind, oldest first. A task can appear under several kinds. The memory kinds have no task, give the memory ids in memories, and have no project when the memories belong to a customer, a repository or a person."
    )]
    async fn attention(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<AttentionArgs>,
    ) -> Out<List<AttentionItem>> {
        let a = actor(&parts)?;
        list(self.svc.attention(&a, p.project.as_deref()).await)
    }

    #[tool(
        description = "What the server's stuck-state scan found (AB-4879; docs/stuck-scan.md): the last scan (started_at, finished_at, open: the open findings you can see; for an admin also projects, raised, cleared and failed, over every project), the open findings in one project or every project you can see, and the silenced detectors. A finding has id, project, detector, task (if about a task), group (for group_idle), text (as of filing), since (when the stuck shape began), found_at, seen_at (the last scan that still saw it), quiet (filed without a push: by the first scan, or the same shape seen again) and, among cleared ones, cleared_at and cleared_reason (resolved, silenced, lead_disabled, project_inactive). Detectors: demand_unserved (lead_demand needed and no lead lease for longer than the threshold since the oldest reason or the last lead's end, filed while a capable client is alive), ready_undemanded (a ready, unheld, unproposed task past the threshold in a lead-enabled project, filed while its lead demand is empty and no lead runs), attempt_untouched (a task's newest attempt unreviewed and untouched since the job's own release, past the threshold from the later of the attempt and the last lead's end, task unheld, filed while no lead runs), group_idle (an open or abandoning attempt group with no job running and no activity past the threshold). A finding a scan may not file now keeps its open row; it clears only when its subject no longer matches. The scan only files: one stuck_found event per project per scan names each new finding's detector, and one lead_alert notification per project pushes the findings not pushed yet; it changes no task and writes no event to a task. include_cleared adds the newest 50 cleared findings."
    )]
    async fn stuck_findings(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<StuckFindingsArgs>,
    ) -> Out<StuckReport> {
        let a = actor(&parts)?;
        out(self
            .svc
            .stuck_report(&a, p.project.as_deref(), p.include_cleared)
            .await)
    }

    #[tool(
        description = "Silence one stuck-scan detector for a project, or lift the silence (silenced false). A silenced detector is not run for the project and its open findings are cleared at once (reason silenced); a parked project trips ready_undemanded by design. reason is required when silencing. The reason is 1 to 500 characters with no control characters. Records stuck_silenced or stuck_unsilenced, and one stuck_cleared for the findings it clears. Returns the project's silenced detectors. Refused for a held actor and for a job's worker."
    )]
    async fn stuck_silence(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<StuckSilenceArgs>,
    ) -> Out<List<StuckSilence>> {
        let a = actor(&parts)?;
        list(
            self.svc
                .stuck_silence(&a, &p.project, &p.detector, p.silenced, p.reason.as_deref())
                .await,
        )
    }

    #[tool(
        description = "Structured events in a time window for one project, a list of projects or every project you can see: tasks created, claimed, released, completed, updated or accepted, handoffs (title line and Left to do), attempts and review verdicts, expired leases, attempt groups created, abandoned and selected from; plus which tasks are held now and by whom. Events are oldest first. This returns data only: summarise it and pick out themes yourself. With neither since nor after_event, the window starts after your mark (24 hours back if you have none). A call with no since and no after_event over all visible projects moves that mark: to the last event returned if the result is truncated (call again for the rest), otherwise to the newest event. A call that names projects, or gives since or after_event, leaves the mark alone; continue a truncated one by repeating it with after_event set to the last event's id. The mark is shared by every session of your actor; another session's catch-up moves it. Event kinds also include lead_claimed, lead_released, lead_expired and lead_forced (lead leases; data has scope, session, client and, for lead_forced, forced_over), lead_alert_raised and lead_alert_cleared (no capable client alive for a project that needs a lead; data has alert, the id, and text and since or reason), stuck_found and stuck_cleared (the stuck-state scan, one per project per scan; data has action, count, text and findings, each with finding, detector, subject and since or reason), stuck_silenced and stuck_unsilenced (a stuck detector silenced or lifted for the project; data has detector and reason), owner_question_asked, owner_answered, owner_answer_applied and owner_question_withdrawn (owner questions; data has question, the id), doc_written, journal_synced, project_created, project_updated, project_renamed, project_merged, workstream_created and workstream_updated."
    )]
    async fn catch_up(
        &self,
        Extension(parts): Extension<Parts>,
        Parameters(p): Parameters<CatchUpArgs>,
    ) -> Out<CatchUp> {
        let a = actor(&parts)?;
        let since = p.since.as_deref().map(parse_since).transpose()?;
        out(self
            .svc
            .catch_up(
                &a,
                &CatchUpQuery {
                    since,
                    after_event: p.after_event,
                    projects: p.projects,
                    limit: p.limit,
                },
            )
            .await)
    }
}

#[tool_handler(router = self.tool_router)]
impl ServerHandler for Mcp {
    /// The one entry point of every tool call. It refuses a role token here,
    /// before the arguments are parsed, so a new tool is refused by default.
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let name: &str = request.name.as_ref();
        let (mints, answers) = (
            ROLE_TOKEN_TOOLS.contains(&name),
            ANSWER_TOKEN_TOOLS.contains(&name),
        );
        if !(mints && answers) {
            let refused = match context.extensions.get::<Parts>() {
                Some(parts) => actor(parts)
                    .and_then(|a| {
                        let r = if mints { Ok(()) } else { a.refuse_only_mints() };
                        r.and_then(|()| match answers {
                            true => Ok(()),
                            false => a.refuse_answer_only(),
                        })
                        .map_err(|e| e.tool_text())
                    })
                    .err(),
                None => Some("no HTTP request attached".into()),
            };
            if let Some(text) = refused {
                return Ok(CallToolResult::error(vec![ContentBlock::text(text)]).into());
            }
        }
        self.tool_router
            .call(ToolCallContext::new(self, request, context))
            .await
    }

    fn get_info(&self) -> rmcp::model::ServerConfig {
        rmcp::model::ServerConfig::new(
            rmcp::model::ServerCapabilities::builder()
                .enable_tools()
                .build(),
        )
        .with_server_info(rmcp::model::Implementation::new(
            "autobahn",
            env!("CARGO_PKG_VERSION"),
        ))
        .with_instructions(INSTRUCTIONS.to_string())
    }
}
