---
status: shipped
opened: 2026-12-22
updated: 2026-12-22
task: AB-2347
branch: task/ab-2347
prs: [264]
---
# The supervisor tells the gateway when a job ends

Status: shipped.

## Goal

`docs/inference-gateway.md`, A1 item 10: when a `gateway = true` worker's
job ends, send `DELETE {[gateway].url}/gateway/v1/jobs/{job_id}` so the
endpoint frees the slots it holds for the job. Before this, no code sent it,
so an endpoint that holds capacity per job was not told that the job had
ended.
Split from AB-83, which keeps leases, the preflight and
`inference_unavailable`. Follows
[the gateway env entry](2026-12-13-gateway-env.md).

## What landed

- `crates/autobahn-client/src/gateway.rs`: `end_job` sends the call with the
  token as a bearer and `X-Autobahn-Job: <job id>`. A 2xx or 404 ends it; a
  connection failure, a timeout or a 5xx is tried again, up to 3 tries of
  3 s, 0.5 s apart; any other answer, a redirect included, fails at once.
  No redirect is followed. A username and password in the URL are neither
  sent nor put in an error message, and a URL that does not parse is not
  quoted. The messages give reqwest's whole error chain.
- `Spec.gateway` (`jobfiles.rs`) records `[gateway]`'s url and token file
  for a gateway worker at dispatch (`dispatch.rs`). The token is not in the
  spec.
- `end_gateway_job` (`supervisor.rs`) runs in `after_worker` (success,
  failure, timeout, cancel) after the `finishing` write and
  `slot_lock = None`; in the stop path (a signal to the supervisor) after
  the task's release, before the side-branch push; in `recover_stopping`,
  also after the release; and in `recover_main` after the worker's group is
  killed and swept, or after the watched worker exits and
  `record_finish_input` writes. Every site follows
  `sweep_leftovers`. It sets `State.gateway_ended`, so a later recovery
  does not send it again. A failure other than a 404 goes to the log and
  the job's warnings.
- `Hooks.gateway_try_ms` shortens the per-try timeout and the wait between
  tries in tests; debug builds only.

## Decisions

- The live supervisor uses the token from the payload's `worker_env`, the
  value the worker was given. A recovery has no `worker_env`, so it reads
  the token file named in the spec. Putting the token in the spec was ruled
  out because the spec is on disk and holds no secrets.
- Called after the job-end sweep. A process the sweep leaves running (one
  on the `[sweep]` keep list, one SIGKILL did not end, one it cannot
  attribute) can still send a request, and the endpoint then holds a slot
  for the job until it frees it by itself.
- In `after_worker` it is sent after the `finishing` write. Sent before it,
  a supervisor lost during the call (up to 10 s with a silent endpoint)
  left the worker's end only in memory, and recovery ended a succeeded, a
  failed and a timed-out job as `supervisor_lost` (review of e3cddb6b).
  After it, recovery resumes from `finishing` and keeps the outcome. It is
  also after `slot_lock = None`, so the call does not hold the local slot.
- In the stop path it is sent after the task's release, which
  `docs/design.md`'s stop path and `docs/inference-gateway.md` A4 put
  first, so a silent endpoint does not delay the release (10.1 s before
  the move, measured in the review). Recovery from `stopping` does the
  same. When the autobahn server does not answer it, no release can be made,
  so it makes the call and leaves the job for the next recovery.
- It is still sent before the push in `after_worker`, so the slots are
  freed without waiting for git.
- A job whose worker never started sends nothing: it made no request. The
  exception is a supervisor lost between recording the worker's process and
  starting the worker: recovery cannot tell, and the extra call is harmless.
- `leave_unrecoverable` (a lost role job canceled while no client has its
  role's token) ends a job without the call.
- With `[isolation]` (AB-87) the call is unchanged: the supervisor makes it,
  not the sandboxed worker, and the supervisor does not run under the
  worker's Seatbelt profile.
- `gateway_ended` is set whatever the answer. A recovery after a failed call
  does not retry it; the endpoint frees the slot by itself.
- Worst-case delay is about 10 s (3 x 3 s + 2 x 0.5 s).

## Ruled out

- Sending the call from `finish_job`, which most paths reach: it runs after
  the push and release, which can take minutes when the server is slow, and
  the slot stays held meanwhile. Reopen if a path other than
  `leave_unrecoverable` is found that ends a worker without passing one of
  the call sites.

## Left to do

- Take item 10 out of AB-83's body when this merges.

## Verification

`cargo test -p autobahn-client --test supervisor gateway`
(`crates/autobahn-client/tests/supervisor/gateway.rs`), 11 tests: the call
arrives once with the job id and token after the worker exited, for each end
and for recovery of a lost supervisor (worker exited before the recovery,
and watched by it); it arrives after the sweep ended a process the worker
started in its own session; on SIGTERM it arrives once, after the release,
and so does the recovery of a supervisor lost in `stopping`; a recovery that
gets no answer from the autobahn server sends it before it gives up, and the
next recovery does not repeat it; a recovery after an answered call does not
send it again; a second job of a `max_jobs = 1` worker starts while the call
waits; a supervisor SIGKILLed while the call waits leaves the job in
`finishing`, and recovery keeps `succeeded`, `failed` and `timed_out` and
sends it again; 404, 500 and no answer leave the job `succeeded`; a worker
without `gateway` sends nothing. Unit tests in `gateway.rs`: a 307 to a page
that answers 200 is a failure; failures, a URL that does not parse included,
name neither the URL's password nor the token; the password is not sent; a
refused connection gives its cause.

Each mutation below failed a test:

- skipping the call in `after_worker` when `worker_end` is `TimedOut`
  (`a_gateway_job_end_is_sent_for_every_end`, case `timed_out`);
- skipping the call in a recovery
  (`recovery_of_a_lost_gateway_job_sends_the_job_end`, case `exited`);
- the call before `sweep_leftovers` in `after_worker`
  (`the_gateway_job_end_comes_after_the_sweep`);
- the call before the `finishing` write
  (`a_supervisor_lost_during_the_gateway_job_end_keeps_the_outcome`);
- the stop path's call removed, or moved before the release
  (`a_sigterm_sends_the_gateway_job_end_after_the_release`);
- the call in recovery from `finishing` removed
  (`a_supervisor_lost_during_the_gateway_job_end_keeps_the_outcome`);
- the call in recovery from `stopping` before the release
  (`recovery_from_stopping_sends_the_gateway_job_end_after_the_release`);
- the call left out when recovery from `stopping` gets no answer from the
  server (`an_unreachable_server_does_not_hold_back_the_gateway_job_end`);
- the `gateway_ended` check removed
  (`a_recovery_after_the_gateway_job_end_does_not_send_it_again`);
- the worker slot given up after the call
  (`the_gateway_job_end_does_not_hold_the_worker_slot`);
- no `redirect::Policy::none()`, and messages built from the URL with its
  userinfo (unit tests in `gateway.rs`).

Not covered by a test: the watch path's call placed before
`record_finish_input`.
