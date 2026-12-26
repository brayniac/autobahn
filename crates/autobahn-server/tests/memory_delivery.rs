//! Memories in `project_brief` and `attention`, the memories recorded on an
//! attempt, and hiding them during a lease (AB-1084; docs/memory.md Sections
//! 6 and 9). The customers, people and facts are invented.

use autobahn_server::clock::Clock;
use autobahn_server::dataset::{self, Options};
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, AgentInfo, Attempt, AttemptOutcome, Detail, KnowledgeSource, MemoryAuthority,
    MemoryScope, MemorySourceKind, MemoryType, NewAttempt, NewReview, TaskState, Verdict,
};
use autobahn_server::service::{
    ActorSettings, AttentionItem, ClaimOptions, DocScope, KnowledgeQuery, MemoryContextQuery,
    MemoryFilter, MemoryReview, MemoryReviewAction, MemoryRoute, NewMemory, NewTask, Service,
    TaskPatch,
};
use autobahn_types::memory::{DeliveredMemory, MemoryArm, MemoryFetchStatus, MemorySurface};

const START: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;
const MINUTE: i64 = 60_000;

struct W {
    svc: Service,
    clock: Clock,
    alice: Actor,
    lead: Actor,
    worker: Actor,
    held: Actor,
    /// In contoso only.
    carol: Actor,
}

/// northwind has NW (billing-api) and WEB; contoso has CT.
async fn world() -> W {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    for slug in ["northwind", "contoso"] {
        svc.create_customer(None, slug, slug).await.unwrap();
        svc.add_member(slug, "alice").await.unwrap();
    }
    svc.add_member("contoso", "carol").await.unwrap();
    for (customer, key, repo) in [
        (
            "northwind",
            "NW",
            "git@github.com:northwind-corp/billing-api.git",
        ),
        ("northwind", "WEB", "https://github.com/northwind-corp/shop"),
        ("contoso", "CT", "https://github.com/contoso-labs/scheduler"),
    ] {
        svc.create_project(&alice, customer, key, key, "", Some(repo))
            .await
            .unwrap();
    }
    let agent = async |name: &str, held: bool, can_accept: bool| {
        let settings = ActorSettings {
            held,
            can_accept,
            ..ActorSettings::default()
        };
        let made = svc.create_token_with("alice", Some(name), "", settings);
        made.await.unwrap().0
    };
    W {
        lead: agent("claude-code", false, true).await,
        worker: agent("pi", false, false).await,
        held: agent("finder", true, true).await,
        svc: svc.clone(),
        clock,
        alice,
        carol,
    }
}

fn say(scope: MemoryScope, description: &str) -> NewMemory {
    NewMemory {
        scope,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::Project,
        authority: None,
        description: description.into(),
        body: format!("Body of {description}."),
        source_kind: MemorySourceKind::Conversation,
        source_ref: "session:1".into(),
        task: None,
        expires_with_source_task: false,
        model: None,
        reverify_after_days: None,
        supersedes_id: None,
        confirm_supersede_owner: false,
        allow_similar: true,
        distinct_reason: Some("a test".into()),
        route: MemoryRoute::Api,
    }
}

fn in_project(key: &str, description: &str) -> NewMemory {
    NewMemory {
        project: Some(key.into()),
        ..say(MemoryScope::Project, description)
    }
}

fn in_customer(slug: &str, description: &str) -> NewMemory {
    NewMemory {
        customer: Some(slug.into()),
        ..say(MemoryScope::Customer, description)
    }
}

fn in_repo(slug: &str, repo: &str, description: &str) -> NewMemory {
    NewMemory {
        customer: Some(slug.into()),
        repo: Some(repo.into()),
        ..say(MemoryScope::Repository, description)
    }
}

fn rule(new: NewMemory) -> NewMemory {
    NewMemory {
        mem_type: MemoryType::Feedback,
        ..new
    }
}

fn mine(description: &str) -> NewMemory {
    rule(say(MemoryScope::User, description))
}

