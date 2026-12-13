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
//!
//! [`Client::review_attempt`] records a review with its reviewer's usage
//! (AB-181). One reviewer agent often reviews several rounds, and its
//! transcript holds them all, so the usage recorded on a review is the
//! messages after the agent's last recorded review: the server keeps each
//! review's window (`usage_window`) and returns the latest as the agent's
//! `review_mark`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, bail};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use autobahn_types::lead::{LeadMark, ReviewUsageWindow, sum_windows};
use autobahn_types::usage::Usage;
use autobahn_types::{AgentInfo, ClaimCheck, NewReview, Verdict};

use crate::Client;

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

/// The one transcript of agent `agent_id` under `profile`. An error if none
/// or more than one is found, or it is over [`MAX_TRANSCRIPT_BYTES`].
pub fn find_transcript(
    profile: &Path,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<PathBuf> {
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
    Ok(path)
}

/// The session id of a subagent transcript at
/// `<project dir>/<session id>/subagents/agent-<id>.jsonl`.
fn session_of(path: &Path) -> Option<String> {
    let s = path.parent()?.parent()?.file_name()?.to_str()?;
    valid_id(s).then(|| s.to_string())
}

/// The cumulative usage of agent `agent_id`'s transcript under `profile`.
/// An error if no transcript or more than one is found, or it has no turns.
pub fn subagent_usage(
    profile: &Path,
    agent_id: &str,
    session_id: Option<&str>,
) -> Result<SubagentUsage> {
    let path = find_transcript(profile, agent_id, session_id)?;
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

/// A review for [`Client::review_attempt`]: the server's `review_attempt`
/// arguments, with the reviewer's usage named by its agent id.
#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub struct ReviewArgs {
    /// Task reference, e.g. "WEB-12".
    pub task: String,
    /// Attempt id: the job's `attempt`, or one from list_attempts.
    pub attempt: String,
    pub verdict: Verdict,
    /// Each problem found, one per entry, specific enough to act on.
    #[serde(default)]
    pub findings: Vec<String>,
    /// Each Done and Decisions claim in the worker's handoff, checked.
    #[serde(default)]
    pub claims: Vec<ClaimCheck>,
    /// The worker's handoff rewritten so that every claim in it is true.
    pub corrected_handoff: Option<String>,
    /// Who wrote `corrected_handoff`, if not the reviewer.
    pub corrected_by: Option<AgentInfo>,
    /// The reviewer's agent and model. Required, with `model` set.
    pub agent: Option<AgentInfo>,
    /// A short name for the reviewer's brief, such as "cs:review".
    pub prompt_template: Option<String>,
    /// The review tier the review ran at (`review_tier`'s `use_tier`, T1
    /// for a T0 the owner did not waive). Sets `prompt_template` to the
    /// tier's template, `cs:review/t1` or `cs:review/t2`; with
    /// `prompt_template` also given, the two must agree.
    pub tier: Option<crate::review_tier::Tier>,
    /// The sha256 of that brief as committed.
    pub prompt_template_version: Option<String>,
    /// The Claude Code subagent that did the review (the Agent tool's
    /// agent id). Its usage since its last recorded review is read from its
    /// transcript and recorded with the review.
    pub reviewer_agent_id: Option<String>,
    /// The session that started that subagent; needed only if two sessions
    /// have a subagent with that id.
    pub reviewer_session_id: Option<String>,
    /// The reviewer's usage, for a reviewer that is not a Claude Code
    /// subagent on this machine. Not with reviewer_agent_id.
    pub usage: Option<Usage>,
    /// Why the review has no usage (the lead reviewed it in its own turns,
    /// say). Required when neither reviewer_agent_id nor usage is given.
    pub no_usage_reason: Option<String>,
}

/// What [`Client::review_attempt`] recorded.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct ReviewRecorded {
    /// The server's acknowledgement: review id, attempt, verdict, counts.
    pub review: Value,
    /// The usage recorded with the review.
    pub usage: Option<Usage>,
    /// The part of the subagent's transcript the usage was read from.
    pub usage_window: Option<ReviewUsageWindow>,
    /// The agent's review mark before this review (Unix ms): the usage
    /// covers only messages after it.
    pub since: Option<i64>,
    pub transcript: Option<String>,
}

/// A refusal [`Client::review_attempt`] reads the transcript again for:
/// another recording moved the agent's marks after the read.
const REREAD: [&str; 2] = ["read the transcript again", "overlaps agent"];

/// Refuse a subagent mark from a server older than migration 0016 (0.1.24
/// and earlier): it ignores `agent_id`, so its mark is the session's own and
/// would be read as the agent's. The mark of a 0016 server names the agent.
pub(crate) fn refuse_old_server(mark: &LeadMark, agent: &str) -> Result<()> {
    if mark.agent_id.as_deref() != Some(agent) {
        bail!(
            "the server returned no mark for agent {agent}: it is older than the subagent \
             usage change (migration 0016, AB-181). Upgrade autobahn-server before using \
             this autobahn-client for subagent usage"
        );
    }
    Ok(())
}

/// The `prompt_template` of a review at `tier`, checked against one given.
fn template_for(
    tier: Option<crate::review_tier::Tier>,
    given: Option<String>,
) -> Result<Option<String>> {
    use crate::review_tier::Tier;
    let Some(tier) = tier else { return Ok(given) };
    if tier == Tier::T0 {
        bail!(
            "a T0 attempt has no review unless the owner waives it; a review run without the \
             waiver is at T1: pass tier T1"
        );
    }
    let t = tier.template();
    match given {
        Some(g) if g != t => bail!("prompt_template {g:?} does not match tier {tier:?} ({t})"),
        _ => Ok(Some(t.to_string())),
    }
}

