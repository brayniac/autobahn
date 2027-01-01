//! Post flags as autobahn tasks (`match post`) and read the leads' answers
//! back (`match feedback`). See docs/design-feedback.md, "Posting flags as
//! tasks", "How a lead answers" and "Reading answers back", and
//! docs/design-realtime.md, section 1, for which flags are candidates.

use anyhow::{Context, Result, anyhow, bail};
use chrono::{DateTime, NaiveDate, SecondsFormat, TimeDelta, Utc};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::{Duration, Instant};

use crate::autobahn::{CallError, Client};
use crate::db::Db;
use crate::write::{
    self, Conflict, Counts, FeedbackRecordArgs, FeedbackReviseArgs, Inserted, PostedLinkArgs,
    PostedRaiseArgs, PostedRowArgs, PostedSetTaskRefArgs, PostedStampArgs, Retry, Target,
};

/// Label every posted task carries.
pub const FLAG_LABEL: &str = "research-flag";

/// How long after the last attempt on a `posted` row the next one is due: a
/// retry of a row with a NULL `task_ref`, or a raise.
const RETRY_AFTER: TimeDelta = TimeDelta::minutes(30);

/// A row is old once the judgement it was posted for is more than this old
/// ([`PostPlan::skip_old`]).
const OLD_AFTER: TimeDelta = TimeDelta::days(7);

/// A run stops after this many consecutive pairs (or, for `match feedback`,
/// tasks) that fail with [`CallError::Unreachable`]. See
/// docs/design-realtime.md, section 2.
const MAX_CONSECUTIVE_UNREACHABLE: usize = 3;

/// How long [`set_task_ref`] retries its write, counted from its first try,
/// past [`POST_DEADLINE`] too: through `serve` under the retry rule, and on
/// the direct path while the database is locked. A write that turns direct
/// partway gives the direct path only what is left. On the direct path each
/// try also waits the connection's busy timeout, so the last one can end
/// that much later.
pub const REF_RETRY_FOR: Duration = Duration::from_secs(180);

/// How long after the process starts `match post` starts a pair or a write
/// other than [`set_task_ref`] (docs/design-serve-writes.md, "The retry
/// rule"): the unit allows 10 minutes, and the timer starts a run every 2.
pub const POST_DEADLINE: Duration = Duration::from_secs(3 * 60);

/// How long `match feedback` may spend in writes over its whole run, every
/// attempt and every wait between attempts counted, before it stops.
pub const FEEDBACK_BUDGET: Duration = Duration::from_secs(10 * 60);

/// The wait between the tries of [`REF_RETRY_FOR`] on the direct path.
const REF_RETRY_WAIT: Duration = Duration::from_millis(200);

/// Longest task title, in characters, `…` included.
const MAX_TITLE_CHARS: usize = 120;

/// What a task's acceptance criteria say.
pub const ACCEPTANCE: &str =
    "Accepted if relevant or declined if not, after a one-sentence progress note.";

/// The per-profile label: `research-<profile>`.
pub fn profile_label(profile: &str) -> String {
    format!("research-{profile}")
}

/// The arXiv abstract page of a paper; every task body starts with it, and
/// `match post` finds an earlier task by it.
pub fn arxiv_link(paper_id: &str) -> String {
    format!("https://arxiv.org/abs/{paper_id}")
}

/// What `match post` reads: the judgements of `model` under each mapped
/// profile's current prompt, and the autobahn project key of each profile
/// that has one.
pub struct PostPlan {
    /// No task is created before this UTC date, and a pair reported in a
    /// digest dated before it, at its verdict or a stronger one, is not
    /// posted.
    pub post_from: NaiveDate,
    /// Profile name to project key. Profiles left out get no tasks.
    pub projects: BTreeMap<String, String>,
    /// Profile name to the hash of its current prompt ([`Prompt::hash`]).
    /// Only flags under it are posted or raised. A mapped profile must have
    /// one.
    ///
    /// [`Prompt::hash`]: crate::judge::Prompt::hash
    pub prompts: BTreeMap<String, String>,
    /// The model whose flags are posted: the one the judge uses.
    pub model: String,
    /// Do not retry or raise a row whose judgement is more than 7 days old.
    /// A pair with no `posted` row is attempted whatever its age.
    pub skip_old: bool,
    /// Count what would be created, recovered and raised, and make no call
    /// and no write.
    pub dry_run: bool,
    /// Where the run writes its `posted` rows.
    pub writes: Target,
    /// No pair starts after this, and no write but the task ref's starts an
    /// attempt after it: [`POST_DEADLINE`] after the process started. None
    /// for no deadline.
    pub deadline: Option<Instant>,
    /// How long the task ref's write is retried: [`REF_RETRY_FOR`].
    pub ref_retry_for: Duration,
}

impl PostPlan {
    /// How many profiles of the plan post to `project`. A flag names its
    /// profile in its title and its question when there is more than one
    /// ([`task_title`], [`task_body`]); with one profile per project the
    /// project key says it all.
    fn profiles_posting_to(&self, project: &str) -> usize {
        self.projects.values().filter(|p| **p == project).count()
    }

    /// The profile a flag of this plan for `project` has to name to be told
    /// apart from the other profiles' flags: `Some(profile)` when more than
    /// one profile posts to `project`, else None.
    fn names_profile<'a>(&self, profile: &'a str, project: &str) -> Option<&'a str> {
        (self.profiles_posting_to(project) > 1).then_some(profile)
    }
}

#[derive(Debug, Default)]
pub struct PostReport {
    /// Tasks created.
    pub created: usize,
    /// Pairs whose task an earlier run created but did not record, found by
    /// search and recorded.
    pub recovered: usize,
    /// Tasks raised to priority 2 because their weak flag turned strong.
    pub raised: usize,
    /// Pairs not given a task of their own because another profile's task
    /// for the same paper is in the same project; the pair's row links to
    /// it. Counted when the link is made, also when the raise made with it
    /// fails (then counted in `raise_failed` too), and not when a later
    /// strong flag raises the linked task.
    pub linked: usize,
    /// Pairs on their first attempt left for their own retry 30 minutes
    /// later, because another profile's row for the paper in the same
    /// project has no ref, was tried less than 30 minutes ago, and its task
    /// is not found yet: its `create_task` may still commit ([`create`]).
    /// Their row is written; they are not failures.
    pub waiting: usize,
    /// Pairs not posted this run because a call or a `posted` insert failed.
    /// A failed call is tried again by a run 30 minutes or more later; a
    /// failed `posted` insert leaves no row and is tried by the next run. Old
    /// pairs are counted here only when autobahn was unreachable
    /// ([`CallError::Unreachable`]).
    pub failed: usize,
    /// Weak flags turned strong whose task was already at priority 2 or
    /// lower (a lead set it); recorded as strong without a change.
    pub already_high: usize,
    /// Weak flags turned strong whose task autobahn reports `not found` in
    /// a project the actor can see; recorded as strong and not tried again.
    pub missing: usize,
    /// Tasks whose priority could not be raised; tried again by a run 30
    /// minutes or more later. Old pairs are counted here only when autobahn
    /// was unreachable.
    pub raise_failed: usize,
    /// Pairs judged more than 7 days ago that have a `posted` row left to
    /// retry or raise, attempted or not, and such pairs first attempted and
    /// failed this run.
    pub old: usize,
    /// Those of `old` that this run attempted.
    pub old_attempted: usize,
    /// Those of `old` that failed other than by autobahn being unreachable.
    /// They are in neither `failed` nor `raise_failed`.
    pub old_failed: usize,
    /// Pairs of mapped profiles flagged under the current prompt by a model
    /// other than [`PostPlan::model`], with no `posted` row, that would
    /// otherwise be candidates. They are not posted.
    pub other_model: usize,
    /// With [`PostPlan::dry_run`]: tasks a run would create (fresh
    /// candidates), rows it would search for, and raises it would make.
    pub would_create: usize,
    pub would_recover: usize,
    /// With [`PostPlan::dry_run`]: fresh candidates a run would link to
    /// another profile's task for the paper in the same project, not
    /// counted in `would_create`: a recorded task, or one an earlier pair
    /// of the dry run would create, or search for and create if not found.
    pub would_link: usize,
    /// With [`PostPlan::dry_run`]: fresh candidates that would wait for
    /// another profile's unrecorded task, as [`PostReport::waiting`] counts,
    /// unless the run's search finds that task, which gives a link. A row
    /// the run only searches for (a retry whose pair is no longer a flag)
    /// gets the search's time as its last attempt, so a fresh candidate
    /// after it waits too; a dry run counts that one in `would_create`.
    pub would_wait: usize,
    pub would_raise: usize,
    /// The run ended early, after 3 consecutive pairs that each failed with
    /// autobahn unreachable. The pairs after them were not attempted.
    pub stopped: bool,
    pub last_error: Option<String>,
    /// Pairs the run would have acted on and did not start, or whose next
    /// write it did not start, because [`PostPlan::deadline`] had passed.
    /// They are not failures: a later run takes them.
    pub left: usize,
    /// The run's writes.
    pub writes: Counts,
}

impl PostReport {
    /// Count what [`create`] did. A raise that failed right after its link
    /// is returned as the pair's error, with `link_raise` set, so the
    /// caller counts it in `raise_failed`.
    fn tally(&mut self, link_raise: &mut bool, done: Created) -> Result<(), CallError> {
        match done {
            Created::Task => self.created += 1,
            Created::Waiting => self.waiting += 1,
            Created::Linked { recovered, raise } => {
                self.linked += 1;
                self.recovered += usize::from(recovered);
                match raise {
                    Some(Ok(Raise::Raised)) => self.raised += 1,
                    Some(Ok(Raise::AlreadyHigh)) => self.already_high += 1,
                    Some(Ok(Raise::Missing)) => self.missing += 1,
                    Some(Err(e)) => {
                        *link_raise = true;
                        return Err(e);
                    }
                    None => {}
                }
            }
        }
        Ok(())
    }

    /// The line `match post` prints at the end of a run that is not a dry
    /// run.
    pub fn summary(&self, model: &str) -> String {
        let mut s = format!(
            "created {} tasks, linked {} pairs to another profile's task for the same paper, \
             found {} created by an earlier run, raised {} to priority 2 \
             ({} already at 2 or lower, {} not found); {} failed, {} raises failed; \
             {} pairs flagged by models other than {model} are not posted",
            self.created,
            self.linked,
            self.recovered,
            self.raised,
            self.already_high,
            self.missing,
            self.failed,
            self.raise_failed,
            self.other_model,
        );
        if self.waiting > 0 {
            let _ = std::fmt::Write::write_fmt(
                &mut s,
                format_args!(
                    "; {} pairs wait 30 minutes for another profile's task for the same \
                     paper to show",
                    self.waiting
                ),
            );
        }
        if self.left > 0 {
            let _ = std::fmt::Write::write_fmt(
                &mut s,
                format_args!(
                    "; the run's deadline passed, leaving {} pairs to a later run",
                    self.left
                ),
            );
        }
        s
    }

    /// The error `match post` exits with, or None. A run that only its
    /// deadline ended has none.
    pub fn error(&self, url: &str) -> Option<String> {
        let last = self.last_error.as_deref().unwrap_or_default();
        if self.stopped {
            return Some(format!(
                "stopped after 3 consecutive pairs could not reach {url}; {} pairs failed. A \
                 later match post tries the pairs not reached at once and the failed ones \
                 after 30 minutes. Last error: {last}",
                self.failed + self.raise_failed,
            ));
        }
        if self.failed + self.raise_failed > 0 {
            return Some(format!(
                "{} pairs failed against {url}; run match post again in 30 minutes or later. \
                 Last error: {last}",
                self.failed + self.raise_failed,
            ));
        }
        None
    }
}

/// A write `match post` did not start because its deadline had passed.
#[derive(Debug, thiserror::Error)]
#[error("the run's deadline passed; not starting this write")]
struct DeadlinePassed;

fn deadline_stopped(e: &CallError) -> bool {
    match e {
        CallError::Transport(e) | CallError::Unreachable(e) => {
            e.downcast_ref::<DeadlinePassed>().is_some()
        }
        _ => false,
    }
}

/// `match post`'s writes: through `serve` or directly, bounded by the run's
/// deadline, except the task ref's.
struct PostWrites<'a> {
    client: write::Client,
    db: &'a Db,
    deadline: Option<Instant>,
    ref_retry_for: Duration,
}

impl PostWrites<'_> {
    fn passed(&self) -> bool {
        self.deadline.is_some_and(|d| Instant::now() >= d)
    }

    /// The timings of a write bounded by the deadline: no attempt starts
    /// after it. [`DeadlinePassed`] once it has passed.
    fn bounded(&self) -> Result<Option<Retry>> {
        let Some(deadline) = self.deadline else {
            return Ok(None);
        };
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(DeadlinePassed.into());
        }
        Ok(match self.client.target() {
            Target::Serve(s) => Some(Retry {
                retry_for: left.min(s.retry.retry_for),
                ..s.retry
            }),
            Target::Direct => None,
        })
    }

    /// The pair's `posted` row with `task_ref` NULL, written before
    /// `create_task`. It is the row that stops a second task for the pair,
    /// so a run whose write failed, or found another row, sends nothing: a
    /// later run posts the pair, and writes its row first.
    fn insert_row(&mut self, c: &Candidate, prompt: &str, now: DateTime<Utc>) -> Result<()> {
        let retry = self.bounded()?;
        let args = PostedRowArgs {
            paper_id: c.paper_id.clone(),
            profile: c.profile.clone(),
            verdict: c.verdict.clone().unwrap_or_default(),
            prompt: prompt.to_string(),
            posted_at: rfc3339(now),
        };
        let db = self.db;
        let got = self
            .client
            .write_or_conflict(
                "posted.insert",
                &args,
                retry,
                || posted_insert(&db.conn, &args),
                |r| Inserted::from_result(&r),
                |e| Ok(Inserted::Conflict(e)),
            )
            .context("writing the pair's posted row")?;
        match got {
            Inserted::New | Inserted::Same => Ok(()),
            Inserted::Conflict(e) => bail!("writing the pair's posted row: {e}"),
        }
    }

    /// Record the time of an attempt on the pair's row.
    fn stamp(&mut self, c: &Candidate, now: DateTime<Utc>) -> Result<()> {
        let retry = self.bounded()?;
        let args = PostedStampArgs {
            paper_id: c.paper_id.clone(),
            profile: c.profile.clone(),
            posted_at: rfc3339(now),
        };
        let db = self.db;
        self.client.write(
            "posted.stamp",
            &args,
            retry,
            || posted_stamp(&db.conn, &args).map(drop),
            |_| Ok(()),
        )
    }

    /// Set the row's verdict, prompt and time before `create_task`.
    fn prepare(&mut self, args: &PostedRowArgs) -> Result<()> {
        let retry = self.bounded()?;
        let db = self.db;
        self.client.write(
            "posted.prepare",
            args,
            retry,
            || posted_prepare(&db.conn, args).map(drop),
            |_| Ok(()),
        )
    }

    /// Link the pair's row to `link_of`'s task, which stands for the pair's.
    fn link(&mut self, args: &PostedLinkArgs) -> Result<()> {
        let retry = self.bounded()?;
        let db = self.db;
        self.client.write(
            "posted.link",
            args,
            retry,
            || posted_link(&db.conn, args).map(drop),
            |_| Ok(()),
        )
    }

    /// Record that the pair's task is at priority 2 or needs no raise.
    fn raised(&mut self, c: &Candidate) -> Result<()> {
        self.raised_pair(&c.paper_id, &c.profile)
    }

    /// [`PostWrites::raised`] for a pair named by its key.
    fn raised_pair(&mut self, paper_id: &str, profile: &str) -> Result<()> {
        let retry = self.bounded()?;
        let args = PostedRaiseArgs {
            paper_id: paper_id.to_string(),
            profile: profile.to_string(),
        };
        let db = self.db;
        self.client.write(
            "posted.raise",
            &args,
            retry,
            || posted_raise(&db.conn, &args).map(drop),
            |_| Ok(()),
        )
    }

    /// Record the pair's task and the verdict its priority was set for,
    /// retried for [`PostPlan::ref_retry_for`] from the first try, past the
    /// deadline too: the task exists by now, and without its ref a later
    /// run has to search for it.
    fn set_task_ref(&mut self, c: &Candidate, task_ref: &str, verdict: &str) -> Result<()> {
        let first = Instant::now();
        let allowance = self.ref_retry_for;
        let args = PostedSetTaskRefArgs {
            paper_id: c.paper_id.clone(),
            profile: c.profile.clone(),
            task_ref: task_ref.to_string(),
            verdict: verdict.to_string(),
        };
        let retry = self.client.retry_for(allowance);
        let db = self.db;
        self.client
            .write(
                "posted.set_task_ref",
                &args,
                retry,
                || {
                    if let Some(e) = task_ref_holder(&db.conn, &args)? {
                        return Err(Conflict(e).into());
                    }
                    // What is left of the one allowance.
                    let left = allowance.saturating_sub(first.elapsed());
                    retry_busy(left, || update_task_ref(&db.conn, &args))?;
                    Ok(())
                },
                |_| Ok(()),
            )
            .with_context(|| format!("recording {task_ref}"))
    }
}