fn sized(new: NewMemory, body: usize) -> NewMemory {
    NewMemory {
        body: "x".repeat(body),
        ..new
    }
}

fn attempt(task: &str, delivered: Vec<DeliveredMemory>) -> NewAttempt {
    NewAttempt {
        job_id: None,
        served_models: None,
        agent_session_id: None,
        task: task.into(),
        agent: AgentInfo {
            agent: "pi".into(),
            model: Some("worker-model".into()),
            ..Default::default()
        },
        worker: None,
        outcome: AttemptOutcome::Succeeded,
        error: None,
        base_commit: "93d4dfc".into(),
        code: None,
        handoff_id: None,
        duration_ms: None,
        prompt: "p".into(),
        prompt_sources: vec![],
        trajectory: None,
        trajectory_format: None,
        diff: Some("diff".into()),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        sibling_refs: None,
        default_branch_commit: None,
        delivered_memories: delivered,
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

fn given(id: &str, position: u32) -> DeliveredMemory {
    DeliveredMemory {
        id: id.into(),
        position,
        bytes: 100 + position,
        delivered: true,
    }
}

fn of_kind<'a>(items: &'a [AttentionItem], kind: &str) -> Vec<&'a AttentionItem> {
    items.iter().filter(|i| i.kind == kind).collect()
}

impl W {
    async fn write(&self, actor: &Actor, new: NewMemory) -> String {
        self.clock.advance(1000);
        self.svc.write_memory(actor, new).await.unwrap().id
    }

    async fn task(&self, project: &str) -> String {
        let new = NewTask {
            project: project.into(),
            title: "Feed the quokka".into(),
            state: Some(TaskState::Ready),
            ..Default::default()
        };
        let task = self.svc.create_task(&self.alice, new).await.unwrap();
        task.reference
    }

    async fn claim(&self, actor: &Actor, task: &str, suppress_memories: bool) {
        let options = ClaimOptions {
            suppress_memories,
            ..Default::default()
        };
        self.svc
            .claim_task_with(actor, task, &options)
            .await
            .unwrap();
    }

    async fn attention(&self, actor: &Actor, project: Option<&str>) -> Vec<AttentionItem> {
        self.svc.attention(actor, project).await.unwrap()
    }

    async fn record(&self, new: &NewAttempt) -> Attempt {
        self.svc.record_attempt(&self.worker, new).await.unwrap()
    }

    /// Whether the actor finds a memory with `search_knowledge`.
    async fn finds_memories(&self, actor: &Actor) -> bool {
        let q = KnowledgeQuery {
            query: None,
            scope: DocScope::default(),
            sources: vec![KnowledgeSource::Memory],
            memory: MemoryFilter::default(),
            detail: Detail::Full,
            limit: 10,
        };
        !self.svc.search(actor, &q).await.unwrap().is_empty()
    }
}

