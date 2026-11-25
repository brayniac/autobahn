use autobahn_server::error::Error;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{DocScope, NewTask, Service, TaskFilter, TaskPatch};

struct World {
    svc: Service,
    /// Admin, not a member of any customer.
    admin: Actor,
    /// Member of acme.
    alice: Actor,
    /// alice's agent.
    alice_bot: Actor,
    /// Member of acme.
    bob: Actor,
    /// Member of globex only.
    carol: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let admin = svc.create_user("root", "Root", true).await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (alice_bot, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    svc.create_project(&alice, "acme", "web", "Website", "The marketing site")
        .await
        .unwrap();
    svc.create_project(&carol, "globex", "OPS", "Ops", "")
        .await
        .unwrap();
    World {
        svc,
        admin,
        alice,
        alice_bot,
        bob,
        carol,
    }
}

async fn task(w: &World, title: &str) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: title.into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

/// Force a task's lease into the past, as if its holder stopped renewing.
async fn expire_lease(w: &World, reference: &str) {
    let number: i64 = reference.rsplit_once('-').unwrap().1.parse().unwrap();
    let n = sqlx::query(
        "UPDATE tasks SET lease_expires_at = 1 WHERE number = ? AND lease_actor_id IS NOT NULL",
    )
    .bind(number)
    .execute(w.svc.pool())
    .await
    .unwrap()
    .rows_affected();
    assert_eq!(n, 1);
}

#[tokio::test]
async fn project_keys_are_uppercased_and_tasks_numbered_per_project() {
    let w = world().await;
    assert_eq!(task(&w, "one").await, "WEB-1");
    assert_eq!(task(&w, "two").await, "WEB-2");
    let ops = w
        .svc
        .create_task(
            &w.carol,
            NewTask {
                project: "ops".into(),
                title: "x".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(ops.reference, "OPS-1");
    assert_eq!(ops.state, "backlog");
}

#[tokio::test]
async fn non_members_cannot_see_a_customer() {
    let w = world().await;
    let r = task(&w, "secret").await;
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "notes",
            "Notes",
            "acme secret",
            "",
            None,
        )
        .await
        .unwrap();

    // carol is in globex only.
    assert!(matches!(
        w.svc.resolve_task(&w.carol, &r).await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        w.svc.project_brief(&w.carol, "WEB").await,
        Err(Error::NotFound(_))
    ));
    assert!(matches!(
        w.svc.resolve_customer(&w.carol, "acme").await,
        Err(Error::NotFound(_))
    ));
    let projects = w.svc.list_projects(&w.carol, None, true).await.unwrap();
    assert_eq!(
        projects.iter().map(|p| p.key.as_str()).collect::<Vec<_>>(),
        ["OPS"]
    );
    let hits = w
        .svc
        .search_knowledge(&w.carol, "secret", &DocScope::default(), 10)
        .await
        .unwrap();
    assert!(hits.is_empty());
    let tasks = w
        .svc
        .search_tasks(
            &w.carol,
            &TaskFilter {
                query: Some("secret".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(tasks.is_empty());
    let events = w
        .svc
        .recent_activity(&w.carol, None, None, 100)
        .await
        .unwrap();
    assert!(events.iter().all(|e| e.customer == "globex"), "{events:?}");

    // An agent has its user's access; an admin sees everything.
    assert!(w.svc.resolve_task(&w.alice_bot, &r).await.is_ok());
    assert!(w.svc.resolve_task(&w.admin, &r).await.is_ok());
    assert_eq!(
        w.svc
            .search_knowledge(&w.admin, "secret", &DocScope::default(), 10)
            .await
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn only_admins_create_customers() {
    let w = world().await;
    assert!(matches!(
        w.svc.create_customer(Some(&w.alice), "x", "X").await,
        Err(Error::Forbidden(_))
    ));
    assert!(
        w.svc
            .create_customer(Some(&w.admin), "x", "X")
            .await
            .is_ok()
    );
}

#[tokio::test]
async fn claim_is_exclusive_until_released() {
    let w = world().await;
    let r = task(&w, "build it").await;

    let t = w.svc.claim_task(&w.alice_bot, &r, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.assignee.as_deref(), Some("alice/claude-code"));
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));

    // A second actor, even the same user's human actor, cannot claim it.
    let err = w.svc.claim_task(&w.bob, &r, None).await.unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("leased by alice/claude-code")),
        "{err}"
    );
    assert!(matches!(
        w.svc.claim_task(&w.alice, &r, None).await,
        Err(Error::Conflict(_))
    ));

    // The holder can renew.
    assert!(w.svc.claim_task(&w.alice_bot, &r, Some(60)).await.is_ok());

    // Bob cannot release or complete it.
    assert!(matches!(
        w.svc.release_task(&w.bob, &r, None, None, false).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "done", None).await,
        Err(Error::Conflict(_))
    ));

    let t = w
        .svc
        .release_task(&w.alice_bot, &r, None, Some("stuck on auth"), false)
        .await
        .unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
    assert_eq!(t.lease_holder, None);

    let t = w.svc.claim_task(&w.bob, &r, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));

    let kinds: Vec<String> = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .into_iter()
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "task_created",
            "task_claimed",
            "lease_renewed",
            "task_released",
            "task_claimed"
        ]
    );
}

