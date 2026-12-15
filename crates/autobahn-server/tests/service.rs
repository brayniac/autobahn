use autobahn_server::error::Error;
use autobahn_server::model::{Actor, AgentInfo, CodeRef, NewHandoff, TaskDetail, TaskState};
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
    svc.create_project(&alice, "acme", "web", "Website", "The marketing site", None)
        .await
        .unwrap();
    svc.create_project(&carol, "globex", "OPS", "Ops", "", None)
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
        .recent_activity(&w.carol, None, None, 100, false)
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

    let t = w
        .svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.assignee.as_deref(), Some("alice/claude-code"));
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));

    // A second actor, even the same user's human actor, cannot claim it.
    let err = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap_err();
    assert!(
        matches!(&err, Error::Conflict(m) if m.contains("leased by alice/claude-code")),
        "{err}"
    );
    assert!(matches!(
        w.svc.claim_task(&w.alice, &r, None, None).await,
        Err(Error::Conflict(_))
    ));

    // The holder can renew.
    assert!(
        w.svc
            .claim_task(&w.alice_bot, &r, Some(60), None)
            .await
            .is_ok()
    );

    // Bob cannot release or complete it.
    assert!(matches!(
        w.svc
            .release_task(&w.bob, &r, None, None, None, false)
            .await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "done", None, None).await,
        Err(Error::Conflict(_))
    ));

    let t = w
        .svc
        .release_task(&w.alice_bot, &r, None, Some("stuck on auth"), None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
    assert_eq!(t.lease_holder, None);

    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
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
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;

    // Bob can take an expired lease before the sweeper runs.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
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
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 0);
}

/// A task in `review` after a worker (alice) claimed it and released it to
/// review, as autobahn-client's dispatch does when a job succeeds.
async fn task_in_review(w: &World, title: &str) -> String {
    let r = task(w, title).await;
    w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.alice, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("alice"));
    r
}

#[tokio::test]
async fn claim_from_review_moves_to_in_progress() {
    let w = world().await;
    let r = task_in_review(&w, "check my commit").await;
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.kind, "task_claimed");
    assert_eq!(last.data["from_state"], "review");
    // Renewing keeps it in progress.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
}

#[tokio::test]
async fn release_after_claim_from_review() {
    let w = world().await;
    // Default release: back to ready and unassigned, as for any release.
    let r = task_in_review(&w, "findings").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.bob, &r, None, Some("two findings"), None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
    assert_eq!(t.lease_holder, None);

    // A reviewer who stops without a verdict can put it back in review.
    let r = task_in_review(&w, "not finished reviewing").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .release_task(&w.bob, &r, Some(TaskState::Review), None, None, false)
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn complete_after_claim_from_review() {
    let w = world().await;
    let r = task_in_review(&w, "accept").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .complete_task(&w.bob, &r, "checked the diff and ran the tests", None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "done");
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.assignee.as_deref(), Some("bob"));

    let r = task_in_review(&w, "hand to another reviewer").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let t = w
        .svc
        .complete_task(
            &w.bob,
            &r,
            "needs a second look",
            Some(TaskState::Review),
            None,
        )
        .await
        .unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn lease_expiry_after_claim_from_review_returns_it_to_review() {
    let w = world().await;
    let r = task_in_review(&w, "reviewer goes quiet").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder, None);
    let last = w
        .svc
        .get_task(&w.bob, &r)
        .await
        .unwrap()
        .history
        .pop()
        .unwrap();
    assert_eq!(last.kind, "lease_expired");
    assert_eq!(last.data["state"], "in_progress");

    // Reclaiming an expired, unswept lease keeps the state it was first
    // claimed from: the task is already in_progress at the second claim.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    let t = w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
    assert_eq!(t.state, "in_progress");
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "review");
    assert_eq!(t.assignee.as_deref(), Some("alice"));

    // A later stretch claimed from ready expires to ready: the review claim
    // does not carry over.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .release_task(&w.bob, &r, None, None, None, false)
        .await
        .unwrap();
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "ready");
    assert_eq!(t.assignee, None);
}