#[tokio::test]
async fn the_brief_lists_what_applies_and_counts_what_waits() {
    let w = world().await;
    let fact = w.write(&w.lead, in_project("NW", "a fact")).await;
    let standing = w.write(&w.alice, rule(in_project("NW", "a rule"))).await;
    let repo = in_repo("northwind", "northwind-corp/billing-api", "of the repo");
    w.write(&w.lead, repo).await;
    w.write(&w.lead, in_customer("northwind", "of the customer"))
        .await;
    w.write(&w.alice, mine("my rule")).await;
    w.write(&w.lead, in_project("WEB", "elsewhere")).await;
    w.write(&w.lead, in_customer("contoso", "another customer"))
        .await;
    for new in [
        in_project("NW", "proposal"),
        in_customer("northwind", "customer proposal"),
        in_project("WEB", "other proposal"),
    ] {
        w.write(&w.worker, new).await;
    }
    w.write(&w.lead, mine("proposed to me")).await;

    let b = w.svc.project_brief(&w.lead, "NW").await.unwrap();
    let got: Vec<&str> = b.memories.iter().map(|m| m.description.as_str()).collect();
    let want = [
        "a rule",
        "my rule",
        "a fact",
        "of the repo",
        "of the customer",
    ];
    assert_eq!(got, want);
    assert_eq!(b.memories_total, 5);
    assert_eq!(b.memories[2].body.as_deref(), Some("Body of a fact."));
    assert_eq!(b.inbox.proposed_memories, 2);
    assert_eq!(
        (b.inbox.stale_memories, b.inbox.stale_owner_memories),
        (0, 0)
    );

    // 31 days: the project facts are stale. 181: the rules too.
    w.clock.advance(31 * DAY);
    let b = w.svc.project_brief(&w.lead, "NW").await.unwrap();
    assert_eq!(
        (b.inbox.stale_memories, b.inbox.stale_owner_memories),
        (3, 0)
    );
    w.clock.advance(150 * DAY);
    let b = w.svc.project_brief(&w.lead, "NW").await.unwrap();
    assert_eq!(
        (b.inbox.stale_memories, b.inbox.stale_owner_memories),
        (3, 1)
    );
    assert_eq!(b.memories[0].id, standing);
    assert!(b.memories[0].stale);
    assert_eq!(b.memories[2].id, fact);

    // The brief form has no body, and a colleague no rule of alice's.
    let short = autobahn_server::brief::ProjectBriefShort::new(b);
    let json = serde_json::to_value(&short).unwrap();
    assert!(json["memories"][0].get("body").is_none(), "{json}");
    assert!(json.get("owner_rules_over_cap").is_none(), "{json}");
    w.svc.add_member("northwind", "carol").await.unwrap();
    let b = w.svc.project_brief(&w.carol, "NW").await.unwrap();
    assert_eq!(b.memories_total, 4);
}

#[tokio::test]
async fn the_brief_lists_forty_memories_and_the_bodies_that_fit() {
    let w = world().await;
    for i in 0..45 {
        let new = sized(in_project("NW", &format!("fact {i}")), 1000);
        w.write(&w.lead, new).await;
    }
    let b = w.svc.project_brief(&w.lead, "NW").await.unwrap();
    assert_eq!((b.memories.len(), b.memories_total), (40, 45));
    let bodies: Vec<_> = b.memories.iter().filter_map(|m| m.body.as_ref()).collect();
    assert_eq!(bodies.len(), 7);
    assert!(bodies.iter().all(|t| t.len() == 1000));
}

#[tokio::test]
async fn rules_that_do_not_fit_are_reported_to_the_owner() {
    let w = world().await;
    let mut ids = Vec::new();
    for text in ["a", "b", "c"] {
        ids.push(
            w.write(&w.alice, sized(rule(in_project("NW", text)), 1500))
                .await,
        );
    }
    let b = w.svc.project_brief(&w.alice, "NW").await.unwrap();
    assert_eq!(b.owner_rules_over_cap, ids[2..]);
    let items = w.attention(&w.alice, None).await;
    let [item] = of_kind(&items, "owner_rules_over_cap")[..] else {
        panic!("{items:?}")
    };
    assert_eq!(
        (item.project.as_str(), &item.memories[..]),
        ("NW", &ids[2..])
    );
    assert!(item.task.is_empty() && item.why.contains("scope project"));
    // It is what the endpoint leaves out.
    let q = MemoryContextQuery {
        surface: MemorySurface::Sync,
        task: None,
        project: Some("NW".into()),
        repo: None,
        max_bytes: None,
        max_items: None,
    };
    let c = w.svc.memory_context(&w.alice, &q).await.unwrap();
    assert_eq!(c.omitted_owner_rule_ids, ids[2..]);
    assert!(w.attention(&w.alice, Some("WEB")).await.is_empty());
    assert!(w.attention(&w.carol, None).await.is_empty());
}