#[tokio::test]
async fn expired_lease_can_be_taken_and_is_swept() {
    let w = world().await;
    let r = task(&w, "build it").await;
    w.svc.claim_task(&w.alice_bot, &r, None).await.unwrap();
    expire_lease(&w, &r).await;

    // Bob can take an expired lease before the sweeper runs.
    let t = w.svc.claim_task(&w.bob, &r, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));

    // The sweeper returns an expired in_progress task to ready, unassigned.
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let detail = w.svc.get_task(&w.alice, &r).await.unwrap();
    assert_eq!(detail.task.state, "ready");
    assert_eq!(detail.task.assignee, None);
    assert_eq!(detail.task.lease_holder, None);
    let last = detail.history.last().unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(last.actor, None);
    assert_eq!(last.data["holder"], "bob");

    // Nothing left to sweep; a live lease is untouched.
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 0);
    w.svc.claim_task(&w.alice, &r, None).await.unwrap();
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 0);
}

#[tokio::test]
async fn sweeper_keeps_state_of_a_task_not_in_progress() {
    let w = world().await;
    let r = task(&w, "review me").await;
    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                state: Some(TaskState::Review),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Claiming a review task keeps it in review.
    let t = w.svc.claim_task(&w.bob, &r, None).await.unwrap();
    assert_eq!(t.state, "review");
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn log_progress_extends_but_never_shortens_the_lease() {
    let w = world().await;
    let r = task(&w, "x").await;
    let long = w
        .svc
        .claim_task(&w.alice, &r, Some(240))
        .await
        .unwrap()
        .lease_expires_at
        .unwrap();
    let after = w
        .svc
        .log_progress(&w.alice, &r, "halfway")
        .await
        .unwrap()
        .lease_expires_at
        .unwrap();
    assert_eq!(after, long);

    expire_lease(&w, &r).await;
    let renewed = w
        .svc
        .log_progress(&w.alice, &r, "still going")
        .await
        .unwrap()
        .lease_expires_at
        .unwrap();
    assert!(renewed > autobahn_server::model::ts::now() + 29 * 60_000);

    // A note from a non-holder does not touch the lease.
    let t = w.svc.log_progress(&w.bob, &r, "fyi").await.unwrap();
    assert_eq!(t.lease_expires_at, Some(renewed));
}

#[tokio::test]
async fn update_respects_lease_unless_forced() {
    let w = world().await;
    let r = task(&w, "x").await;
    w.svc.claim_task(&w.alice_bot, &r, None).await.unwrap();

    let patch = TaskPatch {
        state: Some(TaskState::Blocked),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.bob, &r, patch.clone()).await,
        Err(Error::Conflict(_))
    ));

    let t = w
        .svc
        .update_task(
            &w.bob,
            &r,
            TaskPatch {
                force: true,
                ..patch
            },
        )
        .await
        .unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.lease_holder, None);
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.data["forced_over_lease"], "alice/claude-code");

    // in_progress is only reachable through claim_task.
    let p = TaskPatch {
        state: Some(TaskState::InProgress),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.bob, &r, p).await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn assignee_must_have_access_to_the_customer() {
    let w = world().await;
    let r = task(&w, "x").await;
    let assign = |name: &str| TaskPatch {
        assignee: Some(name.into()),
        ..Default::default()
    };
    assert!(matches!(
        w.svc.update_task(&w.alice, &r, assign("carol")).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.update_task(&w.alice, &r, assign("nobody")).await,
        Err(Error::NotFound(_))
    ));
    let t = w
        .svc
        .update_task(&w.alice, &r, assign("alice/claude-code"))
        .await
        .unwrap();
    assert_eq!(t.assignee.as_deref(), Some("alice/claude-code"));
    let t = w.svc.update_task(&w.alice, &r, assign("")).await.unwrap();
    assert_eq!(t.assignee, None);
}