/// `posted.insert` on `conn`: insert the pair's row with `task_ref` NULL.
/// A row identical to `a` (`task_ref` NULL, kind `flag`, the same verdict,
/// prompt and time) is this request written before, and is
/// [`Inserted::Same`]; any other row for the pair is a conflict.
pub(crate) fn posted_insert(conn: &rusqlite::Connection, a: &PostedRowArgs) -> Result<Inserted> {
    let there: Option<(Option<String>, String, String, String, String)> = conn
        .query_row(
            "SELECT task_ref, kind, verdict, prompt, posted_at FROM posted
             WHERE paper_id = ?1 AND profile = ?2",
            params![a.paper_id, a.profile],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .optional()?;
    match there {
        Some((None, kind, verdict, prompt, at))
            if kind == "flag"
                && verdict == a.verdict
                && prompt == a.prompt
                && at == a.posted_at =>
        {
            Ok(Inserted::Same)
        }
        Some((task_ref, ..)) => Ok(Inserted::Conflict(format!(
            "{} {} already has a posted row ({})",
            a.paper_id,
            a.profile,
            task_ref.as_deref().unwrap_or("no task ref")
        ))),
        None => {
            conn.execute(
                "INSERT INTO posted (paper_id, profile, task_ref, kind, verdict, prompt, posted_at)
                 VALUES (?1, ?2, NULL, 'flag', ?3, ?4, ?5)",
                params![a.paper_id, a.profile, a.verdict, a.prompt, a.posted_at],
            )?;
            Ok(Inserted::New)
        }
    }
}

/// `posted.stamp` on `conn`: the rows changed.
pub(crate) fn posted_stamp(conn: &rusqlite::Connection, a: &PostedStampArgs) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE posted SET posted_at = ?3 WHERE paper_id = ?1 AND profile = ?2",
        params![a.paper_id, a.profile, a.posted_at],
    )?)
}

/// `posted.prepare` on `conn`: the rows changed. The row becomes kind
/// `flag`: a link row whose holder's task is gone gets a task of its own.
pub(crate) fn posted_prepare(conn: &rusqlite::Connection, a: &PostedRowArgs) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE posted SET kind = 'flag', verdict = ?3, prompt = ?4, posted_at = ?5
         WHERE paper_id = ?1 AND profile = ?2",
        params![a.paper_id, a.profile, a.verdict, a.prompt, a.posted_at],
    )?)
}

/// The kind of a row linked to `profile`'s task: `link:<profile>`.
fn link_kind(profile: &str) -> String {
    format!("link:{profile}")
}

/// `posted.link` on `conn`: turn the pair's row, which has no task, into a
/// link to `a.link_of`'s task. Rows changed.
pub(crate) fn posted_link(conn: &rusqlite::Connection, a: &PostedLinkArgs) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE posted SET kind = ?3, verdict = ?4, prompt = ?5, posted_at = ?6
         WHERE paper_id = ?1 AND profile = ?2 AND task_ref IS NULL",
        params![
            a.paper_id,
            a.profile,
            link_kind(&a.link_of),
            a.verdict,
            a.prompt,
            a.posted_at
        ],
    )?)
}

/// `posted.raise` on `conn`: the rows changed.
pub(crate) fn posted_raise(conn: &rusqlite::Connection, a: &PostedRaiseArgs) -> Result<usize> {
    Ok(conn.execute(
        "UPDATE posted SET verdict = 'strong' WHERE paper_id = ?1 AND profile = ?2",
        params![a.paper_id, a.profile],
    )?)
}

/// `posted.set_task_ref` on `conn`: the rows changed. A `task_ref` another
/// pair has is a [`Conflict`].
pub(crate) fn posted_set_task_ref(
    conn: &rusqlite::Connection,
    a: &PostedSetTaskRefArgs,
) -> Result<usize> {
    if let Some(e) = task_ref_holder(conn, a)? {
        return Err(Conflict(e).into());
    }
    Ok(update_task_ref(conn, a)?)
}

/// Why `a.task_ref` cannot be recorded for its pair: another pair has it.
fn task_ref_holder(
    conn: &rusqlite::Connection,
    a: &PostedSetTaskRefArgs,
) -> rusqlite::Result<Option<String>> {
    let other: Option<(String, String)> = conn
        .query_row(
            "SELECT paper_id, profile FROM posted
             WHERE task_ref = ?3 AND NOT (paper_id = ?1 AND profile = ?2)",
            params![a.paper_id, a.profile, a.task_ref],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(other.map(|(p, f)| format!("{} is already the task of {p} {f}", a.task_ref)))
}

fn update_task_ref(
    conn: &rusqlite::Connection,
    a: &PostedSetTaskRefArgs,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE posted SET task_ref = ?3, verdict = ?4 WHERE paper_id = ?1 AND profile = ?2",
        params![a.paper_id, a.profile, a.task_ref, a.verdict],
    )
}

/// `feedback.record` on `conn`: insert one answer. A row for the same
/// `task_ref` identical to `a` is this request written before, and is
/// [`Inserted::Same`]; any other row for it is a conflict.
pub(crate) fn feedback_record(
    conn: &rusqlite::Connection,
    a: &FeedbackRecordArgs,
) -> Result<Inserted> {
    if let Some(task_ref) = &a.task_ref {
        let there: Option<(FeedbackRecordArgs, bool)> = conn
            .query_row(
                "SELECT paper_id, profile, source, answer, reason, task_ref, answered_at,
                        client IS NULL
                 FROM feedback WHERE task_ref = ?1",
                params![task_ref],
                |r| {
                    let row = FeedbackRecordArgs {
                        paper_id: r.get(0)?,
                        profile: r.get(1)?,
                        source: r.get(2)?,
                        answer: r.get(3)?,
                        reason: r.get(4)?,
                        task_ref: r.get(5)?,
                        answered_at: r.get(6)?,
                    };
                    Ok((row, r.get(7)?))
                },
            )
            .optional()?;
        match there {
            Some((row, true)) if row == *a => return Ok(Inserted::Same),
            Some((row, _)) => {
                return Ok(Inserted::Conflict(format!(
                    "{task_ref} already has an answer: {} from {} at {}",
                    row.answer, row.source, row.answered_at
                )));
            }
            None => {}
        }
    }
    conn.execute(
        "INSERT INTO feedback (paper_id, profile, source, answer, reason, task_ref, client, answered_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7)",
        params![a.paper_id, a.profile, a.source, a.answer, a.reason, a.task_ref, a.answered_at],
    )?;
    Ok(Inserted::New)
}

/// `feedback.revise` on `conn`: replace the answer read from task
/// `a.task_ref` with its revision. Only a row read from the task changes:
/// not a web answer (`client` set) and not one recorded [`MISSING_SOURCE`].
pub(crate) fn feedback_revise(
    conn: &rusqlite::Connection,
    a: &FeedbackReviseArgs,
) -> rusqlite::Result<usize> {
    conn.execute(
        "UPDATE feedback SET source = ?2, answer = ?3, reason = ?4, answered_at = ?5
         WHERE task_ref = ?1 AND client IS NULL AND source <> ?6",
        params![
            a.task_ref,
            a.source,
            a.answer,
            a.reason,
            a.answered_at,
            MISSING_SOURCE
        ],
    )
}

/// The statement that creates the partial index the candidate query uses.
/// [`crate::db::Db::open`] runs it; see [`crate::db::FLAGS_INDEX`].
pub use crate::db::FLAGS_INDEX;

/// The rule that a pair reported before `post_from` (`?4`), at the
/// verdict of judgement `j` or a stronger one, is not posted: `strong`
/// covers both verdicts, `weak` covers `weak`.
macro_rules! not_reported_before {
    ($j:literal) => {
        concat!(
            "NOT EXISTS (SELECT 1 FROM digested d WHERE d.paper_id = ",
            $j,
            ".paper_id AND d.profile = ",
            $j,
            ".profile AND d.digest < ?4 AND (d.verdict = 'strong' OR d.verdict = ",
            $j,
            ".verdict))"
        )
    };
}