#[tokio::test]
async fn rules_of_two_repositories_do_not_compete() {
    let w = world().await;
    let repos = ["upstream-org/parser".to_string()];
    w.svc
        .update_project(&w.alice, "NW", None, None, None, None, Some(&repos), None)
        .await
        .unwrap();
    for repo in ["northwind-corp/billing-api", "upstream-org/parser"] {
        for text in ["a", "b"] {
            let new = sized(rule(in_repo("northwind", repo, text)), 1500);
            w.write(&w.alice, new).await;
        }
    }
    let b = w.svc.project_brief(&w.alice, "NW").await.unwrap();
    assert!(b.owner_rules_over_cap.is_empty());
    assert!(of_kind(&w.attention(&w.alice, None).await, "owner_rules_over_cap").is_empty());
    // A third rule in one of them does not fit there.
    let third = sized(rule(in_repo("northwind", "upstream-org/parser", "c")), 1500);
    let third = w.write(&w.alice, third).await;
    let b = w.svc.project_brief(&w.alice, "NW").await.unwrap();
    assert_eq!(b.owner_rules_over_cap, [third]);
}

#[tokio::test]
async fn attention_lists_proposals_and_groups_more_than_five() {
    let w = world().await;
    let standing = w.write(&w.alice, rule(in_project("NW", "the rule"))).await;
    let mut ids = Vec::new();
    for i in 0..5 {
        let new = in_project("NW", &format!("proposal {i}"));
        ids.push(w.write(&w.worker, new).await);
    }
    let items = w.attention(&w.lead, Some("NW")).await;
    let listed = of_kind(&items, "proposed_memory");
    assert_eq!(listed.len(), 5);
    assert_eq!(listed[0].title, "proposal 0");
    assert_eq!(listed[0].memories, ids[..1]);
    assert!(
        listed[0]
            .why
            .starts_with("Proposed by alice/pi for project NW; a trusted actor")
    );

    // A sixth turns them into one item. Other scopes keep their own.
    let replacement = NewMemory {
        supersedes_id: Some(standing),
        ..in_project("NW", "proposal 5")
    };
    ids.push(w.write(&w.worker, replacement).await);
    w.write(&w.held, in_customer("northwind", "from outside"))
        .await;
    let items = w.attention(&w.lead, Some("NW")).await;
    let [all, other] = of_kind(&items, "proposed_memory")[..] else {
        panic!("{items:?}")
    };
    assert_eq!(all.title, "6 proposed memories for project NW");
    assert_eq!((all.project.as_str(), &all.memories), ("NW", &ids));
    assert_eq!(
        (other.title.as_str(), other.project.as_str()),
        ("from outside", "")
    );
    assert!(other.why.contains("tainted"), "{}", other.why);

    // The proposal to replace a rule says so once it is listed by itself.
    let decline = MemoryReview {
        reason: Some("no".into()),
        ..MemoryReview::new(&ids[0], MemoryReviewAction::Retract)
    };
    w.svc.review_memory(&w.lead, decline).await.unwrap();
    let items = w.attention(&w.lead, Some("NW")).await;
    let replaces = items.iter().find(|i| i.title == "proposal 5").unwrap();
    assert!(
        replaces.why.contains("a person accepts"),
        "{}",
        replaces.why
    );
    assert!(replaces.why.contains("replace an owner memory"));
}

#[tokio::test]
async fn attention_names_memories_only_to_those_who_see_them() {
    let w = world().await;
    let own = w.write(&w.lead, mine("about me")).await;
    w.write(&w.worker, in_customer("northwind", "northwind's"))
        .await;
    w.write(&w.worker, in_customer("contoso", "contoso's"))
        .await;
    let titles = |items: &[AttentionItem]| -> Vec<String> {
        items.iter().map(|i| i.title.clone()).collect()
    };
    let all = w.attention(&w.alice, None).await;
    assert_eq!(titles(&all), ["about me", "northwind's", "contoso's"]);
    assert_eq!(all[0].memories, [own]);
    assert!(all[0].why.contains("for you, in every customer; a person"));
    // One project is not asked about what is in no customer.
    assert_eq!(
        titles(&w.attention(&w.alice, Some("NW")).await),
        ["northwind's"]
    );
    assert_eq!(titles(&w.attention(&w.carol, None).await), ["contoso's"]);
}

