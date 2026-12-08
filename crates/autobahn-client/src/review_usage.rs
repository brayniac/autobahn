//! A Claude Code subagent's usage, read from its transcript, for
//! `review_attempt`'s `usage`.
//!
//! Claude Code (2.1.x) writes each subagent's transcript to
//! `<profile>/projects/<project dir>/<session id>/subagents/agent-<agent id>.jsonl`,
//! with `agent-<agent id>.meta.json` beside it (`description`, `model`,
//! `toolUseId`). `<profile>` is `CLAUDE_CONFIG_DIR`, else `~/.claude`. The
//! Agent tool's result carries the agent id. The transcript has one
//! `assistant` line per content block with that message's full `usage`, so
//! [`autobahn_types::turns::transcript_usage`] sums distinct message ids.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use schemars::JsonSchema;
use serde::Serialize;

use autobahn_types::usage::Usage;

/// Largest transcript read, in bytes.
pub const MAX_TRANSCRIPT_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct SubagentUsage {
    /// Pass this unchanged as `review_attempt`'s `usage`. `cost_usd` is
    /// notional (list prices; not a charge for subscription use) and absent
    /// for a model whose price is not known.
    pub usage: Usage,
    pub model: Option<String>,
    pub description: Option<String>,
    pub transcript: String,
}

/// An agent or session id: 1-64 of `[A-Za-z0-9_-]`, so it cannot leave the
/// directory it is joined to.
fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 64
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The transcripts of agent `agent_id` under `profile`, in session
/// `session_id` if given.
pub fn find_transcripts(
    profile: &Path,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<Vec<PathBuf>> {
    if !valid_id(agent_id) {
        bail!("agent_id must be 1-64 letters, digits, '-' or '_': {agent_id:?}");
    }
    if let Some(s) = session_id
        && !valid_id(s)
    {
        bail!("session_id must be 1-64 letters, digits, '-' or '_': {s:?}");
    }
    let file = format!("agent-{agent_id}.jsonl");
    let projects = profile.join("projects");
    let mut found = Vec::new();
    let dirs =
        std::fs::read_dir(&projects).with_context(|| format!("reading {}", projects.display()))?;
    for project in dirs.flatten() {
        let sessions: Vec<PathBuf> = match session_id {
            Some(s) => vec![project.path().join(s)],
            None => match std::fs::read_dir(project.path()) {
                Ok(rd) => rd.flatten().map(|e| e.path()).collect(),
                Err(_) => continue,
            },
        };
        for session in sessions {
            let p = session.join("subagents").join(&file);
            if p.is_file() {
                found.push(p);
            }
        }
    }
    Ok(found)
}

/// The usage of agent `agent_id`'s transcript under `profile`. An error if
/// no transcript or more than one is found, or it has no turns.
pub fn subagent_usage(
    profile: &Path,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<SubagentUsage> {
    let found = find_transcripts(profile, agent_id, session_id)?;
    let path = match found.as_slice() {
        [] => bail!(
            "no transcript agent-{agent_id}.jsonl under {}/projects/*/{}/subagents",
            profile.display(),
            session_id.unwrap_or("*")
        ),
        [p] => p.clone(),
        many => bail!(
            "{} transcripts for agent {agent_id}; pass session_id: {many:?}",
            many.len()
        ),
    };
    let len = std::fs::metadata(&path)?.len();
    if len > MAX_TRANSCRIPT_BYTES {
        bail!(
            "{} is {len} bytes, over the {MAX_TRANSCRIPT_BYTES}-byte limit",
            path.display()
        );
    }
    let text =
        std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
    let usage = autobahn_types::turns::transcript_usage(&text)
        .with_context(|| format!("{} has no assistant turns", path.display()))?;
    let meta: Option<serde_json::Value> =
        std::fs::read_to_string(path.with_file_name(format!("agent-{agent_id}.meta.json")))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
    let field = |k: &str| {
        meta.as_ref()
            .and_then(|m| m[k].as_str())
            .map(str::to_string)
    };
    Ok(SubagentUsage {
        usage,
        model: field("model"),
        description: field("description"),
        transcript: path.display().to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str =
        include_str!("../../autobahn-types/tests/fixtures/claude-subagent-transcript.jsonl");

    fn profile_with(session: &str, agent: &str) -> tempfile::TempDir {
        let t = tempfile::tempdir().unwrap();
        let dir = t
            .path()
            .join("projects/-Users-x-repo")
            .join(session)
            .join("subagents");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(format!("agent-{agent}.jsonl")), FIXTURE).unwrap();
        std::fs::write(
            dir.join(format!("agent-{agent}.meta.json")),
            r#"{"description":"Review AB-1","model":"claude-opus-5-5"}"#,
        )
        .unwrap();
        t
    }

    #[test]
    fn reads_a_subagent_transcript() {
        let p = profile_with("s1", "a7c79c42dddf459cd");
        let u = subagent_usage(p.path(), "a7c79c42dddf459cd", None).unwrap();
        assert_eq!(u.usage.turns, Some(49));
        assert!(u.usage.cost_usd.unwrap() > 0.0);
        assert_eq!(u.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(u.description.as_deref(), Some("Review AB-1"));
        assert!(subagent_usage(p.path(), "a7c79c42dddf459cd", Some("s1")).is_ok());
        let e = subagent_usage(p.path(), "a7c79c42dddf459cd", Some("s2")).unwrap_err();
        assert!(format!("{e}").contains("no transcript"), "{e}");
    }

    #[test]
    fn ids_cannot_leave_the_directory() {
        let p = profile_with("s1", "a1");
        for bad in ["../a1", "a/1", "", &"a".repeat(65)] {
            assert!(subagent_usage(p.path(), bad, None).is_err(), "{bad}");
            assert!(subagent_usage(p.path(), "a1", Some(bad)).is_err(), "{bad}");
        }
    }
}
