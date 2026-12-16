//! Finds the memories a write or an accept conflicts with
//! (docs/memory.md Section 3), and turns them into the refusal or the record
//! of what the caller overrode.

use serde_json::{Map, Value, json};
use sqlx::{QueryBuilder, Sqlite, SqliteConnection};

use super::docs::knowledge_fts_query;
use super::memories::{Target, push_memory_visible};
use super::memory_similarity::{Analysis, OVERLAP_JACCARD};
use crate::error::{Error, Result};
use crate::model::{Actor, MemoryLink, MemoryScope, ts};

const MAX_ACTIVE_CANDIDATES: i64 = 10;
const MAX_RETRACTED_CANDIDATES: i64 = 5;
const MAX_POSSIBLE_CONFLICTS: usize = 3;
/// How many memories of a kind a refusal quotes with their body, which can
/// be 4 KiB. It names the rest by id and description.
const MAX_QUOTED_BODIES: usize = 3;

/// Keys of the event `data` that records an override.
const RETRACTED_KEY: &str = "matches_retracted_ids";
const CONTRADICTS_KEY: &str = "contradicts_ids";
const SIMILAR_KEY: &str = "similar_ids";
const REASON_KEY: &str = "distinct_reason";

#[derive(Debug, sqlx::FromRow)]
struct Candidate {
    id: String,
    status: String,
    authority: String,
    description: String,
    body: String,
    last_verified_at: i64,
    retracted_reason: Option<String>,
}

/// Memories left out of the comparison.
#[derive(Debug, Default)]
pub(super) struct Except {
    /// Active ones: the one being replaced, and those the author already
    /// declared different.
    pub(super) active: Vec<String>,
    pub(super) retracted: Vec<String>,
}

impl Except {
    /// What the author of a proposal overrode, from the `data` of its
    /// `memory_created` event.
    pub(super) fn overridden(data: &Value) -> Self {
        let ids = |key: &str| -> Vec<String> {
            let ids = data[key].as_array().into_iter().flatten();
            ids.filter_map(|v| v.as_str().map(str::to_string)).collect()
        };
        let mut active = ids(CONTRADICTS_KEY);
        active.extend(ids(SIMILAR_KEY));
        Self {
            active,
            retracted: ids(RETRACTED_KEY),
        }
    }
}

/// The `distinct_reason` recorded in an event's `data`.
pub(super) fn recorded_reason(data: &Value) -> Option<&str> {
    data[REASON_KEY].as_str()
}

/// What a memory's text conflicts with, each most similar first.
#[derive(Debug, Default)]
pub(super) struct Conflicts {
    retracted: Vec<Candidate>,
    contradicts: Vec<Candidate>,
    similar: Vec<Candidate>,
    overlapping: Vec<Candidate>,
}

