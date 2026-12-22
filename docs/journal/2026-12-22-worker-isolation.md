---
status: open
opened: 2026-12-22
updated: 2026-12-22
task: AB-87
branch: task/ab-87
prs: []
commits: []
---
# Worker isolation: dispatched workers under a Seatbelt profile

## Goal

Keep a dispatched worker away from the person's cloud, GitHub, ssh and token
credentials and from outward-facing commands, by the operating system rather
than the prompt. A worker had run the real `gcloud` with the person's
credentials while testing a script against a stub directory that did not
exist. The design, its options and their measurements are the AB project doc
`design/ab-87-worker-credential-isolation` (version 4, agreed by the owner on
2026-12-22, plus six review corrections recorded in version 5).
`docs/design.md`, "Worker isolation", says what the client does.

## What changed

- `crates/autobahn-client/src/sandbox.rs` (new): the profile generator
  (`render_profile`), the self-test (`sandbox-probe`, `run_selftest`), the
  job's sandbox preparation (`prepare_job`), the refusal shims'
  subcommand and log, and the job-end cleanup.
- `src/config.rs`: `[isolation]`, default off.
- `src/dispatch.rs`: the sandbox step before `spec.json` is written; the
  prompt paragraph; the WIP commit in `finish` under the profile text.
- `src/supervisor.rs`: the refusal listener, the side-branch commit under the
  profile, and the cleanup at the job's end.
- `src/git.rs`: `Repo::with_sandbox`.
- `src/procs.rs`: `try_lock_existing` opens read-only, so the worker's own
  `job_status`, `wait_job` and `extend_job` work under the profile.
- Tests: `tests/sandbox.rs` (profile under the real `sandbox-exec`, control
  outside, one mutant per probe, git under the profile) and, in
  `tests/dispatch.rs`, an isolated dispatch end to end and a refused codex
  dispatch.

## Decisions

- Follow design v4 with the review corrections: `packed-refs.lock` writable
  (`packed-refs` denied); `/private/tmp/claude-<uid>/` write-denied except
  entries whose name contains the job id; the stopped-process sweep kills
  only stopped, parent-1, zero-CPU processes started during the job; probe
  7 by `sandbox_check`; `SelfTest.app` at `<state>/sandbox-selftest/`; one
  `CARGO_HOME` per job.
- Probe 7 calls `sandbox_check` through Rust FFI in the client's own
  `sandbox-probe` rather than a separate C helper. It makes the same two
  calls, and the self-test then needs no compiler or extra binary.
- Probes 1 to 6 run in the same subcommand, as real operations. Probe 3 uses
  `sandbox_check` for the keychain's two mach services instead of matching
  `security`'s error text, which differs between denied and not-found only
  in the name of the failing call.
- Grants are `read = [paths]` and `ports = [n]` per worker or project,
  rather than named grants such as `ssh-rack`, so no host-specific key name
  is in the code.
- The profile is rendered and the self-test run at dispatch, not in the
  supervisor, so a failure refuses the dispatch with the task given back
  and the caller sees the reason. The profile text goes in `spec.json`,
  which the worker cannot write; the supervisor commits under that text.
- The refusal log is written by the supervisor from a unix socket
  (`r.sock`), because the worker can write anything in its job directory.
  A socket path over 104 bytes disables the log with a warning.
- A codex worker is refused while isolation applies to it, until it is
  known whether codex rotates its refresh token.
- pi workers get `PI_CODING_AGENT_DIR` with copies of `models.json` and
  `settings.json`. The profile does not deny `~/.pi/agent/models.json`,
  as in design v4.

## Measured while implementing

On this Mac (macOS 27.2.1), once each unless stated:

- A headless Claude Code worker keeps its scratch files under
  `/private/tmp/claude-<uid>/<slug of its working directory>`, and the slug
  of a job worktree contains the job id. Hence the allow by job id.
- Any Seatbelt profile, `(allow default)` alone included, makes exec of a
  setuid binary fail: `sandbox-exec -f <profile> /bin/ps` exited 71 with
  `execvp() of '/bin/ps' failed: Operation not permitted`. `pgrep` is not
  setuid and sees other processes from inside the sandbox; probe 6 uses it.
- `flock(LOCK_EX)` on a read-only descriptor works on a file the profile
  write-denies.
- `sandbox_check` for `appleevent-send` and for the
  `com.apple.coreservices.appleevents` lookup returned 1 under a profile
  with both denies and 0 outside.
- Mutation: removing the rule each probe covers makes exactly that probe
  fail (`tests/sandbox.rs`, `each_probe_catches_its_rule_removed`, run
  repeatedly; probe 6's two mutants once with
  `AUTOBAHN_TEST_LAUNCHSERVICES=1`). Removing the coreservices regex fails
  probes 6 and 7, since it covers both services. Dropping the
  `sandbox-exec` wrap in dispatch made the end-to-end test fail with the
  canary read and `main` moved.

## Ruled out

- A canary socket in the state directory: under the test harness's
  temporary directory its path was over 104 bytes and `bind` failed. The
  socket moved to `/private/tmp/autobahn-canary-<uid>/`, which the profile
  denies too. Reopen if that directory becomes unsuitable (another user
  owning it is refused).

## Left to do

- The real-dispatch demonstrations (design 5, acceptance 1 to 4) need the
  lead, since a worker cannot dispatch; the steps are in the AB-87 handoff.
- Not checked: codex refresh-token rotation; whether `task_for_pid` lets a
  sandboxed process drive an unsandboxed one; whether Claude Code writes
  into the linked `plugins` directory at start (denied under the profile).
- The per-job memory cap of design 4 is not built.
