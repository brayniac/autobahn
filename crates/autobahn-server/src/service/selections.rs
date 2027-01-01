//! The reads of attempt groups and the choice among a group's attempts
//! (docs/design.md, "Attempt groups", "Choosing"). Group and slot records
//! are kept by [`super::groups`].

use std::collections::HashSet;

use serde_json::json;
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::groups::{
    GroupRow, earlier_selectable_group, fetch_group, group_row, live_group, newer_group,
    next_step_after_newer_group, visible_group,
};
use super::handoffs::{Body, MAX_HANDOFF_BYTES, check_len, insert_handoff};
use super::stored::{listed, stored};
use super::tasks::{fetch_task, scope};
use super::{Service, new_id, push_visible};
use crate::error::{Error, Result};
use crate::model::{
    Actor, AgentInfo, AttemptOutcome, CodeRef, Group, GroupAttempt, GroupDetail, GroupState,
    NewHandoff, Selection, SelectionAck, SiblingRef, SlotState, Task, Verdict, ts,
};

/// Largest selection reason, in bytes.
const MAX_REASON_BYTES: usize = 4 * 1024;
/// Most groups `list_groups` returns.
pub const MAX_LISTED_GROUPS: i64 = 100;

/// What `select_attempt` records.
#[derive(Debug, Clone, serde::Deserialize, schemars::JsonSchema)]
pub struct NewSelection {
    /// The group id.
    pub group: String,
    /// The attempt that goes forward, or null for none, which sends the task
    /// to ready.
    #[serde(deserialize_with = "serde::Deserialize::deserialize")]
    #[schemars(with = "serde_json::Value", extend("type" = ["string", "null"]))]
    pub chosen: Option<String>,
    /// Tiers of accepted attempt ids, best first; a tier with more than one
    /// id is a tie. Lists every accepted attempt, with `chosen` in the first
    /// tier. Required when three or more attempts are accepted; omitted, it
    /// is `[[chosen], [every other accepted attempt]]`.
    #[serde(default)]
    pub ranking: Option<Vec<Vec<String>>>,
    /// Why, at most 4 KiB. For a tie, why `chosen` is the one of them that
    /// goes forward.
    pub reason: String,
    /// Your agent name.
    pub agent: String,
    /// Your model.
    pub model: String,
}

#[derive(sqlx::FromRow)]
struct AttemptRow {
    id: String,
    job_id: Option<String>,
    worker: Option<String>,
    outcome: String,
    repo: Option<String>,
    branch: Option<String>,
    commit_sha: Option<String>,
    handoff_id: Option<String>,
    sibling_refs: Option<String>,
    default_branch_commit: Option<String>,
    slot: Option<i64>,
    slot_state: Option<String>,
    claimed_at: Option<i64>,
    verdict: Option<String>,
}

impl AttemptRow {
    fn succeeded(&self) -> bool {
        self.outcome == "succeeded"
    }

    /// A later slot re-runs its job.
    fn replaced(&self) -> bool {
        self.slot_state.as_deref() == Some("replaced")
    }

    /// What a selection ranks: succeeded, not replaced, and accepted by its
    /// newest review.
    fn accepted(&self) -> bool {
        self.succeeded() && !self.replaced() && self.verdict.as_deref() == Some("accept")
    }

    fn code(&self) -> Option<CodeRef> {
        match (&self.repo, &self.commit_sha) {
            (Some(repo), Some(commit)) => Some(CodeRef {
                repo: repo.clone(),
                branch: self.branch.clone(),
                commit: commit.clone(),
            }),
            _ => None,
        }
    }
}

/// The group's attempts, by slot, each with its newest review's verdict.
/// An unknown outcome, slot state or verdict is an error
/// (`super::stored`): a selection, and `get_group` that a selection is made
/// from, would otherwise rank a new verdict as a reject and a new outcome
/// as a failure.
async fn group_attempts(conn: &mut SqliteConnection, group_id: &str) -> Result<Vec<AttemptRow>> {
    let rows: Vec<AttemptRow> = sqlx::query_as(
        "SELECT a.id, a.job_id, a.worker, a.outcome, a.repo, a.branch, a.commit_sha, \
         a.handoff_id, a.sibling_refs, a.default_branch_commit, j.slot, j.state AS slot_state, j.claimed_at, \
         (SELECT r.verdict FROM reviews r WHERE r.attempt_id = a.id \
          ORDER BY r.created_at DESC, r.rowid DESC LIMIT 1) AS verdict \
         FROM attempts a \
         LEFT JOIN group_jobs j ON j.group_id = a.group_id AND j.job_id = a.job_id \
         WHERE a.group_id = ? ORDER BY j.slot, a.created_at, a.id",
    )
    .bind(group_id)
    .fetch_all(&mut *conn)
    .await?;
    for a in &rows {
        let of = || format!("attempt {} of group {group_id}", a.id);
        stored::<AttemptOutcome>(of, &a.outcome)?;
        if let Some(st) = &a.slot_state {
            stored::<SlotState>(of, st)?;
        }
        if let Some(v) = &a.verdict {
            stored::<Verdict>(of, v)?;
        }
    }
    Ok(rows)
}