#[tokio::test]
async fn owner_memories_to_check_are_one_item_per_scope() {
    let w = world().await;
    let a = w.write(&w.alice, rule(in_project("NW", "a"))).await;
    let written = w.clock.now();
    let b = w.write(&w.alice, rule(in_project("NW", "b"))).await;
    w.write(&w.alice, rule(in_customer("northwind", "c"))).await;
    // An agent's fact goes stale first and is only counted in the brief.
    w.write(&w.lead, in_project("NW", "d")).await;
    w.clock.advance(100 * DAY);
    assert!(w.attention(&w.alice, None).await.is_empty());
    w.clock.advance(100 * DAY);
    let items = w.attention(&w.alice, None).await;
    let stale = of_kind(&items, "stale_owner_memories");
    assert_eq!(stale.len(), 2);
    assert_eq!(stale[0].title, "Owner memories to check for project NW: 2");
    assert_eq!(stale[0].memories, [a.clone(), b]);
    assert_eq!(stale[0].since, written + 180 * DAY);
    let verify = MemoryReview::new(&a, MemoryReviewAction::Verify);
    w.svc.review_memory(&w.alice, verify).await.unwrap();
    let items = w.attention(&w.alice, Some("NW")).await;
    assert_eq!(items[0].memories.len(), 1);
}

#[tokio::test]
async fn a_worker_or_held_actor_has_at_most_twenty_open_proposals() {
    let w = world().await;
    for actor in [&w.worker, &w.held] {
        let mut first = None;
        for i in 0..20 {
            let id = w.write(actor, in_project("NW", &format!("p{i}"))).await;
            first.get_or_insert(id);
        }
        let more = in_project("WEB", "one more");
        let e = w.svc.write_memory(actor, more.clone()).await.unwrap_err();
        assert!(matches!(e, Error::Conflict(_)), "{e}");
        assert!(e.to_string().contains("20 proposed memories"), "{e}");
        // A decision on one makes room.
        let decline = MemoryReview {
            reason: Some("no".into()),
            ..MemoryReview::new(&first.unwrap(), MemoryReviewAction::Retract)
        };
        w.svc.review_memory(&w.lead, decline).await.unwrap();
        w.write(actor, more).await;
    }
    // A lead's proposals to the owner are not limited.
    for i in 0..21 {
        let new = NewMemory {
            authority: Some(MemoryAuthority::Owner),
            ..rule(in_project("NW", &format!("lead {i}")))
        };
        w.write(&w.lead, new).await;
    }
}

#[tokio::test]
async fn an_attempt_keeps_its_memories_whether_or_not_training_is_on() {
    let w = world().await;
    let a = w.write(&w.lead, in_project("NW", "a")).await;
    let b = w.write(&w.alice, rule(in_project("NW", "b"))).await;
    let hidden = {
        let dave = w.svc.create_user("dave", "Dave", false).await.unwrap();
        w.write(&dave, mine("dave's")).await
    };
    for training in [false, true] {
        w.svc
            .set_training_opt_in("northwind", training)
            .await
            .unwrap();
        let t = w.task("NW").await;
        w.claim(&w.worker, &t, false).await;
        let new = NewAttempt {
            memory_arm: Some(MemoryArm::Treatment),
            memory_fetch_status: Some(MemoryFetchStatus::Trimmed),
            ..attempt(
                &t,
                vec![
                    given(&a, 1),
                    given(&b, 0),
                    given(&a, 2),
                    given(&hidden, 3),
                    given("nonsense", 4),
                ],
            )
        };
        let stored = w.record(&new).await;
        assert_eq!(stored.content_stored, training);
        assert_eq!(stored.delivered_memories, [b.clone(), a.clone()]);
        assert_eq!(stored.memory_arm, Some(MemoryArm::Treatment));
        assert_eq!(stored.memory_fetch_status, Some(MemoryFetchStatus::Trimmed));
        let [note] = &stored.content_notes[..] else {
            panic!("{:?}", stored.content_notes)
        };
        assert!(
            note.contains(&hidden) && note.contains("nonsense"),
            "{note}"
        );
        assert!(!note.contains(&a), "{note}");
        let listed = w.svc.list_attempts(&w.lead, &t).await.unwrap();
        assert_eq!(listed[0].delivered_memories, stored.delivered_memories);
        let rows: Vec<(String, i64, i64, bool)> = sqlx::query_as(
            "SELECT memory_id, position, bytes, delivered FROM attempt_memories \
             WHERE attempt_id = ? ORDER BY position",
        )
        .bind(&stored.id)
        .fetch_all(w.svc.pool())
        .await
        .unwrap();
        assert_eq!(rows, [(b.clone(), 0, 100, true), (a.clone(), 1, 101, true)]);
    }
}