#[tokio::test]
async fn sweeper_keeps_state_of_a_task_not_in_progress() {
    let w = world().await;
    let r = task(&w, "blocked").await;
    w.svc
        .update_task(
            &w.alice,
            &r,
            TaskPatch {
                state: Some(TaskState::Blocked),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Claiming a blocked task keeps it blocked.
    let t = w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert_eq!(t.state, "blocked");
    expire_lease(&w, &r).await;
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    let t = w.svc.resolve_task(&w.bob, &r).await.unwrap();
    assert_eq!(t.state, "blocked");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert_eq!(t.lease_holder, None);
}

#[tokio::test]
async fn log_progress_extends_but_never_shortens_or_revives_the_lease() {
    let w = world().await;
    let r = task(&w, "x").await;
    let long = w
        .svc
        .claim_task(&w.alice, &r, Some(240), None)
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

    // A note from a non-holder does not touch the lease.
    let t = w.svc.log_progress(&w.bob, &r, "fyi").await.unwrap();
    assert_eq!(t.lease_expires_at, Some(long));

    // Once the lease has expired, progress does not revive it.
    expire_lease(&w, &r).await;
    let err = w
        .svc
        .log_progress(&w.alice, &r, "still going")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("claim_task again"), "{err}");
}

#[tokio::test]
async fn update_respects_lease_unless_forced() {
    let w = world().await;
    let r = task(&w, "x").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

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
        .complete_task(&w.bob, &r, "fixed in #12", None, None)
        .await
        .unwrap();
    assert_eq!(t.state, "done");
    assert_eq!(t.assignee.as_deref(), Some("bob"));
    assert!(matches!(
        w.svc.complete_task(&w.bob, &r, "again", None, None).await,
        Err(Error::Conflict(_))
    ));
    assert!(matches!(
        w.svc.claim_task(&w.bob, &r, None, None).await,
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
    w.svc
        .claim_task(&w.alice_bot, &a, None, None)
        .await
        .unwrap();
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
    w.svc.claim_task(&w.alice, &a, None, None).await.unwrap();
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
async fn tokens_list_and_revoke_by_id_or_label() {
    let w = world().await;
    let (_, bob_cli) = w.svc.create_token("bob", None, "cli").await.unwrap();
    w.svc
        .create_token("bob", Some("pi"), "shared")
        .await
        .unwrap();
    w.svc
        .create_token("carol", Some("codex"), "shared")
        .await
        .unwrap();

    // world() made alice's laptop token; four in all, bob's two by user.
    let all = w.svc.list_tokens(None, false).await.unwrap();
    assert_eq!(all.len(), 4, "{all:?}");
    let bobs = w.svc.list_tokens(Some("bob"), false).await.unwrap();
    let mut actors: Vec<&str> = bobs.iter().map(|t| t.actor.as_str()).collect();
    actors.sort();
    assert_eq!(actors, ["human", "pi"]);
    assert!(bobs.iter().all(|t| t.handle == "bob"));

    // An ambiguous label is refused and names both ids.
    let err = w.svc.revoke_token_by_label("shared").await.unwrap_err();
    let shared: Vec<String> = all
        .iter()
        .filter(|t| t.label == "shared")
        .map(|t| t.id.clone())
        .collect();
    match err {
        Error::Conflict(msg) => assert!(shared.iter().all(|id| msg.contains(id)), "{msg}"),
        other => panic!("expected a conflict, got {other:?}"),
    }
    assert_eq!(w.svc.list_tokens(None, false).await.unwrap().len(), 4);

    // A unique label revokes that token only.
    let t = w.svc.revoke_token_by_label("cli").await.unwrap();
    assert_eq!((t.handle.as_str(), t.actor.as_str()), ("bob", "human"));
    assert!(matches!(
        w.svc.authenticate(&bob_cli).await,
        Err(Error::Unauthorized)
    ));
    assert!(matches!(
        w.svc.revoke_token_by_label("cli").await,
        Err(Error::NotFound(_))
    ));

    // By id; revoked tokens show only with include_revoked.
    w.svc.revoke_token_by_id(&shared[0]).await.unwrap();
    assert!(matches!(
        w.svc.revoke_token_by_id(&shared[0]).await,
        Err(Error::NotFound(_))
    ));
    assert_eq!(w.svc.list_tokens(None, false).await.unwrap().len(), 2);
    let with_revoked = w.svc.list_tokens(None, true).await.unwrap();
    assert_eq!(with_revoked.len(), 4);
    assert_eq!(
        with_revoked
            .iter()
            .filter(|t| t.revoked_at.is_some())
            .count(),
        2
    );
    // The remaining shared token can now be revoked by label.
    w.svc.revoke_token_by_label("shared").await.unwrap();

    // An empty label never matches the tokens created without one.
    w.svc.create_token("carol", None, "").await.unwrap();
    assert!(matches!(
        w.svc.revoke_token_by_label("").await,
        Err(Error::Invalid(_))
    ));
    assert_eq!(
        w.svc.list_tokens(Some("carol"), false).await.unwrap().len(),
        1
    );
    // An unknown user is an error, not an empty list.
    assert!(matches!(
        w.svc.list_tokens(Some("nobody"), false).await,
        Err(Error::NotFound(_))
    ));
    // Labels with control characters, and an agent named human, are refused.
    assert!(matches!(
        w.svc.create_token("bob", Some("pi"), "a\tb").await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.create_token("bob", Some("human"), "x").await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.create_token("bob", Some("pi"), "-").await,
        Err(Error::Invalid(_))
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

fn handoff(body: &str, commit: &str) -> NewHandoff {
    NewHandoff {
        body: body.into(),
        code: Some(CodeRef {
            repo: "git@github.com:acme/web.git".into(),
            branch: Some("login".into()),
            commit: commit.into(),
        }),
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("claude-opus-5-5".into()),
            session_id: Some("s-1".into()),
            machine: Some("laptop".into()),
        }),
    }
}

#[tokio::test]
async fn handoff_passes_from_one_worker_to_the_next() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

    // A checkpoint keeps the lease.
    let cp = w
        .svc
        .write_handoff(&w.alice_bot, &r, &handoff("## Goal\ncheckpoint", "abc1234"))
        .await
        .unwrap();
    assert_eq!(cp.author, "alice/claude-code");
    assert_eq!(cp.task, r);
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));

    // Releasing with a handoff stores it; the commit is normalized to lowercase.
    w.svc
        .release_task(
            &w.alice_bot,
            &r,
            None,
            Some("out of time"),
            Some(&handoff("## Goal\nfinal", "DEF5678")),
            false,
        )
        .await
        .unwrap();

    // The next worker gets the newest handoff on claim and in get_task.
    let (t, latest) = w
        .svc
        .claim_task_with_handoff(&w.bob, &r, None, None)
        .await
        .unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
    let latest = latest.unwrap();
    assert_eq!(latest.body, "## Goal\nfinal");
    let code = latest.code.as_ref().unwrap();
    assert_eq!(code.commit, "def5678");
    assert_eq!(code.branch.as_deref(), Some("login"));
    assert_eq!(
        latest.agent.as_ref().unwrap().model.as_deref(),
        Some("claude-opus-5-5")
    );
    let detail = w.svc.get_task(&w.bob, &r).await.unwrap();
    assert_eq!(detail.latest_handoff, Some(latest.clone()));

    let all = w.svc.list_handoffs(&w.bob, &r, 10).await.unwrap();
    let bodies: Vec<&str> = all.iter().map(|h| h.body.as_str()).collect();
    assert_eq!(bodies, ["## Goal\nfinal", "## Goal\ncheckpoint"]);

    // The release event points at the handoff it stored.
    let released = detail
        .history
        .iter()
        .find(|e| e.kind == "task_released")
        .unwrap();
    assert_eq!(released.data["handoff_id"], latest.id.as_str());

    // Another customer's member cannot see the handoffs.
    assert!(matches!(
        w.svc.list_handoffs(&w.carol, &r, 10).await,
        Err(Error::NotFound(_))
    ));
}

#[tokio::test]
async fn write_handoff_requires_a_live_lease() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let h = handoff("notes", "abc1234");

    // No lease at all.
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    // Someone else's lease.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.bob, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // Your own lease after it expired and was swept: the last holder can
    // still save its handoff, without getting the lease back.
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    w.svc.write_handoff(&w.alice_bot, &r, &h).await.unwrap();
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder, None);
    assert_eq!(t.state, "ready");

    // Once someone else claims it, the previous holder cannot write.
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
    // Nor after bob's lease lapses: bob is now the last claimant.
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert!(matches!(
        w.svc.write_handoff(&w.alice_bot, &r, &h).await,
        Err(Error::Conflict(_))
    ));
}