/// Whether `actor` claimed a slot of the group or recorded one of its
/// attempts.
async fn ran_a_job(
    conn: &mut SqliteConnection,
    task_id: &str,
    group_id: &str,
    actor_id: &str,
) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM attempts WHERE group_id = ?1 AND actor_id = ?2) \
         OR EXISTS (SELECT 1 FROM events WHERE task_id = ?3 AND actor_id = ?2 \
         AND kind IN ('task_claimed', 'lease_renewed') AND json_extract(data, '$.group') = ?1)",
    )
    .bind(group_id)
    .bind(actor_id)
    .bind(task_id)
    .fetch_one(&mut *conn)
    .await?)
}

/// The tiers a selection stores: `given` checked against the accepted
/// attempts, else the default.
fn ranked(
    given: Option<&[Vec<String>]>,
    accepted: &[&str],
    chosen: Option<&str>,
) -> Result<Vec<Vec<String>>> {
    let Some(given) = given else {
        if accepted.len() >= 3 {
            return Err(Error::Invalid(format!(
                "{} attempts are accepted; give a ranking that lists every one: {}",
                accepted.len(),
                accepted.join(", ")
            )));
        }
        let (first, rest): (Vec<&str>, Vec<&str>) = accepted
            .iter()
            .partition(|a| chosen.is_none_or(|c| **a == c));
        return Ok([first, rest]
            .into_iter()
            .filter(|t| !t.is_empty())
            .map(|t| t.into_iter().map(String::from).collect())
            .collect());
    };
    let mut seen = HashSet::new();
    for tier in given {
        if tier.is_empty() {
            return Err(Error::Invalid("a ranking tier is empty".into()));
        }
        for id in tier {
            if !accepted.contains(&id.as_str()) {
                return Err(Error::Invalid(format!(
                    "ranking names {id}, which is not an accepted attempt of the group; only \
                     attempts that succeeded, were not replaced and whose newest review is \
                     accept are ranked"
                )));
            }
            if !seen.insert(id.as_str()) {
                return Err(Error::Invalid(format!("ranking names {id} twice")));
            }
        }
    }
    let missing: Vec<&str> = accepted
        .iter()
        .copied()
        .filter(|a| !seen.contains(a))
        .collect();
    if !missing.is_empty() {
        return Err(Error::Invalid(format!(
            "ranking must list every accepted attempt; missing: {}",
            missing.join(", ")
        )));
    }
    if let Some(c) = chosen
        && !given.first().is_some_and(|t| t.iter().any(|a| a == c))
    {
        return Err(Error::Invalid(format!(
            "chosen attempt {c} must be in the ranking's first tier"
        )));
    }
    Ok(given.to_vec())
}

/// The body of a selection handoff for a chosen attempt: a first line naming
/// the group, the attempt and the reason, then the attempt's handoff.
fn selection_body(group: &str, attempt: &str, reason: &str, handoff: Option<&str>) -> String {
    let first = format!(
        "Attempt group {group}: attempt {attempt} was selected. Reason: {}\n\n",
        one_line(reason)
    );
    with_first_line(
        first,
        handoff,
        "The attempt has no handoff.\n",
        "\n\n[The attempt's handoff is cut here to fit the handoff size limit.]\n",
    )
}

