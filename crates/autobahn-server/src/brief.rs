//! The shapes MCP tools return in place of an echo of what the caller sent
//! (write tools) and for `detail: "brief"` (read tools). The service layer
//! and the REST API keep returning the full rows; only `mcp.rs` uses these.

use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;

use crate::model::{
    BriefMemory, Detail, DocSummary, Event, Group, Handoff, HandoffAck, Inbox, Memory,
    MemoryDetail, MemoryEvent, MemoryLink, Project, ProjectBrief, Task, TaskDetail,
    WorkstreamTasks, ts,
};

/// Characters of a task body in a brief task.
pub const EXCERPT_CHARS: usize = 200;
/// History events a brief `get_task` or `get_memory` keeps (the newest).
pub const BRIEF_HISTORY: usize = 10;
/// Recent events a brief `project_brief` keeps (the newest).
pub const BRIEF_EVENTS: usize = 5;

/// The first `max` characters of `s`, with `…` appended when cut.
pub fn excerpt(s: &str, max: usize) -> String {
    match s.char_indices().nth(max) {
        Some((i, _)) => format!("{}…", s[..i].trim_end()),
        None => s.to_string(),
    }
}

/// What a task write returns: identity, state and lease, never the body or
/// acceptance the caller sent.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskAck {
    #[serde(rename = "ref")]
    pub reference: String,
    pub project: String,
    pub title: String,
    pub state: String,
    pub priority: i64,
    pub assignee: Option<String>,
    pub workstream: Option<String>,
    pub labels: Vec<String>,
    pub lease_holder: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub lease_expires_at: Option<i64>,
    /// The session id of the claim that holds the lease.
    pub lease_session_id: Option<String>,
    /// For a blocked task: `person`, `external` or unset.
    pub blocked_on: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub updated_at: i64,
    /// True while the task waits for a trusted actor's accept_task.
    pub proposed: bool,
    /// For `update_task`: the fields the call set.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<&'static str>,
}

impl From<Task> for TaskAck {
    fn from(t: Task) -> Self {
        TaskAck {
            reference: t.reference,
            project: t.project,
            title: t.title,
            state: t.state,
            priority: t.priority,
            assignee: t.assignee,
            workstream: t.workstream,
            labels: t.labels,
            lease_holder: t.lease_holder,
            lease_expires_at: t.lease_expires_at,
            lease_session_id: t.lease_session_id,
            blocked_on: t.blocked_on,
            updated_at: t.updated_at,
            proposed: t.proposed,
            changed: Vec::new(),
        }
    }
}

/// A task in a search or a brief: no acceptance, a short body excerpt.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskBrief {
    #[serde(rename = "ref")]
    pub reference: String,
    pub project: String,
    pub title: String,
    pub state: String,
    pub priority: i64,
    pub assignee: Option<String>,
    pub workstream: Option<String>,
    pub labels: Vec<String>,
    pub lease_holder: Option<String>,
    /// For a blocked task: `person`, `external` or unset.
    pub blocked_on: Option<String>,
    /// True while the task waits for a trusted actor's accept_task.
    pub proposed: bool,
    /// The derived SDLC stage (docs/pipeline.md), when the read derives it;
    /// see the same field on the full task. Without the detail, for size.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stage: Option<String>,
    /// Whether the task is flagged for the owner: an open owner question,
    /// or an open task labelled needs-owner (with no open question, the
    /// lead's to convert). Set with `stage`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub needs_owner: Option<bool>,
    /// The first 200 characters of the body.
    pub excerpt: String,
}

impl From<Task> for TaskBrief {
    fn from(t: Task) -> Self {
        TaskBrief {
            excerpt: excerpt(&t.body, EXCERPT_CHARS),
            reference: t.reference,
            project: t.project,
            title: t.title,
            state: t.state,
            priority: t.priority,
            assignee: t.assignee,
            workstream: t.workstream,
            labels: t.labels,
            lease_holder: t.lease_holder,
            blocked_on: t.blocked_on,
            proposed: t.proposed,
            stage: t.stage,
            needs_owner: t.needs_owner,
        }
    }
}

/// A task as `search_tasks` returns it: the full row or the brief.
// Built once per row of a page and serialized at once, so the size gap
// between the variants costs nothing worth a box.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum TaskItem {
    Full(Task),
    Brief(TaskBrief),
}

/// The newest handoff in `get_task`: whole, or identity and code only.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum HandoffView {
    Full(Handoff),
    Brief(HandoffAck),
}

