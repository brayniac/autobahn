//! Deterministic simulation of task, lease and attempt state.
//!
//! `cargo test` runs `DEFAULT_SEEDS` seeds. `SIM_SEEDS=N` runs seeds 0..N;
//! `SIM_SEED=S` replays one seed. A failure prints the seed, the shrunk
//! event list and the failed invariant; paste the list into
//! `regressions.rs`. See `engine.rs` for the model and the invariants.

mod engine;
mod regressions;

use engine::{generate, run, shrink};

const DEFAULT_SEEDS: u64 = 200;
const EVENTS_PER_SEED: usize = 80;

fn rt() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

/// Seeds are split across threads, each with its own runtime and databases.
/// A failure in any thread panics the test with that thread's message.
fn run_seeds(seeds: std::ops::Range<u64>) {
    let threads = std::thread::available_parallelism().map_or(1, |n| n.get().min(8)) as u64;
    let handles: Vec<_> = (0..threads)
        .map(|k| {
            let seeds = seeds.clone();
            std::thread::spawn(move || run_seed_list(seeds.filter(|s| s % threads == k).collect()))
        })
        .collect();
    for h in handles {
        if let Err(e) = h.join() {
            std::panic::resume_unwind(e);
        }
    }
}

fn run_seed_list(seeds: Vec<u64>) {
    let rt = rt();
    for seed in seeds {
        let events = generate(seed, EVENTS_PER_SEED);
        // A panic in the service or the harness still names its seed.
        let res =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(run(&events))));
        let res = match res {
            Ok(r) => r,
            Err(p) => {
                eprintln!("simulation panicked: seed {seed}");
                std::panic::resume_unwind(p);
            }
        };
        if let Err(f) = res {
            let small = rt.block_on(shrink(events, f.kind));
            let again = rt.block_on(run(&small)).unwrap_err();
            panic!(
                "simulation failed: seed {seed}, invariant {:?}: {}\n\
                 shrunk to {} events (failed at step {}: {}):\n{:#?}",
                f.kind,
                f.msg,
                small.len(),
                again.step,
                again.msg,
                small
            );
        }
    }
}

#[test]
fn default_seeds() {
    let n = std::env::var("SIM_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_SEEDS);
    run_seeds(0..n);
}

/// Replay one seed: `SIM_SEED=17 cargo test -p autobahn-server --test sim one_seed`.
#[test]
fn one_seed() {
    if let Some(s) = std::env::var("SIM_SEED").ok().and_then(|v| v.parse().ok()) {
        run_seeds(s..s + 1);
    }
}

/// A long run for occasional use: `cargo test --test sim -- --ignored`.
#[test]
#[ignore]
fn many_seeds() {
    run_seeds(0..5_000);
}

#[path = "../../../../test-support/hygiene.rs"]
mod hygiene;