#[tokio::test]
async fn closed_tasks_cannot_be_released() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .complete_task(&w.bob, &r, "done", None, None)
        .await
        .unwrap();
    let h = handoff("x", "abc1234");
    assert!(matches!(
        w.svc
            .release_task(&w.alice, &r, None, None, Some(&h), true)
            .await,
        Err(Error::Conflict(_))
    ));
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.state, "done");
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn oversized_handoff_and_agent_fields_are_rejected() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let long = "x".repeat(300);
    let bad_agent = AgentInfo {
        agent: "pi".into(),
        model: Some(long.clone()),
        session_id: None,
        machine: None,
    };
    let empty_agent = AgentInfo::default();
    for a in [&bad_agent, &empty_agent] {
        assert!(matches!(
            w.svc.claim_task(&w.bob, &r, None, Some(a)).await,
            Err(Error::Invalid(_))
        ));
    }
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let big = handoff(&"y".repeat(64 * 1024 + 1), "abc1234");
    let mut long_branch = handoff("x", "abc1234");
    long_branch.code.as_mut().unwrap().branch = Some(long.clone());
    for h in [&big, &long_branch] {
        assert!(matches!(
            w.svc.write_handoff(&w.bob, &r, h).await,
            Err(Error::Invalid(_))
        ));
    }
    assert!(matches!(
        w.svc
            .complete_task(&w.bob, &r, "done", None, Some(&bad_agent))
            .await,
        Err(Error::Invalid(_))
    ));
    // Exactly at the limit is accepted.
    let max = handoff(&"y".repeat(64 * 1024), "abc1234");
    w.svc.write_handoff(&w.bob, &r, &max).await.unwrap();
}