impl Conflicts {
    /// Compare a memory at `target` with the memories that some reader gets
    /// together with it. Only memories `actor` can see are compared, so a
    /// conflict discloses none that is hidden from them.
    pub(super) async fn find(
        conn: &mut SqliteConnection,
        actor: &Actor,
        target: &Target,
        description: &str,
        body: &str,
        except: &Except,
    ) -> Result<Self> {
        let mut found = Self::default();
        let text = Analysis::new(description, body);
        let Some(query) = knowledge_fts_query(&text.query_text()) else {
            return Ok(found);
        };
        let domain = Domain::of(conn, target).await?;
        for (status, limit, except) in [
            ("retracted", MAX_RETRACTED_CANDIDATES, &except.retracted),
            ("active", MAX_ACTIVE_CANDIDATES, &except.active),
        ] {
            // The weights cover every column, so `memory_id` takes one too.
            let mut qb = QueryBuilder::<Sqlite>::new(
                "SELECT m.id, m.status, m.authority, m.description, m.body, m.last_verified_at, \
                 m.retracted_reason \
                 FROM memories_fts JOIN memories m ON m.id = memories_fts.memory_id \
                 WHERE memories_fts MATCH ",
            );
            qb.push_bind(&query)
                .push(" AND m.status = ")
                .push_bind(status);
            domain.push(&mut qb);
            push_memory_visible(&mut qb, actor);
            if !except.is_empty() {
                qb.push(" AND m.id NOT IN ");
                push_list(&mut qb, except);
            }
            qb.push(" ORDER BY bm25(memories_fts, 0.0, 2.0, 1.0), m.id LIMIT ")
                .push_bind(limit);
            let rows: Vec<Candidate> = qb.build_query_as().fetch_all(&mut *conn).await?;
            let mut rows: Vec<(f64, Analysis, Candidate)> = rows
                .into_iter()
                .map(|c| {
                    let other = Analysis::new(&c.description, &c.body);
                    (text.jaccard(&other), other, c)
                })
                .collect();
            rows.sort_by(|a, b| b.0.total_cmp(&a.0));
            for (jaccard, other, c) in rows {
                let duplicate = text.duplicates(&other);
                if status == "retracted" {
                    if duplicate {
                        found.retracted.push(c);
                    }
                // First: "do not use X" is also nearly the same text as
                // "use X".
                } else if text.disagreement(&other).is_some() {
                    found.contradicts.push(c);
                } else if duplicate {
                    found.similar.push(c);
                } else if jaccard >= OVERLAP_JACCARD {
                    found.overlapping.push(c);
                }
            }
        }
        Ok(found)
    }

    /// Refuse unless the caller overrode what was found: `allow_similar` for
    /// a near-duplicate, and a `distinct_reason` as well for a contradiction
    /// or a retracted fact. `accepting` a proposal gives other advice than
    /// writing one. `hidden` leaves out the memories' text, for an actor they
    /// are hidden from.
    pub(super) fn check(
        &self,
        allow_similar: bool,
        distinct_reason: Option<&str>,
        accepting: bool,
        hidden: bool,
    ) -> Result<()> {
        let explained = allow_similar && distinct_reason.is_some();
        let mut problems = Vec::new();
        if !explained {
            for c in &self.retracted {
                let text = match hidden {
                    true => String::new(),
                    false => format!(
                        ": {:?}, because {:?}",
                        c.description,
                        c.retracted_reason.as_deref().unwrap_or_default()
                    ),
                };
                problems.push(format!(
                    "repeats memory {}, which was retracted{text}; if it holds again or is a \
                     different fact, pass allow_similar and distinct_reason",
                    c.id
                ));
            }
            let advice = if accepting {
                "retract the one that is wrong, or pass allow_similar and distinct_reason if both \
                 hold"
            } else {
                "pass its id as supersedes_id to replace it, or allow_similar and distinct_reason \
                 if both hold"
            };
            for (i, c) in self.contradicts.iter().enumerate() {
                problems.push(format!(
                    "seems to contradict {}; {advice}",
                    c.quote(i < MAX_QUOTED_BODIES, hidden)
                ));
            }
        }
        if !allow_similar {
            let advice = if accepting {
                "retract this proposal, or pass allow_similar if both are needed"
            } else {
                "verify that one with review_memory, pass its id as supersedes_id to replace it, \
                 or pass allow_similar if both are needed"
            };
            for (i, c) in self.similar.iter().enumerate() {
                problems.push(format!(
                    "is nearly the same as {}; {advice}",
                    c.quote(i < MAX_QUOTED_BODIES, hidden)
                ));
            }
        }
        if problems.is_empty() {
            return Ok(());
        }
        Err(Error::Conflict(format!(
            "this memory {}",
            problems.join("\nthis memory ")
        )))
    }

    pub(super) fn matches_retracted(&self) -> bool {
        !self.retracted.is_empty()
    }

