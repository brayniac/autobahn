//! Lead leases (AB-2510): one lead session per project and scope, with
//! force takeover, renewal (by renew_lead and record_lead_usage), expiry,
//! release with the last release stored, and launch reservations.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{Actor, Role, TaskState};
use autobahn_server::service::accounting::NewLeadUsage;
use autobahn_server::service::clients::NewClientRegistration;
use autobahn_server::service::leads::{NewLeadClaim, NewLeadRelease};
use autobahn_server::service::{CatchUpQuery, NewTask, Service};
use autobahn_types::lead::LeadWindow;
use autobahn_types::usage::Usage;

/// 2026-12-25T00:00:00Z.
const T0: i64 = 1_798_156_800_000;
const MIN: i64 = 60_000;

struct World {
    svc: Service,
    clock: Clock,
    /// alice's Claude Code token.
    alice: Actor,
    /// alice's autobahn-client service token, another agent of alice.
    alice_client: Actor,
    bob: Actor,
}

/// Register `id` as `actor`'s client, leading WEB, so a claim naming it
/// passes the capability check (AB-2531).
async fn register(svc: &Service, actor: &Actor, id: &str) {
    svc.register_client(
        actor,
        id,
        &NewClientRegistration {
            display: "mac".into(),
            version: "0.1.36".into(),
            lead_projects: vec!["WEB".into()],
            ..Default::default()
        },
    )
    .await
    .unwrap();
}

async fn world() -> World {
    let clock = Clock::manual(T0);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let admin = svc.create_user("alice", "Alice", false).await.unwrap();
    let (alice, _) = svc
        .create_token("alice", Some("claude-code"), "")
        .await
        .unwrap();
    let (alice_client, _) = svc
        .create_token("alice", Some("autobahn-client"), "")
        .await
        .unwrap();
    svc.create_user("bob", "Bob", false).await.unwrap();
    let (bob, _) = svc
        .create_token("bob", Some("claude-code"), "")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&admin, "acme", "WEB", "Web", "", None)
        .await
        .unwrap();
    register(&svc, &alice_client, "client-1").await;
    register(&svc, &bob, "client-2").await;
    World {
        svc,
        clock,
        alice,
        alice_client,
        bob,
    }
}

fn claim(session: &str) -> NewLeadClaim {
    NewLeadClaim {
        session: session.into(),
        ..Default::default()
    }
}

fn conflict(e: Error) -> String {
    match e {
        Error::Conflict(m) => m,
        other => panic!("expected a conflict, got {other:?}"),
    }
}

async fn kinds(w: &World) -> Vec<(String, serde_json::Value)> {
    w.svc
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
        .filter(|e| e.kind.starts_with("lead_"))
        .map(|e| (e.kind, e.data))
        .collect()
}

#[tokio::test]
async fn claim_then_second_claim_refused_naming_holder_and_client() {
    let w = world().await;
    let c = w
        .svc
        .claim_lead(
            &w.alice,
            "WEB",
            &NewLeadClaim {
                client: Some("client-1".into()),
                ..claim("s1")
            },
        )
        .await
        .unwrap();
    assert_eq!(c.lease.holder, "alice/claude-code");
    assert_eq!(c.lease.session, "s1");
    assert_eq!(c.lease.client.as_deref(), Some("client-1"));
    assert!(!c.lease.reserved);
    assert_eq!(c.lease.since, T0);
    assert_eq!(c.lease.expires_at, T0 + 30 * MIN);
    assert!(c.forced_over.is_none());

    // The same session claiming again renews.
    w.clock.advance(10 * MIN);
    let again = w
        .svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    assert_eq!(again.lease.expires_at, T0 + 40 * MIN);
    assert_eq!(again.lease.client.as_deref(), Some("client-1"));

    // Another person, and another session of the same actor, are refused.
    for (who, session) in [(&w.bob, "s2"), (&w.alice, "s3")] {
        let m = conflict(
            w.svc
                .claim_lead(who, "WEB", &claim(session))
                .await
                .unwrap_err(),
        );
        assert!(m.contains("held by alice/claude-code"), "{m}");
        assert!(m.contains("session s1"), "{m}");
        assert!(m.contains("client client-1"), "{m}");
        assert!(m.contains("since 2026-12-25T00:00:00Z"), "{m}");
        assert!(m.contains("force"), "{m}");
    }
    let status = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert_eq!(status.lease.unwrap().session, "s1");
    let k = kinds(&w).await;
    assert_eq!(k.len(), 1, "{k:?}");
    assert_eq!(k[0].0, "lead_claimed");
    assert_eq!(k[0].1["session"], "s1");
}

