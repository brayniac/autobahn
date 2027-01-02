---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5504
branch: task/ab-5504
prs: []
---
# The lead-scope OOM test and a second kill in the scope

## Goal

`a_lead_scope_outlives_an_oom_kill_of_a_child`
(`crates/autobahn-client/src/leads/tmux.rs`, from
[the lead OOM scope entry](2026-12-29-lead-oom-scope.md)) starts a child
that allocates 400 MB in a scope capped at 200 MB, and expects the scope's
shell to live on and exit 7. The review of AB-4114 (PR #345) saw it fail in
1 of 7 full runs of the leads tests at a load average of about 150: the pane
ended with signal 9, and the scope's journal had two OOM kills 3 s apart
(from the task's report, AB-5504; the journal is not in the tree). Wanted:
a test that tells such a second kill from a scope policy that stops the
scope, and that still fails for the latter.

## Findings

- Inferred, not shown: under load, the kernel looked again before the
  killed child's memory was freed, and killed the shell. The child already
  sets its own `oom_score_adj` to 1000.
- systemd logs "A process of this unit has been killed by the OOM killer"
  once per kill when the kills are seconds apart, and "Failed with result
  'oom-kill'" only when it stopped the unit for one. Checked on the
  development machine with a temporary copy of the test (not committed)
  whose shell ran two 400 MB children 3 s apart and then `kill -9 $$`: each
  of its 3 runs read "2 kills, stopped false" from the scope's journal and
  was tried again, and the test then failed with "a second kill in each of
  3 runs".
- With `OOMPolicy=stop` the shell dies of SIGTERM (signal 15), not 9, and
  the journal has the "Failed with result" line. Checked with a temporary
  copy of the test that passed `--property=OOMPolicy=stop`: it failed,
  pane "signal 15".

## What shipped

- `oom_run` runs the scenario once and classifies it (`OomRun`): passed; a
  second kill (pane ended by SIGKILL, at least two kill lines in the
  scope's journal and no "Failed with result"); failed; or no 200 MB cap
  (the existing skip). Each run also checks that the client's own reader,
  `Tmux::oom`, says the same of the scope's journal. A stop line is waited
  for 2 s longer where the shell did not exit 7, because systemd logs it
  after the kill line.
- `a_lead_scope_outlives_an_oom_kill_of_a_child` runs it at most
  `OOM_TRIES` (3) times while each run is a second kill, and prints a line
  for each retry.
- `the_oom_check_fails_a_scope_with_oom_policy_stop` runs the same scenario
  with `--property=OOMPolicy=stop` after the client's own `continue` (the
  wrapper passes the launch's properties after its own, `WRAPPER`), and
  expects a failure that names the stop, not a retry.
- The allocation and its two guards (the cgroup name and `memory.max` of
  209715200) are unchanged.
- Left over from PR #394 (AB-5479):
  `exit_status_and_signals_pass_through`
  (`crates/autobahn-client/tests/sandbox_run.rs`) waits for the child when
  its output ends before the `trap-set` line, and names its exit status;
  `docs/pipeline.md` 3.2 says a finished group's `updated_at` is when it
  finished.

## Decisions

- Tell the second kill apart by the journal and try again, rather than
  protect the shell with `oom_score_adj`. An unprivileged process cannot
  lower the shell's score below its starting value (the lead's note on the
  task), and the child is already at 1000, the maximum; once the child is
  being reaped, the kernel passes over it and the shell is the only other
  candidate. The journal is what the client itself reads (`Tmux::oom`), and
  it outlives the scope, whose `memory.events` is gone once the shell has
  died. Reopen if systemd stops logging one line per kill.
- At least two kill lines, not one, for a retry: a pane ended by SIGKILL
  with one kill is not the case seen, and is left to fail.

## Ruled out

- Reading the scope's `memory.events` (`oom_kill`): the cgroup is removed
  when the shell dies, which is the case to classify. Reopen if the test
  keeps a process of its own in the scope.
- A nested cgroup for the child: the kill would then be the child cgroup's,
  not the scope's, so the scope's `OOMPolicy` would not be tested.

## Verification

20 runs of `cargo test --locked -p autobahn-client --lib -- leads::` with
`XDG_RUNTIME_DIR=/run/user/$(id -u)` and `AUTOBAHN_TEST_SYSTEMD=1`, one
after another, at the machine's own load (1-minute load average 54 to 64
at the start of each run, not the 150 of the failure): both OOM tests
passed in 20 of 20, with no retry, so the second kill did not occur in
them. Two runs each failed another test, not changed here and not
investigated here (AB-6310):
`leads::tests::a_launch_at_the_floor_holds_the_next_for_the_settle_time`
(`crates/autobahn-client/src/leads/tests.rs:5766`, run 5) and
`a_systemd_run_without_expand_environment_still_gives_the_scope`
(`crates/autobahn-client/src/leads/tmux.rs:1080`, its `settled` assertion,
run 14). The retry path and the stop check were shown by the temporary
copies under Findings.

After the check of `Tmux::oom` was added to each run, the two OOM tests
passed in 9 of 9 more runs of the pair, with no retry.