/// The project key of task reference `task` ("WEB-12" is "WEB").
fn project_of(task: &str) -> Result<&str> {
    task.rsplit_once('-')
        .map(|(p, _)| p)
        .filter(|p| !p.is_empty())
        .ok_or_else(|| anyhow!("not a task reference: {task:?}"))
}

impl Client {
    /// Record a review with the server's `review_attempt`. With
    /// `reviewer_agent_id`, the review's usage is the agent's messages after
    /// its last recorded review, read from its transcript under `profile`,
    /// and the window is sent with it so the next review starts after it.
    /// Without it, `usage` or `no_usage_reason` must be given.
    pub async fn review_attempt(&self, profile: &Path, a: ReviewArgs) -> Result<ReviewRecorded> {
        let agent = a.reviewer_agent_id.as_deref().filter(|s| !s.is_empty());
        let reason = a
            .no_usage_reason
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (agent, &a.usage, reason) {
            (Some(_), Some(_), _) => bail!("pass reviewer_agent_id or usage, not both"),
            (Some(_), _, Some(_)) | (_, Some(_), Some(_)) => {
                bail!("no_usage_reason is for a review recorded without usage")
            }
            (None, None, None) => bail!(
                "pass reviewer_agent_id (the reviewer subagent's agent id, from the Agent \
                 tool's result), or usage, or no_usage_reason saying why the review has none"
            ),
            _ => {}
        }
        let prompt_template = template_for(a.tier, a.prompt_template)?;
        let mut review = NewReview {
            verdict: a.verdict,
            findings: a.findings,
            claims: a.claims,
            corrected_handoff: a.corrected_handoff,
            corrected_by: a.corrected_by,
            agent: a.agent,
            prompt_template,
            prompt_template_version: a.prompt_template_version,
            usage: a.usage,
            usage_window: None,
            usage_omitted: reason.map(str::to_string),
        };
        let Some(agent) = agent else {
            let ack = self.send_review(&a.task, &a.attempt, &review).await?;
            return Ok(ReviewRecorded {
                review: ack,
                usage: review.usage,
                usage_window: None,
                since: None,
                transcript: None,
            });
        };
        let project = project_of(&a.task)?;
        let (p, ag, s) = (
            profile.to_path_buf(),
            agent.to_string(),
            a.reviewer_session_id.clone(),
        );
        let path =
            tokio::task::spawn_blocking(move || find_transcript(&p, &ag, s.as_deref())).await??;
        let session = session_of(&path)
            .with_context(|| format!("no session id in the path {}", path.display()))?;
        // Another recording of this agent (the lead-usage timer, or a second
        // review) between the read and the send moves its marks, and the
        // server refuses the window. Read again, once.
        let mut retried = false;
        loop {
            let mut args = json!({"project": project, "session_id": session});
            args["agent_id"] = json!(agent);
            let mark: LeadMark = self.tracker.call("lead_usage_mark", args).await?;
            refuse_old_server(&mark, agent)?;
            let since = mark.review_mark;
            let p = path.clone();
            let (windows, _) = tokio::task::spawn_blocking(move || {
                crate::lead_usage::read_subagent_windows(&p, since)
            })
            .await??;
            let Some((usage, started_at, ended_at)) = sum_windows(&windows) else {
                bail!(
                    "agent {agent} has no messages after its last recorded review{}. If an \
                     earlier call for this review lost its response, the review may be \
                     recorded already: check list_attempts for it first. Otherwise check \
                     reviewer_agent_id, or pass no_usage_reason if the agent did not review",
                    since.map(|m| format!(" (Unix ms {m})")).unwrap_or_default()
                );
            };
            review.usage = Some(usage);
            review.usage_window = Some(ReviewUsageWindow {
                session_id: session.clone(),
                agent_id: agent.to_string(),
                started_at,
                ended_at,
            });
            match self.send_review(&a.task, &a.attempt, &review).await {
                Err(e) if !retried && REREAD.iter().any(|m| format!("{e:#}").contains(m)) => {
                    retried = true;
                }
                Err(e) => return Err(e),
                Ok(ack) => {
                    return Ok(ReviewRecorded {
                        review: ack,
                        usage: review.usage,
                        usage_window: review.usage_window,
                        since,
                        transcript: Some(path.display().to_string()),
                    });
                }
            }
        }
    }

    async fn send_review(&self, task: &str, attempt: &str, r: &NewReview) -> Result<Value> {
        let mut args = serde_json::to_value(r)?;
        args["task"] = json!(task);
        args["attempt"] = json!(attempt);
        self.tracker.call("review_attempt", args).await
    }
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
    fn the_tier_sets_the_template() {
        use crate::review_tier::Tier;
        assert_eq!(template_for(None, None).unwrap(), None);
        assert_eq!(
            template_for(None, Some("cs:review".into()))
                .unwrap()
                .as_deref(),
            Some("cs:review")
        );
        assert_eq!(
            template_for(Some(Tier::T1), None).unwrap().as_deref(),
            Some("cs:review/t1")
        );
        assert_eq!(
            template_for(Some(Tier::T2), Some("cs:review/t2".into()))
                .unwrap()
                .as_deref(),
            Some("cs:review/t2")
        );
        assert!(template_for(Some(Tier::T1), Some("cs:review".into())).is_err());
        assert!(template_for(Some(Tier::T0), None).is_err());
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