#[tokio::test]
async fn force_takes_over_and_the_loser_cannot_renew() {
    let w = world().await;
    w.svc
        .claim_lead(
            &w.alice,
            "WEB",
            &NewLeadClaim {
                client: Some("client-1".into()),
                ..claim("auto")
            },
        )
        .await
        .unwrap();
    w.clock.advance(MIN);
    let c = w
        .svc
        .claim_lead(
            &w.bob,
            "WEB",
            &NewLeadClaim {
                force: true,
                ..claim("hand")
            },
        )
        .await
        .unwrap();
    assert_eq!(c.lease.holder, "bob/claude-code");
    assert_eq!(c.lease.session, "hand");
    let over = c.forced_over.unwrap();
    assert_eq!(over.holder, "alice/claude-code");
    assert_eq!(over.session, "auto");
    assert_eq!(over.client.as_deref(), Some("client-1"));

    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_forced"]
    );
    assert_eq!(k[1].1["forced_over"]["session"], "auto");
    assert_eq!(k[1].1["forced_over"]["holder"], "alice/claude-code");

    let m = conflict(
        w.svc
            .renew_lead(&w.alice, "WEB", None, "auto")
            .await
            .unwrap_err(),
    );
    assert!(
        m.contains("session auto does not hold the lead lease"),
        "{m}"
    );
    assert!(m.contains("held by bob/claude-code"), "{m}");
    // The winner renews.
    w.clock.advance(5 * MIN);
    let l = w.svc.renew_lead(&w.bob, "WEB", None, "hand").await.unwrap();
    assert_eq!(l.expires_at, T0 + 36 * MIN);
    // The loser cannot release it either.
    let m = conflict(
        w.svc
            .release_lead(
                &w.alice,
                "WEB",
                &NewLeadRelease {
                    session: "auto".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
    );
    assert!(m.contains("does not hold"), "{m}");
}

#[tokio::test]
async fn lease_expires_after_thirty_minutes_without_renewal() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    w.clock.advance(29 * MIN);
    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 0);
    w.svc
        .claim_lead(&w.bob, "WEB", &claim("s2"))
        .await
        .unwrap_err();
    w.clock.advance(MIN);
    // Past expiry and not yet swept: not held, and the holder cannot renew.
    assert!(
        w.svc
            .lead_lease(&w.alice, "WEB", None)
            .await
            .unwrap()
            .lease
            .is_none()
    );
    let m = conflict(
        w.svc
            .renew_lead(&w.alice, "WEB", None, "s1")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("expired"), "{m}");
    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 1);
    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 0);
    let m = conflict(
        w.svc
            .renew_lead(&w.alice, "WEB", None, "s1")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("expired or was never claimed"), "{m}");
    w.svc.claim_lead(&w.bob, "WEB", &claim("s2")).await.unwrap();
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_expired", "lead_claimed"]
    );
    assert_eq!(k[1].1["session"], "s1");
}

#[tokio::test]
async fn claim_over_an_expired_unswept_lease_records_the_expiry() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    let c = w.svc.claim_lead(&w.bob, "WEB", &claim("s2")).await.unwrap();
    assert!(c.forced_over.is_none());
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_expired", "lead_claimed"]
    );
}

