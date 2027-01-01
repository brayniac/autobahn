//! Owner questions (AB-2529): structured questions a lead files on a task
//! for the owner, answered in the web inbox or over MCP.
//!
//! - `ask_owner` creates a question (2-8 options, a recommendation), adds
//!   the `needs-owner` label to the task when it is missing, records
//!   `owner_question_asked` and queues a push notification
//!   (`super::notifications`). The same open question text on the same task
//!   returns the existing question, so a respawned lead does not ask twice.
//!   A question is a `decision` (the default: the owner picks an option) or
//!   an `action` (AB-3986): something only the owner can do, stated in one
//!   plain line of at most [`MAX_ACTION_CHARS`] characters, with the
//!   options defaulting to done ("Done") and wont ("Not doing this") so the
//!   caller leaves options and recommendation out. The web inbox lists an
//!   open action as a "Waiting on you" to-do, not a question card.
//! - `answer_question` is open only to a human actor with access to the
//!   project, so an agent cannot answer its own question. It records
//!   `owner_answered` and removes `needs-owner` when no open question is
//!   left on the task.
//! - `apply_answer` marks an answered question acted on. A question asked
//!   with `applied_by: "client"` may be applied only by a caller presenting
//!   the asking client's id.
//! - `withdraw_question`, by the asker or a human, when it no longer
//!   matters.
//!
//! A question's id is `<task ref>#q<n>`, built from the task's current
//! reference, so it follows a project rename; a former reference still
//! finds it. Design: project doc `design/lead-sessions-in-tmux`, section 6;
//! `docs/design.md`, "Owner questions".

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use sqlx::SqliteConnection;

use super::leads::normalize_client;
use super::notifications::QueuedQuestion;
use super::tasks::find_task;
use super::{EventScope, Service, new_id};
use crate::error::{Error, Result};
use crate::model::{Actor, Task, ts};

/// The label a task with an open owner question carries.
pub const NEEDS_OWNER_LABEL: &str = "needs-owner";
/// The kinds of a question: the owner picks an option, or does something
/// only the owner can do.
pub const KIND_DECISION: &str = "decision";
pub const KIND_ACTION: &str = "action";
/// Longest `action` question, in characters: one plain line saying what the
/// owner does.
pub const MAX_ACTION_CHARS: usize = 200;
/// The answer that picks no option; it needs a note.
pub const OTHER_ANSWER: &str = "other";
/// Fewest and most options a question may have.
pub const MIN_OPTIONS: usize = 2;
pub const MAX_OPTIONS: usize = 8;
/// Longest option id.
pub const MAX_OPTION_ID: usize = 16;
/// Longest texts accepted, in characters.
const MAX_QUESTION_CHARS: usize = 8_000;
const MAX_CONTEXT_CHARS: usize = 32_000;
const MAX_LABEL_CHARS: usize = 200;
const MAX_DETAIL_CHARS: usize = 4_000;
const MAX_NOTE_CHARS: usize = 8_000;
const MAX_SESSION_CHARS: usize = 128;

/// One choice of a question.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct QuestionOption {
    /// 1-16 characters of a-z, 0-9 or '-', unique in the question; not
    /// "other".
    pub id: String,
    /// One line, shown as the choice.
    pub label: String,
    /// Markdown, optional: what choosing it means.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// An `ask_owner` call, after the task.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct NewQuestion {
    /// "decision" (default): the owner picks an option. "action": something
    /// only the owner can do; question is then one plain line (no markdown,
    /// at most 200 characters) saying what, options and recommendation are
    /// left out (they default to done "Done" / wont "Not doing this",
    /// recommending done), and steps go in context.
    #[serde(default)]
    pub kind: Option<String>,
    /// The question, markdown: one paragraph to a few. For kind "action":
    /// one plain line saying what the owner does.
    pub question: String,
    /// Markdown, optional: what you saw and why you ask.
    #[serde(default)]
    pub context: Option<String>,
    /// 2 to 8 choices. Leave out for kind "action".
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    /// The id of the option you recommend. Leave out for kind "action".
    #[serde(default)]
    pub recommendation: String,
    /// Whether the owner may answer "other" with a note. Default true.
    #[serde(default)]
    pub allow_other: Option<bool>,
    /// "client" when the asking autobahn-client applies the answer itself
    /// (it wakes no lead); needs client. Omit for a question a lead applies.
    #[serde(default)]
    pub applied_by: Option<String>,
    /// The asking autobahn-client's registry id.
    #[serde(default)]
    pub client: Option<String>,
    /// The asking lead session's id, if any.
    #[serde(default)]
    pub session: Option<String>,
}