#[tokio::test]
async fn a_control_attempt_records_what_it_was_not_given() {
    let w = world().await;
    let a = w.write(&w.lead, in_project("NW", "a")).await;
    let t = w.task("NW").await;
    w.claim(&w.worker, &t, true).await;
    let withheld = DeliveredMemory {
        delivered: false,
        ..given(&a, 0)
    };
    let new = NewAttempt {
        memory_arm: Some(MemoryArm::Control),
        memory_fetch_status: Some(MemoryFetchStatus::Ok),
        ..attempt(&t, vec![withheld])
    };
    let stored = w.record(&new).await;
    assert!(stored.delivered_memories.is_empty() && stored.content_notes.is_empty());
    assert_eq!(stored.memory_arm, Some(MemoryArm::Control));
    let rows: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM attempt_memories WHERE delivered = 0")
        .fetch_one(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(rows, 1);

    // An older client sends none of the fields.
    let mut json = serde_json::to_value(attempt(&t, vec![])).unwrap();
    for field in ["delivered_memories", "memory_arm", "memory_fetch_status"] {
        assert!(json.get(field).is_none());
    }
    json["error"] = serde_json::json!("x");
    let old = w.record(&serde_json::from_value(json).unwrap()).await;
    assert_eq!((old.memory_arm, old.memory_fetch_status), (None, None));
}

/// A pi session of one exchange, which an export can turn into a record.
const PI_SESSION_TEXT: &str = r#"{"type":"session","version":3,"id":"s"}
{"type":"message","id":"1","parentId":null,"message":{"role":"system","content":"You are pi."}}
{"type":"message","id":"2","parentId":"1","message":{"role":"user","content":[{"type":"text","text":"Do the task."}]}}
{"type":"message","id":"3","parentId":"2","message":{"role":"assistant","content":[{"type":"text","text":"Done."}]}}"#;

#[tokio::test]
async fn an_export_leaves_out_prompts_with_an_excluded_models_memory() {
    let w = world().await;
    w.svc.set_training_opt_in("northwind", true).await.unwrap();
    let by = |model: &str| NewMemory {
        model: Some(model.into()),
        ..in_project("NW", model)
    };
    let excluded = w.write(&w.lead, by("secret-model")).await;
    let open = w.write(&w.lead, by("open-model")).await;
    let of_person = w.write(&w.alice, by("typed by hand")).await;
    // What the prompt held, and how many of the attempts so far the export
    // keeps and leaves out.
    let withheld = DeliveredMemory {
        delivered: false,
        ..given(&excluded, 0)
    };
    for (delivered, kept, left_out) in [
        (vec![given(&open, 0), given(&of_person, 1)], 1, 0),
        (vec![given(&open, 0), given(&excluded, 1)], 1, 1),
        (vec![withheld], 2, 1),
    ] {
        let t = w.task("NW").await;
        w.claim(&w.worker, &t, false).await;
        let handoff = autobahn_server::model::NewHandoff {
            body: "## Done\n- f".into(),
            code: None,
            agent: None,
        };
        let h = w.svc.write_handoff(&w.worker, &t, &handoff).await.unwrap();
        let new = NewAttempt {
            handoff_id: Some(h.id),
            trajectory: Some(PI_SESSION_TEXT.into()),
            trajectory_format: Some(dataset::PI_SESSION.into()),
            ..attempt(&t, delivered)
        };
        let id = w.record(&new).await.id;
        let review: NewReview = serde_json::from_value(serde_json::json!({
            "verdict": Verdict::Accept,
            "claims": [{"claim": "Added f", "supported": true}],
            "agent": {"agent": "claude-code", "model": "open-model"},
        }))
        .unwrap();
        w.svc
            .review_attempt(&w.lead, &t, &id, &review)
            .await
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let opts = Options {
            exclude_models: vec!["secret-model".into()],
            check_prompts: true,
            map_labels: Default::default(),
        };
        let c = dataset::export(&w.svc, dir.path(), &opts).await.unwrap();
        assert_eq!(c.sft, kept, "{:?}", c.skipped);
        let skipped = c.skipped.get("sft: prompt has excluded text").copied();
        assert_eq!(skipped.unwrap_or(0), left_out, "{:?}", c.skipped);
    }
}

#[tokio::test]
async fn a_claim_can_hide_every_memory_from_its_holder() {
    let w = world().await;
    let id = w
        .write(&w.alice, rule(in_project("NW", "quokka rule")))
        .await;
    w.write(&w.alice, sized(rule(in_project("NW", "long rule")), 4090))
        .await;
    w.write(&w.worker, in_project("NW", "quokka proposal"))
        .await;
    let t = w.task("NW").await;
    assert!(w.finds_memories(&w.worker).await);
    w.claim(&w.worker, &t, true).await;

    assert!(!w.finds_memories(&w.worker).await);
    let e = w.svc.get_memory(&w.worker, &id).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e}");
    let b = w.svc.project_brief(&w.worker, "NW").await.unwrap();
    assert!(b.memories.is_empty() && b.owner_rules_over_cap.is_empty());
    assert_eq!((b.memories_total, b.inbox.proposed_memories), (0, 0));
    assert!(w.attention(&w.worker, None).await.is_empty());

    // The dispatcher, with the same token, still learns what was selected.
    let q = MemoryContextQuery {
        surface: MemorySurface::Dispatch,
        task: Some(t.clone()),
        project: None,
        repo: None,
        max_bytes: None,
        max_items: None,
    };
    let c = w.svc.memory_context(&w.worker, &q).await.unwrap();
    assert!(c.suppressed);
    assert_eq!(c.owner_rules[0].id, id);
    assert!(
        c.owner_rules
            .iter()
            .all(|m| m.text.is_none() && m.bytes > 50)
    );
    let open = w.svc.memory_context(&w.lead, &q).await.unwrap();
    assert!(!open.suppressed);
    assert_eq!(open.owner_rules[0].bytes, c.owner_rules[0].bytes);
    assert_ne!(open.etag, c.etag);

    // Nobody else is affected, the same person's other agents included.
    assert!(w.finds_memories(&w.lead).await);
    assert_eq!(
        w.svc
            .project_brief(&w.lead, "NW")
            .await
            .unwrap()
            .memories_total,
        2
    );
}

