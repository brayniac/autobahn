//! The `memories` schema (AB-1080, migration 0024, docs/memory.md Section 1):
//! every invariant the schema enforces is shown rejecting an invalid row, with
//! a positive control for the same shape of row, and the documented rollback
//! is shown to leave a database the previous migrations accept.

use std::borrow::Cow;

use autobahn_server::model::TaskState;
use autobahn_server::service::{NewTask, Service};
use sqlx::SqlitePool;

struct W {
    svc: Service,
    alice_human: String,
    bob_human: String,
    agent: String,
    held: String,
    /// Agent with `can_accept = 0`, like a dispatched worker.
    worker: String,
    /// Projects: A1 and A2 under acme, G1 under globex.
    a1: String,
    a2: String,
    g1: String,
    acme: String,
    globex: String,
    acme_task: String,
    globex_task: String,
}

async fn world_at(url: &str) -> W {
    let svc = Service::open(url).await.unwrap();
    seed(svc).await
}

async fn seed(svc: Service) -> W {
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let (agent, _) = svc.create_token("alice", Some("claude"), "").await.unwrap();
    let (held, _) = svc
        .create_token_with_intake("alice", Some("finder"), "", true)
        .await
        .unwrap();
    let (worker, _) = svc.create_token("alice", Some("pi"), "").await.unwrap();
    sqlx::query("UPDATE actors SET can_accept = 0 WHERE id = ?")
        .bind(&worker.id)
        .execute(svc.pool())
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "alice").await.unwrap();
    let mut ids = vec![];
    for (c, k) in [("acme", "AONE"), ("acme", "ATWO"), ("globex", "GONE")] {
        ids.push(
            svc.create_project(&alice, c, k, k, "", None)
                .await
                .unwrap()
                .id,
        );
    }
    let mut tasks = vec![];
    for p in ["AONE", "GONE"] {
        let t = svc
            .create_task(
                &alice,
                NewTask {
                    project: p.into(),
                    title: "t".into(),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        tasks.push(t.id);
    }
    let cid = |slug: &'static str| {
        let pool = svc.pool().clone();
        async move {
            sqlx::query_scalar::<_, String>("SELECT id FROM customers WHERE slug = ?")
                .bind(slug)
                .fetch_one(&pool)
                .await
                .unwrap()
        }
    };
    W {
        alice_human: alice.id.clone(),
        bob_human: bob.id.clone(),
        agent: agent.id,
        held: held.id,
        worker: worker.id,
        a1: ids[0].clone(),
        a2: ids[1].clone(),
        g1: ids[2].clone(),
        acme: cid("acme").await,
        globex: cid("globex").await,
        acme_task: tasks[0].clone(),
        globex_task: tasks[1].clone(),
        svc,
    }
}

async fn world() -> W {
    seed(Service::open("sqlite::memory:").await.unwrap()).await
}

async fn user_of(w: &W, actor: &str) -> String {
    sqlx::query_scalar("SELECT user_id FROM actors WHERE id = ?")
        .bind(actor)
        .fetch_one(w.svc.pool())
        .await
        .unwrap()
}

