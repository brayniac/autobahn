//! `detail: "brief"` shapes of the client's read tools. `job_status` and
//! `pickup` return these in place of the full job or task; `wait_job`,
//! `dispatch`, `cancel_job` and `extend_job` still return the full job.

use autobahn_types::markdown::section;
use autobahn_types::{CodeRef, Handoff};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::dispatch::{Job, JobState, QueueView};

/// A handoff reduced to the two sections a lead acts on.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct HandoffSections {
    pub id: String,
    /// The "Left to do" section, if the handoff has one.
    pub left_to_do: Option<String>,
    /// The "Open questions" section, if the handoff has one.
    pub open_questions: Option<String>,
}

impl HandoffSections {
    pub fn new(h: &Handoff) -> Self {
        HandoffSections {
            id: h.id.clone(),
            left_to_do: section(&h.body, "Left to do"),
            open_questions: section(&h.body, "Open questions"),
        }
    }
}

/// A job as `job_status` shows it with `detail: "brief"`.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct JobBrief {
    pub id: String,
    pub task: String,
    pub worker: String,
    /// The model the worker ran, if known.
    pub model: Option<String>,
    pub state: JobState,
    pub phase: Option<String>,
    pub end: Option<String>,
    /// The attempt id for `review_attempt`.
    pub attempt: Option<String>,
    /// The pushed commit, once finished.
    pub code: Option<CodeRef>,
    /// The commit the worktree started from: diff from here to review.
    pub base_commit: String,
    pub branch: String,
    pub warnings: Vec<String>,
    pub error: Option<String>,
    pub queue: Option<QueueView>,
    /// The attempt group the job belongs to, and the slot it fills.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub group_slot: Option<i64>,
    pub deadline_ms: Option<u64>,
    /// Left to do and Open questions of the job's handoff. Absent in a job
    /// list.
    pub handoff: Option<HandoffSections>,
}

impl JobBrief {
    pub fn new(j: &Job, with_handoff: bool) -> Self {
        JobBrief {
            id: j.id.clone(),
            task: j.task.clone(),
            worker: j.worker.clone(),
            model: j.model.clone(),
            state: j.state,
            phase: j.phase.clone(),
            end: j.end.clone(),
            attempt: j.attempt.clone(),
            code: j.code.clone(),
            base_commit: j.base_commit.clone(),
            branch: j.branch.clone(),
            warnings: j.warnings.clone(),
            error: j.error.clone(),
            queue: j.queue.clone(),
            group: j.group.clone(),
            group_slot: j.group_slot,
            deadline_ms: j.deadline_ms,
            handoff: if with_handoff {
                j.handoff.as_ref().map(HandoffSections::new)
            } else {
                None
            },
        }
    }
}

/// A job in `job_status`'s result: the whole job or the brief.
#[derive(Debug, Clone, Serialize, JsonSchema)]
#[serde(untagged)]
pub enum JobView {
    Full(Box<Job>),
    Brief(Box<JobBrief>),
}

/// The jobs `job_status` returns. A single job defaults to full, a list to
/// brief; `detail` overrides either.
pub fn job_views(
    jobs: Vec<Job>,
    single: bool,
    detail: Option<autobahn_types::Detail>,
) -> Vec<JobView> {
    use autobahn_types::Detail;
    let detail = detail.unwrap_or(if single { Detail::Full } else { Detail::Brief });
    jobs.into_iter()
        .map(|j| match detail {
            Detail::Full => JobView::Full(Box::new(j)),
            Detail::Brief => JobView::Brief(Box::new(JobBrief::new(&j, single))),
        })
        .collect()
}

