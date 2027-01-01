---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5451
branch: task/ab-5451
prs: []
---
# Client tests: the variables that make a skip fail reach the test

## Goal

`test-support/hygiene.rs` removed every `AUTOBAHN_*` variable before `main`,
so `AUTOBAHN_TEST_SYSTEMD`, `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN` and
`AUTOBAHN_TEST_LAUNCHSERVICES` never reached a test binary that includes
it. With `AUTOBAHN_TEST_SYSTEMD=1`, a `leads::tmux` test printed
`skipped: ...` and passed (task AB-5451, found in the review of AB-4114).
Keep the three through the scrub, and make every skipped sandbox or systemd
test print one line in one form.

## What landed

- `test-support/hygiene.rs`: `KEPT_VARS` lists the three names; the scrub
  removes every other `AUTOBAHN_*`. The `AUTOBAHN_TEST_` prefix is not
  kept whole: `AUTOBAHN_TEST_SLEEP`, `AUTOBAHN_TEST_SETSID` and the like
  are test hooks a stray environment must not set.
- `test-support/skip.rs`: `skip(require, why)` panics with
  `<VAR>=1, but <test> would skip: <why>` when `require` names a variable
  set to `1`, else prints `test skipped: <test>: <why>` on one line. The
  test's name is the libtest thread's name. The line is written with
  `std::io::stderr()`, which libtest's capture does not take (it takes only
  `print!` and `eprint!`), so it shows in a plain `cargo test` run of a
  passing test.
- Skip sites moved to it: `leads::tmux::tests::skip`
  (`AUTOBAHN_TEST_SYSTEMD`); `usable` in `tests/sandbox/linux.rs`,
  `supported` in `tests/sandbox_run.rs` and `linux_sandbox_usable` in
  `tests/dispatch.rs` (`AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN`); the tmux skip
  in `tests/sandbox/macos.rs` (no variable). `linux_dispatch_refused` in
  `tests/dispatch.rs` checks the refusal rather than skipping, so it no
  longer goes through `linux_sandbox_usable` and prints no skip line; it
  still fails with the variable set where the sandbox refuses.
- The skip line can share a line with libtest's output. With
  `--test-threads=1` libtest prints `test <name> ... ` before the test
  runs, so the skip line follows it. With parallel tests, rack-ci's log of
  this branch has one test's skip line inside another test's result line,
  whose `ok` follows the reason. `skip::lines_in` finds `test skipped: `
  anywhere in a line, and the tests use it.
- Tests: in `tests/leftovers.rs`,
  `the_scrub_keeps_only_the_listed_test_variables` (the three reach a child
  run of the binary, three other `AUTOBAHN_TEST_*` do not) and
  `a_skip_fails_only_where_its_variable_requires_the_test`;
  `leads::tmux::tests::a_skip_fails_with_autobahn_test_systemd_and_prints_one_line_without`
  runs the OOM test in a child with a `PATH` of only git and ps;
  `a_refusing_sandbox_run_skips_a_test_or_fails_it_where_required` in
  `tests/sandbox/linux.rs` runs a test in a child with the debug-only
  `AUTOBAHN_SANDBOX_RUN_MUTANT=reject-resolve-unix`.
- Corrected: `2026-12-29-lead-oom-scope.md` (its verification run and the
  "found, not fixed" item) and `2026-12-26-sandboxed-dispatch-linux.md` (its
  `--test dispatch` run did not have the variable).
  `2026-12-26-sandbox-run-linux.md` needed none: `tests/sandbox_run.rs` does
  not include the hygiene module.

## Decisions

- An explicit list, not reading the variables before the scrub: one place
  to add a name, and the child processes a test starts see them too.
- Past the capture rather than relying on `--show-output`: AB-6266 needs
  the line in a CI log, and the CI command need not change.
- `AUTOBAHN_TEST_LAUNCHSERVICES` is only kept; macOS probe 6 still runs
  only with it, and a run without it prints no skip line. Reopen if a
  macOS CI needs to show it.

## Measured

On this Linux machine (kernel `7.2.12+deb13-amd64`, load average 40 to
65), on the branch:

- `cargo test -p autobahn-client --test leftovers`: 7 passed. With
  `AUTOBAHN_TEST_LAUNCHSERVICES` taken out of `KEPT_VARS`, and with the
  whole `AUTOBAHN_TEST_` prefix kept instead of the list,
  `the_scrub_keeps_only_the_listed_test_variables` failed (both mutants
  reverted). A first version that read `hygiene::KEPT_VARS` in the test
  passed the first mutant, so the test names the three itself.
- `cargo test -p autobahn-client --lib leads::tmux`: 14 passed. The job's
  environment has no `XDG_RUNTIME_DIR` or `DBUS_SESSION_BUS_ADDRESS`, so
  `every_launch_ends_in_the_clients_scope`,
  `a_systemd_run_without_expand_environment_still_gives_the_scope` and
  `a_lead_scope_outlives_an_oom_kill_of_a_child` each printed one
  `test skipped: leads::tmux::tests::<name>: systemd-run --user --scope ...
  failed ...` line in a plain run. With `AUTOBAHN_TEST_SYSTEMD=1` the same
  three failed with `AUTOBAHN_TEST_SYSTEMD=1, but <name> would skip: ...`.
  With `XDG_RUNTIME_DIR=/run/user/<uid>` and `AUTOBAHN_TEST_SYSTEMD=1`, 14
  passed and none skipped.
- `cargo test -p autobahn-client --test sandbox`: 9 passed, unset and with
  `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN=1`; none skipped (the sandbox works
  here). Also with `RUST_TEST_THREADS=1` for the new test.
- `cargo test -p autobahn-client --test sandbox_run`: 16 passed and
  `exit_status_and_signals_pass_through` failed, unset and set, three runs
  in a row (`left: Some(143)`, want 9): the SIGTERM sent 500 ms after the
  spawn reached `sh` before its `trap`. With the wait raised to 5 s (not
  committed) it passed. That test and that wait are unchanged here; it is
  a load flake, not a skip. None skipped.
- `cargo test -p autobahn-client --test dispatch` on the 14 tests that use
  `linux_sandbox_usable`, `sandboxed` or `linux_dispatch_refused`: 14
  passed, unset and set; none skipped.

## Left to do

- Done in AB-5479: `exit_status_and_signals_pass_through` in
  `tests/sandbox_run.rs` failed at a load of about 50 (see "Measured"); it
  now waits for the program's own line before it sends the signal.
- Silent on macOS: six Linux-only tests in `leads/tmux.rs` return at a
  `cfg!` check without a skip line. In a release build the new sandbox test
  does the same, because its mutant is debug-only.
- The tmux-only skips in `tests/leads.rs` (`have_tmux`) and
  `tests/supervisor.rs` (`a_live_lead_session_counts_toward_the_agent_cap`)
  still print their own `skipped:` text inside the capture; they need
  neither a sandbox nor systemd.
- AB-6266: set `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN` in CI once its guest
  can run the sandbox. `.rack-ci.toml` is unchanged here.