/// AB-2543: an expired, unswept lease is reported in `expired_lease`; once
/// swept, `last_end` says the session expired; a later clean release makes
/// `last_end` a release. A scoped lease's expiry is not the unscoped one's.
#[tokio::test]
async fn lead_status_reports_the_expired_lease_and_how_the_last_session_ended() {
    let w = world().await;
    let s = w.svc.lead_lease(&w.alice, "WEB", None).await.unwrap();
    assert!(s.last_end.is_none() && s.expired_lease.is_none());
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    w.svc
        .claim_lead(
            &w.alice,
            "WEB",
            &NewLeadClaim {
                scope: Some("memory".into()),
                ..claim("m1")
            },
        )
        .await
        .unwrap();
    w.clock.advance(31 * MIN);
    let s = w.svc.lead_lease(&w.alice, "WEB", None).await.unwrap();
    assert!(s.lease.is_none());
    assert_eq!(s.expired_lease.as_ref().unwrap().session, "s1");
    assert!(s.last_end.is_none());

    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 2);
    let s = w.svc.lead_lease(&w.alice, "WEB", None).await.unwrap();
    assert!(s.expired_lease.is_none());
    let end = s.last_end.unwrap();
    assert_eq!(
        (end.kind.as_str(), end.session.as_str(), end.at),
        ("expired", "s1", T0 + 30 * MIN)
    );
    assert_eq!(end.by, "alice/claude-code");

    w.svc.claim_lead(&w.bob, "WEB", &claim("s2")).await.unwrap();
    w.clock.advance(MIN);
    w.svc
        .release_lead(
            &w.bob,
            "WEB",
            &NewLeadRelease {
                session: "s2".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let end = w
        .svc
        .lead_lease(&w.alice, "WEB", None)
        .await
        .unwrap()
        .last_end
        .unwrap();
    assert_eq!(
        (end.kind.as_str(), end.session.as_str()),
        ("released", "s2")
    );
    let scoped = w
        .svc
        .lead_lease(&w.alice, "WEB", Some("memory"))
        .await
        .unwrap()
        .last_end
        .unwrap();
    assert_eq!(
        (scoped.kind.as_str(), scoped.session.as_str()),
        ("expired", "m1")
    );
}

fn window(start: i64, end: i64) -> LeadWindow {
    LeadWindow {
        started_at: start,
        ended_at: end,
        model: Some("claude-opus-5-5".into()),
        usage: Usage {
            input_tokens: Some(1),
            ..Default::default()
        },
    }
}

#[tokio::test]
async fn record_lead_usage_renews_the_sessions_lease() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    // Another person's call for the same session id renews nothing. (Once
    // alice has usage under s1, the server refuses bob's calls for it.)
    w.clock.advance(5 * MIN);
    let r = w
        .svc
        .record_lead_usage(
            &w.bob,
            "WEB",
            &NewLeadUsage {
                agent_id: None,
                session_id: "s1".into(),
                windows: vec![],
            },
        )
        .await
        .unwrap();
    assert!(!r.lease_renewed);
    let l = w
        .svc
        .lead_lease(&w.alice, "WEB", None)
        .await
        .unwrap()
        .lease
        .unwrap();
    assert_eq!(l.expires_at, T0 + 30 * MIN);
    // Recorded through another of alice's tokens, as the client does.
    w.clock.advance(15 * MIN);
    let r = w
        .svc
        .record_lead_usage(
            &w.alice_client,
            "WEB",
            &NewLeadUsage {
                agent_id: None,
                session_id: "s1".into(),
                windows: vec![window(T0, T0 + 19 * MIN)],
            },
        )
        .await
        .unwrap();
    assert!(r.lease_renewed);
    let l = w
        .svc
        .lead_lease(&w.alice, "WEB", None)
        .await
        .unwrap()
        .lease
        .unwrap();
    assert_eq!(l.expires_at, T0 + 50 * MIN);
    w.clock.advance(31 * MIN);
    assert!(
        w.svc
            .lead_lease(&w.alice, "WEB", None)
            .await
            .unwrap()
            .lease
            .is_none()
    );
    // The holder's own usage after the expiry says the lease is gone.
    let r = w
        .svc
        .record_lead_usage(
            &w.alice_client,
            "WEB",
            &NewLeadUsage {
                agent_id: None,
                session_id: "s1".into(),
                windows: vec![window(T0 + 20 * MIN, T0 + 50 * MIN)],
            },
        )
        .await
        .unwrap();
    assert_eq!(r.recorded, 1);
    assert!(!r.lease_renewed);
}

#[tokio::test]
async fn another_person_presenting_the_holders_session_is_refused() {
    let w = world().await;
    // A reservation: bob's claim with its session does not convert it.
    w.svc
        .claim_lead(
            &w.alice_client,
            "WEB",
            &NewLeadClaim {
                client: Some("client-1".into()),
                reserve: true,
                ..claim("auto")
            },
        )
        .await
        .unwrap();
    let m = conflict(
        w.svc
            .claim_lead(&w.bob, "WEB", &claim("auto"))
            .await
            .unwrap_err(),
    );
    assert!(m.contains("reserved for a launch by"), "{m}");
    // Nor does releasing it free it.
    let release = NewLeadRelease {
        session: "auto".into(),
        ..Default::default()
    };
    let m = conflict(
        w.svc
            .release_lead(&w.bob, "WEB", &release)
            .await
            .unwrap_err(),
    );
    assert!(m.contains("does not hold"), "{m}");
    let c = w
        .svc
        .claim_lead(&w.alice, "WEB", &claim("auto"))
        .await
        .unwrap();
    assert!(c.converted);

    // The lease: bob cannot renew or release it with its session id.
    let m = conflict(
        w.svc
            .renew_lead(&w.bob, "WEB", None, "auto")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("held by alice/claude-code"), "{m}");
    let m = conflict(
        w.svc
            .release_lead(&w.bob, "WEB", &release)
            .await
            .unwrap_err(),
    );
    assert!(m.contains("held by alice/claude-code"), "{m}");
    let status = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert_eq!(status.lease.unwrap().session, "auto");
    assert!(status.last_release.is_none());
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_claimed"]
    );
}