/// The task in `pickup`'s result with `detail: "brief"`: the claim's task
/// without the creator and timestamps. The claim's task has no history.
pub fn brief_claim_task(t: &Value) -> Value {
    let mut t = t.clone();
    if let Some(m) = t.as_object_mut() {
        for k in ["created_by", "created_at", "updated_at"] {
            m.remove(k);
        }
    }
    t
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Billing;
    use autobahn_types::Detail;
    use serde_json::json;

    const BODY: &str = "## Goal\nGOALMARK\n\n## Done\nDONEMARK\n\n## Left to do\n- LEFTMARK\n\n## Open questions\n- QUESTIONMARK?\n\n## How to verify\nVERIFYMARK\n";

    fn job(id: &str, with_handoff: bool) -> Job {
        Job {
            id: id.into(),
            task: "WEB-1".into(),
            worker: "w".into(),
            agent: "claude-code".into(),
            model: Some("MODELMARK".into()),
            billing: Billing::Subscription,
            state: JobState::Succeeded,
            branch: "task/web-1".into(),
            base: "HEAD".into(),
            warnings: vec!["WARNMARK".into()],
            worktree: "/WORKTREEMARK".into(),
            cleaned_up: false,
            repo: "/r".into(),
            log: "/l".into(),
            exit_code: Some(0),
            error: None,
            code: Some(CodeRef {
                repo: "u".into(),
                branch: Some("task/web-1".into()),
                commit: "abc1234".into(),
            }),
            handoff: with_handoff.then(|| Handoff {
                id: "h1".into(),
                task: "WEB-1".into(),
                author: "a".into(),
                body: BODY.into(),
                code: None,
                agent: None,
                group: None,
                role: None,
                drops_role: false,
                created_at: "t".into(),
                review: None,
            }),
            base_commit: "def5678".into(),
            attempt: Some("att1".into()),
            phase: Some("done".into()),
            end: Some("succeeded".into()),
            queue: None,
            deadline_ms: None,
            max_deadline_ms: None,
            last_progress_ms: None,
            last_progress: None,
            stopped_after_result: false,
            group: None,
            group_slot: None,
            role: None,
        }
    }

    fn json_of(v: &[JobView]) -> Value {
        serde_json::to_value(v).unwrap()
    }

    #[test]
    fn one_job_is_full_by_default() {
        let v = json_of(&job_views(vec![job("j", true)], true, None));
        assert!(
            v[0]["handoff"]["body"]
                .as_str()
                .unwrap()
                .contains("GOALMARK")
        );
        assert_eq!(v[0]["worktree"], "/WORKTREEMARK");
    }

    #[test]
    fn a_list_is_brief_by_default_with_no_handoff() {
        let v = json_of(&job_views(vec![job("j", true)], false, None));
        let j = &v[0];
        assert_eq!(j["id"], "j");
        assert_eq!(j["state"], "succeeded");
        assert_eq!(j["model"], "MODELMARK");
        assert_eq!(j["phase"], "done");
        assert_eq!(j["end"], "succeeded");
        assert_eq!(j["attempt"], "att1");
        assert_eq!(j["code"]["commit"], "abc1234");
        assert_eq!(j["base_commit"], "def5678");
        assert_eq!(j["warnings"], json!(["WARNMARK"]));
        assert!(j["handoff"].is_null());
        let text = j.to_string();
        for m in ["GOALMARK", "LEFTMARK", "WORKTREEMARK"] {
            assert!(!text.contains(m), "{m} in {text}");
        }
    }

    #[test]
    fn brief_for_one_job_keeps_left_to_do_and_open_questions_only() {
        let v = json_of(&job_views(vec![job("j", true)], true, Some(Detail::Brief)));
        let h = &v[0]["handoff"];
        assert_eq!(h["id"], "h1");
        assert_eq!(h["left_to_do"], "- LEFTMARK");
        assert_eq!(h["open_questions"], "- QUESTIONMARK?");
        let text = v[0].to_string();
        for m in ["GOALMARK", "DONEMARK", "VERIFYMARK"] {
            assert!(!text.contains(m), "{m} in {text}");
        }
    }

    #[test]
    fn full_on_a_list_keeps_the_whole_jobs() {
        let v = json_of(&job_views(vec![job("j", true)], false, Some(Detail::Full)));
        assert!(
            v[0]["handoff"]["body"]
                .as_str()
                .unwrap()
                .contains("DONEMARK")
        );
    }

    #[test]
    fn a_handoff_without_the_sections_gives_none() {
        let mut j = job("j", true);
        j.handoff.as_mut().unwrap().body = "## Goal\nx\n".into();
        let v = json_of(&job_views(vec![j], true, Some(Detail::Brief)));
        assert!(v[0]["handoff"]["left_to_do"].is_null());
        assert!(v[0]["handoff"]["open_questions"].is_null());
    }

    #[test]
    fn brief_claim_task_drops_creator_and_timestamps() {
        let t = json!({"ref": "WEB-1", "body": "b", "acceptance": "a", "created_by": "x",
            "created_at": "t", "updated_at": "t", "state": "in_progress"});
        let b = brief_claim_task(&t);
        assert_eq!(
            b,
            json!({"ref": "WEB-1", "body": "b", "acceptance": "a", "state": "in_progress"})
        );
    }

    #[test]
    fn brief_task_keeps_identity_state_and_lease_only() {
        let t = json!({"ref": "WEB-1", "project": "WEB", "title": "T", "body": "BODYMARK",
            "acceptance": "ACCEPTMARK", "state": "review", "priority": 2, "assignee": null,
            "workstream": null, "labels": [], "lease_holder": null, "lease_expires_at": null,
            "created_by": "x", "created_at": "t", "updated_at": "u"});
        let b = crate::brief_task(&t);
        assert_eq!(b["ref"], "WEB-1");
        assert_eq!(b["state"], "review");
        assert!(b["lease_holder"].is_null());
        assert_eq!(b["updated_at"], "u");
        assert!(!b.to_string().contains("MARK") && b.get("created_by").is_none());
    }
}
