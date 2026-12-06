---
status: open
opened: 2026-12-05
updated: 2026-12-05
task: AB-135
branch: task/ab-135
prs: []
---
# Record who sent SIGTERM/SIGINT to a supervisor

## Goal

A job ended `failed` with `stopped by SIGTERM in phase running` well before
its deadline and nothing recorded the sender (AB-135, 2026-12-04). A likely
source was a test agent's cleanup that matched processes by name, since real
supervisors share the `autobahn-client` name. The supervisor now records
`si_pid`, `si_uid` and the sender's executable path.

## What shipped

- `crates/autobahn-client/src/procs.rs`: `install_sender_capture` wraps
  tokio's SIGTERM and SIGINT handlers with an `SA_SIGINFO` handler that stores
  `pid << 32 | uid` in one `AtomicU64` per signal and then calls the previous
  handler. `SenderSlot::get` resolves the path outside the handler.
- `crates/autobahn-client/src/supervisor.rs`: `stopped_by_sender` in
  `state.json`; the stop path adds `from pid N (uid U: path)` to the error;
  record mode adds it to the `... and finished anyway` warning.
- Tests: `sigterm_sender_pid_and_uid_are_recorded` and
  `sigint_sender_pid_and_uid_are_recorded` in
  `crates/autobahn-client/tests/supervisor.rs`, and unit tests in
  `procs.rs` (`sender_tests`).
- `docs/design.md` (Job supervisors) and `CHANGELOG.md` (Unreleased).

## Decisions

- First sender wins: the slot is written with a compare-exchange, so a later
  signal does not overwrite the sender recorded for the one the stop path
  acts on.
- SIGHUP is not captured. The task named SIGTERM and SIGINT, and the
  terminal sends SIGHUP with pid 0.
- A signal with `si_pid` 0 (kernel or terminal) records no sender and the
  error has no "from".
- Executable path only, capped at 256 bytes at a char boundary, on both
  platforms (`proc_pidpath`; `readlink /proc/<pid>/exe`). The sender's argv
  can hold secrets (a Claude Code Bash tool call's argv is the whole shell
  command) and the error goes to the server in the attempt's `error`.
- The lookup happens after the signal, outside the handler, because reading
  `/proc` or calling `proc_pidpath` is not async-signal-safe.

## Ruled out

- Recording argv through `KERN_PROCARGS2` or `/proc/<pid>/cmdline`: argv can
  hold secrets, and a review probe showed the macOS parse leaking environment
  entries. With a sender that rewrote its argv (perl `$0`), `take(argc)`
  returned `SECRET_TOKEN=hunter2`; an empty argv[0] did the same. Reopen only
  with a parser that stops at the argument count by structure and a policy
  for secrets in argv.
- Reading siginfo through tokio's signal stream: tokio's `Signal` gives no
  `si_pid`, so the handler wrap is needed.

## Limits

- If the sender exited and its pid was reused before the lookup, the path
  can name an unrelated process.
- A sender that already exited, the common case for `kill`, records pid and
  uid with no path.

## Verification

- `cargo test -p autobahn-client --test supervisor sender` and the unit tests
  in `procs.rs`.
- Linux build: `libc` 0.2.191 exposes `si_pid()` and `si_uid()` as unsafe
  methods on Linux. The signal code was copied into a standalone crate pinned
  to `libc = "=0.2.191"`; `cargo check --target aarch64-unknown-linux-gnu`
  and `--target x86_64-unknown-linux-gnu` both passed.
- Mutation checks: see the task's handoff.

## Left to do

- Confirm on a Linux host (rack-ci pi target) that the full crate builds and
  the two tests pass; only the signal code was checked there.
