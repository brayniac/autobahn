//! Memories in `search_knowledge` (AB-1083; docs/memory.md Section 10, item
//! 4): who sees which, the filters, and the order against other sources. The
//! customers, people and facts are invented.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{
    Actor, Detail, DocHit, KnowledgeSource, MemoryAuthority, MemoryScope, MemorySourceKind,
    MemoryStatus, MemoryType, ts,
};
use autobahn_server::service::{
    ActorSettings, DocScope, KnowledgeQuery, MemoryFilter, MemoryReview, MemoryReviewAction,
    MemoryRoute, NewMemory, Service,
};

const START: i64 = 1_800_000_000_000;
const DAY: i64 = 86_400_000;

struct W {
    svc: Service,
    clock: Clock,
    alice: Actor,
    lead: Actor,
    worker: Actor,
    held: Actor,
    /// In contoso only.
    carol: Actor,
    /// An admin who is in no customer.
    root: Actor,
}

async fn agent(svc: &Service, name: &str, held: bool, can_accept: bool) -> Actor {
    let settings = ActorSettings {
        held,
        can_accept,
        ..ActorSettings::default()
    };
    svc.create_token_with("alice", Some(name), "", settings)
        .await
        .unwrap()
        .0
}

/// northwind has NW (with the repository billing-api) and WEB; contoso has CT.
async fn world() -> W {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    let root = svc.create_user("root", "Root", true).await.unwrap();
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
    W {
        lead: agent(&svc, "claude-code", false, true).await,
        worker: agent(&svc, "pi", false, false).await,
        held: agent(&svc, "finder", true, true).await,
        alice,
        carol,
        root,
        clock,
        svc,
    }
}

