//! The client capability registry, project lead settings and lead placement
//! (AB-2531): register_client, liveness and the 30-day deletion, matching in
//! lead_demand and claim_lead, update_project's lead settings, and the
//! no-capable-client alert. All on a manual clock.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{Actor, LeadSettings, TaskState};
use autobahn_server::service::clients::{
    LeadAlertSweep, LeadSettingsUpdate, NewClientRegistration,
};
use autobahn_server::service::lead_demand::{LeadDemand, LeadDemandQuery};
use autobahn_server::service::leads::{NewLeadClaim, NewLeadRelease};
use autobahn_server::service::{CatchUpQuery, NewTask, Service, TaskPatch};
use serde_json::json;

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;
const DAY: i64 = 24 * 60 * MIN;

struct World {
    svc: Service,
    clock: Clock,
    /// alice, a person, member of acme (WEB, API).
    alice: Actor,
    /// alice's autobahn-client service token.
    client: Actor,
    /// alice's Claude Code token: the lead.
    lead: Actor,
    /// bob, member of acme.
    bob: Actor,
    /// carol, member of globex only (OPS).
    carol: Actor,
}

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    let carol = svc.create_user("carol", "Carol", false).await.unwrap();
    let (client, _) = svc
        .create_token("alice", Some("autobahn-client"), "")
        .await
        .unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (bob, _) = svc
        .create_token("bob", Some("autobahn-client"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.create_customer(None, "globex", "Globex").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.add_member("globex", "carol").await.unwrap();
    for key in ["WEB", "API"] {
        svc.create_project(&alice, "acme", key, key, "", None)
            .await
            .unwrap();
    }
    svc.create_project(&carol, "globex", "OPS", "Ops", "", None)
        .await
        .unwrap();
    World {
        svc,
        clock,
        alice,
        client,
        lead,
        bob,
        carol,
    }
}

fn reg(tags: &[&str], projects: &[&str]) -> NewClientRegistration {
    NewClientRegistration {
        display: "mac-studio".into(),
        version: "0.1.36".into(),
        tags: tags.iter().map(|t| t.to_string()).collect(),
        facts: None,
        lead_projects: projects.iter().map(|p| p.to_string()).collect(),
        budget: None,
    }
}

async fn requires(w: &World, key: &str, tags: &[&str]) {
    w.svc
        .update_project(
            &w.alice,
            key,
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                requires: Some(tags.iter().map(|t| t.to_string()).collect()),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
}

async fn demand(w: &World, client: &str) -> LeadDemand {
    w.svc
        .lead_demand(
            &w.client,
            "WEB",
            &LeadDemandQuery {
                client: Some(client.into()),
                ..Default::default()
            },
        )
        .await
        .unwrap()
}

/// A task of WEB in review, so WEB needs a lead.
async fn review_task(w: &World) -> String {
    let r = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "a change".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    set_state(w, &r, TaskState::Review).await;
    r
}

async fn set_state(w: &World, r: &str, state: TaskState) {
    w.svc
        .update_task(
            &w.alice,
            r,
            TaskPatch {
                state: Some(state),
                force: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
}

fn forbidden(e: Error) -> String {
    match e {
        Error::Forbidden(m) => m,
        other => panic!("expected forbidden, got {other:?}"),
    }
}

#[tokio::test]
async fn register_then_re_register_replaces_and_keeps_first_seen() {
    let w = world().await;
    let mut r = reg(&["OS:macos", "worker:claude", "os:macos"], &["web"]);
    r.facts = Some(
        json!({"cores": 24, "mem_gb": 128})
            .as_object()
            .unwrap()
            .clone(),
    );
    let c = w.svc.register_client(&w.client, "c1", &r).await.unwrap();
    assert_eq!(c.id, "c1");
    assert_eq!(c.owner, "alice/autobahn-client");
    assert_eq!(c.tags, ["os:macos", "worker:claude"]);
    assert_eq!(c.lead_projects, ["WEB"]);
    assert_eq!(
        serde_json::Value::Object(c.facts),
        json!({"cores": 24, "mem_gb": 128})
    );
    assert_eq!((c.first_seen, c.last_seen, c.registered_at), (T0, T0, T0));
    assert!(c.alive);

    w.clock.advance(10 * MIN);
    let c = w
        .svc
        .register_client(&w.client, "c1", &reg(&["os:linux"], &["WEB", "API"]))
        .await
        .unwrap();
    assert_eq!(c.tags, ["os:linux"]);
    assert_eq!(c.lead_projects, ["WEB", "API"]);
    assert!(c.facts.is_empty(), "facts omitted means {{}}");
    assert_eq!(c.first_seen, T0);
    assert_eq!(
        (c.last_seen, c.registered_at),
        (T0 + 10 * MIN, T0 + 10 * MIN)
    );

    let list = w.svc.list_clients(&w.bob, "API").await.unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].id, "c1");
    // carol cannot see acme's projects, so not its clients either.
    assert!(w.svc.list_clients(&w.carol, "WEB").await.is_err());
}

#[tokio::test]
async fn another_actors_client_id_is_refused() {
    let w = world().await;
    w.svc
        .register_client(&w.client, "c1", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    // Another person.
    let m = forbidden(
        w.svc
            .register_client(&w.bob, "c1", &reg(&[], &["WEB"]))
            .await
            .unwrap_err(),
    );
    assert!(m.contains("registered by another actor"), "{m}");
    // Another token of the same person is another actor too.
    forbidden(
        w.svc
            .register_client(&w.lead, "c1", &reg(&[], &["WEB"]))
            .await
            .unwrap_err(),
    );
    // The row is unchanged.
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(list[0].owner, "alice/autobahn-client");
}

#[tokio::test]
async fn bad_registrations_are_refused() {
    let w = world().await;
    // A project the caller cannot see is not found.
    let e = w
        .svc
        .register_client(&w.client, "c1", &reg(&[], &["OPS"]))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    for (id, r) in [
        ("not an id", reg(&[], &[])),
        ("c1", reg(&["has space"], &[])),
        (
            "c1",
            NewClientRegistration {
                display: " ".into(),
                ..reg(&[], &[])
            },
        ),
        (
            "c1",
            NewClientRegistration {
                facts: Some(json!({"x": "y".repeat(3000)}).as_object().unwrap().clone()),
                ..reg(&[], &[])
            },
        ),
    ] {
        let e = w.svc.register_client(&w.client, id, &r).await.unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{id}: {e:?}");
    }
    assert!(
        w.svc
            .list_clients(&w.alice, "WEB")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn alive_and_stale_boundaries_and_lead_demand_refreshes_last_seen() {
    let w = world().await;
    w.svc
        .register_client(&w.client, "c1", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    // At exactly 5 minutes the client is alive.
    w.clock.set(T0 + 5 * MIN);
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert!(list[0].alive);
    // One millisecond later it is stale.
    w.clock.set(T0 + 5 * MIN + 1);
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert!(!list[0].alive);
    assert_eq!(list[0].last_seen, T0);

    // lead_demand with client moves last_seen, so it is alive again.
    let d = demand(&w, "c1").await;
    assert!(d.capable, "{:?}", d.capable_note);
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert!(list[0].alive);
    assert_eq!(list[0].last_seen, T0 + 5 * MIN + 1);

    // Another person's token naming the client does not move it.
    w.clock.advance(4 * MIN);
    w.svc
        .lead_demand(
            &w.bob,
            "WEB",
            &LeadDemandQuery {
                client: Some("c1".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(list[0].last_seen, T0 + 5 * MIN + 1);
}

#[tokio::test]
async fn clients_unseen_for_30_days_are_deleted() {
    let w = world().await;
    w.svc
        .register_client(&w.client, "old", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    w.clock.advance(DAY);
    w.svc
        .register_client(&w.client, "new", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    // At exactly 30 days unseen, kept.
    w.clock.set(T0 + 30 * DAY);
    assert_eq!(w.svc.sweep_stale_clients().await.unwrap(), 0);
    w.clock.set(T0 + 30 * DAY + 1);
    assert_eq!(w.svc.sweep_stale_clients().await.unwrap(), 1);
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(
        list.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
        ["new"]
    );
    // The deleted id is free again, for anyone.
    w.svc
        .register_client(&w.bob, "old", &reg(&[], &["WEB"]))
        .await
        .unwrap();
}

#[tokio::test]
async fn update_project_sets_and_reads_lead_settings_with_defaults() {
    let w = world().await;
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert_eq!(p.lead, LeadSettings::default());
    assert_eq!(
        serde_json::to_value(&p.lead).unwrap(),
        json!({"enabled": true, "requires": [], "allow_merge": true, "allow_release": false})
    );
    let d = w
        .svc
        .lead_demand(&w.alice, "WEB", &LeadDemandQuery::default())
        .await
        .unwrap();
    assert_eq!(d.settings, LeadSettings::default());
    // Without client: not capable, nothing missing.
    assert!(!d.capable);
    assert!(d.missing.is_empty());

    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(false),
                requires: Some(vec!["Label:GPU".into(), "os:macos".into()]),
                allow_merge: Some(false),
                allow_release: Some(true),
            }),
        )
        .await
        .unwrap();
    let want = LeadSettings {
        enabled: false,
        requires: vec!["label:gpu".into(), "os:macos".into()],
        allow_merge: false,
        allow_release: true,
    };
    assert_eq!(p.lead, want);
    // A partial update keeps the other fields.
    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            Some("Web v2"),
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                allow_merge: Some(true),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(
        p.lead,
        LeadSettings {
            allow_merge: true,
            ..want.clone()
        }
    );
    // No lead argument keeps them all.
    let p = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            Some("Web v3"),
            None,
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(
        p.lead,
        LeadSettings {
            allow_merge: true,
            ..want
        }
    );
    let d = w
        .svc
        .lead_demand(&w.alice, "WEB", &LeadDemandQuery::default())
        .await
        .unwrap();
    assert_eq!(d.settings, p.lead);
    // Other projects keep the defaults.
    assert_eq!(
        w.svc.get_project(&w.alice, "API").await.unwrap().lead,
        LeadSettings::default()
    );
    // A bad tag is refused.
    let e = w
        .svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                requires: Some(vec!["a b".into()]),
                ..Default::default()
            }),
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

/// `lead.allow_release` (AB-5490): off by default, set and cleared on its
/// own, kept by an update that leaves it out (as an older client's does),
/// recorded in the project_updated event, and returned by lead_demand
/// beside allow_merge.
#[tokio::test]
async fn allow_release_defaults_false_and_round_trips_beside_allow_merge() {
    let w = world().await;
    let p = w.svc.get_project(&w.alice, "WEB").await.unwrap();
    assert!(!p.lead.allow_release);
    let update = |lead: LeadSettingsUpdate| {
        let svc = &w.svc;
        let alice = &w.alice;
        async move {
            svc.update_project(alice, "WEB", None, None, None, None, None, Some(&lead))
                .await
                .unwrap()
        }
    };
    let p = update(LeadSettingsUpdate {
        allow_release: Some(true),
        ..Default::default()
    })
    .await;
    assert!(p.lead.allow_release);
    assert!(p.lead.allow_merge, "allow_merge keeps its default");
    let d = w
        .svc
        .lead_demand(&w.alice, "WEB", &LeadDemandQuery::default())
        .await
        .unwrap();
    let settings = serde_json::to_value(&d.settings).unwrap();
    assert_eq!(settings["allow_merge"], true);
    assert_eq!(settings["allow_release"], true);
    // An update naming only allow_merge, as a client that does not know
    // allow_release sends, keeps it.
    let p = update(LeadSettingsUpdate {
        allow_merge: Some(false),
        ..Default::default()
    })
    .await;
    assert!(!p.lead.allow_merge);
    assert!(p.lead.allow_release);
    // Cleared on its own.
    let p = update(LeadSettingsUpdate {
        allow_release: Some(false),
        ..Default::default()
    })
    .await;
    assert!(!p.lead.allow_release);
    assert!(!p.lead.allow_merge);
    // The other project is untouched.
    assert!(
        !w.svc
            .get_project(&w.alice, "API")
            .await
            .unwrap()
            .lead
            .allow_release
    );
    // The update that set it is recorded.
    let events: Vec<String> =
        sqlx::query_scalar("SELECT data FROM events WHERE kind = 'project_updated' ORDER BY id")
            .fetch_all(w.svc.pool())
            .await
            .unwrap();
    let sets: Vec<_> = events
        .iter()
        .map(|e| serde_json::from_str::<serde_json::Value>(e).unwrap())
        .filter_map(|e| e.get("lead.allow_release").cloned())
        .collect();
    assert_eq!(sets, [json!(true), json!(false)]);
}

/// Settings stored by a server before `allow_release`, read back by this
/// one: the field is absent and reads as false.
#[test]
fn lead_settings_without_allow_release_read_as_false() {
    let s: LeadSettings =
        serde_json::from_value(json!({"enabled": true, "requires": [], "allow_merge": true}))
            .unwrap();
    assert!(!s.allow_release);
    assert!(s.allow_merge);
}

#[tokio::test]
async fn matching_reports_capable_and_missing() {
    let w = world().await;
    requires(&w, "WEB", &["os:macos", "label:gpu"]).await;
    // Not registered: every required tag is missing.
    let d = demand(&w, "c1").await;
    assert!(!d.capable);
    assert_eq!(d.missing, ["label:gpu", "os:macos"]);
    assert!(d.capable_note.unwrap().contains("not registered"));

    // A missing tag.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:macos"], &["WEB"]))
        .await
        .unwrap();
    let d = demand(&w, "c1").await;
    assert!(!d.capable);
    assert_eq!(d.missing, ["label:gpu"]);
    assert_eq!(d.settings.requires, ["label:gpu", "os:macos"]);

    // Every tag: capable.
    w.svc
        .register_client(
            &w.client,
            "c1",
            &reg(&["os:macos", "label:gpu", "arch:aarch64"], &["WEB"]),
        )
        .await
        .unwrap();
    let d = demand(&w, "c1").await;
    assert!(d.capable, "{:?}", d.capable_note);
    assert!(d.missing.is_empty());
    assert!(d.capable_note.is_none());

    // facts change neither capable nor missing.
    let mut with_facts = reg(&["os:macos", "label:gpu"], &["WEB"]);
    with_facts.facts = Some(
        json!({"cores": 2, "gpu": false})
            .as_object()
            .unwrap()
            .clone(),
    );
    w.svc
        .register_client(&w.client, "c1", &with_facts)
        .await
        .unwrap();
    let d = demand(&w, "c1").await;
    assert!(d.capable);
    assert!(d.missing.is_empty());
    let mut few = reg(&["os:macos"], &["WEB"]);
    few.facts = Some(json!({"label:gpu": true}).as_object().unwrap().clone());
    w.svc.register_client(&w.client, "c1", &few).await.unwrap();
    let d = demand(&w, "c1").await;
    assert!(!d.capable);
    assert_eq!(d.missing, ["label:gpu"]);

    // The project not in lead_projects.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:macos", "label:gpu"], &["API"]))
        .await
        .unwrap();
    let d = demand(&w, "c1").await;
    assert!(!d.capable);
    assert!(d.missing.is_empty());
    assert!(d.capable_note.unwrap().contains("lead_projects"));

    // A stale client: lead_demand refreshes it, so check through claim_lead
    // and list_clients instead.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:macos", "label:gpu"], &["WEB"]))
        .await
        .unwrap();
    w.clock.advance(5 * MIN + 1);
    let m = forbidden(
        w.svc
            .claim_lead(
                &w.lead,
                "WEB",
                &NewLeadClaim {
                    session: "s1".into(),
                    client: Some("c1".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
    );
    assert!(m.contains("stale"), "{m}");
}

#[tokio::test]
async fn claim_lead_refuses_an_incapable_client_and_takes_one_without_client() {
    let w = world().await;
    requires(&w, "WEB", &["os:macos"]).await;
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:linux"], &["WEB"]))
        .await
        .unwrap();
    let claim = |client: Option<&str>, reserve: bool| NewLeadClaim {
        session: "s1".into(),
        client: client.map(String::from),
        reserve,
        ..Default::default()
    };
    // A missing tag: refused, for the lease and for a launch reservation.
    for reserve in [false, true] {
        let m = forbidden(
            w.svc
                .claim_lead(&w.client, "WEB", &claim(Some("c1"), reserve))
                .await
                .unwrap_err(),
        );
        assert!(m.contains("os:macos"), "{m}");
    }
    // An unregistered client: refused.
    forbidden(
        w.svc
            .claim_lead(&w.lead, "WEB", &claim(Some("nope"), false))
            .await
            .unwrap_err(),
    );
    // bob cannot borrow alice's client, capable or not.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:macos"], &["WEB"]))
        .await
        .unwrap();
    forbidden(
        w.svc
            .claim_lead(&w.bob, "WEB", &claim(Some("c1"), false))
            .await
            .unwrap_err(),
    );
    // Capable: the client's reservation, converted by the lead's own claim
    // (another token of alice).
    let r = w
        .svc
        .claim_lead(&w.client, "WEB", &claim(Some("c1"), true))
        .await
        .unwrap();
    assert!(r.lease.reserved);
    let c = w
        .svc
        .claim_lead(&w.lead, "WEB", &claim(Some("c1"), false))
        .await
        .unwrap();
    assert!(c.converted);
    w.svc
        .release_lead(
            &w.lead,
            "WEB",
            &NewLeadRelease {
                session: "s1".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();

    // A hand-run lead (no client) is not checked, even with no capable
    // client anywhere.
    requires(&w, "WEB", &["label:nowhere"]).await;
    let c = w
        .svc
        .claim_lead(&w.lead, "WEB", &claim(None, false))
        .await
        .unwrap();
    assert!(c.lease.client.is_none());
}

#[tokio::test]
async fn alert_is_raised_after_the_threshold_once_and_cleared() {
    let w = world().await;
    requires(&w, "WEB", &["os:macos"]).await;
    // No demand: no alert, however long.
    w.clock.advance(60 * MIN);
    assert_eq!(
        w.svc.check_lead_alerts(30).await.unwrap(),
        LeadAlertSweep::default()
    );
    let t = review_task(&w).await;
    let since = w.clock.now();
    // Demand, no capable client: nothing before 30 minutes.
    w.clock.advance(30 * MIN - 1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 0);
    w.clock.advance(1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 1);
    let alerts = w.svc.lead_alerts(&w.alice, None, false).await.unwrap();
    assert_eq!(alerts.len(), 1);
    let a = &alerts[0];
    assert_eq!(a.project, "WEB");
    assert_eq!(a.since, since);
    assert_eq!(a.raised_at, since + 30 * MIN);
    assert_eq!(
        a.text,
        "no client can lead WEB: needs os:macos; capable clients: none registered"
    );
    // The notification went through queue_lead_alert.
    let n = w.svc.notifications(10).await.unwrap();
    assert_eq!(n.len(), 1);
    assert_eq!(n[0].kind, "lead_alert");
    assert_eq!(Some(&n[0].id), a.notification.as_ref());
    assert_eq!(n[0].payload.alert.as_deref(), Some(a.text.as_str()));
    // carol does not see acme's alerts.
    assert!(
        w.svc
            .lead_alerts(&w.carol, None, false)
            .await
            .unwrap()
            .is_empty()
    );

    // Once: later passes raise nothing more.
    for _ in 0..3 {
        w.clock.advance(10 * MIN);
        assert_eq!(
            w.svc.check_lead_alerts(30).await.unwrap(),
            LeadAlertSweep::default()
        );
    }
    assert_eq!(w.svc.notifications(10).await.unwrap().len(), 1);

    // A client without the tag does not clear it.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:linux"], &["WEB"]))
        .await
        .unwrap();
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().cleared, 0);

    // A capable client alive clears it, with the time.
    w.svc
        .register_client(&w.client, "c1", &reg(&["os:macos"], &["WEB"]))
        .await
        .unwrap();
    let cleared_at = w.clock.now();
    assert_eq!(
        w.svc.check_lead_alerts(30).await.unwrap(),
        LeadAlertSweep {
            raised: 0,
            cleared: 1
        }
    );
    assert!(
        w.svc
            .lead_alerts(&w.alice, None, false)
            .await
            .unwrap()
            .is_empty()
    );
    let all = w
        .svc
        .lead_alerts(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].cleared_at, Some(cleared_at));
    assert_eq!(
        all[0].cleared_reason.as_deref(),
        Some("capable_client_alive")
    );

    // The client goes stale: the threshold counts from when it was last
    // alive (last_seen + 5 minutes).
    w.clock.advance(5 * MIN + 30 * MIN - 1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 0);
    w.clock.advance(1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 1);
    let a = &w.svc.lead_alerts(&w.alice, None, false).await.unwrap()[0];
    assert!(
        a.text.starts_with(
            "no client can lead WEB: needs os:macos; capable clients: none alive, last seen \
             2026-12-25T"
        ),
        "{}",
        a.text
    );
    assert!(a.text.ends_with("(mac-studio)"), "{}", a.text);

    // Demand ends: cleared.
    set_state(&w, &t, TaskState::Done).await;
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().cleared, 1);
    let all = w
        .svc
        .lead_alerts(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(all[0].cleared_reason.as_deref(), Some("demand_ended"));

    // The events.
    let kinds: Vec<String> = w
        .svc
        .catch_up(
            &w.alice,
            &CatchUpQuery {
                since: Some(T0 - 1),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .events
        .into_iter()
        .filter(|e| e.kind.starts_with("lead_alert"))
        .map(|e| e.kind)
        .collect();
    assert_eq!(
        kinds,
        [
            "lead_alert_raised",
            "lead_alert_cleared",
            "lead_alert_raised",
            "lead_alert_cleared"
        ]
    );
}

#[tokio::test]
async fn alert_skips_disabled_projects_and_held_leases() {
    let w = world().await;
    review_task(&w).await;
    w.clock.advance(31 * MIN);
    // lead.enabled false: no alert.
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 0);
    // A held lease (a hand-run lead): no alert.
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(true),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    w.svc
        .claim_lead(
            &w.lead,
            "WEB",
            &NewLeadClaim {
                session: "s1".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 0);
    // Released: the threshold counts from the release.
    w.svc
        .release_lead(
            &w.lead,
            "WEB",
            &NewLeadRelease {
                session: "s1".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.clock.advance(30 * MIN - 1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 0);
    w.clock.advance(1);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 1);
    // Disabling the project clears the open alert.
    w.svc
        .update_project(
            &w.alice,
            "WEB",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().cleared, 1);
    let all = w
        .svc
        .lead_alerts(&w.alice, Some("WEB"), true)
        .await
        .unwrap();
    assert_eq!(all[0].cleared_reason.as_deref(), Some("lead_disabled"));
}

/// The sweep never considers what is left of a merged project: its open
/// alert is cleared on the next pass, and no later pass raises one for it,
/// however long its leftover demand would have lasted.
#[tokio::test]
async fn alert_sweep_skips_a_merged_project() {
    let w = world().await;
    requires(&w, "WEB", &["os:nowhere"]).await;
    review_task(&w).await;
    w.clock.advance(31 * MIN);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 1);
    // The destination's lead is off, so the moved review task raises
    // nothing there and the sweep sees only the merged row's state.
    w.svc
        .update_project(
            &w.alice,
            "API",
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(false),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
    w.svc
        .merge_project("WEB", "API", &Default::default())
        .await
        .unwrap();
    // The merge leaves the row done, and no service call can make it active
    // again (`update_project` refuses a merged project). Set it active
    // directly, so the test covers the merged check on its own and not the
    // status check: without the merged check, the sweep would read the
    // row's demand and clear the alert as `demand_ended`.
    sqlx::query("UPDATE projects SET status = 'active' WHERE key = 'WEB_MERGED'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    assert_eq!(
        w.svc.check_lead_alerts(30).await.unwrap(),
        LeadAlertSweep {
            raised: 0,
            cleared: 1
        }
    );
    let all = w
        .svc
        .lead_alerts(&w.alice, Some("WEB_MERGED"), true)
        .await
        .unwrap();
    assert_eq!(all[0].cleared_reason.as_deref(), Some("project_inactive"));
    // With no project named, its alerts are in no listing.
    let listed = w.svc.lead_alerts(&w.alice, None, true).await.unwrap();
    assert!(
        listed.iter().all(|a| a.project != "WEB_MERGED"),
        "{listed:?}"
    );
    w.clock.advance(24 * 60 * MIN);
    assert_eq!(
        w.svc.check_lead_alerts(30).await.unwrap(),
        LeadAlertSweep::default()
    );
}

#[tokio::test]
async fn removing_a_member_stops_their_client_from_leading() {
    let w = world().await;
    w.svc
        .register_client(&w.bob, "b1", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    let claim = NewLeadClaim {
        session: "s1".into(),
        client: Some("b1".into()),
        reserve: true,
        ..Default::default()
    };
    // The service has no call to remove a member; the table is the truth.
    sqlx::query(
        "DELETE FROM customer_members WHERE user_id = (SELECT id FROM users WHERE handle = 'bob')",
    )
    .execute(w.svc.pool())
    .await
    .unwrap();
    // bob can no longer see WEB at all.
    let e = w.svc.claim_lead(&w.bob, "WEB", &claim).await.unwrap_err();
    assert!(matches!(e, Error::NotFound(_)), "{e:?}");
    // Nor is the client listed for WEB as alive and capable in the alert.
    review_task(&w).await;
    w.clock.advance(30 * MIN);
    assert_eq!(w.svc.check_lead_alerts(30).await.unwrap().raised, 1);
    let a = &w.svc.lead_alerts(&w.alice, None, false).await.unwrap()[0];
    assert!(
        a.text.contains(
            "none registered; 1 other client lists WEB but lacks a required tag or access"
        ),
        "{}",
        a.text
    );
}

async fn set_enabled(w: &World, key: &str, enabled: bool) {
    w.svc
        .update_project(
            &w.alice,
            key,
            None,
            None,
            None,
            None,
            None,
            Some(&LeadSettingsUpdate {
                enabled: Some(enabled),
                ..Default::default()
            }),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn lead_enabled_false_suppresses_demand_and_refuses_the_launch_reservation() {
    let w = world().await;
    w.svc
        .register_client(&w.client, "c1", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    let task = review_task(&w).await;
    let claim = |session: &str, reserve: bool| NewLeadClaim {
        session: session.into(),
        client: Some("c1".into()),
        reserve,
        ..Default::default()
    };
    set_enabled(&w, "WEB", false).await;
    // Not needed; the reasons are still listed, for information.
    let d = demand(&w, "c1").await;
    assert!(!d.needed);
    assert!(!d.settings.enabled);
    assert_eq!(d.reasons.len(), 1);
    assert_eq!(d.reasons[0].task, task);
    // The automatic launch's reservation is refused, naming the setting.
    let m = forbidden(
        w.svc
            .claim_lead(&w.client, "WEB", &claim("s1", true))
            .await
            .unwrap_err(),
    );
    assert!(m.contains("lead.enabled = false"), "{m}");
    assert!(
        w.svc
            .lead_lease(&w.alice, "WEB", None)
            .await
            .unwrap()
            .lease
            .is_none()
    );
    // A hand-run lead's claim (no reserve) is unaffected.
    w.svc
        .claim_lead(&w.lead, "WEB", &claim("s0", false))
        .await
        .unwrap();
    w.svc
        .release_lead(
            &w.lead,
            "WEB",
            &NewLeadRelease {
                session: "s0".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // Flipped back on: needed again, and the reservation is taken.
    set_enabled(&w, "WEB", true).await;
    let d = demand(&w, "c1").await;
    assert!(d.needed && d.settings.enabled);
    let r = w
        .svc
        .claim_lead(&w.client, "WEB", &claim("s1", true))
        .await
        .unwrap();
    assert!(r.lease.reserved);
}

// ---- The budget summary (AB-5349) -----------------------------------------

fn budget_report() -> autobahn_types::budget::BudgetReport {
    serde_json::from_value(json!({
        "at": "2026-12-25T00:00:00Z",
        "subscriptions": [{
            "name": "team-max",
            "vendor": "claude",
            "automatic_share": 0.5,
            "pacing": "linear",
            "burn_window_hours": 12.0,
            "burn_share": 1.0,
            "state": "over_paced",
            "phase": "paced",
            "used_percent": 40.0,
            "allowed_percent": 28.6,
            "resets_at": "2026-12-28T00:00:00Z",
            "read_at": "2026-12-25T00:00:00Z",
            "workers": ["claude"],
            "leads": true,
            "lead_projects": ["WEB"],
        }],
    }))
    .unwrap()
}

#[tokio::test]
async fn the_budget_is_stored_and_read_back_only_by_its_owner_and_an_admin() {
    let w = world().await;
    let root = w.svc.create_user("root", "Root", true).await.unwrap();
    let r = NewClientRegistration {
        budget: Some(budget_report()),
        ..reg(&[], &["WEB"])
    };
    let c = w.svc.register_client(&w.client, "c1", &r).await.unwrap();
    assert_eq!(c.budget, Some(budget_report()));

    // The owner, through any of alice's actors, and an admin.
    for (who, reader) in [("alice", &w.alice), ("lead", &w.lead), ("root", &root)] {
        let list = w.svc.list_clients(reader, "WEB").await.unwrap();
        assert_eq!(list[0].budget, Some(budget_report()), "{who}");
        let v = serde_json::to_value(&list[0]).unwrap();
        assert_eq!(v["budget"]["subscriptions"][0]["state"], "over_paced");
    }
    // bob shares WEB: he sees the client, and nothing of its budget, not
    // even that there is one.
    let list = w.svc.list_clients(&w.bob, "WEB").await.unwrap();
    assert_eq!(list[0].id, "c1");
    assert_eq!(list[0].budget, None);
    let v = serde_json::to_value(&list[0]).unwrap();
    assert!(v.get("budget").is_none(), "{v}");
    assert!(!v.to_string().contains("team-max"), "{v}");

    // A registration without one clears it: an older client, or one with
    // no [subscriptions].
    let c = w
        .svc
        .register_client(&w.client, "c1", &reg(&[], &["WEB"]))
        .await
        .unwrap();
    assert_eq!(c.budget, None);
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(list[0].budget, None);
    assert!(
        serde_json::to_value(&list[0])
            .unwrap()
            .get("budget")
            .is_none()
    );
}

#[tokio::test]
async fn a_budget_out_of_bounds_is_refused() {
    use autobahn_types::budget::{MAX_SUBSCRIPTIONS, SubscriptionBudget};
    let w = world().await;
    let one = budget_report().subscriptions[0].clone();
    type Spoil = Box<dyn Fn(&mut autobahn_types::budget::BudgetReport)>;
    let bad: Vec<(&str, Spoil)> = vec![
        ("at", Box::new(|b| b.at = "now".into())),
        (
            "used_percent",
            Box::new(|b| b.subscriptions[0].used_percent = Some(-3.0)),
        ),
        (
            "name",
            Box::new(|b| b.subscriptions[0].name = "a\u{7}b".into()),
        ),
        (
            "subscriptions",
            Box::new(move |b| {
                b.subscriptions = (0..=MAX_SUBSCRIPTIONS)
                    .map(|i| SubscriptionBudget {
                        name: format!("s{i}"),
                        ..one.clone()
                    })
                    .collect()
            }),
        ),
    ];
    for (what, f) in bad {
        let mut b = budget_report();
        f(&mut b);
        let r = NewClientRegistration {
            budget: Some(b),
            ..reg(&[], &["WEB"])
        };
        let e = w
            .svc
            .register_client(&w.client, "c1", &r)
            .await
            .unwrap_err();
        assert!(matches!(e, Error::Invalid(_)), "{what}: {e:?}");
    }
    assert!(
        w.svc
            .list_clients(&w.alice, "WEB")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn a_job_worker_token_and_a_held_actor_do_not_get_the_budget() {
    use autobahn_server::model::Role;
    let w = world().await;
    let r = NewClientRegistration {
        budget: Some(budget_report()),
        ..reg(&[], &["WEB"])
    };
    w.svc.register_client(&w.client, "c1", &r).await.unwrap();

    // A job's worker token, minted for alice's task: it sees the client,
    // not its budget. The supervisor's token is alice's own session.
    let (_, token) = w
        .svc
        .create_role_token("alice", Some("integrator"), "", Role::Integrator)
        .await
        .unwrap();
    let integrator = w.svc.authenticate(&token).await.unwrap();
    let task = w
        .svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "Fix the footer".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let tokens = w
        .svc
        .mint_job_token(&integrator, &task, "19a2b3c4-100-1-0a1b2c3d")
        .await
        .unwrap();
    let worker = w
        .svc
        .authenticate(tokens.worker_token.as_ref().unwrap())
        .await
        .unwrap();
    let list = w.svc.list_clients(&worker, "WEB").await.unwrap();
    assert_eq!(list[0].id, "c1");
    assert_eq!(list[0].budget, None);
    let v = serde_json::to_value(&list[0]).unwrap();
    assert!(v.get("budget").is_none(), "{v}");
    let list = w.svc.list_clients(&w.lead, "WEB").await.unwrap();
    assert_eq!(list[0].budget, Some(budget_report()));

    // A held agent actor of alice's.
    let held = w
        .svc
        .set_actor_intake("alice", Some("claude-code"), "held")
        .await
        .unwrap();
    let list = w.svc.list_clients(&held, "WEB").await.unwrap();
    assert_eq!(list[0].budget, None);
    assert!(
        serde_json::to_value(&list[0])
            .unwrap()
            .get("budget")
            .is_none()
    );
    // alice herself still does.
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(list[0].budget, Some(budget_report()));
}

#[tokio::test]
async fn a_stored_budget_the_server_cannot_read_is_flagged_to_the_owner() {
    let w = world().await;
    let r = NewClientRegistration {
        budget: Some(budget_report()),
        ..reg(&[], &["WEB"])
    };
    w.svc.register_client(&w.client, "c1", &r).await.unwrap();
    sqlx::query("UPDATE clients SET budget = '{\"at\": 7}' WHERE id = 'c1'")
        .execute(w.svc.pool())
        .await
        .unwrap();
    let list = w.svc.list_clients(&w.alice, "WEB").await.unwrap();
    assert_eq!(list[0].budget, None);
    assert!(list[0].budget_unreadable);
    let v = serde_json::to_value(&list[0]).unwrap();
    assert_eq!(v["budget_unreadable"], true);
    // bob learns nothing of it.
    let list = w.svc.list_clients(&w.bob, "WEB").await.unwrap();
    assert!(!list[0].budget_unreadable);
    let v = serde_json::to_value(&list[0]).unwrap();
    assert!(v.get("budget_unreadable").is_none(), "{v}");
}