#[tokio::test]
async fn releasing_a_reservation_keeps_the_last_release() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    w.clock.advance(MIN);
    w.svc
        .release_lead(
            &w.alice,
            "WEB",
            &NewLeadRelease {
                session: "s1".into(),
                handoff_path: Some("handoffs/lead-2026-12-25".into()),
                handoff_version: Some(3),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    w.clock.advance(MIN);
    w.svc
        .claim_lead(
            &w.alice_client,
            "WEB",
            &NewLeadClaim {
                client: Some("client-1".into()),
                reserve: true,
                ..claim("auto")
            },
        )
        .await
        .unwrap();
    // The launch failed; the client frees its reservation.
    let release = NewLeadRelease {
        session: "auto".into(),
        ..Default::default()
    };
    w.svc
        .release_lead(&w.alice_client, "WEB", &release)
        .await
        .unwrap();
    let status = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert!(status.lease.is_none());
    let last = status.last_release.unwrap();
    assert_eq!(last.session, "s1");
    assert_eq!(last.at, T0 + MIN);
    assert_eq!(last.handoff_version, Some(3));
    // A reservation's release is not stored, so a repeat is refused.
    let m = conflict(
        w.svc
            .release_lead(&w.alice_client, "WEB", &release)
            .await
            .unwrap_err(),
    );
    assert!(m.contains("expired or was never claimed"), "{m}");
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        [
            "lead_claimed",
            "lead_released",
            "lead_claimed",
            "lead_released"
        ]
    );
    assert_eq!(k[3].1["reserved"], true);
    // The next lead can claim.
    w.svc.claim_lead(&w.bob, "WEB", &claim("s2")).await.unwrap();
}

#[tokio::test]
async fn a_job_worker_cannot_claim_renew_or_release() {
    let w = world().await;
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
    // The worker may not touch a lease its person's lead holds.
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    let forbidden = |e: Error, call: &str| match e {
        Error::Forbidden(m) => assert!(m.contains(call), "{m}"),
        other => panic!("expected forbidden for {call}, got {other:?}"),
    };
    forbidden(
        w.svc
            .claim_lead(
                &worker,
                "WEB",
                &NewLeadClaim {
                    force: true,
                    ..claim("s1")
                },
            )
            .await
            .unwrap_err(),
        "claim_lead",
    );
    forbidden(
        w.svc
            .renew_lead(&worker, "WEB", None, "s1")
            .await
            .unwrap_err(),
        "renew_lead",
    );
    forbidden(
        w.svc
            .release_lead(
                &worker,
                "WEB",
                &NewLeadRelease {
                    session: "s1".into(),
                    ..Default::default()
                },
            )
            .await
            .unwrap_err(),
        "release_lead",
    );
    let l = w
        .svc
        .lead_lease(&w.alice, "WEB", None)
        .await
        .unwrap()
        .lease
        .unwrap();
    assert_eq!((l.session.as_str(), l.expires_at), ("s1", T0 + 30 * MIN));
}