#[tokio::test]
async fn reclaiming_an_expired_lease_is_a_new_claim() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    w.svc
        .write_handoff(&w.bob, &r, &handoff("cp", "abc1234"))
        .await
        .unwrap();
    // Expired but not yet swept; bob claims again, then abandons it.
    expire_lease(&w, &r).await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    let d = w.svc.get_task(&w.bob, &r).await.unwrap();
    let claims = d
        .history
        .iter()
        .filter(|e| e.kind == "task_claimed")
        .count();
    assert_eq!(claims, 2);
    let exp = d
        .history
        .iter()
        .rfind(|e| e.kind == "lease_expired")
        .unwrap();
    assert_eq!(exp.data["handoff_since_claim"], false);
}

#[tokio::test]
async fn invalid_handoff_is_rejected_and_release_is_rolled_back() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();

    let empty = handoff("  ", "abc1234");
    let short_sha = handoff("x", "abc12");
    let not_hex = handoff("x", "zzzzzzz");
    let mut no_agent_name = handoff("x", "abc1234");
    no_agent_name.agent.as_mut().unwrap().agent = " ".into();
    let mut no_repo = handoff("x", "abc1234");
    no_repo.code.as_mut().unwrap().repo = "".into();
    for h in [&empty, &short_sha, &not_hex, &no_agent_name, &no_repo] {
        assert!(
            matches!(
                w.svc.write_handoff(&w.alice_bot, &r, h).await,
                Err(Error::Invalid(_))
            ),
            "{h:?}"
        );
    }

    // A release whose handoff is invalid leaves the task leased.
    assert!(matches!(
        w.svc
            .release_task(&w.alice_bot, &r, None, None, Some(&not_hex), false)
            .await,
        Err(Error::Invalid(_))
    ));
    let t = w.svc.resolve_task(&w.alice, &r).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("alice/claude-code"));
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );

    // A handoff with no code reference is allowed (non-code tasks).
    let plain = NewHandoff {
        body: "talked to the customer".into(),
        code: None,
        agent: None,
    };
    let h = w.svc.write_handoff(&w.alice_bot, &r, &plain).await.unwrap();
    assert_eq!(h.code, None);
    assert_eq!(h.agent, None);
}

#[tokio::test]
async fn lease_expiry_records_whether_the_holder_left_a_handoff() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let last_expiry = |d: TaskDetail| {
        d.history
            .iter()
            .rev()
            .find(|e| e.kind == "lease_expired")
            .unwrap()
            .data["handoff_since_claim"]
            .clone()
    };

    // Claimed, abandoned with no handoff.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        false
    );

    // Claimed, checkpointed, then abandoned.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    w.svc
        .write_handoff(&w.alice_bot, &r, &handoff("cp", "abc1234"))
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        true
    );

    // The same actor claims again and abandons it: the earlier handoff
    // belongs to the earlier claim and does not count.
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    expire_lease(&w, &r).await;
    w.svc.sweep_expired_leases().await.unwrap();
    assert_eq!(
        last_expiry(w.svc.get_task(&w.alice, &r).await.unwrap()),
        false
    );
}