/// The body of a selection handoff that takes an earlier selection back: a
/// first line, then the group's base handoff.
fn none_body(group: &str, reason: &str, base: Option<&str>) -> String {
    let first = format!(
        "Attempt group {group}: no attempt was selected. Reason: {}\n\n",
        one_line(reason)
    );
    with_first_line(
        first,
        base,
        "The group has no base handoff.\n",
        "\n\n[The base handoff is cut here to fit the handoff size limit.]\n",
    )
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `first` followed by `rest`, or by `absent`, cut with the line `cut` to fit
/// [`MAX_HANDOFF_BYTES`].
fn with_first_line(first: String, rest: Option<&str>, absent: &str, cut: &str) -> String {
    let Some(rest) = rest else {
        return first + absent;
    };
    if first.len() + rest.len() <= MAX_HANDOFF_BYTES {
        return first + rest;
    }
    let end = rest.floor_char_boundary(MAX_HANDOFF_BYTES - first.len() - cut.len());
    format!("{first}{}{cut}", &rest[..end])
}

/// The chosen attempt's handoff: the one it names, else the newest one its
/// job wrote.
async fn attempt_handoff(
    conn: &mut SqliteConnection,
    group_id: &str,
    a: &AttemptRow,
) -> Result<Option<String>> {
    Ok(sqlx::query_scalar(
        "SELECT body FROM handoffs WHERE group_id = ?1 AND (id = ?2 OR session_id = ?3) \
         ORDER BY id = ?2 DESC, created_at DESC, id DESC LIMIT 1",
    )
    .bind(group_id)
    .bind(&a.handoff_id)
    .bind(&a.job_id)
    .fetch_optional(&mut *conn)
    .await?)
}

#[derive(sqlx::FromRow)]
struct SelectionRow {
    chosen_attempt_id: Option<String>,
    ranking: String,
    reason: String,
    selected_by: String,
    agent: Option<String>,
    model: Option<String>,
    handoff_id: Option<String>,
    created_at: i64,
}

/// The group's newest selection, which is the one that counts.
pub(super) async fn newest_selection(
    conn: &mut SqliteConnection,
    group_id: &str,
) -> Result<Option<Selection>> {
    let row: Option<SelectionRow> = sqlx::query_as(
        "SELECT s.chosen_attempt_id, s.ranking, s.reason, an.display AS selected_by, s.agent, \
         s.model, s.handoff_id, s.created_at FROM group_selections s \
         JOIN actor_names an ON an.id = s.actor_id WHERE s.group_id = ? \
         ORDER BY s.rowid DESC LIMIT 1",
    )
    .bind(group_id)
    .fetch_optional(&mut *conn)
    .await?;
    Ok(row.map(|r| Selection {
        chosen: r.chosen_attempt_id,
        ranking: serde_json::from_str(&r.ranking).unwrap_or_default(),
        reason: r.reason,
        selected_by: r.selected_by,
        agent: r.agent,
        model: r.model,
        handoff_id: r.handoff_id,
        created_at: ts::fmt(r.created_at),
    }))
}

/// The handoff a selection of none writes. There is one only when the task's
/// current handoff is the one the group's previous selection wrote, which
/// would otherwise keep an attempt nobody chose as the task's next base. A
/// newer handoff stays current.
async fn base_handoff(
    conn: &mut SqliteConnection,
    task_id: &str,
    g: &GroupRow,
    reason: &str,
) -> Result<Option<(CodeRef, String)>> {
    let Some(previous) = newest_selection(conn, &g.id)
        .await?
        .and_then(|s| s.handoff_id)
    else {
        return Ok(None);
    };
    let current: Option<String> = sqlx::query_scalar(
        "SELECT id FROM handoffs WHERE task_id = ? AND group_id IS NULL \
         ORDER BY created_at DESC, id DESC LIMIT 1",
    )
    .bind(task_id)
    .fetch_optional(&mut *conn)
    .await?;
    if current != Some(previous) {
        return Ok(None);
    }
    let base: Option<(String, Option<String>)> =
        sqlx::query_as("SELECT body, branch FROM handoffs WHERE id = ?")
            .bind(&g.handoff_id)
            .fetch_optional(&mut *conn)
            .await?;
    let (body, branch) = base.map_or((None, None), |(body, branch)| (Some(body), branch));
    let code = CodeRef {
        repo: g.repo.clone(),
        branch,
        commit: g.base_commit.clone(),
    };
    Ok(Some((code, none_body(&g.id, reason, body.as_deref()))))
}

/// Refuse a selection the group's or the task's state does not allow.
async fn check_selectable(
    conn: &mut SqliteConnection,
    actor: &Actor,
    task: &Task,
    g: &GroupRow,
    attempts: &[AttemptRow],
) -> Result<()> {
    if autobahn_types::task_state_closed(&task.state) {
        return Err(Error::Conflict(format!(
            "{} is {}; a closed task takes no selection",
            task.reference, task.state
        )));
    }
    if task.proposed {
        return Err(Error::Conflict(format!(
            "{} is proposed; a trusted actor accepts it first",
            task.reference
        )));
    }
    if task.lease_actor_id.is_some() {
        return Err(Error::Conflict(format!(
            "{} has a lease (held by {}); select once the task has none",
            task.reference,
            task.lease_holder.as_deref().unwrap_or("?")
        )));
    }
    // Its jobs' base predates the newer group, which may build on an earlier
    // selection, so a selection here would not account for that work.
    if let Some(newer) = newer_group(conn, &task.id, &g.id).await? {
        let next = next_step_after_newer_group(&newer);
        return Err(Error::Conflict(format!(
            "{} has a newer attempt group {} ({}); {next}",
            task.reference,
            newer.id,
            newer.state.as_str()
        )));
    }
    match g.state()? {
        GroupState::Finished => {}
        GroupState::Abandoned if !attempts.is_empty() => {}
        GroupState::Abandoned => {
            // The group `get_task` shows: if it never ran and no live or
            // newer counting group blocks the earlier candidate, point at
            // that earlier selectable group so the reader has somewhere to go.
            let earlier = if live_group(conn, &task.id).await?.is_none() {
                earlier_selectable_group(conn, &task.id, &g.id).await?
            } else {
                None
            };
            return Err(Error::Conflict(match earlier {
                Some((id, state)) => format!(
                    "group {} was abandoned with no attempt; there is nothing to select; group {} \
                     ({}) takes a selection",
                    g.id,
                    id,
                    state.as_str()
                ),
                None => format!(
                    "group {} was abandoned with no attempt; there is nothing to select",
                    g.id
                ),
            }));
        }
        GroupState::Open | GroupState::Abandoning => {
            return Err(Error::Conflict(format!(
                "group {} is {}; select once it is finished or abandoned",
                g.id, g.state
            )));
        }
    }
    if let Some(live) = live_group(conn, &task.id).await?
        && live.id != g.id
    {
        return Err(Error::Conflict(format!(
            "{} has attempt group {} ({}); select once it is finished or abandoned",
            task.reference, live.id, live.state
        )));
    }
    if ran_a_job(conn, &task.id, &g.id, &actor.id).await? {
        return Err(Error::Forbidden(format!(
            "{} ran a job of group {}; another actor selects",
            actor.display, g.id
        )));
    }
    let unreviewed: Vec<&str> = attempts
        .iter()
        .filter(|a| a.succeeded() && !a.replaced() && a.verdict.is_none())
        .map(|a| a.id.as_str())
        .collect();
    if !unreviewed.is_empty() {
        return Err(Error::Conflict(format!(
            "every succeeded attempt is reviewed before a selection; review_attempt these first: {}",
            unreviewed.join(", ")
        )));
    }
    Ok(())
}

impl Service {
    /// Record which of a group's attempts goes forward. With one chosen, it
    /// writes the task's current handoff from it; with none, the task goes to
    /// ready, and if an earlier selection's handoff is still current it writes
    /// one at the group's base. A later call records another selection, which
    /// then counts. Nothing is deleted.
    pub async fn select_attempt(&self, actor: &Actor, new: &NewSelection) -> Result<SelectionAck> {
        let group = new.group.trim();
        check_len("group", group)?;
        let reason = new.reason.trim();
        if reason.is_empty() {
            return Err(Error::Invalid("reason is required".into()));
        }
        if reason.len() > MAX_REASON_BYTES {
            return Err(Error::Invalid(format!(
                "reason is longer than {MAX_REASON_BYTES} bytes"
            )));
        }
        let (agent, model) = (new.agent.trim(), new.model.trim());
        for (name, v) in [("agent", agent), ("model", model)] {
            if v.is_empty() {
                return Err(Error::Invalid(format!("{name} is required")));
            }
            check_len(name, v)?;
        }
        let (_, task) = visible_group(self, actor, group).await?;
        if !actor.can_accept || actor.is_held() {
            return Err(Error::Forbidden(format!(
                "{} cannot select an attempt: it takes a trusted actor that can accept",
                actor.display
            )));
        }
        let mut tx = self.write_tx().await?;
        let task = fetch_task(&mut tx, &task.id).await?;
        let g = group_row(&mut tx, group)
            .await?
            .ok_or_else(|| Error::NotFound(format!("group {group:?}")))?;
        let attempts = group_attempts(&mut tx, group).await?;
        check_selectable(&mut tx, actor, &task, &g, &attempts).await?;

        let chosen = match new.chosen.as_deref().map(str::trim) {
            None => None,
            Some(id) => {
                check_len("chosen", id)?;
                let a = attempts
                    .iter()
                    .find(|a| a.id == id)
                    .ok_or_else(|| Error::NotFound(format!("attempt {id:?} of group {group}")))?;
                if !a.accepted() {
                    return Err(Error::Conflict(format!(
                        "attempt {id} cannot be chosen: it must have succeeded, not be replaced, \
                         and its newest review must be accept"
                    )));
                }
                Some(a)
            }
        };
        let accepted: Vec<&str> = attempts
            .iter()
            .filter(|a| a.accepted())
            .map(|a| a.id.as_str())
            .collect();
        let chosen_id = chosen.map(|a| a.id.as_str());
        let ranking = ranked(new.ranking.as_deref(), &accepted, chosen_id)?;

        let mut state = task.state.clone();
        let written = match chosen {
            Some(a) => {
                let code = a.code().ok_or_else(|| {
                    Error::Conflict(format!(
                        "attempt {} has no pushed commit to carry forward",
                        a.id
                    ))
                })?;
                let body = attempt_handoff(&mut tx, group, a).await?;
                Some((code, selection_body(group, &a.id, reason, body.as_deref())))
            }
            None => {
                state = "ready".into();
                base_handoff(&mut tx, &task.id, &g, reason).await?
            }
        };
        let handoff_id = match written {
            Some((code, body)) => {
                let handoff = NewHandoff {
                    body,
                    code: Some(code),
                    agent: Some(AgentInfo {
                        agent: agent.into(),
                        model: Some(model.into()),
                        session_id: None,
                        machine: None,
                    }),
                };
                // No session id and no job, so it is not a group handoff.
                // The body is composed from another handoff, whose lines
                // may be a worker's, so it never drops a role.
                let h = insert_handoff(self, &mut tx, actor, &task, &handoff, None, Body::Server)
                    .await?;
                Some(h.id)
            }
            None => None,
        };
        let now = self.clock.now();
        // A handoff alone leaves `updated_at`, which dates the task's review
        // item.
        if state != task.state {
            sqlx::query("UPDATE tasks SET state = ?, updated_at = ? WHERE id = ?")
                .bind(&state)
                .bind(now)
                .bind(&task.id)
                .execute(&mut *tx)
                .await?;
        }
        let id = new_id();
        sqlx::query(
            "INSERT INTO group_selections (id, group_id, actor_id, agent, model, \
             chosen_attempt_id, ranking, reason, handoff_id, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&id)
        .bind(group)
        .bind(&actor.id)
        .bind(agent)
        .bind(model)
        .bind(chosen_id)
        .bind(serde_json::to_string(&ranking).map_err(anyhow::Error::from)?)
        .bind(reason)
        .bind(&handoff_id)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        // If a review already corrected the handoff this one copies (the chosen
        // attempt's, or the base handoff for a selection of none), index the
        // corrected text instead of the copied body.
        if let Some(hid) = handoff_id.as_deref()
            && let Some(corrected) =
                super::docs::latest_corrected_handoff(&mut tx, &task.id, hid, None, &actor.id)
                    .await?
        {
            super::docs::replace_handoff_sections(&mut tx, &task.id, hid, &corrected, now).await?;
        }
        self.record(
            &mut tx,
            Some(actor),
            scope(&task),
            "attempt_selected",
            json!({
                "group": group,
                "chosen": chosen_id,
                "ranking": ranking,
                "reason": reason,
                "state": state,
            }),
        )
        .await?;
        tx.commit().await?;
        Ok(SelectionAck {
            id,
            group: group.into(),
            task: task.reference,
            chosen: chosen_id.map(String::from),
            ranking,
            handoff_id,
            task_state: state,
            created_at: ts::fmt(now),
        })
    }

    /// Groups the caller can see, newest first, optionally of one project,
    /// task or state. At most [`MAX_LISTED_GROUPS`].
    pub async fn list_groups(
        &self,
        actor: &Actor,
        project: Option<&str>,
        task: Option<&str>,
        state: Option<GroupState>,
    ) -> Result<Vec<Group>> {
        let project = match project {
            Some(k) => Some(self.resolve_project(actor, k).await?.id),
            None => None,
        };
        let task = match task {
            Some(r) => Some(self.resolve_task(actor, r).await?.id),
            None => None,
        };
        let mut qb = QueryBuilder::<Sqlite>::new(
            "SELECT g.id FROM attempt_groups g JOIN tasks t ON t.id = g.task_id \
             JOIN projects p ON p.id = t.project_id WHERE 1=1",
        );
        push_visible(&mut qb, actor, "p.customer_id");
        if let Some(id) = project {
            qb.push(" AND p.id = ").push_bind(id);
        }
        if let Some(id) = task {
            qb.push(" AND t.id = ").push_bind(id);
        }
        if let Some(s) = state {
            qb.push(" AND g.state = ").push_bind(s.as_str());
        }
        // Insertion order, as in `newer_group` and `task_group`: a clock step
        // back or two groups in the same millisecond would reorder the other
        // way.
        qb.push(" ORDER BY g.rowid DESC LIMIT ")
            .push_bind(MAX_LISTED_GROUPS);
        let mut tx = self.pool.begin().await?;
        let ids: Vec<String> = qb.build_query_scalar().fetch_all(&mut *tx).await?;
        let mut groups = Vec::with_capacity(ids.len());
        // An unknown group or slot state leaves the group out of the
        // listing, with a warning (AB-5331).
        for id in ids {
            groups.extend(listed(fetch_group(&mut tx, &id).await)?);
        }
        tx.commit().await?;
        Ok(groups)
    }

    /// A group with its attempts and newest selection, without prompts,
    /// trajectories or diffs.
    pub async fn get_group(&self, actor: &Actor, group: &str) -> Result<GroupDetail> {
        let group = group.trim();
        visible_group(self, actor, group).await?;
        let mut tx = self.pool.begin().await?;
        let view = fetch_group(&mut tx, group).await?;
        let attempts = group_attempts(&mut tx, group)
            .await?
            .into_iter()
            .map(|a| GroupAttempt {
                code: a.code(),
                outcome: if a.succeeded() {
                    AttemptOutcome::Succeeded
                } else {
                    AttemptOutcome::Failed
                },
                // Checked by `group_attempts`.
                verdict: a.verdict.as_deref().and_then(Verdict::parse),
                sibling_refs: a
                    .sibling_refs
                    .as_deref()
                    .and_then(|s| serde_json::from_str::<Vec<SiblingRef>>(s).ok()),
                default_branch_commit: a.default_branch_commit,
                started_at: a.claimed_at.map(ts::fmt),
                id: a.id,
                job_id: a.job_id,
                worker: a.worker,
                slot: a.slot,
            })
            .collect();
        let selection = newest_selection(&mut tx, group).await?;
        tx.commit().await?;
        Ok(GroupDetail {
            group: view,
            attempts,
            selection,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chosen_is_required_and_may_be_null() {
        let mut v = serde_json::json!({
            "group": "g", "reason": "r", "agent": "a", "model": "m"
        });
        let missing = serde_json::from_value::<NewSelection>(v.clone()).unwrap_err();
        assert!(missing.to_string().contains("chosen"), "{missing}");
        v["chosen"] = serde_json::Value::Null;
        assert_eq!(
            serde_json::from_value::<NewSelection>(v).unwrap().chosen,
            None
        );
        let schema = serde_json::to_value(schemars::schema_for!(NewSelection)).unwrap();
        assert!(
            schema["required"]
                .as_array()
                .unwrap()
                .contains(&"chosen".into())
        );
        assert_eq!(
            schema["properties"]["chosen"]["type"],
            serde_json::json!(["string", "null"])
        );
    }

    #[test]
    fn a_long_handoff_is_cut_to_the_limit_on_a_char_boundary() {
        let long = "é".repeat(MAX_HANDOFF_BYTES);
        let body = selection_body("g1", "a1", "two\nlines", Some(&long));
        assert!(body.len() <= MAX_HANDOFF_BYTES, "{}", body.len());
        assert!(body.len() > MAX_HANDOFF_BYTES - 2);
        assert!(
            body.starts_with("Attempt group g1: attempt a1 was selected. Reason: two lines\n\néé")
        );
        assert!(body.ends_with("size limit.]\n"));

        let first = selection_body("g1", "a1", "r", Some("")).len();
        let exact = "x".repeat(MAX_HANDOFF_BYTES - first);
        let body = selection_body("g1", "a1", "r", Some(&exact));
        assert_eq!(body.len(), MAX_HANDOFF_BYTES);
        assert!(body.ends_with('x'));
    }
}
