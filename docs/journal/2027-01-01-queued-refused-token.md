---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4852
branch: task/ab-4852
prs: []
---
# A queued job whose token is refused says so; the refused-token advice finished

## Goal

Left over from the reviews of AB-4042
([2026-12-30-refused-token-message](2026-12-30-refused-token-message.md),
PR #340). A job that waits in the queue checks its lease with the server
when it leaves the queue (`leave_queue`, `crates/autobahn-client/src/
supervisor.rs`). On a 401 the check dropped the error and the job went on
waiting, so nothing said why it stayed queued. The kept-release completion
(`complete_pending_release`) called a 401 of its lease check "no
response". The advice of #340 named `token_env` for a worker that has both
`token` and `token_env`, though the inline token is the one used
(`WorkerConfig::resolve_token`, `config.rs`), and its "restart the client"
is not enough for the installed service, whose variables come from the env
file `service install` writes (`service.rs`). Three lines of #340 had no
test that fails when they are undone.

Outcome: shipped. A queued job and a kept release name a 401; the advice
names the token source used and the service's `service install`; the three
lines have tests that fail when undone.

## What changed

- `leave_queue`: a 401 on `get_task` or `log_progress` adds one warning
  and one log line, the first time (`queue_no_answer`): "the server refused
  the token for the queue's lease check (HTTP 401); this job keeps the
  token it was dispatched with, so correcting it does not help this job:
  <advice>, then cancel this job and dispatch the task again once its lease
  has ended; the job stays queued and starts by itself only if the server
  accepts its token again". The job still waits. A check whose two calls
  the server both answers removes it (`queue_answered`, called after the
  `log_progress` answer, so a refused `log_progress` after an answered
  `get_task` does not remove it and add it again), and so does any end of
  the job (`finish_done`: a cancel, a lost lease, the exit without a
  tracker, a stop by a signal, a recovery). No response changes nothing, as
  before. `State::token_refused` is not set: it is for the
  `supervisor_gone` notice of an owner that exited, and a queued job's
  owner is alive.
- `LeaseCheck::NoResponse` carries a `lease::NoAnswer`, so
  `complete_pending_release` bails with "the lease check: the server
  refused the token (HTTP 401); kept: ..." on a 401 (`NoAnswer::of_call`),
  and with the old "the lease check got no response; kept: ..." otherwise.
- Dispatch (`dispatch.rs`, the spec's `worker_config`) drops `token_env`
  too when the worker has an inline `token`. Only `Sup::token_advice`
  reads `token_env` from the spec (`grep -rn worker_config.token_env
  crates/*/src`); recovery and the roles code read client.toml.
- `Sup::token_advice` adds, for a token from a variable (worker or role),
  "(for the installed service, run `autobahn-client service install` again
  with the same options, in a shell that has every token, then the
  commands it prints)" (`SERVICE_ADVICE`). `service install` rewrites the
  whole env file and the unit from its shell and arguments
  (`docs/design.md`, `service install`), so a run without them drops what
  the earlier one wrote. `service install` loads nothing; it
  prints the commands that do (`InstallArgs`, `service.rs`).
- `docs/design.md`: the queue's step 3 and S2 step 5.

Tests (`crates/autobahn-client/tests/supervisor.rs` unless named):

- `a_queued_job_whose_token_is_refused_says_so_once_and_waits`: pauses the
  job at `leave_queue_pause`, revokes the token, lets about three checks
  be refused, checks one warning and one log line, no start, no token;
  restores the token in the database (`restore_pi_local`, which stands
  for a temporary 401: the server never un-revokes a token), and the job
  starts with the warning gone.
- `a_queued_job_keeps_its_token_after_a_new_one_in_the_variable`: after
  the 401, a new valid token for pi-local in `WORKER_TOKEN` and a new
  dispatcher leave the job queued with the same warning; a cancel ends it
  with the warning gone and an error that names the 401.
- `a_kept_release_whose_token_is_refused_says_so`: calls
  `complete_pending_release` with a revoked token.
- `a_worker_with_both_token_sources_is_told_about_the_inline_one`: the
  advice names the inline token, and the spec has neither field.
- `a_recovery_that_dies_clears_an_earlier_refused_token`: a recovery
  pauses at `before_kill`, after the clear, and is killed; the notice no
  longer blames the token.
- `a_token_refused_at_the_stop_paths_side_handoffs_is_named`: a 401 at the
  side-branch handoff of the stop path (SIGTERM with a lost lease) and
  then of a recovery from `stopping`; both go through `NoAnswer::during`.
- `a_role_jobs_refused_token_names_the_roles_variable`
  (`tests/supervisor/roles.rs`): the full text of a role job's advice.

## Decisions

- Drop `token_env` from the spec rather than refuse the pair in the config
  check: a client.toml with both would stop loading at the upgrade (the
  lead's note on the task). Reopen if the spec's `token_env` gets another
  reader.
- A longer notice line rather than a shorter advice: the advice names the
  worker and the variable, and cutting the service's sentence to fit would
  drop what the task asks for. Reopen if notices are read where 600
  characters a line is too long.
- One static sentence for the service rather than detecting whether this
  client is the service: the supervisor cannot tell which client will
  recover the job, and the sentence is right for both.
- The kept-release message gets no advice: `complete_pending_release` has
  the `PendingRelease`, not the worker's config. Reopen if a kept release
  left by a 401 is seen to stay unexplained.

- The queued job's advice is its own, not `token_advice` alone. The
  supervisor acts with the token of its start payload (`load`,
  `payload.token`) and never reads it again, and the server never accepts
  a revoked token again, so a corrected variable and a restarted client do
  nothing for the queued job; a probe in the review of PR #390 showed it
  staying queued. The cases of #340 keep `token_advice` as it is: there
  the owner exits and a new client recovers the job with its own token.
- The supervisor's behaviour on a 401 is unchanged: the job waits.
  AB-6298 is filed for a job that recovers by itself and for the queue it
  blocks. Reopen there.
- No test reaches a 401 of `log_progress` in `leave_queue` after an
  answered `get_task`. A revoked token refuses both calls, no hook sits
  between them, and the test proxy (`tests/support/proxy.rs`) forwards
  bytes without looking at the call. A test would need a hook in product
  code or an HTTP fake that refuses one method. Reopen if such a hook is
  added for another reason.

## Ruled out

- Refusing `token` with `token_env` in `Config` validation: see above.

## Verification

Second round (after the review of PR #390): see the end of this section.

On 2027-01-01, on a heavily loaded host, filtered runs only (the full
suite is left to CI):

- `cargo test --locked -p autobahn-client --test supervisor --
  a_token_refused_at_the_stop_paths a_role_jobs_refused_token
  refused_inline_token token_refused_before_the_push
  token_refused_for_whoami token_refused_at_the_side_handoff
  a_worker_with_both_token_sources a_queued_job_whose_token`: 8 passed.
  `a_kept_release_whose_token_is_refused_says_so`,
  `a_recovery_that_dies_clears_an_earlier_refused_token` and
  `an_unreachable_server_before_the_push_keeps_its_message` passed in the
  first run of the same target.
- `cargo test --locked -p autobahn-client --test supervisor -- queue
  kept_release release_that_fails supervisor_gone token`: 48 passed.
- `cargo test --locked -p autobahn-client --lib -- notices:: supervisor::
  lease::`: 57 passed.
- Mutations, all five at once, with the five new tests run: the clear of
  `token_refused` at the start of a recovery skipped, `NoAnswer::during`
  setting `token_refused: false`, the role advice without the service's
  sentence, the queue warning added on every check, and dispatch keeping
  `token_env`. Each of the five tests failed, on its own mutation's
  assertion.

Second round, on 2027-01-01, same host, filtered runs only:

- `cargo test --locked -p autobahn-client --test supervisor --
  a_queued_job a_kept_release_whose_token a_recovery_that_dies_clears
  a_role_jobs_refused_token a_worker_with_both_token_sources
  a_token_refused_at_the_stop_paths refused_inline_token`: 12 passed.
- Mutation: the strip of the queued warning in `finish_done` commented
  out; `a_queued_job_keeps_its_token_after_a_new_one_in_the_variable`
  failed on its assertion that the warning is gone after the cancel.
