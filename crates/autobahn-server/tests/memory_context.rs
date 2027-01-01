//! Choosing the memories to deliver (AB-1084; docs/memory.md Section 6): which
//! apply, their order, the caps, and how many of the needed ones are chosen
//! on an invented corpus. The customers, people and facts are invented.

use autobahn_server::api;
use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, MemoryAuthority, MemoryScope, MemorySourceKind, MemoryType, NewHandoff,
};
use autobahn_server::service::{
    MemoryContextQuery, MemoryReview, MemoryReviewAction, MemoryRoute, MergeOptions, NewMemory,
    NewTask, Service,
};
use autobahn_types::memory::{ContextMemory, MemoryContext, MemorySurface};

const START: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;
const NW_REPO: &str = "github.com/northwind-corp/billing-api";

struct W {
    svc: Service,
    clock: Clock,
    alice: Actor,
    lead: Actor,
    /// In contoso only.
    carol: Actor,
}

/// northwind has NW (billing-api, and tools in `repos`) and WEB; contoso
/// has CT.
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
    let (lead, _) = svc
        .create_token_with("alice", Some("claude-code"), "", Default::default())
        .await
        .unwrap();
    W {
        svc,
        clock,
        alice,
        lead,
        carol,
    }
}

fn say(scope: MemoryScope, description: &str) -> NewMemory {
    NewMemory {
        scope,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::Feedback,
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

fn fact(new: NewMemory) -> NewMemory {
    NewMemory {
        mem_type: MemoryType::Project,
        ..new
    }
}

fn sized(new: NewMemory, body: usize) -> NewMemory {
    NewMemory {
        body: "x".repeat(body),
        ..new
    }
}

fn query(surface: MemorySurface) -> MemoryContextQuery {
    MemoryContextQuery {
        surface,
        task: None,
        project: None,
        repo: None,
        max_bytes: None,
        max_items: None,
    }
}

fn sync(project: &str) -> MemoryContextQuery {
    MemoryContextQuery {
        project: Some(project.into()),
        ..query(MemorySurface::Sync)
    }
}

fn on_task(surface: MemorySurface, task: &str) -> MemoryContextQuery {
    MemoryContextQuery {
        task: Some(task.into()),
        ..query(surface)
    }
}

/// The selected memories in order of position.
fn selected(c: &MemoryContext) -> Vec<&ContextMemory> {
    let mut all: Vec<&ContextMemory> = c.owner_rules.iter().chain(&c.agent_memories).collect();
    all.sort_by_key(|m| m.position);
    for (i, m) in all.iter().enumerate() {
        assert_eq!(m.position as usize, i);
        assert_eq!(m.bytes, m.render().len());
    }
    all
}

fn descriptions(c: &MemoryContext) -> Vec<&str> {
    selected(c)
        .into_iter()
        .map(|m| m.text.as_ref().unwrap().description.as_str())
        .collect()
}

impl W {
    async fn write(&self, actor: &Actor, new: NewMemory) -> String {
        self.clock.advance(1000);
        let ack = self.svc.write_memory(actor, new).await.unwrap();
        assert_eq!(ack.status, "active");
        ack.id
    }

    async fn task(&self, project: &str, title: &str, body: &str) -> String {
        let new = NewTask {
            project: project.into(),
            title: title.into(),
            body: body.into(),
            ..Default::default()
        };
        self.svc
            .create_task(&self.alice, new)
            .await
            .unwrap()
            .reference
    }

    /// Add a repository to the project's `repos`.
    async fn list_repo(&self, project: &str, repo: &str) {
        let repos = [repo.to_string()];
        self.svc
            .update_project(
                &self.alice,
                project,
                None,
                None,
                None,
                None,
                Some(&repos),
                None,
            )
            .await
            .unwrap();
    }

    async fn context(&self, q: &MemoryContextQuery) -> MemoryContext {
        self.svc.memory_context(&self.lead, q).await.unwrap()
    }

    async fn refused(&self, actor: &Actor, q: &MemoryContextQuery) -> Error {
        self.svc.memory_context(actor, q).await.unwrap_err()
    }
}

#[tokio::test]
async fn a_surface_gets_what_applies_in_its_place_and_nothing_else() {
    let w = world().await;
    w.list_repo("NW", "upstream-org/parser").await;
    w.list_repo("CT", "upstream-org/parser").await;
    for new in [
        in_project("NW", "quokka project"),
        in_repo("northwind", "northwind-corp/billing-api", "quokka repo"),
        in_repo("northwind", "upstream-org/parser", "quokka second repo"),
        in_customer("northwind", "quokka customer"),
        say(MemoryScope::User, "quokka rule of mine"),
        NewMemory {
            mem_type: MemoryType::User,
            ..say(MemoryScope::User, "quokka profile of mine")
        },
        NewMemory {
            authority: Some(MemoryAuthority::Agent),
            ..say(MemoryScope::User, "quokka guess about me")
        },
        in_project("WEB", "quokka other project"),
        in_customer("contoso", "quokka other customer"),
        in_repo("contoso", "upstream-org/parser", "quokka same repo"),
    ] {
        w.write(&w.alice, new).await;
    }
    let task = w.task("NW", "Feed the quokka", "").await;
    let rules = [
        "quokka project",
        "quokka repo",
        "quokka customer",
        "quokka rule of mine",
    ];
    let c = w.context(&on_task(MemorySurface::Dispatch, &task)).await;
    assert_eq!(descriptions(&c), rules);
    assert_eq!(
        (
            c.project.as_str(),
            c.customer.as_str(),
            c.repo_norm.as_deref()
        ),
        ("NW", "northwind", Some(NW_REPO))
    );
    assert_eq!((c.max_prompt_sources, c.omitted_count), (64, 0));

    for q in [on_task(MemorySurface::Pickup, &task), sync("NW")] {
        let c = w.context(&q).await;
        let got = descriptions(&c);
        assert_eq!(got[..4], rules);
        assert_eq!(
            got[4..],
            ["quokka profile of mine", "quokka guess about me"]
        );
    }
    let second = MemoryContextQuery {
        repo: Some("https://github.com/upstream-org/parser.git".into()),
        ..on_task(MemorySurface::Dispatch, &task)
    };
    let c = w.context(&second).await;
    let mut in_second = rules;
    in_second[1] = "quokka second repo";
    assert_eq!(descriptions(&c), in_second);

    // Another person in the customer gets none of alice's own.
    w.svc.add_member("northwind", "carol").await.unwrap();
    let q = on_task(MemorySurface::Pickup, &task);
    let c = w.svc.memory_context(&w.carol, &q).await.unwrap();
    assert_eq!(descriptions(&c), rules[..3]);
}

#[tokio::test]
async fn a_rule_is_kept_by_scope_and_age_even_when_stale() {
    let w = world().await;
    // Written least specific first, so age alone gives another order.
    w.write(&w.alice, say(MemoryScope::User, "user rule")).await;
    w.write(&w.alice, in_customer("northwind", "customer rule"))
        .await;
    let first = w.write(&w.alice, in_project("NW", "first rule")).await;
    let second = w.write(&w.alice, in_project("NW", "second rule")).await;
    w.write(&w.alice, in_project("NW", "third rule")).await;
    w.clock.advance(200 * DAY);
    // Verifying the second makes it fresh; the others stay stale. Sorted by
    // the last verification it would come last, or first.
    let verify = MemoryReview::new(&second, MemoryReviewAction::Verify);
    w.svc.review_memory(&w.alice, verify).await.unwrap();

    let task = w.task("NW", "Nothing in common", "").await;
    let q = on_task(MemorySurface::Dispatch, &task);
    let c = w.context(&q).await;
    let want = [
        "first rule",
        "second rule",
        "third rule",
        "customer rule",
        "user rule",
    ];
    assert_eq!(descriptions(&c), want);
    let stale: Vec<bool> = c.owner_rules.iter().map(|m| m.stale).collect();
    assert_eq!(stale, [true, false, true, true, true]);
    assert!(!c.owner_rules[0].render().contains("STALE"));

    let one = MemoryContextQuery {
        max_items: Some(1),
        ..q
    };
    let c = w.context(&one).await;
    assert_eq!(c.owner_rules[0].id, first);
    assert_eq!(c.omitted_owner_rule_ids[0], second);
    assert_eq!(c.omitted_count, 4);
}

#[tokio::test]
async fn rules_get_half_of_the_bytes_and_those_left_out_are_named() {
    let w = world().await;
    let mut ids = Vec::new();
    // Two fit in 4,096 bytes, the third does not, and the short one after it
    // does.
    for (text, size) in [("a", 1500), ("b", 1500), ("c", 1500), ("d", 300)] {
        ids.push(w.write(&w.alice, sized(in_project("NW", text), size)).await);
    }
    for i in 0..4 {
        let new = sized(fact(in_project("NW", &format!("fact {i}"))), 1500);
        w.write(&w.lead, new).await;
    }
    let c = w.context(&sync("NW")).await;
    let got = descriptions(&c);
    assert_eq!(got[..3], ["a", "b", "d"]);
    assert_eq!(c.omitted_owner_rule_ids, [ids[2].clone()]);
    // Facts take what the rules left of 8,192 bytes.
    assert_eq!(got.len(), 5);
    assert_eq!(c.omitted_count, 3);
    let tiers: Vec<u8> = selected(&c).iter().map(|m| m.tier).collect();
    assert_eq!(tiers, [1, 1, 1, 2, 2]);
}

#[tokio::test]
async fn no_fact_is_tried_with_under_256_bytes_left() {
    let w = world().await;
    w.write(&w.lead, fact(in_project("NW", "short"))).await;
    let with = async |max_bytes| {
        let q = MemoryContextQuery {
            max_bytes: Some(max_bytes),
            ..sync("NW")
        };
        w.context(&q).await
    };
    let c = with(256).await;
    assert!(c.agent_memories[0].bytes < 250, "{c:?}");
    let c = with(255).await;
    assert_eq!((c.agent_memories.len(), c.omitted_count), (0, 1));
}

#[tokio::test]
async fn the_cap_is_exact_and_never_cuts_a_memory() {
    let w = world().await;
    let size = {
        let new = sized(fact(in_project("NW", "fact 0")), 400);
        w.write(&w.lead, new).await;
        let c = w.context(&sync("NW")).await;
        c.agent_memories[0].bytes
    };
    for i in 1..30 {
        let new = sized(fact(in_project("NW", &format!("fact {}", i % 10))), 400);
        w.write(&w.lead, new).await;
    }
    let fits = async |bytes: usize| {
        let q = MemoryContextQuery {
            max_bytes: Some(bytes as i64),
            max_items: Some(40),
            ..sync("NW")
        };
        let c = w.context(&q).await;
        let all = selected(&c);
        assert!(all.iter().map(|m| m.bytes).sum::<usize>() <= bytes);
        for m in &all {
            assert_eq!(m.text.as_ref().unwrap().body.len(), 400);
        }
        assert_eq!(c.omitted_count, 30 - all.len());
        all.len()
    };
    assert_eq!(fits(3 * size).await, 3);
    assert_eq!(fits(3 * size - 1).await, 2);
    assert_eq!(fits(3 * size + 1).await, 3);
    // The default is 8,192 bytes, and at most 20 memories.
    let c = w.context(&sync("NW")).await;
    assert_eq!(selected(&c).len(), 8192 / size);
    // Out-of-range values are clamped.
    assert_eq!(fits(16_384).await, 16_384 / size);
    let huge = MemoryContextQuery {
        max_bytes: Some(i64::MAX),
        max_items: Some(i64::MAX),
        ..sync("NW")
    };
    assert_eq!(selected(&w.context(&huge).await).len(), 16_384 / size);
    let none = MemoryContextQuery {
        max_bytes: Some(-5),
        max_items: Some(0),
        ..sync("NW")
    };
    assert!(selected(&w.context(&none).await).is_empty());
}

#[tokio::test]
async fn at_most_twenty_memories_by_default() {
    let w = world().await;
    for i in 0..25 {
        let new = sized(fact(in_project("NW", &format!("fact {i}"))), 10);
        w.write(&w.lead, new).await;
    }
    let c = w.context(&sync("NW")).await;
    assert_eq!((selected(&c).len(), c.omitted_count), (20, 5));
}

#[tokio::test]
async fn a_task_gets_what_matches_it_by_weight() {
    let w = world().await;
    let quokka = |new| NewMemory {
        body: "Same text.".into(),
        description: "The quokka exporter".into(),
        ..fact(new)
    };
    let repo = "northwind-corp/billing-api";
    let stale = w.write(&w.lead, quokka(in_project("NW", ""))).await;
    let flag = MemoryReview {
        reason: Some("it moved".into()),
        ..MemoryReview::new(&stale, MemoryReviewAction::FlagStale)
    };
    w.svc.review_memory(&w.lead, flag).await.unwrap();
    let customer = w.write(&w.lead, quokka(in_customer("northwind", ""))).await;
    let in_repo = w
        .write(&w.lead, quokka(in_repo("northwind", repo, "")))
        .await;
    let project = w.write(&w.lead, quokka(in_project("NW", ""))).await;
    let owner = w.write(&w.alice, quokka(in_project("NW", ""))).await;
    let flag = MemoryReview {
        reason: Some("to check".into()),
        ..MemoryReview::new(&owner, MemoryReviewAction::FlagStale)
    };
    w.svc.review_memory(&w.lead, flag).await.unwrap();
    w.write(&w.lead, fact(in_project("NW", "Unrelated numbat")))
        .await;

    let task = w.task("NW", "Move the quokka exporter", "").await;
    let c = w.context(&on_task(MemorySurface::Dispatch, &task)).await;
    let ids: Vec<&str> = selected(&c).iter().map(|m| m.id.as_str()).collect();
    // 1.5 * 1.4, 1.5, 1.3, 1.0, 1.5 * 0.5: only an agent's memory ranks
    // lower for being stale.
    assert_eq!(ids, [&owner, &project, &in_repo, &customer, &stale]);
    // An owner's fact is no standing rule, but is the owner's.
    assert_eq!((c.owner_rules.len(), c.owner_rules[0].tier), (1, 2));
    // What does not match was not left out by the cap.
    assert_eq!(c.omitted_count, 0);
    let note = c.agent_memories.last().unwrap().render();
    assert!(note.contains("[STALE — last verified 2027-01-15"), "{note}");
    assert!(note.contains("it moved"), "{note}");

    // The words of the latest handoff count too.
    let other = w.task("NW", "Something else", "").await;
    let q = on_task(MemorySurface::Dispatch, &other);
    assert!(selected(&w.context(&q).await).is_empty());
    w.svc.claim_task(&w.lead, &other, None, None).await.unwrap();
    let handoff = NewHandoff {
        body: "## Left to do\nThe numbat is not fed.".into(),
        code: None,
        agent: None,
    };
    w.svc
        .write_handoff(&w.lead, &other, &handoff)
        .await
        .unwrap();
    assert_eq!(descriptions(&w.context(&q).await), ["Unrelated numbat"]);
}

#[tokio::test]
async fn only_active_memories_are_chosen() {
    let w = world().await;
    let old = w.write(&w.lead, fact(in_project("NW", "old"))).await;
    let new = NewMemory {
        supersedes_id: Some(old),
        ..fact(in_project("NW", "new"))
    };
    w.write(&w.lead, new).await;
    let gone = w.write(&w.lead, fact(in_project("NW", "gone"))).await;
    let retract = MemoryReview {
        reason: Some("wrong".into()),
        ..MemoryReview::new(&gone, MemoryReviewAction::Retract)
    };
    w.svc.review_memory(&w.lead, retract).await.unwrap();
    let proposal = NewMemory {
        authority: Some(MemoryAuthority::Owner),
        ..in_project("NW", "proposed")
    };
    let ack = w.svc.write_memory(&w.lead, proposal).await.unwrap();
    assert_eq!(ack.status, "proposed");
    assert_eq!(descriptions(&w.context(&sync("NW")).await), ["new"]);
}

#[tokio::test]
async fn the_etag_changes_with_the_selection_and_with_staleness() {
    let w = world().await;
    w.write(&w.lead, fact(in_project("NW", "port"))).await;
    let etag = w.context(&sync("NW")).await.etag;
    w.clock.advance(DAY);
    assert_eq!(w.context(&sync("NW")).await.etag, etag);
    // Nothing is written, but the memory is rendered with a note now.
    w.clock.advance(30 * DAY);
    let stale = w.context(&sync("NW")).await.etag;
    assert_ne!(stale, etag);
    w.write(&w.lead, fact(in_project("NW", "host"))).await;
    assert_ne!(w.context(&sync("NW")).await.etag, stale);
}

#[tokio::test]
async fn a_repository_names_one_project_or_the_caller_must() {
    let w = world().await;
    let by_repo = |repo: &str| MemoryContextQuery {
        repo: Some(repo.into()),
        ..query(MemorySurface::Sync)
    };
    let q = by_repo("git@github.com:northwind-corp/billing-api.git");
    assert_eq!(w.context(&q).await.project, "NW");

    // A second customer lists it in `repos`.
    w.list_repo("CT", "northwind-corp/billing-api").await;
    let e = w.refused(&w.lead, &q).await;
    assert!(matches!(e, Error::Conflict(_)), "{e}");
    assert!(e.to_string().contains("CT, NW"), "{e}");
    let named = MemoryContextQuery {
        project: Some("CT".into()),
        ..q.clone()
    };
    let c = w.context(&named).await;
    assert_eq!(
        (c.customer.as_str(), c.repo_norm.unwrap()),
        ("contoso", NW_REPO.into())
    );
    // Carol sees one of the two, and is not told of the other.
    let c = w.svc.memory_context(&w.carol, &q).await.unwrap();
    assert_eq!(c.project, "CT");

    let e = w.refused(&w.lead, &by_repo("nobody/nothing")).await;
    assert!(matches!(e, Error::NotFound(_)), "{e}");
    let e = w.refused(&w.carol, &sync("NW")).await;
    assert!(matches!(e, Error::NotFound(_)), "{e}");
}

#[tokio::test]
async fn a_merged_project_does_not_make_its_repository_ambiguous() {
    let w = world().await;
    w.list_repo("NW", "northwind-corp/shop").await;
    let q = MemoryContextQuery {
        repo: Some("northwind-corp/shop".into()),
        ..query(MemorySurface::Sync)
    };
    let e = w.refused(&w.lead, &q).await;
    assert!(matches!(e, Error::Conflict(_)), "{e}");
    w.svc
        .merge_project("WEB", "NW", &MergeOptions::default())
        .await
        .unwrap();
    assert_eq!(w.context(&q).await.project, "NW");
}

#[tokio::test]
async fn arguments_that_do_not_go_together_are_refused() {
    let w = world().await;
    let task = w.task("NW", "T", "").await;
    for (q, why) in [
        (query(MemorySurface::Pickup), "require task"),
        (query(MemorySurface::Dispatch), "require task"),
        (query(MemorySurface::Sync), "requires project or repo"),
        (on_task(MemorySurface::Sync, &task), "takes no task"),
        (
            MemoryContextQuery {
                project: Some("NW".into()),
                ..on_task(MemorySurface::Pickup, &task)
            },
            "project is for",
        ),
    ] {
        let e = w.refused(&w.lead, &q).await;
        assert!(matches!(e, Error::Invalid(_)), "{e}");
        assert!(e.to_string().contains(why), "{e} lacks {why:?}");
    }
    let q = on_task(MemorySurface::Pickup, &task);
    let e = w.refused(&w.carol, &q).await;
    assert!(matches!(e, Error::NotFound(_)), "{e}");
}

#[tokio::test]
async fn the_route_answers_with_the_selection() {
    let w = world().await;
    let id = w.write(&w.alice, in_project("NW", "a rule")).await;
    let (_, token) = w.svc.create_token("alice", None, "").await.unwrap();
    let config = api::Config {
        allowed_hosts: vec![],
        metrics_exclude_projects: vec![],
        ui_exclude_projects: vec![],
        researcher_url: None,
        researcher_token: None,
        web_auth: None,
    };
    let app = api::router(w.svc.clone(), config);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!(
        "http://{}/api/memories/context",
        listener.local_addr().unwrap()
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let get = async |args: &str| {
        let r = reqwest::Client::new()
            .get(format!("{base}?{args}"))
            .header("authorization", format!("Bearer {token}"))
            .send()
            .await
            .unwrap();
        (r.status().as_u16(), r.text().await.unwrap())
    };
    let (status, body) =
        get("surface=sync&repo=northwind-corp/billing-api&max_bytes=8192&max_items=20").await;
    assert_eq!(status, 200, "{body}");
    let c: MemoryContext = serde_json::from_str(&body).unwrap();
    assert_eq!(c.owner_rules[0].id, id);
    assert!(!c.suppressed);
    assert_eq!(get("surface=sync").await.0, 400);
    assert_eq!(get("surface=other&project=NW").await.0, 400);
    w.list_repo("CT", "northwind-corp/billing-api").await;
    let (status, body) = get("surface=sync&repo=northwind-corp/billing-api").await;
    assert_eq!(status, 409, "{body}");
}

/// A handoff about other work, as long as real ones are.
const LONG_HANDOFF: &str = include_str!("fixtures/memory_selection_handoff.md");

#[derive(Default)]
struct Recall {
    needed: usize,
    found: usize,
    first_five: usize,
    chosen: usize,
}

/// The share of needed memories that are chosen, over a corpus of invented
/// tasks, as they were filed and with a long handoff about something else.
/// The figures are in docs/journal/2026-12-15-memory-context.md.
#[tokio::test]
async fn most_memories_a_task_needs_are_chosen() {
    let w = world().await;
    let mut names = std::collections::HashMap::new();
    let mut recall = [Recall::default(), Recall::default()];
    let mut tasks = 0;
    for line in include_str!("fixtures/memory_selection.tsv").lines() {
        let f: Vec<&str> = line.split('\t').collect();
        match f[..] {
            ["M", name, mem_type, description, body] => {
                let new = NewMemory {
                    mem_type: MemoryType::parse(mem_type).unwrap(),
                    body: body.into(),
                    ..in_project("NW", description)
                };
                names.insert(w.write(&w.lead, new).await, name);
            }
            ["T", title, body, labels, needs] => {
                let new = NewTask {
                    project: "NW".into(),
                    title: title.into(),
                    body: body.into(),
                    labels: labels.split(',').map(String::from).collect(),
                    ..Default::default()
                };
                let task = w.svc.create_task(&w.alice, new).await.unwrap().reference;
                tasks += 1;
                let needs: Vec<&str> = needs.split(',').collect();
                for (r, handoff) in recall.iter_mut().zip([None, Some(LONG_HANDOFF)]) {
                    if let Some(body) = handoff {
                        w.svc.claim_task(&w.lead, &task, None, None).await.unwrap();
                        let h = NewHandoff {
                            body: body.into(),
                            code: None,
                            agent: None,
                        };
                        w.svc.write_handoff(&w.lead, &task, &h).await.unwrap();
                    }
                    let c = w.context(&on_task(MemorySurface::Dispatch, &task)).await;
                    let got: Vec<&str> = selected(&c).iter().map(|m| names[&m.id]).collect();
                    let missed: Vec<_> = needs.iter().filter(|n| !got.contains(n)).collect();
                    r.needed += needs.len();
                    r.found += needs.len() - missed.len();
                    let first = &got[..got.len().min(5)];
                    r.first_five += needs.iter().filter(|n| first.contains(n)).count();
                    r.chosen += got.len();
                    if !missed.is_empty() {
                        println!("{title} (handoff: {}): {missed:?}", handoff.is_some());
                    }
                }
            }
            _ => assert!(line.starts_with('#'), "{line}"),
        }
    }
    assert_eq!((names.len(), tasks), (60, 30));
    for (r, least) in recall.iter().zip([(0.9, 0.8), (0.8, 0.55)]) {
        let share = |n: usize| n as f64 / r.needed as f64;
        println!(
            "chosen {}/{} = {:.3}, in the first five {} = {:.3}, {:.1} per task, {:.3} by chance",
            r.found,
            r.needed,
            share(r.found),
            r.first_five,
            share(r.first_five),
            r.chosen as f64 / tasks as f64,
            r.chosen as f64 / (tasks * names.len()) as f64,
        );
        assert!(share(r.found) >= least.0 && share(r.first_five) >= least.1);
    }
}
