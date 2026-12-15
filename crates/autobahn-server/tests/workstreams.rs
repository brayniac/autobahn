//! Workstreams and task labels (migration 0011, AB-119).

use autobahn_server::error::Error;
use autobahn_server::model::{Actor, TaskState, WorkstreamState};
use autobahn_server::service::{
    CatchUpQuery, NewTask, NewWorkstream, Service, TaskFilter, TaskPatch, WorkstreamPatch,
};

struct World {
    svc: Service,
    /// Member of acme.
    alice: Actor,
    /// Member of globex only.
    carol: Actor,
}

/// acme has projects WEB and APP; globex has OPS.
async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&alice, "acme", "WEB", "Website", "", None)
        .await
        .unwrap();
    svc.create_project(&alice, "acme", "APP", "App", "", None)
        .await
        .unwrap();
    svc.create_project(&carol, "globex", "OPS", "Ops", "", None)
        .await
        .unwrap();
    World { svc, alice, carol }
}

async fn workstream(w: &World, project: &str, slug: &str, done: Option<&str>) {
    w.svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: project.into(),
                slug: slug.into(),
                name: slug.replace('-', " "),
                goal: format!("The goal of {slug}."),
                done_condition: done.map(str::to_string),
                state: None,
            },
        )
        .await
        .unwrap();
}