/// `get_task`'s result. With `detail: "full"` it has `history` complete and
/// neither count field; brief has the newest events and the counts.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct TaskView {
    pub task: Task,
    pub latest_handoff: Option<HandoffView>,
    pub history: Vec<Event>,
    /// Brief only: the number of events in the whole history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_total: Option<usize>,
    /// Brief only: events per kind over the whole history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub history_counts: Option<BTreeMap<String, usize>>,
    /// The task's attempt group: the open or abandoning one, else the
    /// newest. Omitted when the task has never had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<Group>,
    /// The task's owner questions (ask_owner), oldest first, with their
    /// state and answers. Omitted when it has none.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<crate::service::questions::OwnerQuestion>,
}

impl TaskView {
    pub fn full(d: TaskDetail) -> Self {
        TaskView {
            task: d.task,
            latest_handoff: d.latest_handoff.map(HandoffView::Full),
            history: d.history,
            history_total: None,
            history_counts: None,
            group: d.group,
            questions: d.questions,
        }
    }

    pub fn brief(d: TaskDetail) -> Self {
        let mut counts = BTreeMap::new();
        for e in &d.history {
            *counts.entry(e.kind.clone()).or_insert(0) += 1;
        }
        let total = d.history.len();
        let history = d
            .history
            .into_iter()
            .skip(total.saturating_sub(BRIEF_HISTORY))
            .collect();
        TaskView {
            task: d.task,
            latest_handoff: d
                .latest_handoff
                .map(|h| HandoffView::Brief(HandoffAck::from(&h))),
            history,
            history_total: Some(total),
            history_counts: Some(counts),
            group: d.group,
            questions: d.questions,
        }
    }
}

/// `get_memory`'s result.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryView {
    #[serde(flatten)]
    pub memory: Memory,
    /// Left out with `include_chain` false.
    #[serde(flatten)]
    pub chain: Option<MemoryChain>,
    /// Oldest first; the newest 10 when brief.
    pub events: Vec<MemoryEvent>,
    /// Brief only: the number of events in the whole history.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub events_total: Option<usize>,
}

/// The neighbours of a memory in its chain of replacements.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct MemoryChain {
    /// The active memory at the end of the chain of replacements, which is
    /// this one if it is active. Null when the chain ends in a memory that
    /// is not active.
    pub current_id: Option<String>,
    /// The memory `supersedes_id` names.
    pub supersedes: Option<MemoryLink>,
    /// The memory `superseded_by` names.
    pub replacement: Option<MemoryLink>,
}

impl MemoryView {
    pub fn new(d: MemoryDetail, detail: Detail, include_chain: bool) -> Self {
        let total = d.events.len();
        let (skip, events_total) = match detail {
            Detail::Full => (0, None),
            Detail::Brief => (total.saturating_sub(BRIEF_HISTORY), Some(total)),
        };
        MemoryView {
            memory: d.memory,
            chain: include_chain.then_some(MemoryChain {
                current_id: d.current_id,
                supersedes: d.supersedes,
                replacement: d.replacement,
            }),
            events: d.events.into_iter().skip(skip).collect(),
            events_total,
        }
    }
}

/// `project_brief`'s result with `detail: "brief"`: open tasks as
/// [`TaskBrief`] and only the newest events.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ProjectBriefShort {
    pub project: Project,
    pub counts: BTreeMap<String, i64>,
    pub inbox: Inbox,
    pub open_tasks: Vec<TaskBrief>,
    pub by_workstream: Vec<WorkstreamTasks>,
    pub paused_workstreams: Vec<WorkstreamTasks>,
    pub recent_events: Vec<Event>,
    pub docs: Vec<DocSummary>,
    /// The active memories that apply in the project, at most 40, without
    /// their bodies: standing owner rules first, then by scope.
    pub memories: Vec<BriefMemory>,
    /// How many apply, those not listed included.
    pub memories_total: usize,
    /// Standing owner rules a worker on this project is not given, because
    /// the rules together are too long.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub owner_rules_over_cap: Vec<String>,
}

impl ProjectBriefShort {
    pub fn new(b: ProjectBrief) -> Self {
        ProjectBriefShort {
            project: b.project,
            counts: b.counts,
            inbox: b.inbox,
            open_tasks: b.open_tasks.into_iter().map(TaskBrief::from).collect(),
            by_workstream: b.by_workstream,
            paused_workstreams: b.paused_workstreams,
            // `recent_events` is newest first.
            recent_events: b.recent_events.into_iter().take(BRIEF_EVENTS).collect(),
            docs: b.docs,
            memories: b
                .memories
                .into_iter()
                .map(|m| BriefMemory { body: None, ..m })
                .collect(),
            memories_total: b.memories_total,
            owner_rules_over_cap: b.owner_rules_over_cap,
        }
    }
}

/// `project_brief`'s result: the full brief or the short one.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum ProjectBriefView {
    Full(ProjectBrief),
    Brief(ProjectBriefShort),
}