    /// Record in an event's `data` what [`Conflicts::check`] let through.
    pub(super) fn record(&self, distinct_reason: Option<&str>, data: &mut Map<String, Value>) {
        let mut any = false;
        for (key, list) in [
            (RETRACTED_KEY, &self.retracted),
            (CONTRADICTS_KEY, &self.contradicts),
            (SIMILAR_KEY, &self.similar),
        ] {
            if !list.is_empty() {
                let ids: Vec<&str> = list.iter().map(|c| c.id.as_str()).collect();
                data.insert(key.into(), json!(ids));
                any = true;
            }
        }
        if any && let Some(reason) = distinct_reason {
            data.insert(REASON_KEY.into(), json!(reason));
        }
    }

    /// The active memories that overlap too little to refuse the write.
    pub(super) fn possible(self) -> Vec<MemoryLink> {
        self.overlapping
            .into_iter()
            .take(MAX_POSSIBLE_CONFLICTS)
            .map(|c| MemoryLink {
                id: c.id,
                status: c.status,
                authority: c.authority,
                description: c.description,
            })
            .collect()
    }
}

impl Candidate {
    fn quote(&self, with_body: bool, hidden: bool) -> String {
        let mut quote = format!(
            "active {} memory {} (last verified {})",
            self.authority,
            self.id,
            ts::fmt(self.last_verified_at),
        );
        if hidden {
            return quote;
        }
        quote.push_str(&format!(": {:?}", self.description));
        if with_body {
            quote.push_str(&format!(": {:?}", self.body));
        }
        quote
    }
}

/// Which memories a new one is compared with, and which a search in a
/// project or customer covers: those of the same user at
/// `user` scope, otherwise those of the same customer whose scope overlaps
/// the target's.
pub(super) struct Domain<'a> {
    target: &'a Target,
    /// The project and those repositories listed on it, or the repository
    /// and the projects that list it.
    projects: Vec<String>,
    repos: Vec<String>,
}

impl<'a> Domain<'a> {
    pub(super) async fn of(conn: &mut SqliteConnection, target: &'a Target) -> Result<Self> {
        let mut domain = Self {
            target,
            projects: target.project_id.iter().cloned().collect(),
            repos: target.repo_norm.iter().cloned().collect(),
        };
        if !matches!(target.scope, MemoryScope::Project | MemoryScope::Repository) {
            return Ok(domain);
        }
        type Project = (String, Option<String>, sqlx::types::Json<Vec<String>>);
        let projects: Vec<Project> =
            sqlx::query_as("SELECT id, repo, repos FROM projects WHERE customer_id = ?")
                .bind(&target.customer_id)
                .fetch_all(conn)
                .await?;
        for (id, repo, repos) in projects {
            let mut repos = repo
                .iter()
                .chain(&repos.0)
                .map(|r| autobahn_types::repo::normalize_project_repo(r));
            if target.project_id.as_ref() == Some(&id) {
                domain.repos.extend(repos);
            } else if let Some(repo) = &target.repo_norm
                && repos.any(|r| &r == repo)
            {
                domain.projects.push(id);
            }
        }
        Ok(domain)
    }

    pub(super) fn push(&self, qb: &mut QueryBuilder<Sqlite>) {
        if self.target.scope == MemoryScope::User {
            qb.push(" AND m.scope = 'user' AND m.user_id = ")
                .push_bind(self.target.user_id.clone());
            return;
        }
        qb.push(" AND m.customer_id = ")
            .push_bind(self.target.customer_id.clone());
        // A customer's memory is read in each of its projects.
        if self.target.scope != MemoryScope::Customer {
            qb.push(" AND (m.scope = 'customer' OR (m.scope = 'project' AND m.project_id IN ");
            push_list(qb, &self.projects);
            qb.push(") OR (m.scope = 'repository' AND m.repo_norm IN ");
            push_list(qb, &self.repos);
            qb.push("))");
        }
    }
}

pub(super) fn push_list(qb: &mut QueryBuilder<Sqlite>, items: &[String]) {
    qb.push("(");
    let mut list = qb.separated(", ");
    for item in items {
        list.push_bind(item.clone());
    }
    qb.push(")");
}