/// A memory that says `description`, to be given a scope.
fn say(scope: MemoryScope, description: &str) -> NewMemory {
    NewMemory {
        scope,
        customer: None,
        project: None,
        repo: None,
        mem_type: MemoryType::Feedback,
        authority: None,
        description: description.into(),
        body: format!("Body text of: {description}."),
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

fn mine(description: &str) -> NewMemory {
    say(MemoryScope::User, description)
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

/// A search of everything with no filter, for `query`.
fn q(query: &str) -> KnowledgeQuery {
    KnowledgeQuery {
        query: Some(query.into()),
        scope: DocScope::default(),
        sources: vec![],
        memory: MemoryFilter::default(),
        detail: Detail::Brief,
        limit: 10,
    }
}

/// A listing of memories that match `filter`.
fn listing(filter: MemoryFilter) -> KnowledgeQuery {
    KnowledgeQuery {
        query: None,
        sources: vec![KnowledgeSource::Memory],
        memory: filter,
        limit: 100,
        ..q("")
    }
}

fn project(key: &str) -> DocScope {
    DocScope {
        project: Some(key.into()),
        customer: None,
    }
}

fn customer(slug: &str) -> DocScope {
    DocScope {
        customer: Some(slug.into()),
        project: None,
    }
}

impl W {
    async fn write(&self, actor: &Actor, new: NewMemory) -> String {
        self.svc.write_memory(actor, new).await.unwrap().id
    }

    async fn search(&self, actor: &Actor, query: &KnowledgeQuery) -> Vec<DocHit> {
        self.svc.search(actor, query).await.unwrap()
    }

    /// The sorted titles of what `query` finds.
    async fn titles(&self, actor: &Actor, query: &KnowledgeQuery) -> Vec<String> {
        let mut t: Vec<String> = self
            .search(actor, query)
            .await
            .into_iter()
            .map(|h| h.title)
            .collect();
        t.sort();
        t
    }

    async fn doc(&self, key: &str, path: &str, body: &str) {
        self.svc
            .write_doc(&self.alice, &project(key), path, path, body, "", None)
            .await
            .unwrap();
    }

    async fn review(&self, id: &str, action: MemoryReviewAction, reason: Option<&str>) {
        let review = MemoryReview {
            reason: reason.map(String::from),
            ..MemoryReview::new(id, action)
        };
        self.svc.review_memory(&self.alice, review).await.unwrap();
    }

    async fn invalid(&self, query: &KnowledgeQuery, why: &str) {
        let e = self.svc.search(&self.alice, query).await.unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{e}");
        assert!(e.to_string().contains(why), "{e} lacks {why:?}");
    }
}

#[tokio::test]
async fn a_memory_hit_has_the_description_a_snippet_and_the_body_on_request() {
    let w = world().await;
    let new = NewMemory {
        body: "The quokka exporter listens on port 9187.".into(),
        mem_type: MemoryType::Project,
        ..in_repo("northwind", "northwind-corp/billing-api", "Metrics port")
    };
    let id = w.write(&w.lead, new).await;
    let hits = w.search(&w.lead, &q("quokka")).await;
    let [hit] = &hits[..] else { panic!("{hits:?}") };
    assert_eq!(hit.source, KnowledgeSource::Memory);
    assert_eq!(
        serde_json::to_value(hit).unwrap(),
        serde_json::json!({
            "source": "memory",
            "customer": "northwind",
            "project": null,
            "title": "Metrics port",
            "author": "alice/claude-code",
            "created_at": ts::fmt(START),
            "snippet": "The [quokka] exporter listens on port 9187.",
            "section_heading": null,
            "section_text": "",
            "section_truncated": false,
            "memory": {
                "id": id,
                "scope": "repository",
                "repo": "github.com/northwind-corp/billing-api",
                "mem_type": "project",
                "authority": "agent",
                "status": "active",
                "tainted": false,
                "stale": false,
                "stale_reason": null,
                "last_verified_at": ts::fmt(START),
            },
        })
    );
    let full = KnowledgeQuery {
        detail: Detail::Full,
        ..q("quokka")
    };
    let hits = w.search(&w.lead, &full).await;
    let memory = hits[0].memory.as_ref().unwrap();
    assert_eq!(
        memory.body.as_deref(),
        Some("The quokka exporter listens on port 9187.")
    );
    // A user-scoped memory has no customer, and the field is left out.
    w.write(&w.alice, mine("Answers about the numbat are short"))
        .await;
    let hits = w.search(&w.alice, &q("numbat")).await;
    let json = serde_json::to_value(&hits[0]).unwrap();
    assert!(json.get("customer").is_none(), "{json}");
}

#[tokio::test]
async fn a_memory_is_found_only_by_those_who_may_read_it() {
    let w = world().await;
    w.write(&w.alice, mine("quokka user")).await;
    w.write(&w.alice, in_customer("northwind", "quokka nw customer"))
        .await;
    w.write(&w.alice, in_project("NW", "quokka nw project"))
        .await;
    let shared = "upstream-org/parser";
    w.write(&w.alice, in_repo("northwind", shared, "quokka nw repo"))
        .await;
    w.write(&w.alice, in_repo("contoso", shared, "quokka ct repo"))
        .await;

    let all = [
        "quokka ct repo",
        "quokka nw customer",
        "quokka nw project",
        "quokka nw repo",
        "quokka user",
    ];
    let same_repo = KnowledgeQuery {
        memory: MemoryFilter {
            repo: Some(shared.into()),
            ..Default::default()
        },
        ..q("quokka")
    };
    // Searching and listing apply the same rule.
    for query in [q("quokka"), listing(MemoryFilter::default())] {
        assert_eq!(w.titles(&w.alice, &query).await, all);
        assert_eq!(w.titles(&w.lead, &query).await, all, "her own agent");
        assert_eq!(w.titles(&w.carol, &query).await, all[..1]);
        assert_eq!(w.titles(&w.root, &query).await, all[..4], "an admin");
    }
    assert_eq!(w.titles(&w.carol, &same_repo).await, all[..1]);
    assert_eq!(
        w.titles(&w.alice, &same_repo).await,
        ["quokka ct repo", "quokka nw repo"]
    );
    // A hidden memory that matches better, or is newer, takes no place.
    let better = in_customer("northwind", "quokka quokka quokka");
    w.write(&w.alice, better).await;
    for query in [q("quokka"), listing(MemoryFilter::default())] {
        let first = KnowledgeQuery { limit: 1, ..query };
        assert_eq!(w.titles(&w.carol, &first).await, all[..1]);
        assert_eq!(w.titles(&w.alice, &first).await, ["quokka quokka quokka"]);
    }
    let hidden = KnowledgeQuery {
        scope: project("NW"),
        ..q("quokka")
    };
    let e = w.svc.search(&w.carol, &hidden).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e}");
}

#[tokio::test]
async fn a_project_finds_what_applies_in_it_and_a_customer_what_belongs_to_it() {
    let w = world().await;
    for new in [
        mine("user"),
        in_customer("northwind", "nw customer"),
        in_project("NW", "nw project"),
        in_repo("northwind", "northwind-corp/billing-api", "nw repo"),
        in_project("WEB", "web project"),
        in_repo("northwind", "northwind-corp/shop", "web repo"),
        in_customer("contoso", "ct customer"),
        in_project("CT", "ct project"),
    ] {
        w.write(&w.alice, new).await;
    }
    let within = |scope: DocScope, filter: MemoryFilter| KnowledgeQuery {
        scope,
        ..listing(filter)
    };
    let any = MemoryFilter::default;
    assert_eq!(
        w.titles(&w.alice, &within(project("NW"), any())).await,
        ["nw customer", "nw project", "nw repo", "user"]
    );
    assert_eq!(
        w.titles(&w.alice, &within(customer("northwind"), any()))
            .await,
        [
            "nw customer",
            "nw project",
            "nw repo",
            "web project",
            "web repo"
        ]
    );
    for (scope, want) in [
        (MemoryScope::User, "user"),
        (MemoryScope::Customer, "nw customer"),
        (MemoryScope::Project, "nw project"),
        (MemoryScope::Repository, "nw repo"),
    ] {
        let only = MemoryFilter {
            scope: Some(scope),
            ..any()
        };
        assert_eq!(
            w.titles(&w.alice, &within(project("NW"), only)).await,
            [want]
        );
    }
    let own = MemoryFilter {
        scope: Some(MemoryScope::User),
        ..any()
    };
    w.invalid(
        &within(customer("northwind"), own),
        "belongs to no customer",
    )
    .await;
}

#[tokio::test]
async fn status_author_and_tainted_filter_memories() {
    let w = world().await;
    let nw = |d: &str| in_project("NW", d);
    let old = w.write(&w.lead, nw("quokka superseded")).await;
    let replacement = NewMemory {
        supersedes_id: Some(old.clone()),
        ..nw("quokka active")
    };
    let active = w.write(&w.lead, replacement).await;
    let gone = w.write(&w.lead, nw("quokka retracted")).await;
    w.review(&gone, MemoryReviewAction::Retract, Some("It was wrong"))
        .await;
    w.write(&w.worker, nw("quokka proposed")).await;
    let held = NewMemory {
        mem_type: MemoryType::Project,
        ..nw("quokka tainted")
    };
    w.write(&w.held, held).await;
    // Memory filters leave the other sources out.
    w.doc("NW", "notes", "quokka doc").await;

    use MemoryStatus::*;
    let status = |s: &[MemoryStatus]| MemoryFilter {
        status: s.to_vec(),
        ..Default::default()
    };
    let every = [Proposed, Active, Superseded, Retracted];
    let cases = [
        (status(&[Active]), vec!["quokka active"]),
        (
            status(&[Proposed]),
            vec!["quokka proposed", "quokka tainted"],
        ),
        (status(&[Superseded]), vec!["quokka superseded"]),
        (status(&[Retracted]), vec!["quokka retracted"]),
        (
            status(&[Active, Retracted]),
            vec!["quokka active", "quokka retracted"],
        ),
        (
            MemoryFilter {
                author: Some("alice/pi".into()),
                ..status(&every)
            },
            vec!["quokka proposed"],
        ),
        (
            MemoryFilter {
                author: Some("alice/claude-code".into()),
                ..Default::default()
            },
            vec!["quokka active"],
        ),
        (
            MemoryFilter {
                author: Some("alice/nobody".into()),
                ..status(&every)
            },
            vec![],
        ),
        (
            MemoryFilter {
                tainted: Some(true),
                ..status(&every)
            },
            vec!["quokka tainted"],
        ),
        (
            MemoryFilter {
                tainted: Some(false),
                ..status(&every)
            },
            vec![
                "quokka active",
                "quokka proposed",
                "quokka retracted",
                "quokka superseded",
            ],
        ),
    ];
    for (filter, want) in cases {
        let searched = KnowledgeQuery {
            memory: filter.clone(),
            ..q("quokka")
        };
        assert_eq!(w.titles(&w.alice, &searched).await, want, "{filter:?}");
        let listed = listing(filter.clone());
        assert_eq!(w.titles(&w.alice, &listed).await, want, "{filter:?}");
    }
    // Without a filter only the active one is found, beside the doc.
    assert_eq!(
        w.titles(&w.alice, &q("quokka")).await,
        ["notes", "quokka active"]
    );
    // What became of the others.
    let hits = w
        .search(&w.alice, &listing(status(&[Superseded, Retracted])))
        .await;
    for h in hits {
        let m = h.memory.unwrap();
        if m.id == old {
            assert_eq!(m.superseded_by.as_deref(), Some(active.as_str()));
        } else {
            assert_eq!(m.retracted_reason.as_deref(), Some("It was wrong"));
        }
    }
}

#[tokio::test]
async fn type_repo_and_staleness_filter_memories() {
    let w = world().await;
    let typed = |t: MemoryType, new: NewMemory| NewMemory { mem_type: t, ..new };
    let repo = "northwind-corp/shop";
    w.write(
        &w.lead,
        typed(MemoryType::Project, in_project("NW", "a project fact")),
    )
    .await;
    w.write(
        &w.lead,
        typed(MemoryType::Reference, in_repo("northwind", repo, "a link")),
    )
    .await;
    let rule = w.write(&w.lead, in_project("NW", "a rule")).await;

    let filter = MemoryFilter {
        mem_type: Some(MemoryType::Reference),
        ..Default::default()
    };
    assert_eq!(w.titles(&w.lead, &listing(filter)).await, ["a link"]);
    // A clone URL and owner/name are the same repository.
    for repo in ["git@github.com:northwind-corp/shop.git", repo] {
        let filter = MemoryFilter {
            repo: Some(repo.into()),
            ..Default::default()
        };
        assert_eq!(w.titles(&w.lead, &listing(filter)).await, ["a link"]);
    }
    let stale = || {
        listing(MemoryFilter {
            stale_only: true,
            ..Default::default()
        })
    };
    assert_eq!(w.titles(&w.lead, &stale()).await, [""; 0]);
    // Past the 30 days of a project fact, not the 60 of a reference.
    w.clock.advance(31 * DAY);
    assert_eq!(w.titles(&w.lead, &stale()).await, ["a project fact"]);
    w.review(&rule, MemoryReviewAction::FlagStale, Some("It moved"))
        .await;
    let hits = w.search(&w.lead, &stale()).await;
    let reasons: Vec<_> = hits
        .iter()
        .map(|h| {
            let m = h.memory.as_ref().unwrap();
            assert!(m.stale, "{h:?}");
            (h.title.as_str(), m.stale_reason.as_deref())
        })
        .collect();
    // Listed with the last changed first.
    assert_eq!(
        reasons,
        [("a rule", Some("It moved")), ("a project fact", None)]
    );
}

#[tokio::test]
async fn memories_alternate_with_the_other_sources() {
    let w = world().await;
    // More mentions in a text of one length rank higher.
    for n in 1..=4 {
        let words = |n: usize| format!("{}{}", "quokka ".repeat(n), "filler ".repeat(8 - n));
        w.doc("NW", &format!("d{n}"), &words(n)).await;
        let new = NewMemory {
            body: words(n),
            ..in_project("NW", &format!("m{n}"))
        };
        w.write(&w.lead, new).await;
    }
    let titles = async |limit: i64, sources: &[KnowledgeSource]| -> Vec<String> {
        let query = KnowledgeQuery {
            limit,
            sources: sources.to_vec(),
            ..q("quokka")
        };
        let hits = w.search(&w.lead, &query).await;
        hits.into_iter().map(|h| h.title).collect()
    };
    use KnowledgeSource::{Doc, Handoff, Memory};
    assert_eq!(
        titles(10, &[]).await,
        ["d4", "m4", "d3", "m3", "d2", "m2", "d1", "m1"]
    );
    assert_eq!(titles(1, &[]).await, ["d4"]);
    assert_eq!(titles(5, &[]).await, ["d4", "m4", "d3", "m3", "d2"]);
    assert_eq!(titles(2, &[Memory, Doc]).await, ["d4", "m4"]);
    assert_eq!(titles(3, &[Memory]).await, ["m4", "m3", "m2"]);
    assert_eq!(titles(10, &[Doc]).await, ["d4", "d3", "d2", "d1"]);
    assert_eq!(titles(3, &[Handoff, Memory]).await, ["m4", "m3", "m2"]);

    // The longer list fills the places the shorter one leaves.
    for n in 5..=7 {
        w.doc("NW", &format!("d{n}"), &"quokka ".repeat(n)).await;
    }
    let seven = titles(11, &[]).await;
    assert_eq!(seven.len(), 11);
    assert_eq!(seven[7], "m1");
    assert!(seven[8..].iter().all(|t| t.starts_with('d')), "{seven:?}");
    assert_eq!(titles(9, &[]).await.len(), 9);
}

#[tokio::test]
async fn a_memory_filter_or_a_listing_takes_memories_only() {
    let w = world().await;
    w.write(&w.lead, in_project("NW", "quokka rule")).await;
    let filter = MemoryFilter {
        tainted: Some(false),
        ..Default::default()
    };
    let mixed = KnowledgeQuery {
        sources: vec![KnowledgeSource::Memory, KnowledgeSource::Doc],
        memory: filter.clone(),
        ..q("quokka")
    };
    w.invalid(&mixed, "filter memories only").await;
    let no_query = KnowledgeQuery {
        query: None,
        ..q("")
    };
    w.invalid(&no_query, "query is required").await;
    // As before: a query with no words finds nothing.
    assert!(w.search(&w.lead, &q("")).await.is_empty());
    assert!(w.search(&w.lead, &q("-")).await.is_empty());
    let implied = KnowledgeQuery {
        memory: filter,
        ..no_query
    };
    assert_eq!(w.titles(&w.lead, &implied).await, ["quokka rule"]);
    let wrong_scope = MemoryFilter {
        scope: Some(MemoryScope::Project),
        repo: Some("northwind-corp/shop".into()),
        ..Default::default()
    };
    w.invalid(&listing(wrong_scope), "repository-scoped").await;
}

/// An accept that changes the text is searchable by the new text only.
#[tokio::test]
async fn an_accepted_change_is_what_is_found() {
    let w = world().await;
    let id = w
        .write(
            &w.worker,
            NewMemory {
                authority: Some(MemoryAuthority::Agent),
                ..in_project("NW", "quokka")
            },
        )
        .await;
    let review = MemoryReview {
        updated_at: Some(ts::fmt(START)),
        description: Some("numbat".into()),
        body: Some("Body.".into()),
        ..MemoryReview::new(&id, MemoryReviewAction::Accept)
    };
    w.svc.review_memory(&w.lead, review).await.unwrap();
    assert_eq!(w.titles(&w.lead, &q("numbat")).await, ["numbat"]);
    assert!(w.search(&w.lead, &q("quokka")).await.is_empty());
}
