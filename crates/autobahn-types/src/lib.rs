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
