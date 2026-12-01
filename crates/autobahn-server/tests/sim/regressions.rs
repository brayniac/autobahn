//! Shrunk failing event lists from the simulator, one test each. Paste the
//! list a failure prints, name the test for the bug, and say what it was.

use super::engine::{Ev, run};

/// seed 1: the last claimant wrote a handoff onto a task that had been
/// completed and then closed by someone else.
#[tokio::test]
async fn handoff_after_the_task_closed() {
    let events = vec![
        Ev::Claim {
            actor: 2,
            task: 4,
            minutes: 5,
        },
        Ev::CreateTask {
            actor: 2,
            ready: false,
        },
        Ev::Complete {
            actor: 2,
            task: 3,
            review: true,
        },
        Ev::Update {
            actor: 1,
            task: 3,
            state: 4,
            force: false,
        },
        Ev::Handoff { actor: 2, task: 6 },
    ];
    if let Err(f) = run(&events).await {
        panic!("{f:?}");
    }
}
