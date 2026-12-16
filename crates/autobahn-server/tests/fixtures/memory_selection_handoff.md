## Goal
Split the notification module out of the monolith so it can be built and released on its own, without changing what customers receive.

## Done
- Moved `notify/` into the crate `nw-notify` with its own `Cargo.toml` (commit 4f1c9ab2). The old path re-exports it until the next release.
- `NotifyConfig::from_env` reads NOTIFY_BATCH_SIZE and NOTIFY_INTERVAL_MS, with the same defaults as before (50 and 250).
- Replaced the global registry with a `Dispatcher` that is passed to the handlers. 23 call sites changed, all in `src/handlers/`.
- Added unit tests for batching: an empty batch, one that is exactly full, and one that closes on the interval.

## Decisions (and why)
- Kept the template files where they are. Moving them would change the path that the packaging script reads, and that script belongs to another team.
- The crate does not depend on the web framework. Handlers convert their request types first, which costs a few lines per handler and lets the crate be tested without a server.
- Batching stays in the process. A separate service was considered and needs its own deployment, health checks and alerts for a module that sends a few thousand messages a day.

## Ruled out
- A feature flag that switches between the old and the new path: both would have to be maintained, and nothing differs for the user.
- Generating the templates at compile time. The build became 40 seconds slower on a laptop.

## Left to do
1. Remove the re-export in `src/lib.rs` after the release.
2. Document `Dispatcher::flush` in the README of the crate; callers must call it before they exit.
3. Look at the two tests marked `#[ignore]`: they need a fake clock, and `tokio::time::pause` does not work with the thread they start.

## Open questions
Should the crate be published in the internal registry? It has no user outside this repository yet.

## How to verify
`cargo test -p nw-notify` (31 tests) and `cargo test --workspace`. Then start the server with `just dev`, place an order and check that one confirmation shows up in the local mailbox.