/// SQL literal for a text value.
fn q(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

/// Insert a memory. The defaults are a valid active `customer`-scope
/// memory of acme verified by alice's human actor; `over` replaces columns
/// by name with SQL literals.
async fn insert(w: &W, id: &str, over: &[(&str, String)]) -> Result<(), String> {
    let mut cols: Vec<(&str, String)> = vec![
        ("id", q(id)),
        ("scope", q("customer")),
        ("user_id", "NULL".into()),
        ("customer_id", q(&w.acme)),
        ("project_id", "NULL".into()),
        ("repo_norm", "NULL".into()),
        ("mem_type", q("project")),
        ("authority", q("agent")),
        ("status", q("active")),
        ("description", q("d")),
        ("body", q("b")),
        ("source_kind", q("conversation")),
        ("source_ref", q("session:x")),
        ("source_task_id", "NULL".into()),
        ("author_actor_id", q(&w.agent)),
        ("created_at", "1".into()),
        ("updated_at", "1".into()),
        ("last_verified_at", "1".into()),
        ("verified_by_actor_id", q(&w.alice_human)),
    ];
    for (k, v) in over {
        match cols.iter_mut().find(|(c, _)| c == k) {
            Some(slot) => slot.1 = v.clone(),
            None => cols.push((k, v.clone())),
        }
    }
    let names: Vec<_> = cols.iter().map(|c| c.0).collect();
    let vals: Vec<_> = cols.iter().map(|c| c.1.as_str()).collect();
    let sql = format!(
        "INSERT INTO memories ({}) VALUES ({})",
        names.join(", "),
        vals.join(", ")
    );
    sqlx::query(sqlx::AssertSqlSafe(sql))
        .execute(w.svc.pool())
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

async fn update(w: &W, sql: &str) -> Result<(), String> {
    sqlx::query(sqlx::AssertSqlSafe(sql.to_string()))
        .execute(w.svc.pool())
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
}

#[track_caller]
fn refused(r: Result<(), String>, why: &str) {
    match r {
        Ok(()) => panic!("accepted, expected an error containing {why:?}"),
        Err(e) => assert!(e.contains(why), "{e:?} lacks {why:?}"),
    }
}

#[tokio::test]
async fn scope_columns_must_match_scope() {
    let w = world().await;
    insert(&w, "ok-cust", &[]).await.unwrap();
    insert(
        &w,
        "ok-proj",
        &[
            ("scope", q("project")),
            ("project_id", q(&w.a1)),
            ("mem_type", q("project")),
        ],
    )
    .await
    .unwrap();
    insert(
        &w,
        "ok-repo",
        &[
            ("scope", q("repository")),
            ("repo_norm", q("github.com/a/b")),
        ],
    )
    .await
    .unwrap();
    let alice_user = user_of(&w, &w.alice_human).await;
    insert(
        &w,
        "ok-user",
        &[
            ("scope", q("user")),
            ("user_id", q(&alice_user)),
            ("customer_id", "NULL".into()),
            ("mem_type", q("feedback")),
        ],
    )
    .await
    .unwrap();
    // A customer-scope row with a user_id, a project-scope row without a
    // project, a repository row without repo_norm, a user row with a customer.
    refused(
        insert(&w, "bad1", &[("user_id", q(&alice_user))]).await,
        "CHECK",
    );
    refused(
        insert(&w, "bad2", &[("scope", q("project"))]).await,
        "CHECK",
    );
    refused(
        insert(&w, "bad3", &[("scope", q("repository"))]).await,
        "CHECK",
    );
    refused(
        insert(
            &w,
            "bad4",
            &[
                ("scope", q("user")),
                ("user_id", q(&alice_user)),
                ("mem_type", q("user")),
            ],
        )
        .await,
        "CHECK",
    );
    refused(insert(&w, "bad5", &[("scope", q("galaxy"))]).await, "CHECK");
}

#[tokio::test]
async fn user_scope_takes_only_user_and_feedback_without_task_sources() {
    let w = world().await;
    let au = user_of(&w, &w.alice_human).await;
    let user = |extra: &[(&'static str, String)]| {
        let mut v = vec![
            ("scope", q("user")),
            ("user_id", q(&au)),
            ("customer_id", "NULL".into()),
            ("mem_type", q("user")),
        ];
        v.extend(extra.iter().cloned());
        v
    };
    insert(&w, "ok", &user(&[])).await.unwrap();
    refused(
        insert(&w, "t", &user(&[("mem_type", q("project"))])).await,
        "CHECK",
    );
    refused(
        insert(&w, "r", &user(&[("mem_type", q("reference"))])).await,
        "CHECK",
    );
    refused(
        insert(&w, "s", &user(&[("source_task_id", q(&w.acme_task))])).await,
        "CHECK",
    );
    for k in ["task", "handoff", "review", "doc"] {
        refused(
            insert(&w, "k", &user(&[("source_kind", q(k))])).await,
            "CHECK",
        );
    }
    // Other source kinds are fine at user scope.
    for (i, k) in ["commit", "url", "conversation", "import"]
        .iter()
        .enumerate()
    {
        insert(&w, &format!("k{i}"), &user(&[("source_kind", q(k))]))
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn expiry_needs_a_source_task() {
    let w = world().await;
    insert(
        &w,
        "ok",
        &[
            ("expires_with_source_task", "1".into()),
            ("source_task_id", q(&w.acme_task)),
        ],
    )
    .await
    .unwrap();
    refused(
        insert(&w, "bad", &[("expires_with_source_task", "1".into())]).await,
        "CHECK",
    );
}

#[tokio::test]
async fn status_columns_agree() {
    let w = world().await;
    insert(&w, "new", &[]).await.unwrap();
    // superseded iff superseded_by.
    insert(
        &w,
        "old",
        &[("status", q("superseded")), ("superseded_by", q("new"))],
    )
    .await
    .unwrap();
    refused(
        insert(&w, "b1", &[("status", q("superseded"))]).await,
        "CHECK",
    );
    refused(
        insert(&w, "b2", &[("superseded_by", q("new"))]).await,
        "CHECK",
    );
    // retracted iff all three retraction columns.
    let retr = |skip: &str| {
        let mut v = vec![("status", q("retracted"))];
        for (k, val) in [
            ("retracted_at", "5".to_string()),
            ("retracted_by_actor_id", q(&w.alice_human)),
            ("retracted_reason", q("wrong")),
        ] {
            if k != skip {
                v.push((k, val));
            }
        }
        v
    };
    insert(&w, "r", &retr("")).await.unwrap();
    for skip in ["retracted_at", "retracted_by_actor_id", "retracted_reason"] {
        refused(insert(&w, &format!("r-{skip}"), &retr(skip)).await, "CHECK");
    }
    let mut empty_reason = retr("retracted_reason");
    empty_reason.push(("retracted_reason", q("")));
    refused(insert(&w, "r-empty", &empty_reason).await, "CHECK");
    refused(
        insert(&w, "r-active", &[("retracted_at", "5".into())]).await,
        "CHECK",
    );
    // Self references.
    refused(
        insert(&w, "me", &[("supersedes_id", q("me"))]).await,
        "CHECK",
    );
}

#[tokio::test]
async fn project_must_belong_to_the_memorys_customer() {
    let w = world().await;
    let proj = |p: &str, c: &str| {
        vec![
            ("scope", q("project")),
            ("project_id", q(p)),
            ("customer_id", q(c)),
        ]
    };
    insert(&w, "ok", &proj(&w.a1, &w.acme)).await.unwrap();
    refused(
        insert(&w, "bad", &proj(&w.g1, &w.acme)).await,
        "project belongs to another customer",
    );
    refused(
        insert(&w, "none", &proj("no-such-project", &w.acme)).await,
        "project not found",
    );
    // Update: moving to another customer's project, and to a missing one.
    refused(
        update(
            &w,
            &format!(
                "UPDATE memories SET project_id = {} WHERE id = 'ok'",
                q(&w.g1)
            ),
        )
        .await,
        "project belongs to another customer",
    );
    refused(
        update(
            &w,
            "UPDATE memories SET project_id = 'no-such-project' WHERE id = 'ok'",
        )
        .await,
        "project not found",
    );
    // Same-customer move (what project-merge does) is accepted.
    update(
        &w,
        &format!(
            "UPDATE memories SET project_id = {} WHERE id = 'ok'",
            q(&w.a2)
        ),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn source_task_must_belong_to_the_memorys_customer() {
    let w = world().await;
    insert(&w, "ok", &[("source_task_id", q(&w.acme_task))])
        .await
        .unwrap();
    refused(
        insert(&w, "bad", &[("source_task_id", q(&w.globex_task))]).await,
        "source task belongs to another customer",
    );
    refused(
        update(
            &w,
            &format!(
                "UPDATE memories SET source_task_id = {} WHERE id = 'ok'",
                q(&w.globex_task)
            ),
        )
        .await,
        "source task belongs to another customer",
    );
    // Changing the customer under an existing source task is also refused.
    refused(
        update(
            &w,
            &format!(
                "UPDATE memories SET customer_id = {} WHERE id = 'ok'",
                q(&w.globex)
            ),
        )
        .await,
        "source task belongs to another customer",
    );
}

#[tokio::test]
async fn active_rows_need_a_trusted_accepting_verifier() {
    let w = world().await;
    insert(&w, "ok", &[("verified_by_actor_id", q(&w.agent))])
        .await
        .unwrap();
    for (name, actor) in [("held", &w.held), ("worker", &w.worker)] {
        refused(
            insert(&w, name, &[("verified_by_actor_id", q(actor))]).await,
            "active memory requires a trusted accepting verifier",
        );
    }
    // The same rows are fine while proposed, and activating them is refused.
    for (name, actor) in [("p-held", &w.held), ("p-worker", &w.worker)] {
        insert(
            &w,
            name,
            &[
                ("status", q("proposed")),
                ("verified_by_actor_id", q(actor)),
            ],
        )
        .await
        .unwrap();
        refused(
            update(
                &w,
                &format!("UPDATE memories SET status = 'active' WHERE id = '{name}'"),
            )
            .await,
            "active memory requires a trusted accepting verifier",
        );
    }
    // Changing the verifier of an active row to a held actor is refused.
    refused(
        update(
            &w,
            &format!(
                "UPDATE memories SET verified_by_actor_id = {} WHERE id = 'ok'",
                q(&w.held)
            ),
        )
        .await,
        "active memory requires a trusted accepting verifier",
    );
}

#[tokio::test]
async fn active_owner_memory_needs_a_human_verifier() {
    let w = world().await;
    insert(&w, "ok", &[("authority", q("owner"))])
        .await
        .unwrap();
    refused(
        insert(
            &w,
            "bad",
            &[
                ("authority", q("owner")),
                ("verified_by_actor_id", q(&w.agent)),
            ],
        )
        .await,
        "owner memory requires a human actor to activate",
    );
    // A proposed owner row activated by an agent is refused.
    insert(
        &w,
        "p",
        &[
            ("authority", q("owner")),
            ("status", q("proposed")),
            ("verified_by_actor_id", q(&w.agent)),
        ],
    )
    .await
    .unwrap();
    refused(
        update(&w, "UPDATE memories SET status = 'active' WHERE id = 'p'").await,
        "owner memory requires a human actor to activate",
    );
    // Raising an active agent row to owner authority is refused too.
    insert(&w, "a", &[("verified_by_actor_id", q(&w.agent))])
        .await
        .unwrap();
    refused(
        update(&w, "UPDATE memories SET authority = 'owner' WHERE id = 'a'").await,
        "owner memory requires a human actor to activate",
    );
}

#[tokio::test]
async fn active_user_memory_needs_that_users_human_verifier() {
    let w = world().await;
    let au = user_of(&w, &w.alice_human).await;
    let bu = user_of(&w, &w.bob_human).await;
    let user = |verifier: &str, uid: &str| {
        vec![
            ("scope", q("user")),
            ("user_id", q(uid)),
            ("customer_id", "NULL".into()),
            ("mem_type", q("feedback")),
            ("verified_by_actor_id", q(verifier)),
        ]
    };
    insert(&w, "ok", &user(&w.alice_human, &au)).await.unwrap();
    let why = "user-scoped memory requires that user's human actor to activate";
    // Another user's human, and the user's own agent.
    refused(insert(&w, "b1", &user(&w.bob_human, &au)).await, why);
    refused(insert(&w, "b2", &user(&w.agent, &au)).await, why);
    // Updating user_id on an active user row to another user is refused.
    refused(
        update(
            &w,
            &format!("UPDATE memories SET user_id = {} WHERE id = 'ok'", q(&bu)),
        )
        .await,
        why,
    );
    // Moving an active customer row to user scope with a non-user verifier.
    insert(&w, "c", &[]).await.unwrap();
    refused(
        update(
            &w,
            &format!(
                "UPDATE memories SET scope = 'user', user_id = {}, customer_id = NULL, \
                 mem_type = 'feedback' WHERE id = 'c'",
                q(&bu)
            ),
        )
        .await,
        why,
    );
}

#[tokio::test]
async fn actor_flag_changes_do_not_fail_later_staleness_or_retraction() {
    let w = world().await;
    insert(&w, "m", &[("authority", q("owner"))]).await.unwrap();
    sqlx::query("UPDATE actors SET can_accept = 0, intake = 'held' WHERE id = ?")
        .bind(&w.alice_human)
        .execute(w.svc.pool())
        .await
        .unwrap();
    update(
        &w,
        "UPDATE memories SET needs_verification = 1, stale_reason = 'old', updated_at = 9 \
         WHERE id = 'm'",
    )
    .await
    .unwrap();
    update(
        &w,
        &format!(
            "UPDATE memories SET status = 'retracted', retracted_at = 10, \
             retracted_by_actor_id = {}, retracted_reason = 'wrong' WHERE id = 'm'",
            q(&w.agent)
        ),
    )
    .await
    .unwrap();
}

#[tokio::test]
async fn superseded_by_rules() {
    let w = world().await;
    let sup = |by: &str| vec![("status", q("superseded")), ("superseded_by", q(by))];
    insert(&w, "active", &[]).await.unwrap();
    insert(&w, "prop", &[("status", q("proposed"))])
        .await
        .unwrap();
    // Insert: replacement is active (ok), proposed (refused).
    insert(&w, "old1", &sup("active")).await.unwrap();
    refused(
        insert(&w, "old2", &sup("prop")).await,
        "superseded_by cannot reference a proposed memory",
    );
    // Self reference.
    // (The BEFORE INSERT trigger reports it first as a cycle; the CHECK is the
    // second line.)
    refused(insert(&w, "self", &sup("self")).await, "cycle");
    refused(
        update(
            &w,
            "UPDATE memories SET status = 'superseded', superseded_by = 'active' \
             WHERE id = 'active'",
        )
        .await,
        "cycle",
    );
    // Update: point an active row's superseded_by at a proposed row.
    insert(&w, "x", &[]).await.unwrap();
    refused(
        update(
            &w,
            "UPDATE memories SET status = 'superseded', superseded_by = 'prop' WHERE id = 'x'",
        )
        .await,
        "superseded_by cannot reference a proposed memory",
    );
    // A referenced replacement cannot revert to proposed.
    refused(
        update(
            &w,
            "UPDATE memories SET status = 'proposed' WHERE id = 'active'",
        )
        .await,
        "replacement memory cannot revert to proposed",
    );
    // Control: an unreferenced active row can revert to proposed.
    update(&w, "UPDATE memories SET status = 'proposed' WHERE id = 'x'")
        .await
        .unwrap_or_else(|e| panic!("control: {e}"));
}

#[tokio::test]
async fn supersession_cycles_of_two_and_three_nodes_are_refused() {
    let w = world().await;
    // Chain a -> b -> c (a is superseded by b, b by c); c is active.
    insert(&w, "c", &[]).await.unwrap();
    insert(
        &w,
        "b",
        &[("status", q("superseded")), ("superseded_by", q("c"))],
    )
    .await
    .unwrap();
    insert(
        &w,
        "a",
        &[("status", q("superseded")), ("superseded_by", q("b"))],
    )
    .await
    .unwrap();
    // c superseded by a closes a 3-node cycle.
    refused(
        update(
            &w,
            "UPDATE memories SET status = 'superseded', superseded_by = 'a' WHERE id = 'c'",
        )
        .await,
        "supersession cycle",
    );
    // c superseded by b closes a 2-node cycle.
    refused(
        update(
            &w,
            "UPDATE memories SET status = 'superseded', superseded_by = 'b' WHERE id = 'c'",
        )
        .await,
        "supersession cycle",
    );
    // Control: a longer chain without a cycle is accepted.
    insert(
        &w,
        "z",
        &[("status", q("superseded")), ("superseded_by", q("a"))],
    )
    .await
    .unwrap();
}

/// Rows of a table that must be unchanged by a rollback.
async fn snapshot(pool: &SqlitePool) -> Vec<String> {
    let mut out = vec![];
    for sql in [
        "SELECT handle FROM users ORDER BY handle",
        "SELECT key FROM projects ORDER BY key",
        "SELECT title FROM tasks ORDER BY title",
    ] {
        let rows: Vec<String> = sqlx::query_scalar(sql).fetch_all(pool).await.unwrap();
        out.extend(rows);
    }
    out
}

/// The steps for 0040, 0039, 0038, 0037, 0036, 0035, 0034, 0033, 0032, 0031,
/// 0030, 0029, 0028, 0027, 0026, 0025, then 0024, as CHANGELOG.md gives them.
const ROLLBACK: &[&str] = &[
    "ALTER TABLE clients DROP COLUMN budget",
    "DELETE FROM _sqlx_migrations WHERE version = 40",
    "ALTER TABLE group_jobs DROP COLUMN ended_at",
    "DELETE FROM _sqlx_migrations WHERE version = 39",
    "DROP TABLE token_leases",
    "DELETE FROM _sqlx_migrations WHERE version = 38",
    "ALTER TABLE projects DROP COLUMN lead_allow_release",
    "DELETE FROM _sqlx_migrations WHERE version = 37",
    "DROP TABLE stuck_scanned_projects",
    "DROP TABLE stuck_scans",
    "DROP TABLE stuck_silences",
    "DROP INDEX stuck_findings_subject",
    "DROP INDEX stuck_findings_project",
    "DROP INDEX stuck_findings_open",
    "DROP TABLE stuck_findings",
    "DELETE FROM _sqlx_migrations WHERE version = 36",
    "ALTER TABLE handoffs DROP COLUMN drops_role",
    "DELETE FROM _sqlx_migrations WHERE version = 35",
    "ALTER TABLE handoffs DROP COLUMN role",
    "DELETE FROM _sqlx_migrations WHERE version = 34",
    "ALTER TABLE owner_questions DROP COLUMN kind",
    "DELETE FROM _sqlx_migrations WHERE version = 33",
    "DROP TRIGGER tasks_blocked_on_cleared",
    "ALTER TABLE tasks DROP COLUMN blocked_on",
    "DELETE FROM _sqlx_migrations WHERE version = 32",
    "DROP INDEX lead_alerts_open",
    "DROP TABLE lead_alerts",
    "ALTER TABLE projects DROP COLUMN lead_allow_merge",
    "ALTER TABLE projects DROP COLUMN lead_requires",
    "ALTER TABLE projects DROP COLUMN lead_enabled",
    "DROP INDEX clients_last_seen",
    "DROP TABLE clients",
    "DELETE FROM _sqlx_migrations WHERE version = 31",
    "DROP INDEX notifications_project",
    "DROP INDEX notifications_due",
    "DROP TABLE notifications",
    "DELETE FROM _sqlx_migrations WHERE version = 30",
    "DELETE FROM tokens WHERE kind IS NOT NULL",
    "ALTER TABLE tokens DROP COLUMN kind",
    "DROP INDEX owner_questions_state",
    "DROP TABLE owner_questions",
    "DELETE FROM _sqlx_migrations WHERE version = 29",
    "DROP TABLE lead_leases",
    "DELETE FROM _sqlx_migrations WHERE version = 28",
    "DELETE FROM tokens WHERE job_id IS NOT NULL",
    "DROP INDEX tokens_job_side",
    "ALTER TABLE tokens DROP COLUMN job_id",
    "ALTER TABLE tokens DROP COLUMN task_id",
    "ALTER TABLE tokens DROP COLUMN job_side",
    "ALTER TABLE tokens DROP COLUMN expires_at",
    "ALTER TABLE actors DROP COLUMN role",
    "ALTER TABLE tasks DROP COLUMN lease_session_id",
    "DELETE FROM _sqlx_migrations WHERE version = 27",
    "ALTER TABLE attempts DROP COLUMN agent_session_id",
    "DELETE FROM _sqlx_migrations WHERE version = 26",
    "DELETE FROM doc_sections_fts WHERE source = 'journal'",
    "DELETE FROM knowledge_fts_rowids WHERE source = 'journal'",
    "DROP TABLE journal_entries",
    "DROP TABLE journal_syncs",
    "DELETE FROM _sqlx_migrations WHERE version = 25",
    "DROP TABLE attempt_memories",
    "DROP TABLE memory_events",
    "DROP TABLE memories_fts",
    "DROP TABLE memories",
    "ALTER TABLE attempts DROP COLUMN memory_arm",
    "ALTER TABLE attempts DROP COLUMN memory_fetch_status",
    "ALTER TABLE tasks DROP COLUMN lease_suppress_memories",
    "DELETE FROM _sqlx_migrations WHERE version = 24",
];

/// The previous server version's view of the migrations: versions below 24.
fn previous_migrator() -> sqlx::migrate::Migrator {
    let mut m = sqlx::migrate!("./migrations");
    let before: Vec<_> = m
        .migrations
        .iter()
        .filter(|x| x.version < 24)
        .cloned()
        .collect();
    assert_eq!(before.len(), 23);
    m.migrations = Cow::Owned(before);
    m
}

#[tokio::test]
async fn documented_rollback_leaves_a_database_the_previous_version_accepts() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}?mode=rwc", dir.path().join("db").display());
    let before;
    {
        let w = world_at(&url).await;
        // A memory row, an event, a delivered-memory row, and the new columns
        // in use.
        insert(&w, "m1", &[]).await.unwrap();
        sqlx::query("INSERT INTO memory_events (memory_id, at, kind) VALUES ('m1', 1, 'x')")
            .execute(w.svc.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO memories_fts (memory_id, description, body) VALUES ('m1', 'd', 'b')",
        )
        .execute(w.svc.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempts (id, task_id, actor_id, agent, outcome, base_commit, \
             prompt_sha256, created_at, memory_arm, memory_fetch_status) \
             VALUES ('att1', ?, ?, 'claude-code', 'succeeded', 'deadbeef', 'sha', 1, \
             'treatment', 'ok')",
        )
        .bind(&w.acme_task)
        .bind(&w.worker)
        .execute(w.svc.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO attempt_memories (attempt_id, memory_id, position, bytes, delivered) \
             VALUES ('att1', 'm1', 0, 10, 1)",
        )
        .execute(w.svc.pool())
        .await
        .unwrap();
        sqlx::query("UPDATE tasks SET lease_suppress_memories = 1")
            .execute(w.svc.pool())
            .await
            .unwrap();
        // Populated migration 0025 tables and journal FTS rows so the 0025
        // rollback steps run against real data under PRAGMA foreign_keys = ON.
        sqlx::query(
            "INSERT INTO journal_syncs (project_id, repo, commit_sha, actor_id, synced_at) \
             VALUES (?, 'https://example.com/acme/a1.git', 'deadbeef', ?, 1)",
        )
        .bind(&w.a1)
        .bind(&w.worker)
        .execute(w.svc.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO journal_entries \
             (id, project_id, path, sha256, title, status, body) \
             VALUES ('je1', ?, 'docs/journal/2026-12-15-a.md', 'sha', 'A', 'shipped', 'body')",
        )
        .bind(&w.a1)
        .execute(w.svc.pool())
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO doc_sections_fts (source, source_id, task_id, title, heading, body) \
             VALUES ('journal', 'je1', '', 'A', '', 'body')",
        )
        .execute(w.svc.pool())
        .await
        .unwrap();
        let fts_rowid: i64 = sqlx::query_scalar("SELECT last_insert_rowid()")
            .fetch_one(w.svc.pool())
            .await
            .unwrap();
        sqlx::query(
            "INSERT INTO knowledge_fts_rowids (source, item_key, fts_rowid) \
             VALUES ('journal', 'je1', ?)",
        )
        .bind(fts_rowid)
        .execute(w.svc.pool())
        .await
        .unwrap();
        before = snapshot(w.svc.pool()).await;
        w.svc.pool().close().await;
    }
    let pool = sqlx::SqlitePool::connect(&url).await.unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&pool)
        .await
        .unwrap();
    // Control: before the documented steps, the previous version refuses.
    let err = previous_migrator().run(&pool).await.unwrap_err();
    assert!(
        err.to_string()
            .contains("migration 24 was previously applied"),
        "{err}"
    );

    // The steps, as a single connection with foreign keys on.
    let mut conn = pool.acquire().await.unwrap();
    sqlx::query("PRAGMA foreign_keys = ON")
        .execute(&mut *conn)
        .await
        .unwrap();
    for sql in ROLLBACK {
        sqlx::query(sqlx::AssertSqlSafe((*sql).to_string()))
            .execute(&mut *conn)
            .await
            .unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    drop(conn);
    previous_migrator().run(&pool).await.unwrap();
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master WHERE name LIKE 'memor%' OR name LIKE 'attempt_memor%'",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(tables.is_empty(), "{tables:?}");
    assert_eq!(snapshot(&pool).await, before);
    pool.close().await;

    // A later upgrade applies the migration again.
    let svc = Service::open(&url).await.unwrap();
    let n: i64 = sqlx::query_scalar("SELECT count(*) FROM memories")
        .fetch_one(svc.pool())
        .await
        .unwrap();
    assert_eq!(n, 0);
    assert_eq!(snapshot(svc.pool()).await, before);
}

#[tokio::test]
async fn foreign_keys_hold_on_the_new_tables() {
    let w = world().await;
    insert(&w, "m", &[]).await.unwrap();
    refused(
        insert(&w, "bad", &[("author_actor_id", q("nobody"))]).await,
        "FOREIGN KEY",
    );
    for sql in [
        "INSERT INTO memory_events (memory_id, at, kind) VALUES ('nope', 1, 'x')",
        "INSERT INTO attempt_memories (attempt_id, memory_id, position, bytes) VALUES ('nope', 'm', 0, 1)",
    ] {
        refused(update(&w, sql).await, "FOREIGN KEY");
    }
}
