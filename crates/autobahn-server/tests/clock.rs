//! Time decisions driven by a manual clock: no sleeping.

use autobahn_server::clock::Clock;
use autobahn_server::error::Error;
use autobahn_server::model::{Actor, TaskState};
use autobahn_server::service::{NewTask, Service};

const START: i64 = 1_700_000_000_000;
const MINUTE: i64 = 60_000;

/// A service on a manual clock at `START`, users alice and bob in one
/// project, and a ready task in it.
async fn setup() -> (Clock, Service, Actor, Actor, String) {
    let clock = Clock::manual(START);
    let svc = Service::open_with_clock("sqlite::memory:", clock.clone())
        .await
        .unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let bob = svc.create_user("bob", "Bob", false).await.unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.add_member("acme", "bob").await.unwrap();
    svc.create_project(&alice, "acme", "web", "Website", "", None)
        .await
        .unwrap();
    let r = svc
        .create_task(
            &alice,
            NewTask {
                project: "WEB".into(),
                title: "t".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference;

    (clock, svc, alice, bob, r)
}

#[tokio::test]
async fn lease_expires_when_the_clock_passes_it() {
    let (clock, svc, alice, bob, r) = setup().await;
    svc.claim_task(&alice, &r, Some(10), None).await.unwrap();
    clock.advance(9 * MINUTE);
    let err = svc.claim_task(&bob, &r, None, None).await.unwrap_err();
    assert!(matches!(err, Error::Conflict(_)), "{err:?}");

    clock.advance(2 * MINUTE);
    let t = svc.claim_task(&bob, &r, None, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
}

#[tokio::test]
async fn two_services_hold_different_times() {
    let a = Clock::manual(1);
    let b = Clock::manual(2);
    let sa = Service::open_with_clock("sqlite::memory:", a.clone())
        .await
        .unwrap();
    let sb = Service::open_with_clock("sqlite::memory:", b.clone())
        .await
        .unwrap();
    a.advance(100);
    assert_eq!(sa.clock().now(), 101);
    assert_eq!(sb.clock().now(), 2);
}

#[tokio::test]
async fn the_sweeper_clears_a_lease_once_the_clock_passes_it() {
    let (clock, svc, alice, _bob, r) = setup().await;
    svc.claim_task(&alice, &r, Some(10), None).await.unwrap();
    clock.advance(9 * MINUTE);
    assert_eq!(svc.sweep_expired_leases().await.unwrap(), 0);
    clock.advance(2 * MINUTE);
    assert_eq!(svc.sweep_expired_leases().await.unwrap(), 1);
}

#[test]
#[should_panic(expected = "system clock")]
fn advancing_the_system_clock_panics() {
    Clock::System.advance(1);
}

#[tokio::test]
async fn progress_does_not_revive_an_expired_lease() {
    let (clock, svc, alice, bob, r) = setup().await;
    svc.claim_task(&alice, &r, Some(10), None).await.unwrap();
    clock.advance(5 * MINUTE);
    let t = svc.log_progress(&alice, &r, "working").await.unwrap();
    assert!(t.lease_expires_at.unwrap() > START + 10 * MINUTE);
    // Past the renewed lease, before any sweep.
    clock.advance(31 * MINUTE);
    let err = svc
        .log_progress(&alice, &r, "still here")
        .await
        .unwrap_err();
    assert!(err.to_string().contains("claim_task again"), "{err}");
    // The lease is free for someone else.
    let t = svc.claim_task(&bob, &r, None, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
}

#[tokio::test]
async fn a_lease_is_expired_at_exactly_its_expiry_time() {
    let (clock, svc, alice, bob, r) = setup().await;
    svc.claim_task(&alice, &r, Some(10), None).await.unwrap();
    clock.advance(10 * MINUTE);
    // At the expiry instant the holder can no longer renew it...
    let err = svc.log_progress(&alice, &r, "late").await.unwrap_err();
    assert!(err.to_string().contains("claim_task again"), "{err}");
    // ...and someone else can claim it.
    let t = svc.claim_task(&bob, &r, None, None).await.unwrap();
    assert_eq!(t.lease_holder.as_deref(), Some("bob"));
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;