/// An `answer_question` call, after the id.
#[derive(Debug, Default, Clone, Deserialize, JsonSchema)]
pub struct NewAnswer {
    /// An option id, or "other" (when the question allows it) with a note.
    pub answer: String,
    /// Free text; required for "other".
    #[serde(default)]
    pub note: Option<String>,
}

/// An owner question as the tools return it.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct OwnerQuestion {
    /// "<task ref>#q<n>", e.g. "AB-12#q1".
    pub id: String,
    /// The task's reference.
    pub task: String,
    /// open, answered, applied or withdrawn.
    pub state: String,
    /// "decision" or "action".
    pub kind: String,
    pub question: String,
    pub context: Option<String>,
    pub options: Vec<QuestionOption>,
    pub recommendation: String,
    pub allow_other: bool,
    /// "client" for a question the asking client applies itself.
    pub applied_by: Option<String>,
    /// The asking client's registry id.
    pub client: Option<String>,
    /// The asking actor, e.g. "alice/claude-code".
    pub asked_by: String,
    pub asked_session: Option<String>,
    #[serde(serialize_with = "ts::ser")]
    #[schemars(with = "String")]
    pub created_at: i64,
    /// The chosen option id, or "other".
    pub answer: Option<String>,
    pub answer_note: Option<String>,
    pub answered_by: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub answered_at: Option<i64>,
    pub applied_note: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub applied_at: Option<i64>,
    pub withdrawn_by: Option<String>,
    pub withdrawn_note: Option<String>,
    #[serde(serialize_with = "ts::ser_opt")]
    #[schemars(with = "Option<String>")]
    pub withdrawn_at: Option<i64>,
}

/// What `ask_owner` returns.
#[derive(Debug, Clone, Serialize, JsonSchema)]
pub struct AskedQuestion {
    #[serde(flatten)]
    pub question: OwnerQuestion,
    /// False when the same question was already open on the task and this
    /// call returned it.
    pub created: bool,
}

#[derive(sqlx::FromRow)]
struct Row {
    id: String,
    task: String,
    number: i64,
    state: String,
    kind: String,
    question: String,
    context: Option<String>,
    options: String,
    recommendation: String,
    allow_other: bool,
    applied_by: Option<String>,
    client_id: Option<String>,
    asked_by_id: String,
    asked_by: String,
    asked_session: Option<String>,
    created_at: i64,
    answer: Option<String>,
    answer_note: Option<String>,
    answered_by: Option<String>,
    answered_at: Option<i64>,
    applied_note: Option<String>,
    applied_at: Option<i64>,
    withdrawn_by: Option<String>,
    withdrawn_note: Option<String>,
    withdrawn_at: Option<i64>,
}

impl Row {
    fn public(self) -> Result<OwnerQuestion> {
        let options: Vec<QuestionOption> = serde_json::from_str(&self.options)
            .map_err(|e| Error::Invalid(format!("stored options of a question: {e}")))?;
        Ok(OwnerQuestion {
            id: question_id(&self.task, self.number),
            task: self.task,
            state: self.state,
            kind: self.kind,
            question: self.question,
            context: self.context,
            options,
            recommendation: self.recommendation,
            allow_other: self.allow_other,
            applied_by: self.applied_by,
            client: self.client_id,
            asked_by: self.asked_by,
            asked_session: self.asked_session,
            created_at: self.created_at,
            answer: self.answer,
            answer_note: self.answer_note,
            answered_by: self.answered_by,
            answered_at: self.answered_at,
            applied_note: self.applied_note,
            applied_at: self.applied_at,
            withdrawn_by: self.withdrawn_by,
            withdrawn_note: self.withdrawn_note,
            withdrawn_at: self.withdrawn_at,
        })
    }
}