#[tokio::test]
async fn release_stores_the_last_release() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("s1"))
        .await
        .unwrap();
    w.clock.advance(7 * MIN);
    let release = NewLeadRelease {
        session: "s1".into(),
        handoff_path: Some("handoffs/lead-2026-12-25".into()),
        handoff_version: Some(3),
        ..Default::default()
    };
    let r = w.svc.release_lead(&w.alice, "WEB", &release).await.unwrap();
    assert_eq!(r.session, "s1");
    assert_eq!(r.at, T0 + 7 * MIN);
    assert_eq!(r.by, "alice/claude-code");
    let status = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert!(status.lease.is_none());
    let last = status.last_release.unwrap();
    assert_eq!(last.session, "s1");
    assert_eq!(last.at, T0 + 7 * MIN);
    assert_eq!(
        last.handoff_path.as_deref(),
        Some("handoffs/lead-2026-12-25")
    );
    assert_eq!(last.handoff_version, Some(3));

    // A repeat returns the stored release and records nothing more.
    w.clock.advance(MIN);
    let again = w.svc.release_lead(&w.alice, "WEB", &release).await.unwrap();
    assert_eq!(again.at, T0 + 7 * MIN);
    let m = conflict(
        w.svc
            .renew_lead(&w.alice, "WEB", None, "s1")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("released it at"), "{m}");

    // The next lead's claim keeps the last release until it releases.
    w.svc.claim_lead(&w.bob, "WEB", &claim("s2")).await.unwrap();
    let status = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert_eq!(status.last_release.unwrap().session, "s1");
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_released", "lead_claimed"]
    );
    assert_eq!(k[1].1["handoff_version"], 3);

    // handoff_version needs handoff_path.
    let e = w
        .svc
        .release_lead(
            &w.bob,
            "WEB",
            &NewLeadRelease {
                session: "s2".into(),
                handoff_version: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

#[tokio::test]
async fn reservation_is_converted_by_the_same_session() {
    let w = world().await;
    let reserve = NewLeadClaim {
        client: Some("client-1".into()),
        reserve: true,
        ..claim("auto")
    };
    // A reservation needs a client.
    let e = w
        .svc
        .claim_lead(
            &w.alice_client,
            "WEB",
            &NewLeadClaim {
                reserve: true,
                ..claim("auto")
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
    let r = w
        .svc
        .claim_lead(&w.alice_client, "WEB", &reserve)
        .await
        .unwrap();
    assert!(r.lease.reserved);
    assert_eq!(r.lease.expires_at, T0 + 5 * MIN);
    // A repeated reservation changes nothing.
    w.clock.advance(MIN);
    let again = w
        .svc
        .claim_lead(&w.alice_client, "WEB", &reserve)
        .await
        .unwrap();
    assert_eq!(again.lease.expires_at, T0 + 5 * MIN);

    // Another claim or reservation is refused while it stands.
    let m = conflict(
        w.svc
            .claim_lead(&w.bob, "WEB", &claim("hand"))
            .await
            .unwrap_err(),
    );
    assert!(
        m.contains("reserved for a launch by alice/autobahn-client"),
        "{m}"
    );
    assert!(m.contains("client client-1"), "{m}");
    let m = conflict(
        w.svc
            .claim_lead(
                &w.bob,
                "WEB",
                &NewLeadClaim {
                    client: Some("client-2".into()),
                    reserve: true,
                    ..claim("auto2")
                },
            )
            .await
            .unwrap_err(),
    );
    assert!(m.contains("reserved"), "{m}");
    // A reservation is not renewed.
    let m = conflict(
        w.svc
            .renew_lead(&w.alice_client, "WEB", None, "auto")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("reservation"), "{m}");

    // The lead's own claim, with alice's other token, converts it.
    w.clock.advance(2 * MIN);
    let c = w
        .svc
        .claim_lead(&w.alice, "WEB", &claim("auto"))
        .await
        .unwrap();
    assert!(c.converted);
    assert!(!c.lease.reserved);
    assert_eq!(c.lease.holder, "alice/claude-code");
    assert_eq!(c.lease.client.as_deref(), Some("client-1"));
    assert_eq!(c.lease.expires_at, T0 + 33 * MIN);
    // A reserve by the lease's own session leaves the lease alone.
    let r = w
        .svc
        .claim_lead(&w.alice_client, "WEB", &reserve)
        .await
        .unwrap();
    assert!(!r.lease.reserved);
    assert_eq!(r.lease.expires_at, T0 + 33 * MIN);
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_claimed"]
    );
    assert_eq!(k[0].1["reserved"], true);
    assert_eq!(k[1].1["converted"], true);
}

#[tokio::test]
async fn reservation_expires_after_five_minutes() {
    let w = world().await;
    w.svc
        .claim_lead(
            &w.alice_client,
            "WEB",
            &NewLeadClaim {
                client: Some("client-1".into()),
                reserve: true,
                ..claim("auto")
            },
        )
        .await
        .unwrap();
    w.clock.advance(5 * MIN);
    assert_eq!(w.svc.sweep_expired_lead_leases().await.unwrap(), 1);
    // The launch failed: its late claim is a fresh claim, not a conversion.
    let c = w
        .svc
        .claim_lead(&w.bob, "WEB", &claim("hand"))
        .await
        .unwrap();
    assert!(!c.converted);
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("auto"))
        .await
        .unwrap_err();
    let k = kinds(&w).await;
    assert_eq!(
        k.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>(),
        ["lead_claimed", "lead_expired", "lead_claimed"]
    );
    assert_eq!(k[1].1["reserved"], true);
}

#[tokio::test]
async fn scoped_and_unscoped_leases_are_independent() {
    let w = world().await;
    w.svc
        .claim_lead(&w.alice, "WEB", &claim("auto"))
        .await
        .unwrap();
    let memory = NewLeadClaim {
        scope: Some("Memory".into()),
        ..claim("topic")
    };
    let c = w.svc.claim_lead(&w.bob, "WEB", &memory).await.unwrap();
    assert_eq!(c.lease.scope.as_deref(), Some("memory"));
    // A second claim on the scope is refused, naming the scope.
    let m = conflict(
        w.svc
            .claim_lead(
                &w.alice,
                "WEB",
                &NewLeadClaim {
                    scope: Some("memory".into()),
                    ..claim("other")
                },
            )
            .await
            .unwrap_err(),
    );
    assert!(m.contains("WEB (scope memory)"), "{m}");
    assert!(m.contains("bob/claude-code"), "{m}");
    // Releasing the scoped lease leaves the unscoped one.
    w.svc
        .release_lead(
            &w.bob,
            "WEB",
            &NewLeadRelease {
                scope: Some("memory".into()),
                session: "topic".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let whole = w.svc.lead_lease(&w.bob, "WEB", None).await.unwrap();
    assert_eq!(whole.lease.unwrap().session, "auto");
    assert!(whole.last_release.is_none());
    let scoped = w
        .svc
        .lead_lease(&w.bob, "WEB", Some("memory"))
        .await
        .unwrap();
    assert!(scoped.lease.is_none());
    assert_eq!(scoped.last_release.unwrap().session, "topic");
    // A scoped session id does not renew the unscoped lease.
    let m = conflict(
        w.svc
            .renew_lead(&w.bob, "WEB", None, "topic")
            .await
            .unwrap_err(),
    );
    assert!(m.contains("held by alice/claude-code"), "{m}");
    // A bad scope is refused.
    let e = w
        .svc
        .claim_lead(
            &w.bob,
            "WEB",
            &NewLeadClaim {
                scope: Some("no spaces".into()),
                ..claim("x")
            },
        )
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Invalid(_)), "{e:?}");
}

#[tokio::test]
async fn a_held_actor_cannot_claim() {
    let w = world().await;
    let (held, _) = w
        .svc
        .create_token_with_intake("bob", Some("pi"), "", true)
        .await
        .unwrap();
    let e = w
        .svc
        .claim_lead(&held, "WEB", &claim("s1"))
        .await
        .unwrap_err();
    assert!(matches!(e, Error::Forbidden(_)), "{e:?}");
}

/// The MCP tools and the HTTP routes, through a real server.
mod http {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientConfig};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;
    use serde_json::{Value, json};

    use autobahn_server::api;
    use autobahn_server::service::Service;

    async fn post(base: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
        let resp = reqwest::Client::new()
            .post(format!("{base}{path}"))
            .bearer_auth(token)
            .json(&body)
            .send()
            .await
            .unwrap();
        let status = resp.status().as_u16();
        let text = resp.text().await.unwrap();
        (
            status,
            serde_json::from_str(&text).unwrap_or(Value::String(text)),
        )
    }

    #[tokio::test]
    async fn claim_renew_release_over_mcp_and_http() {
        let svc = Service::open("sqlite::memory:").await.unwrap();
        let app = api::router(
            svc.clone(),
            api::Config {
                allowed_hosts: vec![],
                metrics_exclude_projects: vec![],
                ui_exclude_projects: vec![],
                researcher_url: None,
                researcher_token: None,
                web_auth: None,
            },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let alice = svc.create_user("alice", "Alice", false).await.unwrap();
        svc.create_user("bob", "Bob", false).await.unwrap();
        svc.create_customer(None, "acme", "Acme").await.unwrap();
        svc.add_member("acme", "alice").await.unwrap();
        svc.add_member("acme", "bob").await.unwrap();
        svc.create_project(&alice, "acme", "WEB", "Web", "", None)
            .await
            .unwrap();
        let (_, alice_tok) = svc.create_token("alice", None, "").await.unwrap();
        let (_, bob_tok) = svc.create_token("bob", None, "").await.unwrap();

        // Register the client over HTTP (AB-2531), so the claim naming it
        // passes the capability check.
        let resp = reqwest::Client::new()
            .put(format!("{base}/api/clients/c1"))
            .bearer_auth(&alice_tok)
            .json(&json!({ "display": "mac", "version": "0.1.36", "lead_projects": ["WEB"] }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let v: Value = resp.json().await.unwrap();
        assert_eq!(v["lead_projects"], json!(["WEB"]));
        assert_eq!(v["alive"], true);

        // Claim over MCP, with a client.
        let cfg = StreamableHttpClientTransportConfig::with_uri(format!("{base}/mcp"))
            .auth_header(alice_tok.clone());
        let conn = ClientConfig::default()
            .serve(StreamableHttpClientTransport::from_config(cfg))
            .await
            .unwrap();
        let args = json!({ "project": "WEB", "session": "s1", "client": "c1" });
        let r = conn
            .call_tool(
                CallToolRequestParams::new("claim_lead")
                    .with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap();
        assert_ne!(r.is_error, Some(true), "{:?}", r.content);
        let v = r.structured_content.unwrap();
        assert_eq!(v["lease"]["session"], "s1");
        assert_eq!(v["lease"]["client"], "c1");

        // bob is refused over HTTP with 409, naming the holder and client.
        let (status, body) = post(
            &base,
            "/api/projects/WEB/lead/claim",
            &bob_tok,
            json!({ "session": "s2" }),
        )
        .await;
        assert_eq!(status, 409, "{body}");
        let text = body.to_string();
        assert!(
            text.contains("session s1") && text.contains("client c1"),
            "{text}"
        );

        let (status, body) = post(
            &base,
            "/api/projects/WEB/lead/renew",
            &alice_tok,
            json!({ "session": "s1" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["session"], "s1");

        let (status, body) = post(
            &base,
            "/api/projects/WEB/lead/release",
            &alice_tok,
            json!({ "session": "s1", "handoff_path": "handoffs/lead-2026-12-25",
                    "handoff_version": 2 }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["handoff_version"], 2);

        let (status, body) = post(
            &base,
            "/api/projects/WEB/lead/claim",
            &bob_tok,
            json!({ "session": "s2", "scope": "memory" }),
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert_eq!(body["lease"]["scope"], "memory");
    }
}

/// `token-list --holders` (AB-4965): a lead session holds each token that
/// renewed its lease within the last 30 minutes, renewed by `claim_lead`,
/// `renew_lead` or the client's `record_lead_usage`; a token that stopped
/// renewing it drops out, and so does every token once the lease ends.
#[tokio::test]
async fn a_lead_session_holds_the_tokens_that_renew_its_lease() {
    let w = world().await;
    let (_, lead) = w
        .svc
        .create_token("alice", Some("claude-code"), "old")
        .await
        .unwrap();
    let (_, client) = w
        .svc
        .create_token("alice", Some("autobahn-client"), "old-client")
        .await
        .unwrap();
    let lead = w.svc.authenticate(&lead).await.unwrap();
    let client = w.svc.authenticate(&client).await.unwrap();
    let held = |w: &World| {
        let svc = w.svc.clone();
        async move {
            let mut v: Vec<(String, String)> = svc
                .token_holders(None, None)
                .await
                .unwrap()
                .into_iter()
                .flat_map(|r| {
                    r.holders
                        .into_iter()
                        .map(move |h| (r.token.label.clone(), format!("{} {}", h.kind, h.session)))
                })
                .collect();
            v.sort();
            v
        }
    };
    // A reservation is the launching client's, not the session's.
    register(&w.svc, &client, "client-3").await;
    w.svc
        .claim_lead(
            &client,
            "WEB",
            &NewLeadClaim {
                session: "s1".into(),
                client: Some("client-3".into()),
                reserve: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(held(&w).await, vec![]);
    w.svc.claim_lead(&lead, "WEB", &claim("s1")).await.unwrap();
    assert_eq!(held(&w).await, vec![("old".into(), "lead s1".into())]);
    let usage = NewLeadUsage {
        agent_id: None,
        session_id: "s1".into(),
        windows: vec![],
    };
    w.clock.advance(10 * MIN);
    let r = w
        .svc
        .record_lead_usage(&client, "WEB", &usage)
        .await
        .unwrap();
    assert!(r.lease_renewed);
    assert_eq!(
        held(&w).await,
        vec![
            ("old".into(), "lead s1".into()),
            ("old-client".into(), "lead s1".into())
        ]
    );
    // The session's own token renews no more: past 30 minutes it drops out.
    for _ in 0..3 {
        w.clock.advance(10 * MIN);
        w.svc
            .record_lead_usage(&client, "WEB", &usage)
            .await
            .unwrap();
    }
    assert_eq!(
        held(&w).await,
        vec![("old-client".into(), "lead s1".into())]
    );
    w.svc.renew_lead(&lead, "WEB", None, "s1").await.unwrap();
    assert_eq!(held(&w).await.len(), 2);
    // Lease expired: nothing holds either token.
    w.clock.advance(31 * MIN);
    assert_eq!(held(&w).await, vec![]);
}

/// A job holds the token that renews its task lease, for as long as it
/// renews it with `log_progress` or `write_handoff`. A note by an actor that
/// does not hold the lease, as a lead adds one, does not make its token a
/// holder (the review of AB-4965).
#[tokio::test]
async fn a_job_holds_only_the_token_that_renews_its_lease() {
    use autobahn_server::model::{AgentInfo, NewHandoff};
    let w = world().await;
    let token = async |agent: &str, label: &str| {
        let (_, t) = w
            .svc
            .create_token("alice", Some(agent), label)
            .await
            .unwrap();
        w.svc.authenticate(&t).await.unwrap()
    };
    let lead = token("claude-code", "lead").await;
    let worker = token("claude-worker", "worker").await;
    let job = "6b37d893-3330907-33-1f0ee30b";
    let agent = AgentInfo {
        agent: "claude-code".into(),
        model: None,
        session_id: Some(job.into()),
        machine: None,
    };
    let task = w
        .svc
        .create_task(
            &lead,
            NewTask {
                project: "WEB".into(),
                title: "t".into(),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;
    let held = async || {
        let mut v: Vec<(String, i64)> = w
            .svc
            .token_holders(None, None)
            .await
            .unwrap()
            .into_iter()
            .flat_map(|r| {
                r.holders
                    .into_iter()
                    .map(move |h| (format!("{} {}", r.token.label, h.kind), h.renewed_at))
            })
            .collect();
        v.sort();
        v
    };
    let by_worker = |w: &World| vec![("worker job".to_string(), w.clock.now())];

    w.svc
        .claim_task(&worker, &task, None, Some(&agent))
        .await
        .unwrap();
    w.svc
        .log_progress(&lead, &task, "a note, no lease")
        .await
        .unwrap();
    assert_eq!(held().await, by_worker(&w));
    // Past the 30 minutes of the claim, by progress alone.
    for _ in 0..4 {
        w.clock.advance(10 * MIN);
        w.svc.log_progress(&worker, &task, "on").await.unwrap();
        w.svc.log_progress(&lead, &task, "a note").await.unwrap();
    }
    assert_eq!(held().await, by_worker(&w));
    w.clock.advance(10 * MIN);
    w.svc
        .write_handoff(
            &worker,
            &task,
            &NewHandoff {
                body: "## Goal\nx".into(),
                code: None,
                agent: Some(agent),
            },
        )
        .await
        .unwrap();
    assert_eq!(held().await, by_worker(&w));
}

/// A session that claims its own live lease again renews it, so the token
/// of that call holds it.
#[tokio::test]
async fn a_repeated_claim_lead_records_its_token() {
    let w = world().await;
    let mut actors = Vec::new();
    for label in ["old", "new"] {
        let (_, t) = w
            .svc
            .create_token("alice", Some("claude-code"), label)
            .await
            .unwrap();
        actors.push(w.svc.authenticate(&t).await.unwrap());
    }
    for a in &actors {
        w.svc.claim_lead(a, "WEB", &claim("s1")).await.unwrap();
    }
    let mut labels: Vec<String> = w
        .svc
        .token_holders(None, None)
        .await
        .unwrap()
        .into_iter()
        .filter(|r| !r.holders.is_empty())
        .map(|r| r.token.label)
        .collect();
    labels.sort();
    assert_eq!(labels, ["new", "old"]);
}