#[tokio::test]
async fn hidden_memories_are_named_in_a_refusal_by_id_only() {
    let w = world().await;
    let exact = |new: NewMemory| NewMemory {
        allow_similar: false,
        distinct_reason: None,
        ..new
    };
    let similar = NewMemory {
        body: "The quokka exporter listens on port 9187 of the staging host.".into(),
        ..in_project("NW", "Quokka exporter port")
    };
    let active = w.write(&w.lead, similar.clone()).await;
    let contradicting = NewMemory {
        body: "The quokka exporter listens on port 9999 of the staging host.".into(),
        ..similar.clone()
    };
    let wrong = NewMemory {
        body: "Numbat backups run nightly from the archive machine.".into(),
        ..in_project("NW", "Numbat backups nightly")
    };
    let retracted = w.write(&w.lead, wrong.clone()).await;
    let retract = MemoryReview {
        reason: Some("the wombat said so".into()),
        ..MemoryReview::new(&retracted, MemoryReviewAction::Retract)
    };
    w.svc.review_memory(&w.lead, retract).await.unwrap();
    let t = w.task("NW").await;
    for suppress in [false, true] {
        w.claim(&w.worker, &t, suppress).await;
        for (new, id) in [
            (similar.clone(), &active),
            (contradicting.clone(), &active),
            (wrong.clone(), &retracted),
        ] {
            let e = w.svc.write_memory(&w.worker, exact(new)).await.unwrap_err();
            assert!(matches!(e, Error::Conflict(_)), "{e}");
            let e = e.to_string();
            assert!(e.contains(id), "{e}");
            let quotes = ["uokka", "umbat", "wombat"].iter().any(|s| e.contains(s));
            assert_eq!(quotes, !suppress, "{e}");
        }
        let overlapping = NewMemory {
            body: "The quokka exporter restarts weekly.".into(),
            ..in_project("NW", "Quokka exporter restarts on the staging host")
        };
        let ack = w
            .svc
            .write_memory(&w.worker, exact(overlapping))
            .await
            .unwrap();
        assert_eq!(ack.possible_conflicts.is_empty(), suppress);
    }
    // A person who claims a task this way is not shown the rule they replace.
    let standing = w
        .write(&w.alice, rule(in_project("NW", "quokka rule")))
        .await;
    let t = w.task("NW").await;
    w.claim(&w.alice, &t, true).await;
    let new = NewMemory {
        supersedes_id: Some(standing.clone()),
        ..rule(in_project("NW", "new one"))
    };
    let e = w.svc.write_memory(&w.alice, new).await.unwrap_err();
    assert!(e.to_string().contains("confirm_supersede_owner"), "{e}");
    assert!(!e.to_string().contains("quokka"), "{e}");
    let verify = MemoryReview::new(&standing, MemoryReviewAction::Verify);
    let e = w.svc.review_memory(&w.alice, verify).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e}");
}

