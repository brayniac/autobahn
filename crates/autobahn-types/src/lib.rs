//! Types shared by `autobahn-server` and `autobahn-client`. Anything both
//! sides serialize belongs here, so a field added on one side cannot drift
//! from the other.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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
    /// RFC 3339.
    pub created_at: String,
}