async fn task_in(w: &World, title: &str, ws: Option<&str>, labels: &[&str]) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                workstream: ws.map(str::to_string),
                labels: labels.iter().map(|l| l.to_string()).collect(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

async fn set_state(w: &World, slug: &str, state: WorkstreamState) {
    w.svc
        .update_workstream(
            &w.alice,
            "WEB",
            slug,
            WorkstreamPatch {
                state: Some(state),
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn refs(tasks: &[autobahn_server::model::Task]) -> Vec<String> {
    tasks.iter().map(|t| t.reference.clone()).collect()
}

/// Migration 0011 on a database populated at version 10: existing tasks get
/// a null workstream and no labels, and both can be set afterwards.
#[tokio::test]
async fn migration_0011_leaves_existing_tasks_without_workstream_or_labels() {
    let dir = tempfile::tempdir().unwrap();
    let url = format!("sqlite://{}", dir.path().join("old.db").display());
    {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                url.parse::<sqlx::sqlite::SqliteConnectOptions>()
                    .unwrap()
                    .create_if_missing(true)
                    .foreign_keys(true),
            )
            .await
            .unwrap();
        sqlx::migrate!("./migrations")
            .run_to(10, &pool)
            .await
            .unwrap();
        let has_ws: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM sqlite_master WHERE name IN ('workstreams', 'task_labels')",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(has_ws, 0, "the database starts at version 10");
        for sql in [
            "INSERT INTO users (id, handle, display_name, created_at) VALUES ('u1', 'alice', 'Alice', 1)",
            "INSERT INTO actors (id, user_id, kind, name, created_at) VALUES ('a1', 'u1', 'human', 'alice', 1)",
            "INSERT INTO customers (id, slug, name, created_at) VALUES ('c1', 'acme', 'Acme', 1)",
            "INSERT INTO customer_members (customer_id, user_id) VALUES ('c1', 'u1')",
            "INSERT INTO projects (id, customer_id, key, name, next_number, created_at, updated_at) \
             VALUES ('p1', 'c1', 'WEB', 'Website', 3, 1, 1)",
            "INSERT INTO tasks (id, project_id, number, title, state, created_by, created_at, updated_at) \
             VALUES ('t1', 'p1', 1, 'old one', 'ready', 'a1', 1, 1)",
            "INSERT INTO tasks (id, project_id, number, title, state, created_by, created_at, updated_at) \
             VALUES ('t2', 'p1', 2, 'old two', 'done', 'a1', 1, 1)",
        ] {
            sqlx::query(sql).execute(&pool).await.unwrap();
        }
        pool.close().await;
    }

    let svc = Service::open(&url).await.unwrap();
    let (alice, _) = svc.create_token("alice", None, "t").await.unwrap();
    let all = svc
        .search_tasks(
            &alice,
            &TaskFilter {
                project: Some("WEB".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(all.len(), 2);
    for t in &all {
        assert_eq!(t.workstream, None, "{}", t.reference);
        assert!(t.labels.is_empty(), "{}", t.reference);
    }
    let d = svc.get_task(&alice, "WEB-1").await.unwrap();
    assert_eq!(d.task.workstream, None);
    assert!(d.task.labels.is_empty());

    // The new columns and tables work on the migrated database.
    svc.create_workstream(
        &alice,
        NewWorkstream {
            project: "WEB".into(),
            slug: "launch".into(),
            name: "Launch".into(),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let t = svc
        .update_task(
            &alice,
            "WEB-1",
            TaskPatch {
                workstream: Some("launch".into()),
                labels: Some(vec!["bug".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("launch"));
    assert_eq!(t.labels, vec!["bug"]);
    let ws = svc.list_workstreams(&alice, "WEB", None).await.unwrap();
    assert_eq!((ws[0].open_tasks, ws[0].done_tasks), (1, 0));
}

#[tokio::test]
async fn create_update_and_list_workstreams() {
    let w = world().await;
    let created = w
        .svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: "web".into(),
                slug: "inference-gateway".into(),
                name: "Inference gateway".into(),
                goal: "Route every inference call through one gateway.".into(),
                done_condition: Some("  All workers use the gateway.  ".into()),
                state: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(created.project, "WEB");
    assert_eq!(created.state, "active");
    assert_eq!(
        created.done_condition.as_deref(),
        Some("All workers use the gateway.")
    );
    assert_eq!((created.open_tasks, created.done_tasks), (0, 0));

    // A standing workstream: an empty done condition is stored as none.
    w.svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: "WEB".into(),
                slug: "reliability".into(),
                name: "Reliability".into(),
                done_condition: Some("".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // Same slug in the same project conflicts; in another project it does not.
    let dup = w
        .svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: "WEB".into(),
                slug: "reliability".into(),
                name: "Again".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(dup, Err(Error::Conflict(_))), "{dup:?}");
    workstream(&w, "APP", "reliability", None).await;

    for bad in ["", "under_score", "-lead", "with space", &"x".repeat(41)] {
        let r = w
            .svc
            .create_workstream(
                &w.alice,
                NewWorkstream {
                    project: "WEB".into(),
                    slug: bad.into(),
                    name: "n".into(),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(r, Err(Error::Invalid(_))), "{bad:?}: {r:?}");
    }

    // A customer the caller cannot see is not found.
    let hidden = w
        .svc
        .create_workstream(
            &w.carol,
            NewWorkstream {
                project: "WEB".into(),
                slug: "x".into(),
                name: "x".into(),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(hidden, Err(Error::NotFound(_))), "{hidden:?}");

    let updated = w
        .svc
        .update_workstream(
            &w.alice,
            "WEB",
            "inference-gateway",
            WorkstreamPatch {
                name: Some("Gateway".into()),
                goal: Some("New goal.".into()),
                done_condition: Some("".into()),
                state: Some(WorkstreamState::Paused),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.name, "Gateway");
    assert_eq!(updated.goal, "New goal.");
    assert_eq!(updated.done_condition, None, "empty string clears it");
    assert_eq!(updated.state, "paused");

    // Slugs are lower-cased: "Mixed-Case" is stored as "mixed-case", and
    // the tools find it by either spelling.
    let mixed = w
        .svc
        .create_workstream(
            &w.alice,
            NewWorkstream {
                project: "APP".into(),
                slug: " Mixed-Case ".into(),
                name: "Mixed".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(mixed.slug, "mixed-case");
    let renamed = w
        .svc
        .update_workstream(
            &w.alice,
            "APP",
            "MIXED-case",
            WorkstreamPatch {
                name: Some("Renamed".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(renamed.slug, "mixed-case");

    let missing = w
        .svc
        .update_workstream(&w.alice, "WEB", "nope", WorkstreamPatch::default())
        .await;
    assert!(matches!(missing, Err(Error::NotFound(_))), "{missing:?}");

    // Counts: open is not done/canceled, done is done.
    let a = task_in(&w, "a", Some("reliability"), &[]).await;
    let b = task_in(&w, "b", Some("reliability"), &[]).await;
    task_in(&w, "c", Some("reliability"), &[]).await;
    for (r, s) in [(&a, TaskState::Done), (&b, TaskState::Canceled)] {
        w.svc
            .update_task(
                &w.alice,
                r,
                TaskPatch {
                    state: Some(s),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    let list = w.svc.list_workstreams(&w.alice, "WEB", None).await.unwrap();
    let got: Vec<(&str, &str, i64, i64)> = list
        .iter()
        .map(|x| {
            (
                x.slug.as_str(),
                x.state.as_str(),
                x.open_tasks,
                x.done_tasks,
            )
        })
        .collect();
    assert_eq!(
        got,
        vec![
            ("reliability", "active", 1, 1),
            ("inference-gateway", "paused", 0, 0),
        ],
        "active before paused; only WEB's workstreams"
    );
    let paused = w
        .svc
        .list_workstreams(&w.alice, "WEB", Some(WorkstreamState::Paused))
        .await
        .unwrap();
    assert_eq!(paused.len(), 1);
    assert_eq!(paused[0].slug, "inference-gateway");

    // Both changes are in the project activity feed.
    let events = w
        .svc
        .recent_activity(&w.alice, None, Some("WEB"), 100, false)
        .await
        .unwrap();
    let ws_events: Vec<(&str, serde_json::Value)> = events
        .iter()
        .filter(|e| e.kind.starts_with("workstream_"))
        .map(|e| (e.kind.as_str(), e.data["workstream"].clone()))
        .collect();
    assert_eq!(
        ws_events,
        vec![
            ("workstream_updated", serde_json::json!("inference-gateway")),
            ("workstream_created", serde_json::json!("reliability")),
            ("workstream_created", serde_json::json!("inference-gateway")),
        ]
    );
    let upd = events
        .iter()
        .find(|e| e.kind == "workstream_updated")
        .unwrap();
    assert_eq!(
        upd.data["state"],
        serde_json::json!({ "from": "active", "to": "paused" })
    );
    assert_eq!(upd.data["done_condition"], serde_json::Value::Null);

    // catch_up reports both kinds.
    let cu = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(0),
                after_event: None,
                projects: vec!["WEB".into()],
                limit: None,
            },
        )
        .await
        .unwrap();
    let kinds: Vec<&str> = cu.events.iter().map(|e| e.kind.as_str()).collect();
    assert!(kinds.contains(&"workstream_created"), "{kinds:?}");
    assert!(kinds.contains(&"workstream_updated"), "{kinds:?}");
}

#[tokio::test]
async fn task_workstream_and_labels_are_set_cleared_and_recorded() {
    let w = world().await;
    workstream(&w, "WEB", "launch", Some("Site is live.")).await;
    workstream(&w, "WEB", "seo", None).await;
    let r = task_in(&w, "a", Some("launch"), &[" Bug ", "perf", "bug"]).await;
    let d = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(d.task.workstream.as_deref(), Some("launch"));
    assert_eq!(
        d.task.labels,
        vec!["bug", "perf"],
        "trimmed, lower-cased, deduplicated, sorted"
    );
    assert_eq!(d.history[0].kind, "task_created");
    assert_eq!(d.history[0].data["workstream"], "launch");
    assert_eq!(
        d.history[0].data["labels"],
        serde_json::json!(["bug", "perf"])
    );

    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("seo".into()),
                labels: Some(vec!["docs".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("seo"));
    assert_eq!(t.labels, vec!["docs"]);

    // Leaving both out changes neither.
    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                priority: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("seo"));
    assert_eq!(t.labels, vec!["docs"]);

    // Setting the same workstream (by another spelling) and the same labels
    // records neither.
    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("SEO".into()),
                labels: Some(vec!["DOCS".into()]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream.as_deref(), Some("seo"));
    assert_eq!(t.labels, vec!["docs"]);

    let t = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("".into()),
                labels: Some(vec![]),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(t.workstream, None);
    assert!(t.labels.is_empty());

    let d = w.svc.get_task(&w.alice, &r).await.unwrap();
    let updates: Vec<&serde_json::Value> = d
        .history
        .iter()
        .filter(|e| e.kind == "task_updated")
        .map(|e| &e.data)
        .collect();
    assert_eq!(updates.len(), 4);
    assert_eq!(
        updates[0]["workstream"],
        serde_json::json!({ "from": "launch", "to": "seo" })
    );
    assert_eq!(
        updates[0]["labels"],
        serde_json::json!({ "from": ["bug", "perf"], "to": ["docs"] })
    );
    assert!(updates[1].get("workstream").is_none());
    assert!(updates[1].get("labels").is_none());
    assert!(
        updates[2].get("workstream").is_none(),
        "unchanged workstream: {}",
        updates[2]
    );
    assert!(
        updates[2].get("labels").is_none(),
        "unchanged labels: {}",
        updates[2]
    );
    assert_eq!(
        updates[3]["workstream"],
        serde_json::json!({ "from": "seo", "to": null })
    );
    assert_eq!(
        updates[3]["labels"],
        serde_json::json!({ "from": ["docs"], "to": [] })
    );

    // The task's updates are in the project activity feed too.
    let feed = w
        .svc
        .recent_activity(&w.alice, None, Some("WEB"), 100, false)
        .await
        .unwrap();
    assert_eq!(
        feed.iter()
            .filter(|e| e.kind == "task_updated" && e.task.as_deref() == Some(r.as_str()))
            .count(),
        4
    );

    // Bad labels are refused, and nothing changes.
    for bad in [
        vec!["has space".to_string()],
        vec!["".to_string()],
        vec!["x".repeat(33)],
        (0..11).map(|i| format!("l{i}")).collect(),
    ] {
        let res = w
            .svc
            .update_task(
                &w.alice,
                &r,
                TaskPatch {
                    labels: Some(bad.clone()),
                    ..Default::default()
                },
            )
            .await;
        assert!(matches!(res, Err(Error::Invalid(_))), "{bad:?}: {res:?}");
    }
    let missing = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("nope".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(missing, Err(Error::NotFound(_))), "{missing:?}");
}

#[tokio::test]
async fn a_workstream_from_another_project_is_refused() {
    let w = world().await;
    workstream(&w, "APP", "mobile", None).await;
    let r = task_in(&w, "a", None, &[]).await;

    let upd = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("mobile".into()),
                ..Default::default()
            },
        )
        .await;
    match upd {
        Err(Error::Invalid(m)) => {
            assert!(m.contains("belongs to project APP, not WEB"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    let create = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "b".into(),
                workstream: Some("mobile".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(create, Err(Error::Invalid(_))), "{create:?}");
    assert_eq!(
        w.svc
            .search_tasks(&w.alice, &TaskFilter::default())
            .await
            .unwrap()
            .len(),
        1,
        "the refused create made no task"
    );

    // A workstream in a customer the caller cannot see is reported as not
    // found, so its project is not disclosed.
    w.svc
        .create_workstream(
            &w.carol,
            NewWorkstream {
                project: "OPS".into(),
                slug: "oncall".into(),
                name: "On-call".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let hidden = w
        .svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                workstream: Some("oncall".into()),
                ..Default::default()
            },
        )
        .await;
    match hidden {
        Err(Error::NotFound(m)) => assert!(!m.contains("OPS"), "{m}"),
        other => panic!("{other:?}"),
    }

    // The database refuses it for a writer that skips the service.
    let raw = sqlx::query(
        "UPDATE tasks SET workstream_id = (SELECT id FROM workstreams WHERE slug = 'mobile') \
         WHERE number = 1 AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .execute(w.svc.pool())
    .await;
    let msg = raw.unwrap_err().to_string();
    assert!(
        msg.contains("workstream belongs to another project"),
        "{msg}"
    );

    // The insert trigger: a new WEB task carrying APP's workstream.
    let insert = |ws: String| {
        let pool = w.svc.pool().clone();
        let actor = w.alice.id.clone();
        async move {
            sqlx::query(
                "INSERT INTO tasks (id, project_id, number, title, state, workstream_id, created_by, created_at, updated_at) \
                 VALUES ('raw', (SELECT id FROM projects WHERE key = 'WEB'), 99, 'raw', 'ready', ?, ?, 1, 1)",
            )
            .bind(ws)
            .bind(actor)
            .execute(&pool)
            .await
        }
    };
    let ws_id: String = sqlx::query_scalar("SELECT id FROM workstreams WHERE slug = 'mobile'")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    let msg = insert(ws_id).await.unwrap_err().to_string();
    assert!(
        msg.contains("workstream belongs to another project"),
        "{msg}"
    );
    // A workstream_id that names no workstream is reported as not found,
    // by both triggers.
    let msg = insert("no-such-id".into()).await.unwrap_err().to_string();
    assert!(msg.contains("workstream not found"), "{msg}");
    let raw = sqlx::query(
        "UPDATE tasks SET workstream_id = 'no-such-id' \
         WHERE number = 1 AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .execute(w.svc.pool())
    .await;
    let msg = raw.unwrap_err().to_string();
    assert!(msg.contains("workstream not found"), "{msg}");

    // Moving a task to another project while it keeps its workstream is
    // refused too: put a WEB task in WEB's workstream, then move it to APP.
    workstream(&w, "WEB", "site", None).await;
    let moved = task_in(&w, "moved", Some("site"), &[]).await;
    let number: i64 = moved.trim_start_matches("WEB-").parse().unwrap();
    let raw = sqlx::query(
        "UPDATE tasks SET project_id = (SELECT id FROM projects WHERE key = 'APP') \
         WHERE number = ? AND project_id = (SELECT id FROM projects WHERE key = 'WEB')",
    )
    .bind(number)
    .execute(w.svc.pool())
    .await;
    let msg = raw.unwrap_err().to_string();
    assert!(
        msg.contains("workstream belongs to another project"),
        "{msg}"
    );
}

/// Error messages name the project's current key, not an old key the caller
/// passed.
#[tokio::test]
async fn errors_name_the_current_project_key() {
    let w = world().await;
    workstream(&w, "APP", "mobile", None).await;
    w.svc.rename_project("WEB", "SITE", false).await.unwrap();

    let create = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "web".into(),
                title: "b".into(),
                workstream: Some("mobile".into()),
                ..Default::default()
            },
        )
        .await;
    match create {
        Err(Error::Invalid(m)) => {
            assert!(m.contains("belongs to project APP, not SITE"), "{m}")
        }
        other => panic!("{other:?}"),
    }
    let missing = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "web".into(),
                title: "b".into(),
                workstream: Some("nope".into()),
                ..Default::default()
            },
        )
        .await;
    match missing {
        Err(Error::NotFound(m)) => assert!(m.contains("in project SITE"), "{m}"),
        other => panic!("{other:?}"),
    }
    let upd = w
        .svc
        .update_workstream(&w.alice, "web", "nope", WorkstreamPatch::default())
        .await;
    match upd {
        Err(Error::NotFound(m)) => assert!(m.contains("in project SITE"), "{m}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn search_tasks_filters_by_workstream_and_label() {
    let w = world().await;
    workstream(&w, "WEB", "launch", None).await;
    workstream(&w, "WEB", "seo", None).await;
    workstream(&w, "APP", "launch", None).await;
    let a = task_in(&w, "a", Some("launch"), &["bug"]).await;
    let b = task_in(&w, "b", Some("launch"), &["perf"]).await;
    let c = task_in(&w, "c", Some("seo"), &["bug", "docs"]).await;
    let d = task_in(&w, "d", None, &["bug"]).await;
    let app = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "APP".into(),
                title: "app".into(),
                workstream: Some("launch".into()),
                labels: vec!["bug".into()],
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;

    let search = |project: Option<&str>, ws: Option<&str>, label: Option<&str>| {
        let f = TaskFilter {
            project: project.map(str::to_string),
            workstream: ws.map(str::to_string),
            label: label.map(str::to_string),
            ..Default::default()
        };
        let svc = w.svc.clone();
        let alice = w.alice.clone();
        async move {
            let mut r = refs(&svc.search_tasks(&alice, &f).await.unwrap());
            r.sort();
            r
        }
    };
    let sorted = |mut v: Vec<&String>| {
        v.sort();
        v.into_iter().cloned().collect::<Vec<String>>()
    };

    assert_eq!(
        search(Some("WEB"), Some("launch"), None).await,
        sorted(vec![&a, &b])
    );
    assert_eq!(
        search(None, Some("launch"), None).await,
        sorted(vec![&a, &b, &app]),
        "without a project, the slug matches in every visible project"
    );
    assert_eq!(
        search(Some("WEB"), Some(""), None).await,
        vec![d.clone()],
        "empty string: tasks with no workstream"
    );
    assert_eq!(
        search(Some("WEB"), None, Some("bug")).await,
        sorted(vec![&a, &c, &d])
    );
    assert_eq!(
        search(Some("WEB"), None, Some(" BUG ")).await,
        sorted(vec![&a, &c, &d]),
        "the label filter is trimmed and lower-cased like labels"
    );
    assert_eq!(
        search(Some("WEB"), Some("launch"), Some("bug")).await,
        vec![a.clone()],
        "both filters apply together"
    );
    assert_eq!(
        search(Some("WEB"), Some(" Launch "), None).await,
        sorted(vec![&a, &b]),
        "the workstream filter is trimmed and lower-cased like slugs"
    );
    let bad = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                workstream: Some("not a slug".into()),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(bad, Err(Error::Invalid(_))), "{bad:?}");
    assert!(search(Some("WEB"), None, Some("nope")).await.is_empty());
    assert!(search(Some("WEB"), Some("nope"), None).await.is_empty());
}

#[tokio::test]
async fn project_brief_groups_open_tasks_by_workstream() {
    let w = world().await;
    workstream(&w, "WEB", "zeta", None).await;
    workstream(&w, "WEB", "alpha", Some("done when done")).await;
    workstream(&w, "WEB", "empty", None).await;
    workstream(&w, "WEB", "parked", None).await;
    workstream(&w, "WEB", "finished", None).await;
    workstream(&w, "WEB", "closed", None).await;
    set_state(&w, "parked", WorkstreamState::Paused).await;
    set_state(&w, "finished", WorkstreamState::Done).await;
    set_state(&w, "closed", WorkstreamState::Done).await;

    let z1 = task_in(&w, "z1", Some("zeta"), &[]).await;
    let a1 = task_in(&w, "a1", Some("alpha"), &[]).await;
    let a2 = task_in(&w, "a2", Some("alpha"), &[]).await;
    let a_done = task_in(&w, "a-done", Some("alpha"), &[]).await;
    let none = task_in(&w, "none", None, &[]).await;
    let p1 = task_in(&w, "p1", Some("parked"), &[]).await;
    let f1 = task_in(&w, "f1", Some("finished"), &[]).await;
    let c_done = task_in(&w, "c-done", Some("closed"), &[]).await;
    for r in [&a_done, &c_done] {
        w.svc
            .update_task(
                &w.alice,
                r,
                TaskPatch {
                    state: Some(TaskState::Done),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }
    // Claiming a2 puts it first within alpha (in_progress sorts first).
    w.svc.claim_task(&w.alice, &a2, None, None).await.unwrap();

    let b = w.svc.project_brief(&w.alice, "WEB").await.unwrap();
    // open_tasks is the flat project-wide list, in state then priority
    // order, holding every open task once, paused workstreams included.
    let open = refs(&b.open_tasks);
    assert_eq!(open[0], a2, "in_progress sorts first across workstreams");
    let mut open_sorted = open.clone();
    open_sorted.sort();
    let mut want = vec![
        z1.clone(),
        a1.clone(),
        a2.clone(),
        none.clone(),
        p1.clone(),
        f1.clone(),
    ];
    want.sort();
    assert_eq!(open_sorted, want);
    let groups: Vec<(Option<String>, Vec<String>)> = b
        .by_workstream
        .iter()
        .map(|g| {
            (
                g.workstream.as_ref().map(|x| x.slug.clone()),
                g.tasks.clone(),
            )
        })
        .collect();
    assert_eq!(
        groups,
        vec![
            (Some("alpha".into()), vec![a2.clone(), a1.clone()]),
            (Some("empty".into()), vec![]),
            (Some("zeta".into()), vec![z1.clone()]),
            (Some("finished".into()), vec![f1.clone()]),
            (None, vec![none.clone()]),
        ],
        "active by name (empty ones too), then done ones with open tasks, then no workstream last; \
         a done workstream with nothing open is left out"
    );
    let alpha = b.by_workstream[0].workstream.as_ref().unwrap();
    assert_eq!((alpha.open_tasks, alpha.done_tasks), (2, 1));

    let paused: Vec<(String, Vec<String>)> = b
        .paused_workstreams
        .iter()
        .map(|g| (g.workstream.as_ref().unwrap().slug.clone(), g.tasks.clone()))
        .collect();
    assert_eq!(paused, vec![("parked".to_string(), vec![p1.clone()])]);

    // With every task in a workstream there is no null group.
    let w2 = world().await;
    workstream(&w2, "WEB", "only", None).await;
    task_in(&w2, "x", Some("only"), &[]).await;
    let b2 = w2.svc.project_brief(&w2.alice, "WEB").await.unwrap();
    assert_eq!(b2.by_workstream.len(), 1);
    assert!(b2.by_workstream[0].workstream.is_some());
    assert!(b2.paused_workstreams.is_empty());
}