#[tokio::test]
async fn hiding_lasts_until_the_lease_is_given_up() {
    let w = world().await;
    w.write(&w.lead, in_project("NW", "a")).await;
    let t = w.task("NW").await;
    let hidden = async |actor: &Actor| !w.finds_memories(actor).await;

    // Renewing does not turn it off, nor does a claim after the lease ran
    // out, before the sweeper saw it or after.
    w.claim(&w.worker, &t, true).await;
    w.claim(&w.worker, &t, false).await;
    assert!(hidden(&w.worker).await);
    w.clock.advance(31 * MINUTE);
    assert!(!hidden(&w.worker).await, "no live lease");
    w.claim(&w.worker, &t, false).await;
    assert!(hidden(&w.worker).await);
    w.clock.advance(31 * MINUTE);
    assert_eq!(w.svc.sweep_expired_leases().await.unwrap(), 1);
    w.claim(&w.worker, &t, false).await;
    assert!(hidden(&w.worker).await);

    // Another actor that takes the task over starts without it, and so does
    // the first one after that.
    w.clock.advance(31 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    w.claim(&w.lead, &t, false).await;
    assert!(!hidden(&w.lead).await);
    w.clock.advance(31 * MINUTE);
    w.svc.sweep_expired_leases().await.unwrap();
    w.claim(&w.worker, &t, false).await;
    assert!(!hidden(&w.worker).await);

    // Each way to end a lease turns it off.
    for end in ["release", "complete", "update"] {
        w.claim(&w.worker, &t, true).await;
        assert!(hidden(&w.worker).await, "{end}");
        match end {
            "release" => {
                let released = w.svc.release_task(&w.worker, &t, None, None, None, false);
                released.await.unwrap();
            }
            "complete" => {
                let review = Some(TaskState::Review);
                let completed = w.svc.complete_task(&w.worker, &t, "s", review, None);
                completed.await.unwrap();
            }
            _ => {
                let patch = TaskPatch {
                    state: Some(TaskState::Ready),
                    ..Default::default()
                };
                w.svc.update_task(&w.worker, &t, patch).await.unwrap();
            }
        }
        assert!(!hidden(&w.worker).await, "{end}");
        w.claim(&w.worker, &t, false).await;
        assert!(!hidden(&w.worker).await, "{end}");
    }
}