/// The columns of [`Row`], over `owner_questions q` joined to its task `t`
/// and project `p`.
pub(crate) const QUESTION_SELECT: &str = "SELECT q.id, \
    p.key || '-' || t.number AS task, q.number, q.state, q.kind, q.question, q.context, \
    q.options, q.recommendation, q.allow_other, q.applied_by, q.client_id, \
    q.asked_by AS asked_by_id, ab.display AS asked_by, q.asked_session, q.created_at, \
    q.answer, q.answer_note, an.display AS answered_by, q.answered_at, q.applied_note, \
    q.applied_at, wb.display AS withdrawn_by, q.withdrawn_note, q.withdrawn_at \
    FROM owner_questions q JOIN tasks t ON t.id = q.task_id \
    JOIN projects p ON p.id = t.project_id \
    JOIN actor_names ab ON ab.id = q.asked_by \
    LEFT JOIN actor_names an ON an.id = q.answered_by \
    LEFT JOIN actor_names wb ON wb.id = q.withdrawn_by";

/// "AB-12#q1".
pub fn question_id(task: &str, number: i64) -> String {
    format!("{task}#q{number}")
}

/// Split "AB-12#q1" into the task reference and the number.
fn parse_question_id(id: &str) -> Result<(&str, i64)> {
    let bad = || {
        Error::Invalid(format!(
            "question id {id:?} is not <task ref>#q<n>, e.g. \"AB-12#q1\""
        ))
    };
    let (task, n) = id.trim().rsplit_once("#q").ok_or_else(bad)?;
    let digits = !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) && !n.starts_with('0');
    if task.is_empty() || !digits {
        return Err(bad());
    }
    let n: i64 = n.parse().map_err(|_| bad())?;
    Ok((task, n))
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