#[tokio::test]
async fn complete_records_summary_and_closes() {
    let w = world().await;
    let r = task(&w, "x").await;
    // Completing an unleased task is allowed and assigns it to the completer.
    let t = w
        .svc
        .complete_task(&w.bob, &r, "fixed in #12", None)
        .await
        .unwrap();
    assert_eq!(t.state, "done");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "again", None).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.claim_task(&w.bob, &r, None).await,
        Err(Error::Conflict(_))
    ));
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.data["summary"], "fixed in #12");
}

#[tokio::test]
async fn search_and_mine() {
    let w = world().await;
    let a = task(&w, "Migrate the database to postgres").await;
    let _b = task(&w, "Fix header layout").await;
    let found = w
        .svc
        .search_tasks(
            &w.bob,
            &TaskFilter {
                query: Some("postg".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        found
            .iter()
            .map(|t| t.reference.as_str())
            .collect::<Vec<_>>(),
        [a.as_str()]
    );

    // FTS5 syntax in user input is quoted, not interpreted.
    for q in ["\"unterminated", "NEAR(", "a OR", "*", "col:x"] {
        w.svc
            .search_tasks(
                &w.bob,
                &TaskFilter {
                    query: Some(q.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_or_else(|e| panic!("{q:?}: {e}"));
    }

    // "mine" includes tasks held by any of the user's actors.
    w.svc.claim_task(&w.alice_bot, &a, None).await.unwrap();
    let mine = w
        .svc
        .search_tasks(
            &w.alice,
            &TaskFilter {
                mine: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(mine.len(), 1);
    let bobs = w
        .svc
        .search_tasks(
            &w.bob,
            &TaskFilter {
                mine: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert!(bobs.is_empty());
}

#[tokio::test]
async fn doc_versions_and_conflicts() {
    let w = world().await;
    let scope = DocScope {
        project: Some("WEB".into()),
        customer: None,
    };
    let v1 = w
        .svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "run make deploy",
            "first",
            Some(0),
        )
        .await
        .unwrap();
    assert_eq!(v1.version, 1);
    let v2 = w
        .svc
        .write_doc(
            &w.bob,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "run make ship",
            "",
            Some(1),
        )
        .await
        .unwrap();
    assert_eq!(v2.version, 2);
    assert_eq!(v2.updated_by, "bob");

    // A writer who read version 1 is told it changed.
    let err = w
        .svc
        .write_doc(
            &w.alice,
            &scope,
            "runbooks/deploy",
            "Deploy",
            "x",
            "",
            Some(1),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("version 2")),
        "{err}"
    );
    // Creating with base_version 0 when it exists also conflicts.
    assert!(matches!(
        w.svc
            .write_doc(
                &w.alice,
                &scope,
                "runbooks/deploy",
                "Deploy",
                "x",
                "",
                Some(0)
            )
            .await,
        Err(Error::Conflict(_))
    ));

    let old = w
        .svc
        .read_doc(&w.alice, &scope, "runbooks/deploy", Some(1))
        .await
        .unwrap();
    assert_eq!(old.body, "run make deploy");
    assert_eq!(old.summary.updated_by, "alice");
    let cur = w
        .svc
        .read_doc(&w.alice, &scope, "runbooks/deploy", None)
        .await
        .unwrap();
    assert_eq!(cur.body, "run make ship");

    // Search sees only the current version.
    let hits = w
        .svc
        .search_knowledge(&w.alice, "ship", &DocScope::default(), 10)
        .await
        .unwrap();
    assert_eq!(hits.len(), 1);
    assert!(hits[0].snippet.contains("[ship]"), "{}", hits[0].snippet);
    assert!(
        w.svc
            .search_knowledge(&w.alice, "deploy make", &scope, 10)
            .await
            .unwrap()
            .len()
            == 1
    );
    assert!(
        w.svc
            .search_knowledge(&w.alice, "zzz", &scope, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn customer_and_project_docs_with_same_path_are_distinct() {
    let w = world().await;
    let customer = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    let project = DocScope {
        customer: None,
        project: Some("WEB".into()),
    };
    w.svc
        .write_doc(
            &w.alice,
            &customer,
            "contacts",
            "Contacts",
            "customer level",
            "",
            None,
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &project,
            "contacts",
            "Contacts",
            "project level",
            "",
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        w.svc
            .read_doc(&w.alice, &customer, "contacts", None)
            .await
            .unwrap()
            .body,
        "customer level"
    );
    assert_eq!(
        w.svc
            .read_doc(&w.alice, &project, "contacts", None)
            .await
            .unwrap()
            .body,
        "project level"
    );
    assert_eq!(w.svc.list_docs(&w.alice, &customer).await.unwrap().len(), 1);
    // A customer-scoped search covers the customer's projects too.
    assert_eq!(
        w.svc
            .search_knowledge(&w.alice, "level", &customer, 10)
            .await
            .unwrap()
            .len(),
        2
    );
}

#[tokio::test]
async fn doc_paths_are_validated() {
    let w = world().await;
    let scope = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    for bad in ["", "../etc/passwd", "a//b", "Upper", "a/b/", "/abs", "a b"] {
        assert!(
            matches!(
                w.svc
                    .write_doc(&w.alice, &scope, bad, "t", "b", "", None)
                    .await,
                Err(Error::Invalid(_))
            ),
            "{bad:?} accepted"
        );
    }
}

#[tokio::test]
async fn project_brief_collects_state() {
    let w = world().await;
    let a = task(&w, "a").await;
    task(&w, "b").await;
    w.svc.claim_task(&w.alice, &a, None).await.unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "overview",
            "Overview",
            "x",
            "",
            None,
        )
        .await
        .unwrap();
    let b = w.svc.project_brief(&w.bob, "web").await.unwrap();
    assert_eq!(b.project.open_tasks, 2);
    assert_eq!(b.counts.get("in_progress"), Some(&1));
    assert_eq!(b.counts.get("ready"), Some(&1));
    assert_eq!(b.open_tasks[0].reference, a, "in_progress sorts first");
    assert_eq!(b.docs.len(), 1);
    assert_eq!(b.recent_events[0].kind, "doc_written");
}

#[tokio::test]
async fn tokens_authenticate_until_revoked() {
    let w = world().await;
    let (_, token) = w.svc.create_token("bob", None, "cli").await.unwrap();
    let a = w.svc.authenticate(&token).await.unwrap();
    assert_eq!(a.id, w.bob.id);
    assert!(matches!(
        w.svc.authenticate("ab_wrong").await,
        Err(Error::Unauthorized)
    ));
    w.svc.revoke_token(&token).await.unwrap();
    assert!(matches!(
        w.svc.authenticate(&token).await,
        Err(Error::Unauthorized)
    ));
}

#[tokio::test]
async fn export_writes_current_versions_and_removes_stale_files() {
    let w = world().await;
    let dir = tempfile::tempdir().unwrap();
    let customer = DocScope {
        customer: Some("acme".into()),
        project: None,
    };
    let project = DocScope {
        customer: None,
        project: Some("WEB".into()),
    };
    w.svc
        .write_doc(&w.alice, &customer, "contacts", "Contacts", "old", "", None)
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &customer,
            "contacts",
            "Contacts",
            "new",
            "",
            Some(1),
        )
        .await
        .unwrap();
    w.svc
        .write_doc(
            &w.alice,
            &project,
            "runbooks/deploy",
            "Deploy \"prod\"",
            "make ship",
            "",
            None,
        )
        .await
        .unwrap();

    std::fs::create_dir_all(dir.path().join("acme/docs")).unwrap();
    std::fs::write(dir.path().join(".autobahn-export"), "").unwrap();
    std::fs::write(dir.path().join("acme/docs/stale.md"), "gone").unwrap();

    let n = autobahn_server::export::export(&w.svc, dir.path(), false)
        .await
        .unwrap();
    assert_eq!(n, 2);
    let contacts = std::fs::read_to_string(dir.path().join("acme/docs/contacts.md")).unwrap();
    assert!(
        contacts.contains("version: 2") && contacts.ends_with("new\n"),
        "{contacts}"
    );
    let deploy =
        std::fs::read_to_string(dir.path().join("acme/projects/WEB/runbooks/deploy.md")).unwrap();
    assert!(
        deploy.starts_with("---\ntitle: \"Deploy \\\"prod\\\"\"\n"),
        "{deploy}"
    );
    assert!(!dir.path().join("acme/docs/stale.md").exists());
}