#[tokio::test]
async fn agent_info_is_recorded_on_claim_and_complete() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let agent = AgentInfo {
        agent: "pi".into(),
        model: Some("qwen3-coder".into()),
        session_id: None,
        machine: None,
    };
    w.svc
        .claim_task(&w.alice_bot, &r, None, Some(&agent))
        .await
        .unwrap();
    w.svc
        .complete_task(&w.alice_bot, &r, "done", None, Some(&agent))
        .await
        .unwrap();
    let d = w.svc.get_task(&w.alice, &r).await.unwrap();
    for kind in ["task_claimed", "task_completed"] {
        let e = d.history.iter().find(|e| e.kind == kind).unwrap();
        assert_eq!(e.data["agent"]["agent"], "pi", "{kind}");
        assert_eq!(e.data["agent"]["model"], "qwen3-coder", "{kind}");
    }
}

#[tokio::test]
async fn project_repo_can_be_set_and_cleared() {
    let w = world().await;
    let p = w
        .svc
        .create_project(
            &w.alice,
            "acme",
            "API",
            "API",
            "",
            Some(" git@github.com:acme/api.git "),
        )
        .await
        .unwrap();
    assert_eq!(p.repo.as_deref(), Some("git@github.com:acme/api.git"));

    // None leaves it alone; an empty string clears it.
    let p = w
        .svc
        .update_project(&w.alice, "API", Some("API v2"), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(p.repo.as_deref(), Some("git@github.com:acme/api.git"));
    let p = w
        .svc
        .update_project(&w.alice, "API", None, None, None, Some(""), None)
        .await
        .unwrap();
    assert_eq!(p.repo, None);

    assert!(matches!(
        w.svc
            .update_project(&w.alice, "API", None, None, None, Some("a b"), None)
            .await,
        Err(Error::Invalid(_))
    ));
}

#[tokio::test]
async fn project_repos_are_normalized_replaced_and_kept() {
    let w = world().await;
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert!(p.repos.is_empty());
    let set = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            Some(&set(&[
                " acme/api ",
                "https://github.com/acme/infra.git",
                "ACME/api",
            ])),
        )
        .await
        .unwrap();
    assert_eq!(p.repos, set(&["acme/api", "acme/infra"]));
    // None leaves the list alone.
    let p = w
        .svc
        .update_project(&w.alice, "WEB", Some("Web v3"), None, None, None, None)
        .await
        .unwrap();
    assert_eq!(p.repos, set(&["acme/api", "acme/infra"]));
    for bad in ["acme", "acme/api/x", "a b/c", "../x", "acme/.."] {
        assert!(
            matches!(
                w.svc
                    .update_project(&w.alice, "WEB", None, None, None, None, Some(&set(&[bad])))
                    .await,
                Err(Error::Invalid(_))
            ),
            "{bad} accepted"
        );
    }
    // An empty list clears it.
    let p = w
        .svc
        .update_project(&w.alice, "WEB", None, None, None, None, Some(&[]))
        .await
        .unwrap();
    assert!(p.repos.is_empty());
}

#[tokio::test]
async fn handoff_rejects_unsafe_branch_names_and_credentialed_urls() {
    let w = world().await;
    let r = task(&w, "add login").await;
    w.svc.claim_task(&w.bob, &r, None, None).await.unwrap();
    let mut evil = handoff("x", "abc1234");
    evil.code.as_mut().unwrap().branch = Some("--upload-pack=touch /tmp/x".into());
    let mut creds = handoff("x", "abc1234");
    creds.code.as_mut().unwrap().repo = "https://user:ghp_secret@github.com/acme/web".into();
    for h in [&evil, &creds] {
        assert!(
            matches!(
                w.svc.write_handoff(&w.bob, &r, h).await,
                Err(Error::Invalid(_))
            ),
            "{h:?}"
        );
    }
}

/// Found by the simulator (tests/sim/regressions.rs): the last claimant could
/// write a handoff onto a task that had since been completed.
#[tokio::test]
async fn write_handoff_refused_on_a_closed_task() {
    let w = world().await;
    let r = task(&w, "add login").await;
    let h = handoff("notes", "abc1234");
    w.svc
        .claim_task(&w.alice_bot, &r, None, None)
        .await
        .unwrap();
    w.svc
        .complete_task(&w.alice_bot, &r, "done", None, None)
        .await
        .unwrap();
    match w.svc.write_handoff(&w.alice_bot, &r, &h).await {
        Err(Error::Conflict(m)) => assert_eq!(
            m,
            format!("{r} is done; a closed task takes no handoff. Reopen it with update_task")
        ),
        other => panic!("{other:?}"),
    }
    assert!(
        w.svc
            .list_handoffs(&w.alice, &r, 10)
            .await
            .unwrap()
            .is_empty()
    );
}

fn web() -> TaskFilter {
    TaskFilter {
        project: Some("web".into()),
        ..Default::default()
    }
}