fn valid_option_id(id: &str) -> bool {
    (1..=MAX_OPTION_ID).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Trimmed text, or None when empty; refused past `max` characters.
fn opt_text(what: &str, s: Option<&str>, max: usize) -> Result<Option<String>> {
    let Some(s) = s.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if chars(s) > max {
        return Err(Error::Invalid(format!(
            "{what} is longer than {max} characters"
        )));
    }
    Ok(Some(s.to_string()))
}

fn req_text(what: &str, s: &str, max: usize) -> Result<String> {
    opt_text(what, Some(s), max)?.ok_or_else(|| Error::Invalid(format!("{what} is empty")))
}

/// A new question, checked and trimmed.
struct Checked {
    kind: String,
    question: String,
    context: Option<String>,
    options: Vec<QuestionOption>,
    recommendation: String,
    allow_other: bool,
    applied_by: Option<String>,
    client: Option<String>,
    session: Option<String>,
}

/// The default options of an `action` question: the owner ticks it off done
/// or declines it.
fn action_options() -> Vec<QuestionOption> {
    vec![
        QuestionOption {
            id: "done".into(),
            label: "Done".into(),
            detail: None,
        },
        QuestionOption {
            id: "wont".into(),
            label: "Not doing this".into(),
            detail: None,
        },
    ]
}

fn check_question(q: &NewQuestion) -> Result<Checked> {
    let kind = match q.kind.as_deref().map(str::trim) {
        None | Some("") | Some(KIND_DECISION) => KIND_DECISION,
        Some(KIND_ACTION) => KIND_ACTION,
        Some(other) => {
            return Err(Error::Invalid(format!(
                "kind must be \"{KIND_DECISION}\" or \"{KIND_ACTION}\", not {other:?}"
            )));
        }
    };
    let question = if kind == KIND_ACTION {
        let line = req_text("question", &q.question, MAX_ACTION_CHARS)?;
        if line.contains('\n') {
            return Err(Error::Invalid(
                "an action is one plain line saying what the owner does; \
                 put the steps in context"
                    .into(),
            ));
        }
        line
    } else {
        req_text("question", &q.question, MAX_QUESTION_CHARS)?
    };
    let context = opt_text("context", q.context.as_deref(), MAX_CONTEXT_CHARS)?;
    // An action defaults its options and recommendation, so the caller
    // leaves both out; given options are checked as for a decision.
    let defaulted = kind == KIND_ACTION && q.options.is_empty();
    let given_options;
    let given_recommendation;
    let (q_options, q_recommendation) = if defaulted {
        given_options = action_options();
        given_recommendation = match q.recommendation.trim() {
            "" => "done".to_string(),
            r => r.to_string(),
        };
        (&given_options, given_recommendation.as_str())
    } else {
        (&q.options, q.recommendation.as_str())
    };
    if !(MIN_OPTIONS..=MAX_OPTIONS).contains(&q_options.len()) {
        return Err(Error::Invalid(format!(
            "a question has {MIN_OPTIONS} to {MAX_OPTIONS} options, not {}",
            q_options.len()
        )));
    }
    let mut options = Vec::with_capacity(q_options.len());
    for o in q_options {
        let id = o.id.trim();
        if !valid_option_id(id) {
            return Err(Error::Invalid(format!(
                "option id {:?} must be 1-{MAX_OPTION_ID} characters of a-z, 0-9 or '-'",
                o.id
            )));
        }
        if id == OTHER_ANSWER {
            return Err(Error::Invalid(
                "option id \"other\" is reserved for the owner's own answer; \
                 use allow_other"
                    .into(),
            ));
        }
        if options.iter().any(|x: &QuestionOption| x.id == id) {
            return Err(Error::Invalid(format!("option id {id:?} is given twice")));
        }
        let label = req_text(&format!("label of option {id}"), &o.label, MAX_LABEL_CHARS)?;
        if label.contains('\n') {
            return Err(Error::Invalid(format!(
                "label of option {id} must be one line; put the rest in detail"
            )));
        }
        options.push(QuestionOption {
            id: id.to_string(),
            label,
            detail: opt_text(
                &format!("detail of option {id}"),
                o.detail.as_deref(),
                MAX_DETAIL_CHARS,
            )?,
        });
    }
    let recommendation = q_recommendation.trim().to_string();
    if !options.iter().any(|o| o.id == recommendation) {
        return Err(Error::Invalid(format!(
            "recommendation {:?} names none of the options ({})",
            q_recommendation,
            options
                .iter()
                .map(|o| o.id.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    let client = normalize_client(q.client.as_deref())?;
    let applied_by = match q.applied_by.as_deref().map(str::trim) {
        None | Some("") => None,
        Some("client") if client.is_none() => {
            return Err(Error::Invalid(
                "applied_by \"client\" needs client, the asking client's registry id".into(),
            ));
        }
        Some("client") => Some("client".to_string()),
        Some(other) => {
            return Err(Error::Invalid(format!(
                "applied_by must be \"client\" or omitted, not {other:?}"
            )));
        }
    };
    let session = opt_text("session", q.session.as_deref(), MAX_SESSION_CHARS)?;
    Ok(Checked {
        kind: kind.to_string(),
        question,
        context,
        options,
        recommendation,
        allow_other: q.allow_other.unwrap_or(true),
        applied_by,
        client,
        session,
    })
}

fn task_scope(t: &Task) -> EventScope<'_> {
    EventScope {
        customer_id: &t.customer_id,
        project_id: Some(&t.project_id),
        task_id: Some(&t.id),
        doc_id: None,
    }
}

async fn fetch_row(conn: &mut SqliteConnection, task_id: &str, number: i64) -> Result<Option<Row>> {
    let sql = format!("{QUESTION_SELECT} WHERE q.task_id = ? AND q.number = ?");
    Ok(sqlx::query_as(sqlx::AssertSqlSafe(sql))
        .bind(task_id)
        .bind(number)
        .fetch_optional(conn)
        .await?)
}

/// Whether the task has an open question.
async fn has_open(conn: &mut SqliteConnection, task_id: &str) -> Result<bool> {
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM owner_questions WHERE task_id = ? AND state = 'open')",
    )
    .bind(task_id)
    .fetch_one(conn)
    .await?)
}

/// Remove `needs-owner` from the task when no open question is left on it.
/// Returns whether it removed the label.
async fn clear_label_if_done(conn: &mut SqliteConnection, task_id: &str) -> Result<bool> {
    if has_open(conn, task_id).await? {
        return Ok(false);
    }
    Ok(
        sqlx::query("DELETE FROM task_labels WHERE task_id = ? AND label = ?")
            .bind(task_id)
            .bind(NEEDS_OWNER_LABEL)
            .execute(conn)
            .await?
            .rows_affected()
            > 0,
    )
}

impl Service {
    /// The question `id` ("AB-12#q1") and its task, checking that `actor`
    /// can see the task. Follows renames and merges as `get_task` does.
    async fn find_question(
        &self,
        conn: &mut SqliteConnection,
        actor: &Actor,
        id: &str,
    ) -> Result<(Task, Row)> {
        let (task_ref, number) = parse_question_id(id)?;
        let task = find_task(&mut *conn, actor, task_ref).await?;
        let row = fetch_row(conn, &task.id, number)
            .await?
            .ok_or_else(|| Error::NotFound(format!("question {id:?}")))?;
        Ok((task, row))
    }

    /// Read one question.
    pub async fn get_question(&self, actor: &Actor, id: &str) -> Result<OwnerQuestion> {
        let mut conn = self.pool.acquire().await?;
        self.find_question(&mut conn, actor, id).await?.1.public()
    }

    /// The questions of a task (by internal id), oldest first.
    pub(crate) async fn task_questions(&self, task_id: &str) -> Result<Vec<OwnerQuestion>> {
        let sql = format!("{QUESTION_SELECT} WHERE q.task_id = ? ORDER BY q.number");
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(task_id)
            .fetch_all(&self.pool)
            .await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// Every open question in a project the actor can see, newest first,
    /// for the web inbox. `customer_ids` is not filtered here: the caller
    /// passes the UI's admin viewer and drops hidden projects.
    pub async fn open_questions(&self, actor: &Actor) -> Result<Vec<OwnerQuestion>> {
        let mut qb = sqlx::QueryBuilder::new(format!(
            "{QUESTION_SELECT} WHERE q.state = 'open' AND p.merged_into IS NULL"
        ));
        super::push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" ORDER BY q.created_at DESC, q.id DESC");
        let rows: Vec<Row> = qb.build_query_as().fetch_all(&self.pool).await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// Answered, unapplied questions of a project, for `lead_demand`:
    /// lead-applied ones (`client` None) or one client's (`client` set),
    /// which also returns that client's open ones.
    pub(crate) async fn demand_questions(
        &self,
        conn: &mut SqliteConnection,
        project_id: &str,
        client: Option<&str>,
    ) -> Result<Vec<OwnerQuestion>> {
        let sql = match client {
            None => format!(
                "{QUESTION_SELECT} WHERE t.project_id = ?1 AND q.state = 'answered' \
                 AND q.applied_by IS NULL AND ?2 IS NULL ORDER BY q.answered_at, q.id"
            ),
            Some(_) => format!(
                "{QUESTION_SELECT} WHERE t.project_id = ?1 AND q.state IN ('open', 'answered') \
                 AND q.applied_by = 'client' AND q.client_id = ?2 ORDER BY q.created_at, q.id"
            ),
        };
        let rows: Vec<Row> = sqlx::query_as(sqlx::AssertSqlSafe(sql))
            .bind(project_id)
            .bind(client)
            .fetch_all(conn)
            .await?;
        rows.into_iter().map(Row::public).collect()
    }

    /// File an owner question on `task`. See the module docs.
    pub async fn ask_owner(
        &self,
        actor: &Actor,
        task: &str,
        q: &NewQuestion,
    ) -> Result<AskedQuestion> {
        actor.refuse_answer_only()?;
        let c = check_question(q)?;
        let mut tx = self.write_tx().await?;
        let t = find_task(&mut tx, actor, task).await?;
        actor.check_job_task(&t)?;
        if autobahn_types::task_state_closed(&t.state) {
            return Err(Error::Conflict(format!(
                "{} is {}; ask on an open task",
                t.reference, t.state
            )));
        }
        let same: Option<i64> = sqlx::query_scalar(
            "SELECT number FROM owner_questions WHERE task_id = ? AND state = 'open' \
             AND question = ? AND kind = ? ORDER BY number LIMIT 1",
        )
        .bind(&t.id)
        .bind(&c.question)
        .bind(&c.kind)
        .fetch_optional(&mut *tx)
        .await?;
        if let Some(n) = same {
            let row = fetch_row(&mut tx, &t.id, n).await?.expect("row just read");
            tx.commit().await?;
            return Ok(AskedQuestion {
                question: row.public()?,
                created: false,
            });
        }
        let number: i64 = sqlx::query_scalar(
            "SELECT COALESCE(MAX(number), 0) + 1 FROM owner_questions WHERE task_id = ?",
        )
        .bind(&t.id)
        .fetch_one(&mut *tx)
        .await?;
        let now = self.clock.now();
        let options = serde_json::to_string(&c.options).expect("options serialize");
        let row_id = new_id();
        sqlx::query(
            "INSERT INTO owner_questions (id, task_id, number, asked_by, asked_session, \
             kind, question, context, options, recommendation, allow_other, applied_by, \
             client_id, created_at) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&row_id)
        .bind(&t.id)
        .bind(number)
        .bind(&actor.id)
        .bind(&c.session)
        .bind(&c.kind)
        .bind(&c.question)
        .bind(&c.context)
        .bind(&options)
        .bind(&c.recommendation)
        .bind(c.allow_other)
        .bind(&c.applied_by)
        .bind(&c.client)
        .bind(now)
        .execute(&mut *tx)
        .await?;
        let label_added =
            sqlx::query("INSERT OR IGNORE INTO task_labels (task_id, label) VALUES (?, ?)")
                .bind(&t.id)
                .bind(NEEDS_OWNER_LABEL)
                .execute(&mut *tx)
                .await?
                .rows_affected()
                > 0;
        let id = question_id(&t.reference, number);
        let notification = self
            .queue_question_notification(
                &mut tx,
                QueuedQuestion {
                    question_row_id: &row_id,
                    kind: &c.kind,
                    project_id: &t.project_id,
                    project_key: &t.project,
                    task_id: &t.id,
                    task_ref: &t.reference,
                    task_title: &t.title,
                    id: &id,
                    question: &c.question,
                    options: c
                        .options
                        .iter()
                        .map(|o| format!("{}: {}", o.id, o.label))
                        .collect(),
                    recommendation: &c.recommendation,
                },
            )
            .await?;
        self.record(
            &mut tx,
            Some(actor),
            task_scope(&t),
            "owner_question_asked",
            json!({
                "question": id,
                "kind": c.kind,
                "options": c.options.iter().map(|o| &o.id).collect::<Vec<_>>(),
                "recommendation": c.recommendation,
                "applied_by": c.applied_by,
                "client": c.client,
                "session": c.session,
                "label_added": label_added,
                "notification": notification,
            }),
        )
        .await?;
        let row = fetch_row(&mut tx, &t.id, number)
            .await?
            .expect("row just inserted");
        tx.commit().await?;
        Ok(AskedQuestion {
            question: row.public()?,
            created: true,
        })
    }

    /// Answer an open question, as a human with access to its project.
    /// Repeating the same answer by the same person returns the question.
    pub async fn answer_question(
        &self,
        actor: &Actor,
        id: &str,
        a: &NewAnswer,
    ) -> Result<OwnerQuestion> {
        if actor.kind != "human" || actor.job.is_some() {
            return Err(Error::Forbidden(format!(
                "only a person answers an owner question; {} is an agent. \
                 Ask the owner to answer it in the web inbox",
                actor.display
            )));
        }
        let answer = a.answer.trim().to_string();
        let note = opt_text("note", a.note.as_deref(), MAX_NOTE_CHARS)?;
        let mut tx = self.write_tx().await?;
        let (t, row) = self.find_question(&mut tx, actor, id).await?;
        let public_id = question_id(&row.task, row.number);
        if row.state != "open" {
            let same = row.state == "answered"
                && row.answer.as_deref() == Some(answer.as_str())
                && row.answer_note == note
                && row.answered_by.as_deref() == Some(actor.display.as_str());
            if same {
                tx.commit().await?;
                return row.public();
            }
            return Err(Error::Conflict(format!(
                "question {public_id} is {}{}",
                row.state,
                match (&row.answer, &row.answered_by) {
                    (Some(a), Some(by)) => format!(" (answer {a} by {by})"),
                    _ => String::new(),
                }
            )));
        }
        let options: Vec<QuestionOption> = serde_json::from_str(&row.options)
            .map_err(|e| Error::Invalid(format!("stored options of {public_id}: {e}")))?;
        if answer == OTHER_ANSWER {
            if !row.allow_other {
                return Err(Error::Invalid(format!(
                    "question {public_id} does not allow \"other\"; pick one of its options"
                )));
            }
            if note.is_none() {
                return Err(Error::Invalid(
                    "the answer \"other\" needs a note saying what you want".into(),
                ));
            }
        } else if !options.iter().any(|o| o.id == answer) {
            return Err(Error::Invalid(format!(
                "answer {answer:?} names none of the options of {public_id} ({}{})",
                options
                    .iter()
                    .map(|o| o.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                if row.allow_other { ", other" } else { "" }
            )));
        }
        let now = self.clock.now();
        sqlx::query(
            "UPDATE owner_questions SET state = 'answered', answer = ?, answer_note = ?, \
             answered_by = ?, answered_at = ? WHERE id = ? AND state = 'open'",
        )
        .bind(&answer)
        .bind(&note)
        .bind(&actor.id)
        .bind(now)
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
        let label_removed = clear_label_if_done(&mut tx, &t.id).await?;
        self.record(
            &mut tx,
            Some(actor),
            task_scope(&t),
            "owner_answered",
            json!({
                "question": public_id,
                "answer": answer,
                "note": note,
                "applied_by": row.applied_by,
                "client": row.client_id,
                "label_removed": label_removed,
            }),
        )
        .await?;
        let row = fetch_row(&mut tx, &t.id, row.number)
            .await?
            .expect("row just updated");
        tx.commit().await?;
        row.public()
    }

    /// Mark an answered question applied: the lead (or, for a question
    /// asked with `applied_by: "client"`, the asking client) acted on it.
    pub async fn apply_answer(
        &self,
        actor: &Actor,
        id: &str,
        note: &str,
        client: Option<&str>,
    ) -> Result<OwnerQuestion> {
        actor.refuse_answer_only()?;
        let note = req_text("note", note, MAX_NOTE_CHARS)?;
        let client = normalize_client(client)?;
        let mut tx = self.write_tx().await?;
        let (t, row) = self.find_question(&mut tx, actor, id).await?;
        actor.check_job_task(&t)?;
        let public_id = question_id(&row.task, row.number);
        if row.applied_by.as_deref() == Some("client") && client != row.client_id {
            return Err(Error::Forbidden(format!(
                "question {public_id} is applied by the client that asked it ({}); \
                 pass that client's id as client",
                row.client_id.as_deref().unwrap_or("?")
            )));
        }
        match row.state.as_str() {
            "answered" => {}
            "applied" if row.applied_note.as_deref() == Some(note.as_str()) => {
                tx.commit().await?;
                return row.public();
            }
            "open" => {
                return Err(Error::Conflict(format!(
                    "question {public_id} has no answer yet; only the owner answers it"
                )));
            }
            s => return Err(Error::Conflict(format!("question {public_id} is {s}"))),
        }
        let now = self.clock.now();
        sqlx::query(
            "UPDATE owner_questions SET state = 'applied', applied_note = ?, applied_at = ? \
             WHERE id = ? AND state = 'answered'",
        )
        .bind(&note)
        .bind(now)
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
        self.record(
            &mut tx,
            Some(actor),
            task_scope(&t),
            "owner_answer_applied",
            json!({ "question": public_id, "note": note, "client": client }),
        )
        .await?;
        let row = fetch_row(&mut tx, &t.id, row.number)
            .await?
            .expect("row just updated");
        tx.commit().await?;
        row.public()
    }

    /// Withdraw an open or answered question, by its asker or a person.
    pub async fn withdraw_question(
        &self,
        actor: &Actor,
        id: &str,
        reason: &str,
    ) -> Result<OwnerQuestion> {
        actor.refuse_answer_only()?;
        let reason = req_text("reason", reason, MAX_NOTE_CHARS)?;
        let mut tx = self.write_tx().await?;
        let (t, row) = self.find_question(&mut tx, actor, id).await?;
        actor.check_job_task(&t)?;
        let public_id = question_id(&row.task, row.number);
        if row.asked_by_id != actor.id && actor.kind != "human" {
            return Err(Error::Forbidden(format!(
                "question {public_id} was asked by {}; only its asker or a person withdraws it",
                row.asked_by
            )));
        }
        match row.state.as_str() {
            "open" | "answered" => {}
            "withdrawn" if row.withdrawn_note.as_deref() == Some(reason.as_str()) => {
                tx.commit().await?;
                return row.public();
            }
            s => return Err(Error::Conflict(format!("question {public_id} is {s}"))),
        }
        let now = self.clock.now();
        sqlx::query(
            "UPDATE owner_questions SET state = 'withdrawn', withdrawn_by = ?, \
             withdrawn_note = ?, withdrawn_at = ? WHERE id = ?",
        )
        .bind(&actor.id)
        .bind(&reason)
        .bind(now)
        .bind(&row.id)
        .execute(&mut *tx)
        .await?;
        let label_removed = clear_label_if_done(&mut tx, &t.id).await?;
        self.record(
            &mut tx,
            Some(actor),
            task_scope(&t),
            "owner_question_withdrawn",
            json!({
                "question": public_id,
                "reason": reason,
                "was": row.state,
                "label_removed": label_removed,
            }),
        )
        .await?;
        let row = fetch_row(&mut tx, &t.id, row.number)
            .await?
            .expect("row just updated");
        tx.commit().await?;
        row.public()
    }

    /// Open tasks labelled `needs-owner` with no open question, as
    /// (reference, project key): the label without an open question is lead
    /// hygiene debt (AB-3986) — a lead converts such a task to an
    /// `ask_owner` question or removes the label. The inbox and the
    /// overview count them; the owner is not asked to read them.
    pub async fn unconverted_owner_tasks(&self, actor: &Actor) -> Result<Vec<(String, String)>> {
        let mut qb = sqlx::QueryBuilder::new(
            "SELECT p.key || '-' || t.number, p.key FROM tasks t \
             JOIN projects p ON p.id = t.project_id \
             JOIN task_labels l ON l.task_id = t.id AND l.label = ",
        );
        qb.push_bind(NEEDS_OWNER_LABEL).push(concat!(
            " WHERE t.state NOT IN ",
            closed_task_states!(),
            " AND p.merged_into IS NULL \
                 AND NOT EXISTS (SELECT 1 FROM owner_questions q \
                     WHERE q.task_id = t.id AND q.state = 'open')",
        ));
        super::push_visible(&mut qb, actor, "p.customer_id");
        qb.push(" ORDER BY t.updated_at DESC, t.id DESC");
        Ok(qb.build_query_as().fetch_all(&self.pool).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn opt(id: &str) -> QuestionOption {
        QuestionOption {
            id: id.into(),
            label: format!("Option {id}"),
            detail: None,
        }
    }

    fn q(ids: &[&str], rec: &str) -> NewQuestion {
        NewQuestion {
            question: "Which?".into(),
            options: ids.iter().map(|i| opt(i)).collect(),
            recommendation: rec.into(),
            ..Default::default()
        }
    }

    #[test]
    fn ids_parse() {
        assert_eq!(parse_question_id("AB-12#q1").unwrap(), ("AB-12", 1));
        assert_eq!(parse_question_id(" AB-12#q10 ").unwrap(), ("AB-12", 10));
        for bad in [
            "AB-12",
            "AB-12#q",
            "AB-12#q0",
            "#q1",
            "AB-12#q01",
            "AB-12#qx",
        ] {
            assert!(parse_question_id(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn validation() {
        assert!(check_question(&q(&["a", "b"], "a")).is_ok());
        assert!(check_question(&q(&["a"], "a")).is_err());
        let nine: Vec<String> = (0..9).map(|i| format!("o{i}")).collect();
        let nine: Vec<&str> = nine.iter().map(String::as_str).collect();
        assert!(check_question(&q(&nine, "o0")).is_err());
        assert!(check_question(&q(&nine[..8], "o0")).is_ok());
        assert!(check_question(&q(&["a", "a"], "a")).is_err());
        assert!(check_question(&q(&["a", "B"], "a")).is_err());
        assert!(check_question(&q(&["a", "x".repeat(17).as_str()], "a")).is_err());
        assert!(check_question(&q(&["a", "x".repeat(16).as_str()], "a")).is_ok());
        assert!(check_question(&q(&["a", "other"], "a")).is_err());
        assert!(check_question(&q(&["a", "b"], "c")).is_err());
        let mut c = q(&["a", "b"], "a");
        c.applied_by = Some("client".into());
        assert!(check_question(&c).is_err());
        c.client = Some("c-1".into());
        assert!(check_question(&c).is_ok());
        c.applied_by = Some("lead".into());
        assert!(check_question(&c).is_err());
        let mut e = q(&["a", "b"], "a");
        e.question = "  ".into();
        assert!(check_question(&e).is_err());
    }
}