/// The candidate query, run once per mapped profile with `?1` the model,
/// `?2` the profile, `?3` its current prompt hash and `?4` `post_from`.
/// It returns the pair's flags under that prompt that have no `posted` row
/// and were not reported before `post_from` (to create or link), and those
/// whose task was created weak, is not answered, and are now strong (to
/// raise). A row of kind `link:<profile>` raises `<profile>`'s task (`h`).
/// The filter is spelled `verdict IN ('strong', 'weak')` as in
/// [`FLAGS_INDEX`], or SQLite does not use the partial index.
pub const CANDIDATES: &str = concat!(
    "SELECT j.paper_id, j.verdict, j.judged_at, coalesce(p.title, ''),
            coalesce(p.abstract, ''), x.paper_id IS NOT NULL,
            coalesce(x.task_ref, h.task_ref), x.verdict, x.posted_at
     FROM judgements j
     JOIN papers p ON p.id = j.paper_id
     LEFT JOIN posted x ON x.paper_id = j.paper_id AND x.profile = j.profile
     LEFT JOIN posted h ON h.paper_id = x.paper_id AND x.kind = 'link:' || h.profile
     WHERE j.model = ?1 AND j.profile = ?2 AND j.prompt = ?3
       AND j.verdict IN ('strong', 'weak')
       AND p.deleted = 0
       AND ((x.paper_id IS NULL AND ",
    not_reported_before!("j"),
    ")
            OR (coalesce(x.task_ref, h.task_ref) IS NOT NULL
                AND x.verdict = 'weak' AND j.verdict = 'strong'
                AND NOT EXISTS (SELECT 1 FROM feedback f
                                WHERE f.task_ref = coalesce(x.task_ref, h.task_ref))))"
);

/// The pair `?5`'s flag by model `?1` under profile `?2`'s current prompt
/// `?3`, if the pair is a candidate apart from its `posted` row.
const CURRENT_FLAG: &str = concat!(
    "SELECT j.verdict, j.judged_at FROM judgements j JOIN papers p ON p.id = j.paper_id
     WHERE j.model = ?1 AND j.profile = ?2 AND j.prompt = ?3 AND j.paper_id = ?5
       AND j.verdict IN ('strong', 'weak') AND p.deleted = 0 AND ",
    not_reported_before!("j")
);

/// Flags under profile `?2`'s current prompt `?3` by a model other than
/// `?1` on pairs that have no `posted` row, no flag from `?1` under the
/// prompt, and were not reported before `post_from` `?4`.
const OTHER_MODELS: &str = concat!(
    "SELECT o.paper_id, o.model, o.judged_at FROM judgements o
     JOIN papers p ON p.id = o.paper_id
     WHERE o.profile = ?2 AND o.prompt = ?3 AND o.model != ?1
       AND o.verdict IN ('strong', 'weak') AND p.deleted = 0
       AND NOT EXISTS (SELECT 1 FROM posted x
                       WHERE x.paper_id = o.paper_id AND x.profile = o.profile)
       AND NOT EXISTS (SELECT 1 FROM judgements m
                       WHERE m.paper_id = o.paper_id AND m.profile = o.profile
                         AND m.model = ?1 AND m.prompt = ?3
                         AND m.verdict IN ('strong', 'weak'))
       AND ",
    not_reported_before!("o")
);

/// A pair to act on.
struct Candidate {
    paper_id: String,
    profile: String,
    /// The pair's flag by the plan's model under the profile's current
    /// prompt. None for a NULL-ref row whose pair is not a candidate: it is
    /// searched for, and not created.
    verdict: Option<String>,
    title: String,
    abstract_text: String,
    /// `posted.verdict`, if there is a row.
    posted_verdict: Option<String>,
    /// `posted.posted_at`: the last attempt on the row.
    posted_at: Option<DateTime<Utc>>,
    /// When the judgement that sets the pair's age was made: for a fresh
    /// candidate or a raise, its flag under the current prompt; for a
    /// NULL-ref row, the earliest judgement of the pair under
    /// `posted.prompt`. None if there is none, which counts as old.
    judged_at: Option<DateTime<Utc>>,
    action: Action,
}

impl Candidate {
    /// Whether the last attempt on the `posted` row is 30 minutes old.
    fn due(&self, now: DateTime<Utc>) -> bool {
        self.posted_at.is_none_or(|t| now - t >= RETRY_AFTER)
    }

    fn old(&self, now: DateTime<Utc>) -> bool {
        self.judged_at.is_none_or(|t| now - t > OLD_AFTER)
    }
}

/// What a run does with a candidate.
enum Action {
    /// No `posted` row: insert one and create the task, or link to another
    /// profile's ([`create`]).
    Create,
    /// A row with a NULL `task_ref`: look for the task, else create it if
    /// the pair is a candidate.
    Recover,
    /// A weak flag turned strong, with this task ref.
    Raise(String),
}

/// Every pair a run may act on, read in full before the first write: a
/// read statement left open across a write would hold a read transaction
/// from before the judge's later commits, and the write would fail with
/// `SQLITE_BUSY_SNAPSHOT`.
fn candidates(db: &Db, plan: &PostPlan, today: NaiveDate) -> Result<Vec<Candidate>> {
    let mut out = Vec::new();
    let post_from = plan.post_from.to_string();
    for profile in plan.projects.keys() {
        let prompt = plan
            .prompts
            .get(profile)
            .with_context(|| format!("profile {profile} has a project and no prompt"))?;
        let mut stmt = db.conn.prepare_cached(CANDIDATES)?;
        let rows = stmt.query_map(params![plan.model, profile, prompt, post_from], |r| {
            let task_ref: Option<String> = r.get(6)?;
            let has_row: bool = r.get(5)?;
            Ok(Candidate {
                paper_id: r.get(0)?,
                profile: profile.clone(),
                verdict: Some(r.get(1)?),
                judged_at: time(r.get(2)?),
                title: r.get(3)?,
                abstract_text: r.get(4)?,
                posted_verdict: r.get(7)?,
                posted_at: time(r.get(8)?),
                action: match (has_row, task_ref) {
                    (true, Some(t)) => Action::Raise(t),
                    _ => Action::Create,
                },
            })
        })?;
        for c in rows {
            let c = c?;
            // The date gate: before post_from, no task is created.
            if matches!(c.action, Action::Create) && today < plan.post_from {
                continue;
            }
            out.push(c);
        }
    }
    out.extend(null_refs(db, plan, today)?);
    out.sort_by(|a, b| {
        (a.judged_at, &a.paper_id, &a.profile).cmp(&(b.judged_at, &b.paper_id, &b.profile))
    });
    Ok(out)
}

/// The (paper id, profile) pairs that await a task on `today`: those a run
/// of `match post` would create a task for, and those with a NULL
/// `task_ref` that are still candidates, whether or not their retry is due.
/// The progress pages count these.
pub fn awaiting_task(
    db: &Db,
    plan: &PostPlan,
    today: NaiveDate,
) -> Result<BTreeSet<(String, String)>> {
    Ok(candidates(db, plan, today)?
        .into_iter()
        .filter(|c| c.verdict.is_some() && !matches!(c.action, Action::Raise(_)))
        .map(|c| (c.paper_id, c.profile))
        .collect())
}

/// The `posted` rows with a NULL `task_ref` whose profile is mapped,
/// whatever the pair's current verdict, prompt or date: those of kind
/// `flag`, and the links whose holder's task autobahn reports gone
/// (feedback `source` = [`MISSING_SOURCE`]), so such a flag gets a task of
/// its own.
fn null_refs(db: &Db, plan: &PostPlan, today: NaiveDate) -> Result<Vec<Candidate>> {
    let rows: Vec<Candidate> = {
        let mut stmt = db.conn.prepare(
            "SELECT x.paper_id, x.profile, x.verdict, x.posted_at,
                    coalesce(p.title, ''), coalesce(p.abstract, ''),
                    (SELECT min(k.judged_at) FROM judgements k
                     WHERE k.paper_id = x.paper_id AND k.profile = x.profile
                       AND k.prompt = x.prompt)
             FROM posted x LEFT JOIN papers p ON p.id = x.paper_id
             WHERE x.task_ref IS NULL
               AND (x.kind = 'flag'
                    OR EXISTS (SELECT 1 FROM posted h JOIN feedback f ON f.task_ref = h.task_ref
                               WHERE h.paper_id = x.paper_id
                                 AND x.kind = 'link:' || h.profile
                                 AND f.source = 'missing'))",
        )?;
        stmt.query_map([], |r| {
            Ok(Candidate {
                paper_id: r.get(0)?,
                profile: r.get(1)?,
                verdict: None,
                posted_verdict: Some(r.get(2)?),
                posted_at: time(r.get(3)?),
                title: r.get(4)?,
                abstract_text: r.get(5)?,
                judged_at: time(r.get(6)?),
                action: Action::Recover,
            })
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let mut out = Vec::new();
    for mut c in rows {
        if !plan.projects.contains_key(&c.profile) {
            continue;
        }
        // The pair's current flag, if it is a candidate apart from its row.
        if let Some(prompt) = plan.prompts.get(&c.profile)
            && today >= plan.post_from
        {
            c.verdict = db
                .conn
                .query_row(
                    CURRENT_FLAG,
                    params![
                        plan.model,
                        c.profile,
                        prompt,
                        plan.post_from.to_string(),
                        c.paper_id
                    ],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
        }
        out.push(c);
    }
    Ok(out)
}

/// Flags of the mapped profiles held back because another model gave them.
#[derive(Debug, Default)]
struct OtherModels {
    /// Distinct pairs.
    pairs: usize,
    /// Pairs per model.
    by_model: BTreeMap<String, usize>,
    /// Pairs with a judgement under 24 hours old.
    recent: usize,
}

fn other_models(
    db: &Db,
    plan: &PostPlan,
    today: NaiveDate,
    now: DateTime<Utc>,
) -> Result<OtherModels> {
    let mut o = OtherModels::default();
    if today < plan.post_from {
        return Ok(o);
    }
    let since = now - TimeDelta::hours(24);
    for profile in plan.projects.keys() {
        let Some(prompt) = plan.prompts.get(profile) else {
            continue;
        };
        let mut stmt = db.conn.prepare_cached(OTHER_MODELS)?;
        let rows = stmt
            .query_map(
                params![plan.model, profile, prompt, plan.post_from.to_string()],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut pairs: BTreeMap<String, bool> = BTreeMap::new();
        for (paper, model, at) in rows {
            *o.by_model.entry(model).or_default() += 1;
            let recent = time(at).is_some_and(|t| t > since);
            *pairs.entry(paper).or_default() |= recent;
        }
        o.pairs += pairs.len();
        o.recent += pairs.values().filter(|r| **r).count();
    }
    Ok(o)
}

/// Post every flag by the plan's model under its profile's current prompt
/// whose profile has a project and that has no task yet, from
/// `plan.post_from` on. Its `posted` row is committed with `task_ref` NULL
/// before `create_task`, and a row found with `task_ref` NULL (a run
/// stopped between the two, or a `create_task` whose outcome is unknown) is
/// first looked for in its project ([`find`]), and created again only if
/// the pair is still a candidate. So a pair is posted at most once provided
/// a lost task can still be found in its project by its `research: ` title
/// prefix and its arXiv link. A weak flag that turned strong under the
/// current prompt gets its task raised from priority 3 to 2, unless an
/// answer from the task is recorded ([`raise`]). A pair whose paper another
/// profile's task in the same project already stands for gets no task of
/// its own: its row links to that task ([`create`]).
///
/// A call that fails skips the pair, and so does a `posted` insert that
/// fails: such a pair gets no task, because its row is what stops a second
/// one. `posted.posted_at` is set from `clock`
/// before each `create_task`, recovery search and raise, and a row is
/// retried or raised only once it is 30 minutes old. A row whose judgement
/// is more than 7 days old is left alone with [`PostPlan::skip_old`];
/// without it, its failures are counted apart ([`PostReport::old_failed`])
/// unless autobahn was unreachable.
///
/// Three consecutive pairs that each fail with [`CallError::Unreachable`]
/// end the run ([`PostReport::stopped`]), whatever their age. A pair that
/// completes resets the count; a pair that only waits ([`create`]) and any
/// other failure, a failed database write included, leave it as it is.
///
/// `connect` is called before the first pair that needs a call, and not at
/// all if none does. Its error ends the run with no row written.
///
/// The `posted` rows are written to [`PostPlan::writes`]. Once
/// [`PostPlan::deadline`] has passed, no pair starts and no write but the
/// task ref's starts an attempt; such pairs are counted in
/// [`PostReport::left`], not as failures. The task ref's write has
/// [`PostPlan::ref_retry_for`] of its own, past the deadline too.
pub fn run_post(
    db: &mut Db,
    connect: impl FnOnce() -> Result<Client, CallError>,
    plan: &PostPlan,
    mut clock: impl FnMut() -> DateTime<Utc>,
) -> Result<PostReport> {
    let mut r = PostReport::default();
    let start = clock();
    let today = start.date_naive();
    if !db.has_flags_index()? {
        tracing::warn!(
            "the judgements_flags index is missing, so the candidate query scans \
             judgements; create it with: {FLAGS_INDEX};"
        );
    }
    let others = other_models(db, plan, today, start)?;
    r.other_model = others.pairs;
    if others.recent > 0 {
        let models: Vec<String> = others
            .by_model
            .iter()
            .map(|(m, n)| format!("{m} ({n})"))
            .collect();
        tracing::warn!(
            "{} flagged pairs are from other models than {}, {} of them judged in the \
             last 24 hours, and are not posted: {}. A backfill posts only with the \
             instance's model (MODEL in /etc/researcher/daily.env, else [judge] model)",
            others.pairs,
            plan.model,
            others.recent,
            models.join(", ")
        );
    }
    let mut projects = Projects::default();
    let mut connect = Some(connect);
    let mut session = None;
    let mut unreachable = 0;
    let db: &Db = db;
    let mut w = PostWrites {
        client: write::Client::new(plan.writes.clone()),
        db,
        deadline: plan.deadline,
        ref_retry_for: plan.ref_retry_for,
    };
    // With `dry_run`: the (paper, project) keys an earlier pair of the run
    // would create a task for, or search for and create if not found, so a
    // later pair of the key counts as a link, as in a real run.
    let mut dry_keys: BTreeSet<(String, String)> = BTreeSet::new();
    for c in candidates(db, plan, today)? {
        let Some(project) = plan.projects.get(&c.profile) else {
            continue;
        };
        let prompt = plan.prompts.get(&c.profile).map_or("", String::as_str);
        let now = clock();
        let old = c.old(now);
        let first = matches!(c.action, Action::Create);
        if !first {
            if old {
                r.old += 1;
                if plan.skip_old {
                    continue;
                }
            }
            if !c.due(now) {
                continue;
            }
        }
        let old_retry = usize::from(old && !first);
        if plan.dry_run {
            r.old_attempted += old_retry;
            let key = (c.paper_id.clone(), project.clone());
            match c.action {
                Action::Create
                    if dry_keys.contains(&key)
                        || !project_holders(db, plan, project, &c)?.is_empty() =>
                {
                    r.would_link += 1;
                }
                Action::Create
                    if unrecorded_holders(db, plan, project, &c)?
                        .iter()
                        .any(|u| u.young(now)) =>
                {
                    r.would_wait += 1;
                }
                Action::Create => {
                    r.would_create += 1;
                    dry_keys.insert(key);
                }
                Action::Recover => {
                    r.would_recover += 1;
                    if c.verdict.is_some() {
                        dry_keys.insert(key);
                    }
                }
                Action::Raise(_) => r.would_raise += 1,
            }
            continue;
        }
        // No pair starts once the deadline has passed.
        if w.passed() {
            r.left += 1;
            continue;
        }
        // Another pair's link may have found and recorded this pair's task
        // earlier in the run ([`create`]); the candidate list is older.
        if matches!(c.action, Action::Recover)
            && posted_task(db, &c.paper_id, &c.profile)?
                .flatten()
                .is_some()
        {
            continue;
        }
        r.old_attempted += old_retry;
        let client = match &mut session {
            Some(client) => client,
            None => session.insert(connect.take().context("connected twice")?()?),
        };
        // A raise that failed right after its link: counted in
        // `raise_failed`, not `failed`.
        let mut link_raise = false;
        let waited = r.waiting;
        let outcome = match &c.action {
            Action::Create => w
                .insert_row(&c, prompt, clock())
                .map_err(CallError::from)
                .and_then(|()| create(&mut w, client, &mut projects, plan, &c, clock()))
                .and_then(|done| r.tally(&mut link_raise, done)),
            Action::Recover => w
                .stamp(&c, clock())
                .map_err(CallError::from)
                .and_then(|()| find(db, client, project, &plan.projects, &c))
                .and_then(|found| match found {
                    Some(task_ref) => {
                        w.set_task_ref(&c, &task_ref, stored_verdict(&c))?;
                        tracing::info!(
                            "{} {}: found {task_ref}, created by an earlier run",
                            c.paper_id,
                            c.profile
                        );
                        r.recovered += 1;
                        Ok(())
                    }
                    None if c.verdict.is_some() => {
                        create(&mut w, client, &mut projects, plan, &c, clock())
                            .and_then(|done| r.tally(&mut link_raise, done))
                    }
                    None => Err(CallError::Transport(anyhow!(
                        "no task found, and the pair is not flagged under its profile's \
                         current prompt by {}, so it is not created; searching again in \
                         30 minutes",
                        plan.model
                    ))),
                }),
            Action::Raise(task_ref) => w
                .stamp(&c, clock())
                .map_err(CallError::from)
                .and_then(|()| raise(&mut w, client, &mut projects, &c, task_ref))
                .map(|done| match done {
                    Raise::Raised => r.raised += 1,
                    Raise::AlreadyHigh => r.already_high += 1,
                    Raise::Missing => r.missing += 1,
                }),
        };
        let Err(e) = outcome else {
            // A pair that only waits has not completed: its search answered,
            // which does not show that creates do.
            if r.waiting == waited {
                unreachable = 0;
            }
            continue;
        };
        // A write the deadline stopped leaves the pair to a later run.
        if deadline_stopped(&e) {
            tracing::info!(
                "{} {}: the run's deadline passed before its next write",
                c.paper_id,
                c.profile
            );
            r.left += 1;
            continue;
        }
        match &c.action {
            Action::Raise(task_ref) => tracing::warn!("raising {task_ref} to priority 2: {e:#}"),
            _ => tracing::warn!("posting {} {}: {e:#}", c.paper_id, c.profile),
        }
        // An old first attempt that failed (call or `posted` insert) was not
        // counted in the retry branch above.
        if old && first {
            r.old += 1;
            r.old_attempted += 1;
        }
        if old && !matches!(e, CallError::Unreachable(_)) {
            r.old_failed += 1;
            continue;
        }
        match c.action {
            Action::Raise(_) => r.raise_failed += 1,
            Action::Create | Action::Recover if link_raise => r.raise_failed += 1,
            Action::Create | Action::Recover => r.failed += 1,
        }
        r.last_error = Some(format!("{e:#}"));
        if matches!(e, CallError::Unreachable(_)) {
            unreachable += 1;
            if unreachable >= MAX_CONSECUTIVE_UNREACHABLE {
                tracing::warn!(
                    "stopping: autobahn was unreachable for {unreachable} pairs in a row"
                );
                r.stopped = true;
                break;
            }
        }
    }
    if r.left > 0 {
        tracing::warn!(
            "the run's deadline passed; {} pairs are left to a later run",
            r.left
        );
    }
    r.writes = w.client.counts();
    if r.old > 0 {
        tracing::warn!(
            "{} pairs to retry or raise were judged more than 7 days ago: {} attempted, {} failed{}",
            r.old,
            r.old_attempted,
            r.old_failed,
            if plan.skip_old {
                "; --skip-old leaves them to a run without it"
            } else {
                ""
            }
        );
    }
    Ok(r)
}

/// The verdict the pair's last `create_task` was sent with: [`create`]
/// writes it to `posted.verdict` before each call.
fn stored_verdict(c: &Candidate) -> &str {
    c.posted_verdict
        .as_deref()
        .or(c.verdict.as_deref())
        .unwrap_or("weak")
}

/// Run `write` until it returns something other than `SQLITE_BUSY`, or
/// `retry_for` has passed since the first try.
fn retry_busy<T>(
    retry_for: Duration,
    mut write: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let start = Instant::now();
    loop {
        match write() {
            Err(e)
                if e.sqlite_error_code() == Some(rusqlite::ErrorCode::DatabaseBusy)
                    && start.elapsed() < retry_for =>
            {
                std::thread::sleep(REF_RETRY_WAIT);
            }
            done => return done,
        }
    }
}

/// What [`raise`] did.
enum Raise {
    /// The task was at priority 3 and is now at 2.
    Raised,
    /// The task was already at priority 2 or lower; it was left alone.
    AlreadyHigh,
    /// autobahn reports the task `not found`, and its project can be read.
    Missing,
}

/// Raise the task of a weak flag that turned strong to priority 2, if its
/// priority is above 2 (numerically 3), so a priority a lead set higher is
/// not lowered. In every case but an error, `posted.verdict` becomes
/// `strong` and the raise is not tried again.
fn raise(
    w: &mut PostWrites,
    client: &mut Client,
    projects: &mut Projects,
    c: &Candidate,
    task_ref: &str,
) -> Result<Raise, CallError> {
    let outcome = match client.call("get_task", json!({"task": task_ref})) {
        Err(e) if is_not_found(&e) => Raise::Missing,
        Err(e) => return Err(e),
        Ok(view) => {
            let current = view
                .get("task")
                .and_then(|t| t.get("priority"))
                .and_then(Value::as_i64)
                .with_context(|| format!("get_task {task_ref} returned no priority"))?;
            if current > 2 {
                match client.call("update_task", json!({"task": task_ref, "priority": 2})) {
                    Ok(_) => Raise::Raised,
                    Err(e) if is_not_found(&e) => Raise::Missing,
                    Err(e) => return Err(e),
                }
            } else {
                Raise::AlreadyHigh
            }
        }
    };
    if matches!(outcome, Raise::Missing) {
        projects.visible(client, task_ref)?;
        tracing::warn!(
            "{} {}: {task_ref} not found; not raising it",
            c.paper_id,
            c.profile
        );
    }
    w.raised(c)?;
    // A linked pair raises the task of the pair that holds it: mark that
    // pair's row too, so its own weak flag is not raised a second time.
    if let Some((paper, profile)) = task_holder(w.db, task_ref)?
        && !(paper == c.paper_id && profile == c.profile)
    {
        w.raised_pair(&paper, &profile)?;
    }
    Ok(outcome)
}

/// The pair whose `posted` row has `task_ref`, if any.
fn task_holder(db: &Db, task_ref: &str) -> Result<Option<(String, String)>> {
    Ok(db
        .conn
        .query_row(
            "SELECT paper_id, profile FROM posted WHERE task_ref = ?1",
            params![task_ref],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// What [`create`] did.
enum Created {
    /// A task was created.
    Task,
    /// No task was created and no link made: another profile's `create_task`
    /// for the paper in the same project may still commit. The pair's row
    /// is left with a NULL ref for its retry ([`create`]).
    Waiting,
    /// Another profile's task for the paper in the same project stands for
    /// the pair's; no task was created.
    Linked {
        /// The holder's ref was lost (its `create_task` response, or a run
        /// stopped after it) and was found by search and recorded first.
        recovered: bool,
        /// What raising that task did, if the pair's flag is stronger than
        /// the one it was created for. An error leaves the link written
        /// weak, so a later run retries the raise.
        raise: Option<Result<Raise, CallError>>,
    },
}

/// A pair whose recorded task may stand for another profile's flag of the
/// same paper ([`project_holders`]).
struct Holder {
    profile: String,
    task_ref: String,
    /// The verdict its task was created or last raised for.
    verdict: String,
    /// Its task has an answer recorded.
    answered: bool,
}

/// Whether a `posted` row of `profile` with `task_ref` (None if NULL) is in
/// `project`: its ref's key is `project`, or `profile` posts to `project`
/// in the plan. The second covers a project whose key was renamed or
/// merged, whose refs come back under the new key.
fn in_project(plan: &PostPlan, project: &str, profile: &str, task_ref: Option<&str>) -> bool {
    task_ref.is_some_and(|t| project_of(t) == project)
        || plan.projects.get(profile).is_some_and(|p| p == project)
}

/// The tasks other profiles posted for `c`'s paper into `project`, oldest
/// first: rows of kind `flag` with a ref ([`in_project`]), leaving out a
/// task autobahn reports gone (feedback `source` = [`MISSING_SOURCE`]). A
/// declined, canceled or done task still holds the paper.
fn project_holders(db: &Db, plan: &PostPlan, project: &str, c: &Candidate) -> Result<Vec<Holder>> {
    let mut stmt = db.conn.prepare_cached(
        "SELECT x.profile, x.task_ref, x.verdict,
                EXISTS (SELECT 1 FROM feedback f WHERE f.task_ref = x.task_ref)
         FROM posted x
         WHERE x.paper_id = ?1 AND x.profile != ?2 AND x.kind = 'flag'
           AND x.task_ref IS NOT NULL
           AND NOT EXISTS (SELECT 1 FROM feedback f
                           WHERE f.task_ref = x.task_ref AND f.source = 'missing')
         ORDER BY x.posted_at, x.profile",
    )?;
    let rows = stmt
        .query_map(params![c.paper_id, c.profile], |r| {
            Ok(Holder {
                profile: r.get(0)?,
                task_ref: r.get(1)?,
                verdict: r.get(2)?,
                answered: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<Holder>>>()?;
    Ok(rows
        .into_iter()
        .filter(|h| in_project(plan, project, &h.profile, Some(&h.task_ref)))
        .collect())
}

/// Another profile's row of a paper with a NULL `task_ref`
/// ([`unrecorded_holders`]).
struct Unrecorded {
    profile: String,
    /// The verdict its last `create_task` was sent with.
    verdict: String,
    /// `posted.posted_at`: its last attempt.
    posted_at: Option<DateTime<Utc>>,
}

impl Unrecorded {
    /// Whether its last attempt is less than 30 minutes old, so its
    /// `create_task` may still commit on the server.
    fn young(&self, now: DateTime<Utc>) -> bool {
        self.posted_at.is_some_and(|t| now - t < RETRY_AFTER)
    }
}

/// Other profiles' rows of `c`'s paper of kind `flag` with a NULL
/// `task_ref` whose profile posts to `project`, oldest first: pairs whose
/// task may exist with its ref lost.
fn unrecorded_holders(
    db: &Db,
    plan: &PostPlan,
    project: &str,
    c: &Candidate,
) -> Result<Vec<Unrecorded>> {
    let mut stmt = db.conn.prepare_cached(
        "SELECT profile, verdict, posted_at FROM posted
         WHERE paper_id = ?1 AND profile != ?2 AND kind = 'flag' AND task_ref IS NULL
         ORDER BY posted_at, profile",
    )?;
    let rows = stmt
        .query_map(params![c.paper_id, c.profile], |r| {
            Ok(Unrecorded {
                profile: r.get(0)?,
                verdict: r.get(1)?,
                posted_at: time(r.get(2)?),
            })
        })?
        .collect::<rusqlite::Result<Vec<Unrecorded>>>()?;
    Ok(rows
        .into_iter()
        .filter(|u| in_project(plan, project, &u.profile, None))
        .collect())
}

/// The progress note [`create`] adds to a task that stands for another
/// profile's flag too. It is by the posting actor, so it is never the
/// reason [`answer`] reads: that is a note by the actor that answered.
pub fn link_note(profile: &str) -> String {
    format!(
        "researcher: profile `{profile}` flagged this paper too; this task stands for its \
         flag as well."
    )
}

/// Whether a call failed with a tool error whose message starts
/// `not found`. autobahn answers this both for a task (or project) that
/// does not exist and for one the token's actor cannot see, so on its own
/// it does not show the task is gone; see [`Projects::visible`].
fn is_not_found(e: &CallError) -> bool {
    matches!(e, CallError::Tool { message, .. } if message.starts_with("not found"))
}

/// The project key of a task ref `KEY-N`.
fn project_of(task_ref: &str) -> &str {
    task_ref.rsplit_once('-').map_or(task_ref, |(k, _)| k)
}

/// Which projects the token's actor can see, asked once per project per
/// run, or again after a call that did not reach autobahn. A task `not found` in a project the actor can see is absent from
/// it (for example after autobahn's database was restored). A task
/// `not found` in a project the actor cannot see may exist on another
/// autobahn instance or for another actor, so it is treated as a failed
/// call and read again. A token for another instance whose actor can see
/// a project with the same key is not caught.
#[derive(Default)]
struct Projects {
    /// Ok, or the message of the search's error. An unreachable autobahn is
    /// not kept: it says nothing about the project, and repeating it for
    /// later tasks would count one failed call as several toward
    /// [`MAX_CONSECUTIVE_UNREACHABLE`].
    seen: HashMap<String, Result<(), String>>,
}

impl Projects {
    /// Ok if `search_tasks` on the task's project succeeds; otherwise the
    /// error, for the caller to count as a failure.
    fn visible(&mut self, client: &mut Client, task_ref: &str) -> Result<(), CallError> {
        let project = project_of(task_ref);
        let error = |e: &str| {
            anyhow!(
                "{task_ref} not found, and its project {project} cannot be read ({e}); \
                 check [autobahn] url and token_file"
            )
        };
        if !self.seen.contains_key(project) {
            let got = match client.call("search_tasks", json!({"project": project, "limit": 1})) {
                Err(e @ CallError::Unreachable(_)) => {
                    return Err(CallError::Unreachable(error(&format!("{e:#}"))));
                }
                got => got.map(|_| ()).map_err(|e| format!("{e:#}")),
            };
            self.seen.insert(project.to_string(), got);
        }
        match &self.seen[project] {
            Ok(()) => Ok(()),
            Err(e) => Err(CallError::Transport(error(e))),
        }
    }
}

/// A pair [`create`] links to another profile's task.
struct Linking<'a> {
    c: &'a Candidate,
    /// The pair's flag.
    verdict: &'a str,
    /// The prompt hash of the judgement it comes from.
    prompt: &'a str,
    now: DateTime<Utc>,
}

impl Linking<'_> {
    /// Link the pair to `h`'s task: a progress note on the task, then the
    /// pair's row, then a raise if the pair's flag is stronger. None if
    /// autobahn reports the task `not found` in a project the actor can
    /// see. `recovered` is whether `h`'s ref was found by search first.
    fn to(
        &self,
        w: &mut PostWrites,
        client: &mut Client,
        projects: &mut Projects,
        h: &Holder,
        recovered: bool,
    ) -> Result<Option<Created>, CallError> {
        let c = self.c;
        let note = json!({"task": h.task_ref, "note": link_note(&c.profile)});
        match client.call("log_progress", note) {
            Err(e) if is_not_found(&e) => {
                projects.visible(client, &h.task_ref)?;
                tracing::warn!(
                    "{} {}: {} of {} not found; not linking to it",
                    c.paper_id,
                    c.profile,
                    h.task_ref,
                    h.profile
                );
                return Ok(None);
            }
            Err(e) => return Err(e),
            Ok(_) => {}
        }
        // If the pair's flag is stronger and the answer is not in yet, the
        // row is written weak, so a failed raise is retried as any weak
        // flag turned strong is.
        let stronger = self.verdict == "strong" && h.verdict == "weak" && !h.answered;
        w.link(&PostedLinkArgs {
            paper_id: c.paper_id.clone(),
            profile: c.profile.clone(),
            link_of: h.profile.clone(),
            verdict: if stronger { "weak" } else { self.verdict }.to_string(),
            prompt: self.prompt.to_string(),
            posted_at: rfc3339(self.now),
        })?;
        // The holder's task may be in another project than the pair's, if
        // the holder's profile moved ([`in_project`]).
        tracing::info!(
            "{} {}: {} of {} stands for it; linked, no task created",
            c.paper_id,
            c.profile,
            h.task_ref,
            h.profile
        );
        let raise = stronger.then(|| raise(w, client, projects, c, &h.task_ref));
        Ok(Some(Created::Linked { recovered, raise }))
    }
}

/// Create the pair's task and record its ref, unless another profile's
/// task for the paper in the same project stands for it.
///
/// Before creating, [`project_holders`] are tried oldest first. If none
/// takes the link, other profiles' rows of the paper with a NULL
/// `task_ref` in the same project ([`unrecorded_holders`]) are searched
/// for ([`find`]), oldest first: a task whose ref was lost is recorded for
/// that pair and then holds this one. A holder's task gets a progress note
/// naming this profile ([`link_note`]); one autobahn reports `not found`
/// in a project the actor can see is skipped. Then the pair's row becomes
/// kind `link:<holder>` with no `task_ref`. If its flag is strong, the
/// holder's task was created weak, and it has no answer, the link is
/// written weak and the task is raised ([`raise`]); a raise that fails is
/// retried as for any weak flag turned strong.
///
/// If nothing takes the link, the pair is on its first attempt
/// ([`Action::Create`]), and an unrecorded holder that was not found was
/// tried less than 30 minutes ago, its `create_task` may have timed out at
/// the client and commit later: the pair is left with a NULL ref
/// ([`Created::Waiting`]), and its retry 30 minutes later searches again
/// and may create.
///
/// Otherwise `posted.verdict` is set to the verdict sent, `posted.prompt`
/// to the prompt hash of the judgement it comes from, and `posted_at` to
/// `now`, before the call, so a task whose ref is lost is recovered with
/// the verdict its priority was created for. A held actor's task comes
/// back proposed, in backlog; its ref is recorded the same way.
fn create(
    w: &mut PostWrites,
    client: &mut Client,
    projects: &mut Projects,
    plan: &PostPlan,
    c: &Candidate,
    now: DateTime<Utc>,
) -> Result<Created, CallError> {
    let verdict = c
        .verdict
        .as_deref()
        .context("creating a task for no flag")?;
    let project = plan
        .projects
        .get(&c.profile)
        .context("creating a task for a profile with no project")?;
    let prompt = plan.prompts.get(&c.profile).map_or("", String::as_str);
    let link = Linking {
        c,
        verdict,
        prompt,
        now,
    };
    for h in project_holders(w.db, plan, project, c)? {
        if let Some(done) = link.to(w, client, projects, &h, false)? {
            return Ok(done);
        }
    }
    let mut wait = false;
    for u in unrecorded_holders(w.db, plan, project, c)? {
        let other = Candidate {
            paper_id: c.paper_id.clone(),
            profile: u.profile.clone(),
            verdict: None,
            title: String::new(),
            abstract_text: String::new(),
            posted_verdict: Some(u.verdict.clone()),
            posted_at: None,
            judged_at: None,
            action: Action::Recover,
        };
        let Some(task_ref) = find(w.db, client, project, &plan.projects, &other)? else {
            wait |= matches!(c.action, Action::Create) && u.young(now);
            continue;
        };
        w.set_task_ref(&other, &task_ref, &u.verdict)?;
        tracing::info!(
            "{} {}: found {task_ref}, created by an earlier run",
            other.paper_id,
            other.profile
        );
        // Read back as a recorded holder, with its answer if one is in.
        let found = project_holders(w.db, plan, project, c)?
            .into_iter()
            .find(|h| h.task_ref == task_ref);
        if let Some(h) = found
            && let Some(done) = link.to(w, client, projects, &h, true)?
        {
            return Ok(done);
        }
    }
    if wait {
        tracing::info!(
            "{} {}: another profile's task for the paper in {project} may still be \
             created; trying again in 30 minutes",
            c.paper_id,
            c.profile
        );
        return Ok(Created::Waiting);
    }
    let named = plan.names_profile(&c.profile, project);
    w.prepare(&PostedRowArgs {
        paper_id: c.paper_id.clone(),
        profile: c.profile.clone(),
        verdict: verdict.to_string(),
        prompt: prompt.to_string(),
        posted_at: rfc3339(now),
    })?;
    let ack = client.call(
        "create_task",
        json!({
            "project": project,
            "title": task_title(&c.title, named),
            "body": task_body(&c.paper_id, &c.title, &c.abstract_text, project, named),
            "acceptance": ACCEPTANCE,
            "priority": priority(verdict),
            "state": "backlog",
            "labels": [FLAG_LABEL, profile_label(&c.profile)],
        }),
    )?;
    let task_ref = ack
        .get("ref")
        .and_then(Value::as_str)
        .with_context(|| format!("create_task returned no ref: {ack}"))?;
    w.set_task_ref(c, task_ref, verdict)?;
    if ack.get("proposed").and_then(Value::as_bool) == Some(true) {
        tracing::info!(
            "{} {}: created {task_ref}, proposed (the actor is held)",
            c.paper_id,
            c.profile
        );
    }
    Ok(Created::Task)
}

/// The profile names whose `research-<profile>` label marks a task as
/// another pair's: the profiles in the run's plan, and every profile with
/// a `posted` row. A profile unmapped or removed from the plan still has
/// the rows its earlier run wrote, and its label still marks the task
/// those rows are for, so recovery for another profile's pair does not take
/// that task.
fn profile_names(db: &Db, plan: &BTreeMap<String, String>) -> Result<BTreeSet<String>> {
    let mut names: BTreeSet<String> = plan.keys().cloned().collect();
    let mut stmt = db.conn.prepare("SELECT DISTINCT profile FROM posted")?;
    for p in stmt.query_map([], |r| r.get::<_, String>(0))? {
        names.insert(p?);
    }
    Ok(names)
}

/// Look in `project` for a task an earlier run created for the pair: a
/// `research: ` task whose body has the paper's arXiv link, whose ref no
/// `posted` row has, and that carries no `research-<profile>` label of
/// another profile ([`profile_names`]: the run's plan and the `posted`
/// table), preferring one that carries this profile's label. Other
/// `research-` labels a lead adds (`research-later`) do not count. The
/// search does not filter by label, so a task whose labels the lead
/// replaced is still found. Returns the task's ref.
fn find(
    db: &Db,
    client: &mut Client,
    project: &str,
    plan: &BTreeMap<String, String>,
    c: &Candidate,
) -> Result<Option<String>, CallError> {
    let profiles = profile_names(db, plan)?;
    let found = client.call(
        "search_tasks",
        json!({
            "project": project,
            "query": c.paper_id,
            "open_only": false,
            "detail": "full",
            "limit": 500,
        }),
    )?;
    let link = arxiv_link(&c.paper_id);
    let items = found
        .get("items")
        .and_then(Value::as_array)
        .with_context(|| format!("search_tasks returned no items: {found}"))?;
    let label = profile_label(&c.profile);
    let mut matches = Vec::new();
    for t in items {
        let Some(task_ref) = t.get("ref").and_then(Value::as_str) else {
            continue;
        };
        let ours = t
            .get("title")
            .and_then(Value::as_str)
            .is_some_and(|x| x.starts_with("research: "))
            && t.get("body")
                .and_then(Value::as_str)
                .is_some_and(|b| contains_link(b, &link));
        if !ours {
            continue;
        }
        let recorded: bool = db
            .conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM posted WHERE task_ref = ?1)",
                params![task_ref],
                |r| r.get(0),
            )
            .map_err(anyhow::Error::from)?;
        if recorded {
            continue;
        }
        let labels: Vec<&str> = t
            .get("labels")
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        let another_profiles = profiles
            .iter()
            .filter(|p| **p != c.profile)
            .any(|p| labels.contains(&profile_label(p).as_str()));
        if another_profiles {
            continue;
        }
        let labelled = labels.contains(&label.as_str());
        matches.push((!labelled, task_ref.to_string()));
    }
    // Stable: among equally labelled matches, the server's order is kept.
    matches.sort_by_key(|(unlabelled, _)| *unlabelled);
    Ok(matches.into_iter().next().map(|(_, r)| r))
}

/// Whether `body` contains `link` not followed by more of an id (so
/// `.../2612.0001` does not match `.../2612.00012`).
fn contains_link(body: &str, link: &str) -> bool {
    body.match_indices(link).any(|(i, _)| {
        body[i + link.len()..]
            .chars()
            .next()
            .is_none_or(|ch| !(ch.is_ascii_alphanumeric() || ch == '.' || ch == '/'))
    })
}

/// Task priority for a verdict: 2 for strong, 3 for weak.
fn priority(verdict: &str) -> i64 {
    if verdict == "strong" { 2 } else { 3 }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `research: <title>`, whitespace collapsed, cut to 120 characters with a
/// trailing `…`. With `named`, the profile the flag belongs to, the title is
/// `research: [<profile>] <title>`: the profile goes before the paper title,
/// so a long title is the part cut to fit, and the title still starts
/// `research: `, which is how [`find`] recognises a lost task.
pub fn task_title(title: &str, named: Option<&str>) -> String {
    let full = match named {
        Some(p) => format!("research: [{p}] {}", one_line(title)),
        None => format!("research: {}", one_line(title)),
    };
    if full.chars().count() <= MAX_TITLE_CHARS {
        return full;
    }
    let cut: String = full.chars().take(MAX_TITLE_CHARS - 1).collect();
    format!("{}…", cut.trim_end())
}

/// The task body: the arXiv link, the title and abstract, the question and
/// how to answer. It has nothing the judge wrote (verdict, reason,
/// mechanism sentence, matched problems), so a lead's answer is not
/// anchored to it, and a recall sample looks the same as a flag.
///
/// `named`, the profile the flag belongs to, is Some only when more than one
/// profile posts to the project: the question then names the profile, so a
/// lead is asked about that profile's problems and not about the whole
/// project ([`PostPlan::names_profile`]).
pub fn task_body(
    paper_id: &str,
    title: &str,
    abstract_text: &str,
    project: &str,
    named: Option<&str>,
) -> String {
    let question = format!(
        "Is this paper relevant to {project}{}, and if so, to which of its problems?",
        named.map_or_else(String::new, |p| format!(" (profile `{p}`)"))
    );
    format!(
        "{link}\n\n\
         **{title}**\n\n\
         {abstract}\n\n\
         ## Question\n\n\
         {question}\n\n\
         ## How to answer\n\n\
         - Relevant: add a one-sentence progress note saying which problem the paper bears on \
         and how, then accept the task.\n\
         - Not relevant: add a one-sentence progress note saying why not (for example, \"acts \
         at the cluster scheduler, which {project} does not control\"), then decline the task \
         (set its state to canceled).\n",
        link = arxiv_link(paper_id),
        title = one_line(title),
        abstract = one_line(abstract_text),
    )
}

/// The label that marks a flag whose verdict a lead revised after it was
/// answered. See [`revision`].
pub const REVISED_LABEL: &str = "verdict-revised";

/// The verdict a history event sets as a revision, or None if it is not one.
///
/// A revision is a `task_updated` event whose labels after the update carry
/// [`REVISED_LABEL`] and exactly one of `relevant` and `not-relevant`, and
/// that either adds [`REVISED_LABEL`] or changes which of the two the task
/// carries. An edit that made the task proposed again (`reproposed`) is not
/// one: it is a held actor's, and only a trusted actor's label edit stands
/// without a new accept. A held actor cannot edit the labels of a done or
/// canceled task at all.
fn revision(e: &Value) -> Option<&'static str> {
    if e.get("kind").and_then(Value::as_str) != Some("task_updated") {
        return None;
    }
    let data = e.get("data")?;
    if data.get("reproposed").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let labels = data.get("labels")?;
    let set = |k: &str| -> Vec<&str> {
        labels
            .get(k)
            .and_then(Value::as_array)
            .map(|l| l.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default()
    };
    let verdict = |l: &[&str]| match (l.contains(&"relevant"), l.contains(&"not-relevant")) {
        (true, false) => Some("relevant"),
        (false, true) => Some("not-relevant"),
        _ => None,
    };
    let (from, to) = (set("from"), set("to"));
    if !to.contains(&REVISED_LABEL) {
        return None;
    }
    let new = verdict(&to)?;
    (!from.contains(&REVISED_LABEL) || verdict(&from) != Some(new)).then_some(new)
}

/// A lead's answer read from a task.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// The actor that accepted, declined, revised, completed or canceled the
    /// task.
    pub source: String,
    /// `relevant`, `not-relevant` or `none`.
    pub answer: &'static str,
    /// The newest earlier progress note by `source` for an accept or decline,
    /// or the completion summary for an old-style completion.
    pub reason: Option<String>,
    /// When the task was accepted, declined, completed or canceled, RFC 3339.
    pub answered_at: String,
}

/// The answer in a `get_task` result, or None while the task is waiting.
///
/// A task that is open and proposed is waiting, even if it was accepted
/// before an edit by a held actor made it proposed again. Otherwise, if the
/// history has a `task_accepted` event or a `task_updated` event with
/// `declined: true`, or a revision ([`revision`]), the newest of them is the
/// answer: an accept is `relevant`, a decline `not-relevant` (with or
/// without the label), and a revision the verdict label it sets. Its source
/// and time are that event's actor and time, and its reason is the newest
/// `progress` note by the same actor at or before it. So a revision after an
/// accept or a decline replaces it, and the earlier answer stays in the
/// task's history.
///
/// A task with none of these events is read the old way. An open one has
/// no answer. A done task is `relevant` or `not-relevant` by its labels;
/// with both or neither it is `none`. Its reason is the summary of its last
/// `task_completed` event, and its source that event's actor (else the
/// actor of the update that moved it to done). A canceled task is `none`,
/// with no reason, from the actor that canceled it.
pub fn answer(view: &Value) -> Result<Option<Answer>> {
    let task = view.get("task").context("get_task result has no task")?;
    let state = task
        .get("state")
        .and_then(Value::as_str)
        .context("task has no state")?;
    let closed = autobahn_types::task_state_closed(state);
    if !closed && task.get("proposed").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let history: &[Value] = view
        .get("history")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or(&[]);
    let str_at = |e: &Value, k: &str| e.get(k).and_then(Value::as_str).map(str::to_string);
    fn kind(e: &Value) -> Option<&str> {
        e.get("kind").and_then(Value::as_str)
    }
    // History is oldest first.
    let decided = history.iter().enumerate().rev().find_map(|(at, e)| {
        // A revision first: one that also sets a declined flag's state to
        // canceled again is marked `declined` too, and its labels are the
        // verdict.
        let verdict = match (revision(e), kind(e)) {
            (Some(v), _) => v,
            (None, Some("task_accepted")) => "relevant",
            (None, Some("task_updated"))
                if e.get("data")
                    .and_then(|d| d.get("declined"))
                    .and_then(Value::as_bool)
                    == Some(true) =>
            {
                "not-relevant"
            }
            _ => return None,
        };
        Some((at, e, verdict))
    });
    if let Some((at, e, verdict)) = decided {
        let actor = str_at(e, "actor");
        let reason = history[..=at]
            .iter()
            .rev()
            .filter(|n| kind(n) == Some("progress") && str_at(n, "actor") == actor)
            .find_map(|n| {
                n.get("data")
                    .and_then(|d| d.get("note"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string)
            });
        return Ok(Some(Answer {
            source: actor.unwrap_or_else(|| "unknown".into()),
            answer: verdict,
            reason,
            answered_at: str_at(e, "at")
                .or_else(|| str_at(task, "updated_at"))
                .context("event has no time")?,
        }));
    }
    if !closed {
        return Ok(None);
    }
    let ended = history.iter().rev().find(|e| {
        let data = e.get("data");
        match e.get("kind").and_then(Value::as_str) {
            Some("task_completed") => {
                data.and_then(|d| d.get("state")).and_then(Value::as_str) == Some(state)
            }
            Some("task_updated") => {
                data.and_then(|d| d.get("state"))
                    .and_then(|s| s.get("to"))
                    .and_then(Value::as_str)
                    == Some(state)
            }
            _ => false,
        }
    });
    let completed = history
        .iter()
        .rev()
        .find(|e| e.get("kind").and_then(Value::as_str) == Some("task_completed"));
    let answered_at = ended
        .and_then(|e| str_at(e, "at"))
        .or_else(|| str_at(task, "updated_at"))
        .context("task has no updated_at")?;
    if state == "canceled" {
        return Ok(Some(Answer {
            source: ended
                .and_then(|e| str_at(e, "actor"))
                .unwrap_or_else(|| "unknown".into()),
            answer: "none",
            reason: None,
            answered_at,
        }));
    }
    let labels: Vec<&str> = task
        .get("labels")
        .and_then(Value::as_array)
        .map(|l| l.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let answer = match (
        labels.contains(&"relevant"),
        labels.contains(&"not-relevant"),
    ) {
        (true, false) => "relevant",
        (false, true) => "not-relevant",
        _ => "none",
    };
    let reason = completed
        .and_then(|e| e.get("data"))
        .and_then(|d| d.get("summary"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(str::to_string);
    let source = completed
        .or(ended)
        .and_then(|e| str_at(e, "actor"))
        .unwrap_or_else(|| "unknown".into());
    Ok(Some(Answer {
        source,
        answer,
        reason,
        answered_at,
    }))
}

#[derive(Debug, Default)]
pub struct FeedbackReport {
    /// Tasks read.
    pub read: usize,
    /// Answers recorded, by answer.
    pub relevant: usize,
    pub not_relevant: usize,
    pub none: usize,
    /// Tasks still waiting for an answer.
    pub open: usize,
    /// Recorded answers replaced by a revision ([`revision`]).
    pub revised: usize,
    /// Tasks autobahn reports `not found` in a project the actor can see
    /// ([`Projects`]), recorded as no answer from
    /// `missing` and not read again. Not counted in `read` or `none`.
    pub missing: usize,
    /// Tasks that could not be read, or whose `feedback` insert failed; tried
    /// again next run.
    pub failed: usize,
    /// The run ended early, after 3 consecutive tasks that each failed with
    /// autobahn unreachable. The tasks after them were not read.
    pub stopped: bool,
    /// The run ended early because its writes had spent the budget given to
    /// [`run_feedback`]. The tasks after it were not read.
    pub budget_spent: bool,
    pub last_error: Option<String>,
    /// The run's writes.
    pub writes: Counts,
}

impl FeedbackReport {
    /// The error `match feedback` exits with, or None.
    pub fn error(&self, url: &str) -> Option<String> {
        let last = self.last_error.as_deref().unwrap_or_default();
        if self.stopped {
            return Some(format!(
                "stopped after 3 consecutive tasks could not reach {url}; {} tasks could not be \
                 read or recorded, and the ones after them were not tried; run match feedback \
                 again. Last error: {last}",
                self.failed,
            ));
        }
        if self.budget_spent {
            return Some(format!(
                "stopped after the run's writes took {} s; {} tasks could not be read or \
                 recorded, and the ones after them were not tried; run match feedback again \
                 once researcher-serve answers. Last error: {last}",
                FEEDBACK_BUDGET.as_secs(),
                self.failed,
            ));
        }
        if self.failed > 0 {
            return Some(format!(
                "{} tasks could not be read from {url} or recorded; run match feedback again. \
                 Last error: {last}",
                self.failed,
            ));
        }
        None
    }
}

/// `match feedback`'s writes, and the time they may take over the run.
struct FeedbackWrites<'a> {
    client: write::Client,
    db: &'a Db,
    budget: Duration,
    spent: Duration,
}

impl FeedbackWrites<'_> {
    fn spent(&self) -> bool {
        self.spent >= self.budget
    }

    /// Record one answer, with the retry rule bounded by what is left of
    /// the budget, and count the time it took against it.
    fn record(&mut self, args: &FeedbackRecordArgs) -> Result<()> {
        if self.spent() {
            bail!(
                "the run's writes have taken their {} ms",
                self.budget.as_millis()
            );
        }
        let retry = self.client.retry_for(self.budget - self.spent);
        let db = self.db;
        let started = Instant::now();
        let got = self.client.write_or_conflict(
            "feedback.record",
            args,
            retry,
            || feedback_record(&db.conn, args),
            |r| Inserted::from_result(&r),
            |e| Ok(Inserted::Conflict(e)),
        );
        self.spent += started.elapsed();
        match got.context("writing the task's feedback row")? {
            Inserted::New | Inserted::Same => Ok(()),
            Inserted::Conflict(e) => bail!("writing the task's feedback row: {e}"),
        }
    }

    /// Replace a task's recorded answer with its revision, under the same
    /// budget as [`FeedbackWrites::record`].
    fn revise(&mut self, args: &FeedbackReviseArgs) -> Result<()> {
        if self.spent() {
            bail!(
                "the run's writes have taken their {} ms",
                self.budget.as_millis()
            );
        }
        let retry = self.client.retry_for(self.budget - self.spent);
        let db = self.db;
        let started = Instant::now();
        let got = self.client.write(
            "feedback.revise",
            args,
            retry,
            || Ok(feedback_revise(&db.conn, args).map(drop)?),
            |_| Ok(()),
        );
        self.spent += started.elapsed();
        got.context("revising the task's feedback row")?;
        Ok(())
    }
}

/// Read every posted task that has no answer recorded under its ref, and
/// record the answer of each one that has been answered (accepted, declined,
/// or closed under the old label/completion rules). An answer from
/// the web form does not stop the task's answer being read: the check is by
/// task ref, not by pair. A task autobahn reports `not found` in a project
/// the actor can see (absent from it, for example after autobahn's database
/// was restored) is recorded as no answer with source `missing`, at `now`,
/// so it is not read again. One whose project cannot be read either is
/// counted as failed and read again next run.
///
/// Three consecutive tasks that each fail with [`CallError::Unreachable`]
/// end the run ([`FeedbackReport::stopped`]). A task that is read, or
/// recorded as missing, resets the count; any other failure leaves it as it
/// is. A task whose `feedback` insert fails is skipped and counted as failed
/// ([`FeedbackReport::failed`]), and the run goes on.
///
/// The answers are written to `writes`. Every write, its attempts and the
/// waits between them, counts against `budget`; once it is spent the run
/// stops before the next task ([`FeedbackReport::budget_spent`]), so a
/// `serve` that never answers costs one budget, not one per task.
pub fn run_feedback(
    db: &mut Db,
    client: &mut Client,
    now: DateTime<Utc>,
    writes: Target,
    budget: Duration,
) -> Result<FeedbackReport> {
    let pending: Vec<(String, String, String)> = {
        let mut stmt = db.conn.prepare(
            "SELECT x.paper_id, x.profile, x.task_ref FROM posted x
             WHERE x.task_ref IS NOT NULL
               AND NOT EXISTS (SELECT 1 FROM feedback f WHERE f.task_ref = x.task_ref)
             ORDER BY x.posted_at, x.paper_id, x.profile",
        )?;
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?
    };
    let mut r = FeedbackReport::default();
    let mut projects = Projects::default();
    let mut unreachable = 0;
    let mut w = FeedbackWrites {
        client: write::Client::new(writes),
        db,
        budget,
        spent: Duration::ZERO,
    };
    for (paper_id, profile, task_ref) in pending {
        if w.spent() {
            tracing::warn!(
                "stopping: the run's writes have taken {} ms of their {} ms",
                w.spent.as_millis(),
                w.budget.as_millis()
            );
            r.budget_spent = true;
            break;
        }
        // Ok(None): the task is absent from a project the actor can see.
        let got = match client.call("get_task", json!({"task": task_ref})) {
            Err(e) if is_not_found(&e) => projects.visible(client, &task_ref).map(|()| None),
            Err(e) => Err(e),
            Ok(v) => answer(&v)
                .with_context(|| format!("get_task {task_ref}"))
                .map(Some)
                .map_err(CallError::from),
        };
        let found = match got {
            Ok(found) => found,
            Err(e) => {
                if read_failed(&mut r, &mut unreachable, &format!("reading {task_ref}"), &e) {
                    break;
                }
                continue;
            }
        };
        let Some(a) = found else {
            tracing::warn!("{task_ref} not found; recording no answer for {paper_id} {profile}");
            let a = Answer {
                source: MISSING_SOURCE.into(),
                answer: "none",
                reason: None,
                answered_at: rfc3339(now),
            };
            match w.record(&record_args(&paper_id, &profile, &task_ref, &a)) {
                Ok(()) => {
                    unreachable = 0;
                    r.missing += 1;
                }
                Err(e) => feedback_write_failed(&mut r, &task_ref, &e),
            }
            continue;
        };
        r.read += 1;
        let Some(a) = a else {
            unreachable = 0;
            r.open += 1;
            continue;
        };
        if let Err(e) = w.record(&record_args(&paper_id, &profile, &task_ref, &a)) {
            feedback_write_failed(&mut r, &task_ref, &e);
            continue;
        }
        unreachable = 0;
        match a.answer {
            "relevant" => r.relevant += 1,
            "not-relevant" => r.not_relevant += 1,
            _ => r.none += 1,
        }
    }
    if !r.stopped && !r.budget_spent {
        read_revisions(client, &mut w, &mut r, &mut unreachable)?;
    }
    r.writes = w.client.counts();
    Ok(r)
}

/// Count a failed read or search in `r`, and whether it ends the run: after
/// [`MAX_CONSECUTIVE_UNREACHABLE`] in a row that did not reach autobahn.
fn read_failed(r: &mut FeedbackReport, unreachable: &mut usize, what: &str, e: &CallError) -> bool {
    tracing::warn!("{what}: {e:#}");
    r.failed += 1;
    r.last_error = Some(format!("{e:#}"));
    if matches!(e, CallError::Unreachable(_)) {
        *unreachable += 1;
        if *unreachable >= MAX_CONSECUTIVE_UNREACHABLE {
            tracing::warn!("stopping: autobahn was unreachable for {unreachable} calls in a row");
            r.stopped = true;
            return true;
        }
    }
    false
}

/// Read the revised flags among the tasks whose answer is recorded, and
/// record each revision ([`revision`]) that changes the recorded answer.
///
/// In each project with such a task, `search_tasks` lists the tasks labelled
/// [`REVISED_LABEL`], done and canceled included, as full tasks (a brief has
/// no `updated_at`), in pages. A task whose `updated_at` is at or before its
/// recorded answer's time has not changed since (a label edit moves
/// `updated_at` to its own time or later), and is not read. Each other one is
/// read with `get_task` under its recorded ref, and when [`answer`] gives a
/// verdict whose answer, reason, source or time differs from the row, the
/// row is replaced (`feedback.revise`). The answer before it stays in the
/// task's history; the row keeps only the newest. A revised task changed
/// again after its revision (completed, say) is read on every run.
///
/// Rows keep the ref they were recorded under. When the search's tasks are
/// in another project than the key searched, the project was renamed or
/// merged ([`current_refs`]).
///
/// A web answer (`client` set), and a task recorded [`MISSING_SOURCE`], is
/// not revised. A linked pair (`posted.kind` = `link:<profile>`) has no row
/// of its own, so a revision of its holder's task changes the holder's row
/// only. A search or read that fails is counted in
/// [`FeedbackReport::failed`] and tried next run, under the same stop rules
/// as the unanswered tasks.
fn read_revisions(
    client: &mut Client,
    w: &mut FeedbackWrites,
    r: &mut FeedbackReport,
    unreachable: &mut usize,
) -> Result<()> {
    let recorded: BTreeMap<String, (String, String, Option<String>, String)> = {
        let mut stmt = w.db.conn.prepare(
            "SELECT task_ref, source, answer, reason, answered_at FROM feedback
             WHERE task_ref IS NOT NULL AND client IS NULL AND source <> ?1",
        )?;
        stmt.query_map(params![MISSING_SOURCE], |r| {
            Ok((r.get(0)?, (r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
        })?
        .collect::<rusqlite::Result<_>>()?
    };
    let projects: BTreeSet<&str> = recorded.keys().map(|t| project_of(t)).collect();
    for project in projects {
        let mut hits = Vec::new();
        let mut cursor = String::new();
        let searched = loop {
            let page = match client.call(
                "search_tasks",
                json!({
                    "project": project,
                    "label": REVISED_LABEL,
                    "open_only": false,
                    "detail": "full",
                    "limit": 500,
                    "cursor": cursor,
                }),
            ) {
                Ok(page) => page,
                Err(e) => break Err(e),
            };
            let Some(items) = page.get("items").and_then(Value::as_array) else {
                break Err(CallError::from(anyhow!(
                    "search_tasks returned no items: {page}"
                )));
            };
            hits.extend(items.iter().filter_map(RevisedHit::new));
            match page.get("next_cursor").and_then(Value::as_str) {
                Some(next) if !next.is_empty() => cursor = next.to_string(),
                _ => break Ok(()),
            }
        };
        if let Err(e) = searched {
            let what = format!("searching {project} for revised flags");
            if read_failed(r, unreachable, &what, &e) {
                return Ok(());
            }
            continue;
        }
        let ours: Vec<&str> = recorded
            .keys()
            .filter(|t| project_of(t) == project)
            .map(String::as_str)
            .collect();
        let Some(current) = current_refs(client, project, &ours, &hits, r, unreachable)? else {
            return Ok(());
        };
        let mut due = Vec::new();
        for hit in &hits {
            let Some(task_ref) = current.get(&hit.task_ref) else {
                continue;
            };
            let (_, _, _, answered_at) = &recorded[*task_ref];
            let unchanged = matches!(
                (hit.updated_at, time(Some(answered_at.clone()))),
                (Some(u), Some(a)) if u <= a
            );
            if !unchanged {
                if hit.verdicts != 1 {
                    tracing::warn!(
                        "{}: labelled {REVISED_LABEL} but not with exactly one of relevant \
                         and not-relevant; its recorded answer is kept",
                        hit.task_ref
                    );
                }
                due.push((task_ref.to_string(), hit.task_ref.as_str()));
            }
        }
        for (task_ref, hit_ref) in due {
            if w.spent() {
                r.budget_spent = true;
                return Ok(());
            }
            let got = client
                .call("get_task", json!({"task": task_ref}))
                .and_then(|v| {
                    let now = v.pointer("/task/ref").and_then(Value::as_str);
                    let a = answer(&v)
                        .with_context(|| format!("get_task {task_ref}"))
                        .map_err(CallError::from)?;
                    Ok((now == Some(hit_ref), a))
                });
            let (same, a) = match got {
                Ok(got) => got,
                Err(e) => {
                    if read_failed(r, unreachable, &format!("reading {task_ref}"), &e) {
                        return Ok(());
                    }
                    continue;
                }
            };
            *unreachable = 0;
            if !same {
                // A merge taken for a rename: the hit is another task, and a
                // revision of this one may be missed.
                tracing::warn!(
                    "{task_ref}: read for the revised task {hit_ref}, but it is another task; \
                     its project's refs were not matched"
                );
                continue;
            }
            let (source, answer, reason, answered_at) = &recorded[&task_ref];
            // A task made proposed again, or read without a verdict, keeps
            // the answer recorded.
            let Some(a) = a.filter(|a| a.answer != "none") else {
                continue;
            };
            if (&a.source, a.answer, &a.reason, &a.answered_at)
                == (source, answer.as_str(), reason, answered_at)
            {
                continue;
            }
            let args = FeedbackReviseArgs {
                task_ref: task_ref.clone(),
                source: a.source.clone(),
                answer: a.answer.to_string(),
                reason: a.reason.clone(),
                answered_at: a.answered_at.clone(),
            };
            if let Err(e) = w.revise(&args) {
                feedback_write_failed(r, &task_ref, &e);
                continue;
            }
            tracing::info!("{task_ref}: answer revised from {answer} to {}", a.answer);
            r.revised += 1;
        }
    }
    Ok(())
}

/// A task of a `search_tasks` page for [`REVISED_LABEL`].
struct RevisedHit {
    task_ref: String,
    /// The key of the project the task is in now.
    project: String,
    updated_at: Option<DateTime<Utc>>,
    /// How many of `relevant` and `not-relevant` its labels carry.
    verdicts: usize,
}

impl RevisedHit {
    fn new(t: &Value) -> Option<RevisedHit> {
        let task_ref = t.get("ref").and_then(Value::as_str)?.to_string();
        let project = t
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or(project_of(&task_ref))
            .to_string();
        let verdicts = t.get("labels").and_then(Value::as_array).map_or(0, |l| {
            l.iter()
                .filter(|l| matches!(l.as_str(), Some("relevant" | "not-relevant")))
                .count()
        });
        Some(RevisedHit {
            updated_at: time(t.get("updated_at").and_then(Value::as_str).map(Into::into)),
            task_ref,
            project,
            verdicts,
        })
    }
}

/// The recorded refs `ours` of the project searched under `key`, by the ref
/// each has now: a map from a hit's ref to the recorded ref it stands for.
/// Returns None when the run is to stop.
///
/// While every hit is in `key`, a ref is its own. A hit in another project
/// means `key` is now a former key of it. autobahn still resolves the
/// recorded refs, so one of them is read to tell how. If it comes back with
/// its number under the new key, the project was renamed and every ref keeps
/// its number. Otherwise `key` was merged into that project and its tasks
/// were numbered again, so each recorded ref is read for its current ref:
/// one `get_task` per recorded answer of a merged project, each run. A ref
/// that cannot be read is left out, counted as failed and tried next run.
fn current_refs<'a>(
    client: &mut Client,
    key: &str,
    ours: &[&'a str],
    hits: &[RevisedHit],
    r: &mut FeedbackReport,
    unreachable: &mut usize,
) -> Result<Option<BTreeMap<String, &'a str>>> {
    let Some(moved) = hits.iter().find(|h| h.project != key) else {
        return Ok(Some(ours.iter().map(|t| (t.to_string(), *t)).collect()));
    };
    let to = moved.project.clone();
    let renamed = |t: &str| format!("{to}-{}", t.rsplit_once('-').map_or("", |(_, n)| n));
    let mut current = BTreeMap::new();
    let mut merged = false;
    for (i, &t) in ours.iter().enumerate() {
        if i > 0 && !merged {
            current.insert(renamed(t), t);
            continue;
        }
        let now = client.call("get_task", json!({"task": t})).and_then(|v| {
            v.get("task")
                .and_then(|t| t.get("ref"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .ok_or_else(|| CallError::from(anyhow!("get_task {t} returned no ref: {v}")))
        });
        match now {
            Ok(now) => {
                *unreachable = 0;
                merged = merged || now != renamed(t);
                current.insert(now, t);
            }
            Err(e) => {
                if read_failed(
                    r,
                    unreachable,
                    &format!("reading {t} for its current ref"),
                    &e,
                ) {
                    return Ok(None);
                }
                // The first ref tells nothing: read each one.
                merged = true;
            }
        }
    }
    Ok(Some(current))
}

/// Count a task whose `feedback` insert failed as failed. It has no row, so
/// the next run reads it again. The failure does not change the count of
/// consecutive unreachable tasks: autobahn answered.
fn feedback_write_failed(r: &mut FeedbackReport, task_ref: &str, e: &anyhow::Error) {
    tracing::warn!("recording the answer of {task_ref}: {e:#}");
    r.failed += 1;
    r.last_error = Some(format!("{e:#}"));
}

/// The `feedback.source` of a task absent from a project the actor can see.
pub const MISSING_SOURCE: &str = "missing";

fn record_args(paper_id: &str, profile: &str, task_ref: &str, a: &Answer) -> FeedbackRecordArgs {
    FeedbackRecordArgs {
        paper_id: paper_id.to_string(),
        profile: profile.to_string(),
        source: a.source.clone(),
        answer: a.answer.to_string(),
        reason: a.reason.clone(),
        task_ref: Some(task_ref.to_string()),
        answered_at: a.answered_at.clone(),
    }
}

/// The `posted` row of a pair: its task ref (None if NULL), if there is a
/// row.
pub fn posted_task(db: &Db, paper_id: &str, profile: &str) -> Result<Option<Option<String>>> {
    Ok(db
        .conn
        .query_row(
            "SELECT task_ref FROM posted WHERE paper_id = ?1 AND profile = ?2",
            params![paper_id, profile],
            |r| r.get(0),
        )
        .optional()?)
}

/// The pairs the leads answered, as hand labels for `match eval`: one per
/// `(paper_id, profile)` pair in `feedback`, from that pair's latest answer
/// that is not `none`.
///
/// `none` is what [`run_feedback`] records for a task that answered nothing
/// (a canceled task, a task with neither label or both, a task autobahn has
/// lost), so it is not a retraction: it leaves an earlier answer from another
/// source standing. A pair answered twice is labelled by the later answer; two
/// answers in the same second are labelled by the later row.
///
/// Ordered by profile, then paper id: `match judge --labels` sends the pairs
/// in the order they appear in the file, and consecutive pairs of one profile
/// share that profile's cached system prompt.
pub fn answered_labels(db: &Db) -> Result<Vec<crate::judge::Label>> {
    let mut stmt = db.conn.prepare(
        "SELECT paper_id, profile, answer FROM (
             SELECT paper_id, profile, answer,
                    row_number() OVER (
                        PARTITION BY paper_id, profile
                        ORDER BY answered_at DESC, rowid DESC
                    ) AS newest
             FROM feedback
             WHERE answer <> 'none'
         )
         WHERE newest = 1
         ORDER BY profile, paper_id",
    )?;
    let rows: Vec<(String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (paper_id, profile, answer) in rows {
        // The query excludes `none`; any other value is data this tool never
        // writes, and guessing would put a wrong label in the file.
        let relevant = match answer.as_str() {
            "relevant" => true,
            "not-relevant" => false,
            _ => bail!(
                "the feedback row for {paper_id} {profile} answers {answer:?}, which is not \
                 an answer"
            ),
        };
        out.push(crate::judge::Label {
            paper_id,
            profile,
            relevant,
        });
    }
    Ok(out)
}

/// A stored RFC 3339 time; None if the column is NULL or does not parse.
fn time(s: Option<String>) -> Option<DateTime<Utc>> {
    Some(DateTime::parse_from_rfc3339(&s?).ok()?.to_utc())
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// A write is tried again while the database is locked, until the time
    /// is up; any other error is returned at once.
    #[test]
    fn a_busy_write_is_retried_until_the_time_is_up() {
        let failure = |code| rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(code), None);
        let mut tries = 0;
        let r = retry_busy(Duration::from_secs(60), || {
            tries += 1;
            if tries < 3 {
                Err(failure(rusqlite::ffi::SQLITE_BUSY))
            } else {
                Ok(tries)
            }
        });
        assert_eq!(r.unwrap(), 3);

        let mut tries = 0;
        let r = retry_busy(REF_RETRY_WAIT / 2, || -> rusqlite::Result<()> {
            tries += 1;
            assert!(tries < 100, "still retrying");
            Err(failure(rusqlite::ffi::SQLITE_BUSY))
        });
        r.unwrap_err();
        assert_eq!(tries, 2);

        let mut tries = 0;
        let r = retry_busy(Duration::from_secs(60), || -> rusqlite::Result<()> {
            tries += 1;
            assert!(tries < 100, "still retrying");
            Err(failure(rusqlite::ffi::SQLITE_FULL))
        });
        r.unwrap_err();
        assert_eq!(tries, 1);
    }

    /// The tool result in a captured response.
    fn fixture(name: &str) -> Value {
        let p = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/autobahn")
            .join(name);
        let body = std::fs::read_to_string(p).unwrap();
        let m = crate::autobahn::sse_messages(&body).unwrap().remove(0);
        m["result"]["structuredContent"].clone()
    }

    #[test]
    fn an_open_task_has_no_answer() {
        assert_eq!(answer(&fixture("get_task_ready.sse")).unwrap(), None);
        // A backlog flag (trusted actor, not proposed).
        let mut v = fixture("get_task_ready.sse");
        v["task"]["state"] = json!("backlog");
        assert_eq!(answer(&v).unwrap(), None);
        // A held actor's task: proposed, in backlog.
        v["task"]["proposed"] = json!(true);
        assert_eq!(answer(&v).unwrap(), None);
        // Completed to review is not an answer yet.
        let mut v = fixture("get_task_done_relevant.sse");
        v["task"]["state"] = json!("review");
        assert_eq!(answer(&v).unwrap(), None);
    }

    #[test]
    fn a_done_task_is_answered_by_its_labels() {
        let v = fixture("get_task_done_relevant.sse");
        assert_eq!(
            answer(&v).unwrap(),
            Some(Answer {
                source: "alice/agent".into(),
                answer: "relevant",
                reason: Some(
                    "Fixture capture: bears on the fetch problem through its paging scheme (test answer)."
                        .into()
                ),
                answered_at: "2026-12-15T01:05:11Z".into(),
            })
        );
        for (labels, want) in [
            (json!(["not-relevant", "research-flag"]), "not-relevant"),
            (json!(["research-flag"]), "none"),
            (json!([]), "none"),
            (json!(["not-relevant", "relevant"]), "none"),
        ] {
            let mut v = fixture("get_task_done_relevant.sse");
            v["task"]["labels"] = labels.clone();
            assert_eq!(answer(&v).unwrap().unwrap().answer, want, "{labels}");
        }
    }

    #[test]
    fn a_canceled_task_is_no_answer() {
        let a = answer(&fixture("get_task_canceled.sse")).unwrap().unwrap();
        assert_eq!(a.answer, "none");
        assert_eq!(a.reason, None);
        assert_eq!(a.source, "alice/agent");
        assert_eq!(a.answered_at, "2026-12-15T01:05:11Z");
    }

    /// A task in `state` (proposed or not) with events given as
    /// (kind, actor, data), at one second apart in order.
    fn view(state: &str, proposed: bool, events: &[(&str, &str, Value)]) -> Value {
        let history: Vec<Value> = events
            .iter()
            .enumerate()
            .map(|(i, (kind, actor, data))| {
                json!({"id": i + 1, "at": format!("2026-12-15T02:00:{i:02}Z"),
                       "actor": actor, "kind": kind, "data": data})
            })
            .collect();
        json!({"task": {"ref": "NET-1", "state": state, "proposed": proposed,
                        "labels": ["research-flag"], "updated_at": "2026-12-15T03:00:00Z"},
               "history": history})
    }

    fn note(text: &str) -> Value {
        json!({"note": text})
    }

    fn accepted() -> Value {
        json!({"proposed_by": "finder", "state": {"from": "backlog", "to": "backlog"}})
    }

    fn declined() -> Value {
        json!({"state": {"from": "backlog", "to": "canceled"}, "declined": true})
    }

    fn relabelled() -> Value {
        json!({"labels": {"from": ["research-flag"], "to": ["judged-relevant", "research-flag"]}})
    }

    #[test]
    fn an_accept_is_relevant_with_the_note_before_it() {
        let v = view(
            "backlog",
            false,
            &[
                ("task_created", "finder", json!({})),
                ("progress", "lead", note("Bears on paging.")),
                ("task_accepted", "lead", accepted()),
            ],
        );
        assert_eq!(
            answer(&v).unwrap(),
            Some(Answer {
                source: "lead".into(),
                answer: "relevant",
                reason: Some("Bears on paging.".into()),
                answered_at: "2026-12-15T02:00:02Z".into(),
            })
        );
    }

    #[test]
    fn a_decline_is_not_relevant_with_or_without_the_label() {
        for labels in [
            json!(["research-flag"]),
            json!(["not-relevant", "research-flag"]),
        ] {
            let mut v = view(
                "canceled",
                true,
                &[
                    ("progress", "lead", note("Acts at the scheduler.")),
                    ("task_updated", "lead", declined()),
                ],
            );
            v["task"]["labels"] = labels;
            let a = answer(&v).unwrap().unwrap();
            assert_eq!(a.answer, "not-relevant");
            assert_eq!(a.source, "lead");
            assert_eq!(a.reason.as_deref(), Some("Acts at the scheduler."));
            assert_eq!(a.answered_at, "2026-12-15T02:00:01Z");
        }
    }

    #[test]
    fn an_open_proposed_task_waits_even_after_an_accept() {
        let waiting = view("backlog", true, &[("task_created", "finder", json!({}))]);
        assert_eq!(answer(&waiting).unwrap(), None);
        // An accept, then a label edit by the held actor re-proposed it.
        let v = view(
            "backlog",
            true,
            &[
                ("task_accepted", "lead", accepted()),
                ("task_updated", "finder", relabelled()),
            ],
        );
        assert_eq!(answer(&v).unwrap(), None);
        // The same history, before the edit: an answer.
        let v = view("backlog", false, &[("task_accepted", "lead", accepted())]);
        assert_eq!(answer(&v).unwrap().unwrap().answer, "relevant");
    }

    #[test]
    fn the_newest_of_a_decline_and_an_accept_is_the_answer() {
        let decline = ("task_updated", "lead", declined());
        let accept = ("task_accepted", "lead", accepted());
        let v = view("backlog", false, &[decline.clone(), accept.clone()]);
        assert_eq!(answer(&v).unwrap().unwrap().answer, "relevant");
        let v = view("canceled", true, &[accept, decline]);
        assert_eq!(answer(&v).unwrap().unwrap().answer, "not-relevant");
    }

    /// The labels change of a revision from `from` to `to`.
    fn relabel(from: &[&str], to: &[&str]) -> Value {
        json!({"labels": {"from": from, "to": to}})
    }

    #[test]
    fn a_revision_after_a_decline_is_relevant_with_its_own_note() {
        let v = view(
            "canceled",
            true,
            &[
                ("progress", "lead", note("Acts at the scheduler.")),
                ("task_updated", "lead", declined()),
                (
                    "progress",
                    "owner",
                    note("The full reading shows it bears on paging."),
                ),
                (
                    "task_updated",
                    "owner",
                    relabel(
                        &["not-relevant", "research-flag"],
                        &["relevant", "research-flag", REVISED_LABEL],
                    ),
                ),
            ],
        );
        let a = answer(&v).unwrap().unwrap();
        assert_eq!(a.answer, "relevant");
        assert_eq!(a.source, "owner");
        assert_eq!(
            a.reason.as_deref(),
            Some("The full reading shows it bears on paging.")
        );
        assert_eq!(a.answered_at, "2026-12-15T02:00:03Z");
    }

    #[test]
    fn a_revision_that_also_cancels_again_is_its_label_verdict() {
        // A declined flag stays proposed, so an edit that passes `state:
        // "canceled"` with the labels is marked `declined` again.
        let mut edit = relabel(
            &["not-relevant", "research-flag"],
            &["relevant", "research-flag", REVISED_LABEL],
        );
        edit["declined"] = json!(true);
        let v = view(
            "canceled",
            true,
            &[
                ("progress", "lead", note("Acts at the scheduler.")),
                ("task_updated", "lead", declined()),
                ("progress", "owner", note("It bears on paging.")),
                ("task_updated", "owner", edit),
            ],
        );
        let a = answer(&v).unwrap().unwrap();
        assert_eq!((a.answer, a.source.as_str()), ("relevant", "owner"));
        assert_eq!(a.reason.as_deref(), Some("It bears on paging."));
        assert_eq!(a.answered_at, "2026-12-15T02:00:03Z");
    }

    #[test]
    fn a_revision_after_an_accept_is_not_relevant() {
        let v = view(
            "done",
            false,
            &[
                ("task_accepted", "lead", accepted()),
                (
                    "progress",
                    "lead",
                    note("Its cache needs a GPU the project lacks."),
                ),
                (
                    "task_updated",
                    "lead",
                    relabel(
                        &["research-flag"],
                        &["not-relevant", "research-flag", REVISED_LABEL],
                    ),
                ),
            ],
        );
        let a = answer(&v).unwrap().unwrap();
        assert_eq!(a.answer, "not-relevant");
        assert_eq!(
            a.reason.as_deref(),
            Some("Its cache needs a GPU the project lacks.")
        );
    }

    #[test]
    fn a_second_revision_flips_back_and_a_later_edit_keeps_it() {
        let events = [
            ("task_accepted", "lead", accepted()),
            (
                "task_updated",
                "lead",
                relabel(
                    &["research-flag"],
                    &["not-relevant", "research-flag", REVISED_LABEL],
                ),
            ),
            (
                "task_updated",
                "owner",
                relabel(
                    &["not-relevant", "research-flag", REVISED_LABEL],
                    &["relevant", "research-flag", REVISED_LABEL],
                ),
            ),
            // Another label, the verdict unchanged: not a revision.
            (
                "task_updated",
                "lead",
                relabel(
                    &["relevant", "research-flag", REVISED_LABEL],
                    &["perf", "relevant", "research-flag", REVISED_LABEL],
                ),
            ),
        ];
        let a = answer(&view("done", false, &events)).unwrap().unwrap();
        assert_eq!(a.answer, "relevant");
        assert_eq!(
            (a.source.as_str(), a.answered_at.as_str()),
            ("owner", "2026-12-15T02:00:02Z")
        );
    }

    #[test]
    fn a_label_edit_that_is_not_a_revision_leaves_the_answer() {
        let decline = ("task_updated", "lead", declined());
        for edit in [
            // No revised label.
            relabel(&["not-relevant"], &["relevant"]),
            // Both verdicts.
            relabel(
                &["not-relevant"],
                &["not-relevant", "relevant", REVISED_LABEL],
            ),
            // Neither.
            relabel(&["not-relevant"], &[REVISED_LABEL]),
        ] {
            let v = view(
                "canceled",
                true,
                &[decline.clone(), ("task_updated", "lead", edit)],
            );
            assert_eq!(answer(&v).unwrap().unwrap().answer, "not-relevant");
        }
        // A held actor's edit makes the task proposed again; the flag waits.
        let mut edit = relabel(&["research-flag"], &["not-relevant", REVISED_LABEL]);
        edit["reproposed"] = json!(true);
        let events = [
            ("task_accepted", "lead", accepted()),
            ("task_updated", "finder", edit),
        ];
        assert_eq!(answer(&view("backlog", true, &events)).unwrap(), None);
        // Closed, the reproposed edit is still not a revision.
        let a = answer(&view("done", true, &events)).unwrap().unwrap();
        assert_eq!(a.answer, "relevant");
    }

    #[test]
    fn a_revision_of_a_flag_answered_by_label_and_completion_is_read() {
        let mut v = fixture("get_task_done_relevant.sse");
        v["history"].as_array_mut().unwrap().push(json!({
            "id": 99, "at": "2026-12-20T00:00:00Z", "actor": "owner",
            "kind": "task_updated",
            "data": relabel(&["relevant"], &["not-relevant", REVISED_LABEL]),
        }));
        let a = answer(&v).unwrap().unwrap();
        assert_eq!((a.answer, a.source.as_str()), ("not-relevant", "owner"));
        assert_eq!(a.answered_at, "2026-12-20T00:00:00Z");
    }

    #[test]
    fn the_reason_is_the_newest_note_by_the_answerer_at_or_before_the_answer() {
        let v = view(
            "backlog",
            false,
            &[
                ("progress", "lead", note("First thought.")),
                ("progress", "lead", note("Second thought.")),
                ("progress", "other", note("Someone else.")),
                ("task_accepted", "lead", accepted()),
                ("progress", "lead", note("Afterwards.")),
            ],
        );
        assert_eq!(
            answer(&v).unwrap().unwrap().reason.as_deref(),
            Some("Second thought.")
        );
        // No note by the answerer: no reason.
        let v = view(
            "backlog",
            false,
            &[
                ("progress", "other", note("Someone else.")),
                ("task_accepted", "lead", accepted()),
                ("progress", "lead", note("Afterwards.")),
            ],
        );
        assert_eq!(answer(&v).unwrap().unwrap().reason, None);
    }

    /// The note `match post` adds when a second profile links to a task is
    /// the posting actor's, so it is not the reason of a lead's accept or
    /// decline, even when it is the newest note before it.
    #[test]
    fn a_link_note_is_not_the_reason_of_an_answer() {
        for (event, data, want) in [
            ("task_accepted", accepted(), "relevant"),
            ("task_updated", declined(), "not-relevant"),
        ] {
            let v = view(
                "backlog",
                false,
                &[
                    ("progress", "lead", note("Bears on paging.")),
                    ("progress", "researcher", note(&link_note("gpukern"))),
                    (event, "lead", data),
                ],
            );
            let a = answer(&v).unwrap().unwrap();
            assert_eq!(
                (a.answer, a.reason.as_deref(), a.source.as_str()),
                (want, Some("Bears on paging."), "lead")
            );
        }
        // A task with only the note is still waiting.
        let v = view(
            "backlog",
            false,
            &[("progress", "researcher", note(&link_note("gpukern")))],
        );
        assert_eq!(answer(&v).unwrap(), None);
    }

    #[test]
    fn an_answer_by_label_and_completion_is_read_as_before_when_there_is_no_accept() {
        // The captured done and canceled tasks have neither event.
        let a = answer(&fixture("get_task_done_relevant.sse"))
            .unwrap()
            .unwrap();
        assert_eq!((a.answer, a.source.as_str()), ("relevant", "alice/agent"));
        let a = answer(&fixture("get_task_canceled.sse")).unwrap().unwrap();
        assert_eq!(a.answer, "none");
        // A done task with an unrelated event still goes by its labels.
        let mut v = view(
            "done",
            false,
            &[
                ("task_updated", "lead", relabelled()),
                (
                    "task_completed",
                    "lead",
                    json!({"state": "done", "summary": "Done."}),
                ),
            ],
        );
        v["task"]["labels"] = json!(["not-relevant", "research-flag"]);
        let a = answer(&v).unwrap().unwrap();
        assert_eq!(a.answer, "not-relevant");
        assert_eq!(a.reason.as_deref(), Some("Done."));
    }

    #[test]
    fn the_flag_body_says_to_accept_or_decline() {
        let b = task_body("2612.00001", "A paper", "An abstract.", "NET", None);
        let how = b.split("## How to answer\n\n").nth(1).unwrap();
        assert_eq!(
            how,
            "- Relevant: add a one-sentence progress note saying which problem the paper bears on and how, then accept the task.\n\
             - Not relevant: add a one-sentence progress note saying why not (for example, \"acts at the cluster scheduler, which NET does not control\"), then decline the task (set its state to canceled).\n"
        );
        assert!(!b.contains("label"));
        assert_eq!(
            ACCEPTANCE,
            "Accepted if relevant or declined if not, after a one-sentence progress note."
        );
    }

    /// The line under a flag body's `## Question` heading.
    fn asks(body: &str) -> &str {
        body.split("## Question\n\n")
            .nth(1)
            .unwrap()
            .lines()
            .next()
            .unwrap()
    }

    /// The question asks about the project alone when the project has one
    /// profile, and about that profile when it has several, so a lead is
    /// asked about one profile's problems and not the whole project. Red with
    /// `PostPlan::names_profile` returning None always, or with the question
    /// not naming the profile.
    #[test]
    fn a_shared_project_is_named_in_the_question() {
        let plan = PostPlan {
            post_from: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            projects: BTreeMap::from([
                ("paging".to_string(), "NET".to_string()),
                ("researcher".to_string(), "NET".to_string()),
            ]),
            prompts: BTreeMap::new(),
            model: "m".to_string(),
            skip_old: false,
            dry_run: false,
            writes: Target::Direct,
            deadline: None,
            ref_retry_for: REF_RETRY_FOR,
        };
        assert_eq!(
            plan.names_profile("paging", "NET"),
            Some("paging"),
            "two profiles post to NET"
        );
        assert_eq!(
            asks(&task_body(
                "2612.00001",
                "A paper",
                "An abstract.",
                "NET",
                plan.names_profile("paging", "NET")
            )),
            "Is this paper relevant to NET (profile `paging`), and if so, to which of its problems?"
        );
        assert_eq!(
            task_title("A paper", Some("paging")),
            "research: [paging] A paper"
        );

        // One profile per project: the question and the title name the
        // project alone.
        let alone = PostPlan {
            projects: BTreeMap::from([
                ("paging".to_string(), "NET".to_string()),
                ("scheduler".to_string(), "SCHED".to_string()),
            ]),
            ..plan
        };
        assert_eq!(alone.names_profile("paging", "NET"), None);
        assert_eq!(
            asks(&task_body(
                "2612.00001",
                "A paper",
                "An abstract.",
                "NET",
                alone.names_profile("paging", "NET")
            )),
            "Is this paper relevant to NET, and if so, to which of its problems?"
        );
        assert_eq!(
            task_title("A paper", alone.names_profile("paging", "NET")),
            "research: A paper"
        );
    }

    #[test]
    fn titles_are_cut_to_fit() {
        assert_eq!(
            task_title("A  short\n title", None),
            "research: A short title"
        );
        let t = task_title(&"é".repeat(300), None);
        assert_eq!(t.chars().count(), MAX_TITLE_CHARS);
        assert!(t.ends_with('…'));
        // A named profile is kept when the title is cut to fit.
        let t = task_title(&"é".repeat(300), Some("paging"));
        assert_eq!(t.chars().count(), MAX_TITLE_CHARS);
        assert!(t.starts_with("research: [paging] "));
    }

    /// A `feedback` row for one pair, as `match feedback` writes it.
    fn answered(db: &Db, paper_id: &str, profile: &str, answer: &str, at: &str) {
        db.conn
            .execute(
                "INSERT INTO feedback (paper_id, profile, source, answer, answered_at)
                 VALUES (?1, ?2, 'lead/agent', ?3, ?4)",
                params![paper_id, profile, answer, at],
            )
            .unwrap();
    }

    /// A linked pair's row has no task of its own; a weak flag that turned
    /// strong is a raise candidate on the holder's task, and a holder is
    /// found only in the pair's own project.
    #[test]
    fn a_linked_pair_is_raised_on_its_holders_task() {
        let db = Db::open_in_memory().unwrap();
        let c = &db.conn;
        c.execute(
            "INSERT INTO papers (id, datestamp, submitted, title, abstract, harvested_at)
             VALUES ('p1', '2026-12-10', '2026-12-10T10:00:00Z', 't', 'a', 'x')",
            [],
        )
        .unwrap();
        for (profile, verdict) in [("a", "weak"), ("b", "strong")] {
            c.execute(
                "INSERT INTO judgements (paper_id, profile, model, prompt, verdict, matches,
                                         reason, secs, judged_at)
                 VALUES ('p1', ?1, 'm', 'h', ?2, '[]', 'r', 1, '2026-12-15T00:00:00Z')",
                params![profile, verdict],
            )
            .unwrap();
        }
        c.execute(
            "INSERT INTO posted VALUES ('p1', 'a', 'K-1', 'flag', 'weak', 'h', '2026-12-15T01:00:00Z')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO posted VALUES ('p1', 'b', NULL, 'flag', 'weak', 'h', '2026-12-15T02:00:00Z')",
            [],
        )
        .unwrap();
        let cand = Candidate {
            paper_id: "p1".into(),
            profile: "b".into(),
            verdict: Some("strong".into()),
            title: String::new(),
            abstract_text: String::new(),
            posted_verdict: None,
            posted_at: None,
            judged_at: None,
            action: Action::Create,
        };
        let plan = PostPlan {
            post_from: NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
            projects: BTreeMap::from([("a".into(), "K".into()), ("b".into(), "K".into())]),
            prompts: BTreeMap::from([("a".into(), "h".into()), ("b".into(), "h".into())]),
            model: "m".into(),
            skip_old: false,
            dry_run: false,
            writes: Target::Direct,
            deadline: None,
            ref_retry_for: REF_RETRY_FOR,
        };
        // Only a task in the pair's own project holds it: by its ref's key,
        // or by the holder profile's project in the plan (a renamed key).
        let held = |plan: &PostPlan, project: &str| -> Vec<String> {
            project_holders(&db, plan, project, &cand)
                .unwrap()
                .into_iter()
                .map(|h| h.task_ref)
                .collect()
        };
        assert_eq!(held(&plan, "K"), vec!["K-1".to_string()]);
        assert!(held(&plan, "OTHER").is_empty());
        let renamed = PostPlan {
            projects: BTreeMap::from([("a".into(), "OLD".into()), ("b".into(), "OLD".into())]),
            ..plan
        };
        assert_eq!(held(&renamed, "OLD"), vec!["K-1".to_string()]);
        let plan = PostPlan {
            projects: BTreeMap::from([("a".into(), "K".into()), ("b".into(), "K".into())]),
            ..renamed
        };

        let linked = PostedLinkArgs {
            paper_id: "p1".into(),
            profile: "b".into(),
            link_of: "a".into(),
            verdict: "weak".into(),
            prompt: "h".into(),
            posted_at: "2026-12-15T03:00:00Z".into(),
        };
        assert_eq!(posted_link(c, &linked).unwrap(), 1);
        let kind: String = c
            .query_row("SELECT kind FROM posted WHERE profile = 'b'", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(kind, "link:a");
        // The holder's own weak flag is still weak, so only b's strong flag
        // is a candidate, and it is a raise of K-1.
        let today = NaiveDate::from_ymd_opt(2026, 12, 16).unwrap();
        let got: Vec<(String, String, bool)> = candidates(&db, &plan, today)
            .unwrap()
            .into_iter()
            .map(|c| {
                (
                    c.profile,
                    c.paper_id,
                    matches!(&c.action, Action::Raise(t) if t == "K-1"),
                )
            })
            .collect();
        assert_eq!(got, vec![("b".into(), "p1".into(), true)]);
        // Never a recovery of the link row.
        assert!(null_refs(&db, &plan, today).unwrap().is_empty());
        // An answer on the holder's task ends the raise.
        c.execute(
            "INSERT INTO feedback (paper_id, profile, source, answer, task_ref, answered_at)
             VALUES ('p1', 'a', 'x', 'relevant', 'K-1', '2026-12-16T00:00:00Z')",
            [],
        )
        .unwrap();
        assert!(candidates(&db, &plan, today).unwrap().is_empty());
    }

    /// A pair's label is its latest answer that is not `none`, and a pair is
    /// labelled once. Red with `answered_at DESC` changed to `ASC` (00002
    /// falls back to its first answer), with `WHERE answer <> 'none'` removed
    /// (00003's later `none`, and 00004's `none`, fail `answered_labels`), and
    /// with `ORDER BY profile, paper_id` changed to paper first (00000 moves
    /// ahead of `paging`).
    #[test]
    fn the_latest_answer_that_is_not_none_is_the_label() {
        let db = Db::open_in_memory().unwrap();
        // One answer, and nothing after it.
        answered(
            &db,
            "2612.00001",
            "paging",
            "relevant",
            "2026-12-08T09:00:00Z",
        );
        // The lead changed their mind: the later answer is the label.
        answered(
            &db,
            "2612.00002",
            "paging",
            "relevant",
            "2026-12-08T09:00:00Z",
        );
        answered(&db, "2612.00002", "paging", "none", "2026-12-09T09:00:00Z");
        answered(
            &db,
            "2612.00002",
            "paging",
            "not-relevant",
            "2026-12-10T09:00:00Z",
        );
        // A task that answered nothing after an answer from another source
        // leaves the earlier answer standing.
        answered(
            &db,
            "2612.00003",
            "paging",
            "relevant",
            "2026-12-08T09:00:00Z",
        );
        answered(&db, "2612.00003", "paging", "none", "2026-12-09T09:00:00Z");
        // Answered nothing, and nothing else: no lead has answered this pair.
        answered(&db, "2612.00004", "paging", "none", "2026-12-08T09:00:00Z");
        answered(&db, "2612.00004", "paging", "none", "2026-12-09T09:00:00Z");
        // Earlier paper id on a later profile name: expected last so that
        // ordering by paper first fails the test.
        answered(
            &db,
            "2612.00000",
            "valuecache",
            "not-relevant",
            "2026-12-08T09:00:00Z",
        );
        assert_eq!(
            crate::judge::render_labels(&answered_labels(&db).unwrap()),
            "# <paper id> <profile> <yes|no>\n\
             2612.00001 paging yes\n\
             2612.00002 paging no\n\
             2612.00003 paging yes\n\
             2612.00000 valuecache no\n"
        );
    }

    /// Two answers in the same second are labelled by the later row, so the
    /// file does not depend on the order SQLite happened to return them in.
    /// Red with `rowid DESC` changed to `rowid ASC`.
    #[test]
    fn answers_in_the_same_second_are_labelled_by_the_later_row() {
        let db = Db::open_in_memory().unwrap();
        answered(
            &db,
            "2612.00001",
            "paging",
            "relevant",
            "2026-12-08T09:00:00Z",
        );
        answered(
            &db,
            "2612.00001",
            "paging",
            "not-relevant",
            "2026-12-08T09:00:00Z",
        );
        assert_eq!(
            crate::judge::render_labels(&answered_labels(&db).unwrap()),
            "# <paper id> <profile> <yes|no>\n2612.00001 paging no\n"
        );
    }

    /// An answer that is none of the three this tool writes fails the command
    /// rather than being guessed at.
    #[test]
    fn an_answer_that_is_none_of_the_three_fails_the_labels() {
        let db = Db::open_in_memory().unwrap();
        answered(&db, "2612.00001", "paging", "maybe", "2026-12-08T09:00:00Z");
        let e = format!("{:#}", answered_labels(&db).unwrap_err());
        assert!(
            e.contains("2612.00001 paging") && e.contains("maybe"),
            "{e}"
        );
    }

    #[test]
    fn a_link_matches_only_the_whole_id() {
        let body = "see https://arxiv.org/abs/2612.00012\n";
        assert!(contains_link(body, &arxiv_link("2612.00012")));
        assert!(!contains_link(body, &arxiv_link("2612.0001")));
        assert!(contains_link(
            "https://arxiv.org/abs/2612.0001)",
            &arxiv_link("2612.0001")
        ));
        assert!(!contains_link(
            "https://arxiv.org/abs/2612.0001v2",
            &arxiv_link("2612.0001")
        ));
    }

    /// A `serve` that refuses the task ref `database` for 2 s and then goes
    /// away, with the database locked: the direct path gets what is left of
    /// the one allowance. Red with it given the whole allowance again.
    #[test]
    fn a_task_ref_write_that_turns_direct_keeps_one_allowance() {
        use std::io::{BufRead, BufReader, Write};
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let path = dir.path().join("r.db");
        let db = Db::open(&path).unwrap();
        db.conn.busy_timeout(Duration::from_millis(50)).unwrap();
        let locker = rusqlite::Connection::open(&path).unwrap();
        locker.execute_batch("BEGIN IMMEDIATE").unwrap();

        let socket = dir.path().join("s");
        let l = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let gone = {
            let socket = socket.clone();
            std::thread::spawn(move || {
                let start = Instant::now();
                while start.elapsed() < Duration::from_secs(2) {
                    let (mut c, _) = l.accept().unwrap();
                    let mut line = String::new();
                    BufReader::new(&c).read_line(&mut line).unwrap();
                    assert!(line.contains("posted.set_task_ref"), "{line}");
                    c.write_all(b"{\"ok\":false,\"kind\":\"database\",\"error\":\"busy\"}\n")
                        .unwrap();
                }
                std::fs::remove_file(&socket).unwrap();
                Instant::now()
            })
        };
        let allowance = Duration::from_secs(5);
        let mut w = PostWrites {
            client: write::Client::new(Target::Serve(write::Serve {
                socket,
                retry: Retry {
                    retry_for: Duration::from_secs(60),
                    reply_timeout: Duration::from_secs(20),
                    first_wait: Duration::from_millis(50),
                    max_wait: Duration::from_millis(100),
                },
            })),
            db: &db,
            deadline: None,
            ref_retry_for: allowance,
        };
        let c = Candidate {
            paper_id: "1".into(),
            profile: "a".into(),
            verdict: None,
            title: String::new(),
            abstract_text: String::new(),
            posted_verdict: None,
            posted_at: None,
            judged_at: None,
            action: Action::Create,
        };
        let start = Instant::now();
        let e = w.set_task_ref(&c, "A-1", "weak").unwrap_err();
        let end = Instant::now();
        assert!(format!("{e:#}").contains("no serve listening"), "{e:#}");
        assert!(end - start >= allowance, "{:?}", end - start);
        let direct = end - gone.join().unwrap();
        assert!(direct < allowance, "direct for {direct:?}");
    }
}