#[tokio::test]
async fn rename_changes_refs_and_old_refs_keep_resolving() {
    let w = world().await;
    let r1 = task(&w, "one").await;
    assert_eq!(r1, "WEB-1");
    let r = w.svc.rename_project("web", "site", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("WEB", "SITE"));
    assert_eq!(r.aliases, ["WEB"]);
    assert!(!r.forced && r.leased.is_empty());

    // Reads by the new and the old key answer with the new key.
    for reference in ["SITE-1", "WEB-1", "web-1"] {
        let t = w.svc.get_task(&w.alice, reference).await.unwrap().task;
        assert_eq!(t.reference, "SITE-1", "{reference}");
        assert_eq!(t.project, "SITE");
    }
    for key in ["SITE", "WEB"] {
        let brief = w.svc.project_brief(&w.alice, key).await.unwrap();
        assert_eq!(brief.project.key, "SITE");
        assert_eq!(brief.open_tasks[0].reference, "SITE-1");
        let found = w
            .svc
            .search_tasks(
                &w.alice,
                &TaskFilter {
                    project: Some(key.into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].reference, "SITE-1");
    }
    assert_eq!(w.svc.search_tasks(&w.alice, &web()).await.unwrap().len(), 1);

    // Writes by the old key.
    let claimed = w
        .svc
        .claim_task(&w.alice_bot, "WEB-1", None, None)
        .await
        .unwrap();
    assert_eq!(claimed.reference, "SITE-1");
    let t = w
        .svc
        .log_progress(&w.alice_bot, "web-1", "working")
        .await
        .unwrap();
    assert_eq!(t.reference, "SITE-1");
    let doc = w
        .svc
        .write_doc(
            &w.alice,
            &DocScope {
                project: Some("WEB".into()),
                customer: None,
            },
            "notes",
            "Notes",
            "body",
            "",
            None,
        )
        .await
        .unwrap();
    assert_eq!(doc.project.as_deref(), Some("SITE"));

    // New tasks take the new key, by either key.
    for key in ["WEB", "SITE"] {
        let t = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: key.into(),
                    title: "new".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert!(t.reference.starts_with("SITE-"), "{}", t.reference);
    }

    // The rename is recorded.
    let events = w
        .svc
        .recent_activity(&w.admin, None, Some("SITE"), 100, false)
        .await
        .unwrap();
    let e = events
        .iter()
        .find(|e| e.kind == "project_renamed")
        .expect("project_renamed event");
    assert_eq!(e.data["from"], "WEB");
    assert_eq!(e.data["to"], "SITE");
    assert_eq!(e.data["forced"], false);
    assert_eq!(e.project.as_deref(), Some("SITE"));

    // An old ref is still invisible to a non-member.
    assert!(matches!(
        w.svc.get_task(&w.carol, "WEB-1").await,
        Err(Error::NotFound(_))
    ));
    // A former key cannot be taken by a new project.
    assert!(matches!(
        w.svc
            .create_project(&w.alice, "acme", "WEB", "Again", "", None)
            .await,
        Err(Error::Conflict(_))
    ));
}

#[tokio::test]
async fn rename_is_refused_when_the_new_key_is_taken_or_invalid() {
    let w = world().await;
    // Another project's key, in another customer.
    assert!(matches!(
        w.svc.rename_project("WEB", "OPS", false).await,
        Err(Error::Conflict(_))
    ));
    // Another project's former key.
    w.svc.rename_project("OPS", "OPS2", false).await.unwrap();
    assert!(matches!(
        w.svc.rename_project("WEB", "OPS", false).await,
        Err(Error::Conflict(_))
    ));
    // Creation's key rules.
    for bad in ["A", "1AB", "WE-B", "TOOLONGKEY12"] {
        assert!(
            matches!(
                w.svc.rename_project("WEB", bad, false).await,
                Err(Error::Invalid(_))
            ),
            "{bad}"
        );
    }
    // The key it already has, and a project that does not exist.
    assert!(matches!(
        w.svc.rename_project("WEB", "web", false).await,
        Err(Error::Invalid(_))
    ));
    assert!(matches!(
        w.svc.rename_project("NOPE", "NEW", false).await,
        Err(Error::NotFound(_))
    ));
    // Nothing changed.
    assert_eq!(w.svc.get_project(&w.alice, "WEB").await.unwrap().key, "WEB");
}

#[tokio::test]
async fn rename_is_refused_during_a_live_lease_unless_forced() {
    let w = world().await;
    let a = task(&w, "a").await;
    let b = task(&w, "b").await;
    let c = task(&w, "c").await;
    w.svc.claim_task(&w.alice, &a, None, None).await.unwrap();
    w.svc.claim_task(&w.bob, &c, None, None).await.unwrap();
    w.svc.claim_task(&w.bob, &b, None, None).await.unwrap();
    // An expired lease does not block.
    expire_lease_of(&w, &b).await;

    let err = w
        .svc
        .rename_project("WEB", "SITE", false)
        .await
        .unwrap_err();
    let msg = err.to_string();
    assert!(matches!(err, Error::Conflict(_)), "{msg}");
    assert!(msg.contains("WEB-1") && msg.contains("WEB-3"), "{msg}");
    assert!(!msg.contains("WEB-2"), "{msg}");
    assert_eq!(w.svc.get_project(&w.alice, "WEB").await.unwrap().key, "WEB");

    let r = w.svc.rename_project("WEB", "SITE", true).await.unwrap();
    assert!(r.forced);
    assert_eq!(r.leased, ["WEB-1", "WEB-3"]);
    let events = w
        .svc
        .recent_activity(&w.admin, None, Some("SITE"), 100, false)
        .await
        .unwrap();
    let e = events.iter().find(|e| e.kind == "project_renamed").unwrap();
    assert_eq!(e.data["forced"], true);
    assert_eq!(e.data["leased"], serde_json::json!(["WEB-1", "WEB-3"]));
    // The lease holder carries on under the old ref.
    let t = w
        .svc
        .log_progress(&w.alice, "WEB-1", "still here")
        .await
        .unwrap();
    assert_eq!(t.reference, "SITE-1");
}

/// Expire the lease on `reference` only, by task id.
async fn expire_lease_of(w: &World, reference: &str) {
    let id = w.svc.get_task(&w.admin, reference).await.unwrap().task.id;
    sqlx::query("UPDATE tasks SET lease_expires_at = 1 WHERE id = ?")
        .bind(id)
        .execute(w.svc.pool())
        .await
        .unwrap();
}

#[tokio::test]
async fn renaming_back_to_a_former_key_leaves_no_self_alias() {
    let w = world().await;
    task(&w, "one").await;
    w.svc.rename_project("WEB", "SITE", false).await.unwrap();
    w.svc.rename_project("SITE", "HOME", false).await.unwrap();
    // OLD may be any former key.
    let r = w.svc.rename_project("SITE", "WEB", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("HOME", "WEB"));
    assert_eq!(r.aliases, ["HOME", "SITE"]);
    let aliases: Vec<String> =
        sqlx::query_scalar("SELECT key FROM project_key_aliases ORDER BY key")
            .fetch_all(w.svc.pool())
            .await
            .unwrap();
    assert_eq!(aliases, ["HOME", "SITE"]);
    for reference in ["WEB-1", "SITE-1", "HOME-1"] {
        assert_eq!(
            w.svc
                .get_task(&w.alice, reference)
                .await
                .unwrap()
                .task
                .reference,
            "WEB-1"
        );
    }
    assert_eq!(task(&w, "two").await, "WEB-2");
}

/// Two projects in different customers. Once WEB is renamed to SITE, neither
/// customer can take WEB, in any case, for a new project or by renaming the
/// other project; renaming SITE back in lower case works.
#[tokio::test]
async fn a_former_key_stays_reserved_across_customers_and_case() {
    let w = world().await;
    task(&w, "one").await;
    w.svc.rename_project("Web", "site", false).await.unwrap();
    for key in ["WEB", "web", "Web"] {
        assert!(
            matches!(
                w.svc
                    .create_project(&w.carol, "globex", key, "Mine", "", None)
                    .await,
                Err(Error::Conflict(_))
            ),
            "{key}"
        );
        assert!(
            matches!(
                w.svc.rename_project("ops", key, false).await,
                Err(Error::Conflict(_))
            ),
            "{key}"
        );
    }
    // Carol still cannot see the renamed project by either key.
    for key in ["web", "SITE"] {
        assert!(matches!(
            w.svc.project_brief(&w.carol, key).await,
            Err(Error::NotFound(_))
        ));
    }
    let r = w.svc.rename_project("site", "web", false).await.unwrap();
    assert_eq!((r.from.as_str(), r.to.as_str()), ("SITE", "WEB"));
    assert_eq!(r.aliases, ["SITE"]);
    assert_eq!(w.svc.get_project(&w.carol, "OPS").await.unwrap().key, "OPS");
    assert_eq!(
        w.svc
            .get_task(&w.alice, "site-1")
            .await
            .unwrap()
            .task
            .reference,
        "WEB-1"
    );
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// Page `f` to the end, calling `between` after each page that has a
/// successor. Returns the refs in the order read.
async fn read_pages(
    w: &World,
    f: &TaskFilter,
    mut between: impl AsyncFnMut(&[String]),
) -> Vec<String> {
    let mut cursor = String::new();
    let mut seen = Vec::new();
    for _ in 0..100 {
        let (page, next) = w.svc.search_tasks_page(&w.alice, f, &cursor).await.unwrap();
        assert!(page.len() as i64 <= f.limit.unwrap_or(50));
        seen.extend(page.into_iter().map(|t| t.reference));
        if next.is_empty() {
            return seen;
        }
        between(&seen).await;
        cursor = next;
    }
    panic!("the cursor never emptied: {seen:?}");
}

#[tokio::test]
async fn a_cursor_reads_every_task_once_while_tasks_are_added_and_changed() {
    let w = world().await;
    let mut before = Vec::new();
    for i in 0..10 {
        before.push(task(&w, &format!("task {i}")).await);
    }
    let f = TaskFilter {
        limit: Some(3),
        ..web()
    };
    // The limit still bounds a read without a cursor.
    assert_eq!(w.svc.search_tasks(&w.alice, &f).await.unwrap().len(), 3);

    let mut added = Vec::new();
    let seen = read_pages(&w, &f, async |seen| {
        // Priority 0 sorts first in search_tasks' order, which would shift
        // every later task down one place.
        let t = w
            .svc
            .create_task(
                &w.alice,
                NewTask {
                    project: "WEB".into(),
                    title: "added during the read".into(),
                    priority: Some(0),
                    state: Some(TaskState::Ready),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        added.push(t.reference);
        // Change the order keys of a task already read and of one not yet
        // read.
        let unread = before.iter().rfind(|r| !seen.contains(r));
        for reference in [Some(&seen[0]), unread].into_iter().flatten() {
            w.svc
                .update_task(
                    &w.alice,
                    reference,
                    TaskPatch {
                        priority: Some(if added.len() % 2 == 0 { 3 } else { 0 }),
                        state: Some(TaskState::Backlog),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        }
        // Stop adding, so the read ends.
    })
    .await;

    let mut unique = seen.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), seen.len(), "repeats in {seen:?}");
    // Every task present at the start comes first, in creation order; what
    // was added is after them.
    assert_eq!(seen[..before.len()], before[..], "{seen:?}");
    assert!(
        seen[before.len()..].iter().all(|r| added.contains(r)),
        "{seen:?}"
    );
}

#[tokio::test]
async fn a_cursor_applies_the_filter_and_visibility_to_every_page() {
    let w = world().await;
    let mut open = Vec::new();
    for i in 0..5 {
        let r = task(&w, &format!("task {i}")).await;
        if i == 2 {
            w.svc.claim_task(&w.alice, &r, None, None).await.unwrap();
            w.svc
                .complete_task(&w.alice, &r, "done", None, None)
                .await
                .unwrap();
        } else {
            open.push(r);
        }
    }
    // Another customer's task, which alice must not see on any page.
    w.svc
        .create_task(
            &w.carol,
            NewTask {
                project: "OPS".into(),
                title: "hidden".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let f = TaskFilter {
        open_only: true,
        limit: Some(2),
        ..Default::default()
    };
    // A last page that is exactly full is still the last.
    let (_, next) = w.svc.search_tasks_page(&w.alice, &f, "").await.unwrap();
    assert!(!next.is_empty());
    let (second, end) = w.svc.search_tasks_page(&w.alice, &f, &next).await.unwrap();
    assert_eq!((second.len(), end.as_str()), (2, ""));
    assert_eq!(read_pages(&w, &f, async |_| {}).await, open);

    // Nor is another spelling of a task id: ids compare as text, so it would
    // be a different position. `next` has a hex letter or not by chance, so
    // the uppercase case uses an id that always has one.
    for cursor in [
        "WEB-2".to_string(),
        "0199ABCD-0000-7000-8000-000000000000".to_string(),
        next.replace('-', ""),
        format!("{{{next}}}"),
        format!("urn:uuid:{next}"),
    ] {
        let e = w.svc.search_tasks_page(&w.alice, &f, &cursor).await;
        assert!(matches!(e, Err(Error::Invalid(_))), "{cursor}: {e:?}");
    }
}
