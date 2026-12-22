---
status: shipped
opened: 2026-12-22
updated: 2026-12-22
task: AB-2347
branch: task/ab-2347
prs: []
---
# The supervisor tells the gateway when a job ends

Status: shipped.

## Goal

`docs/inference-gateway.md`, A1 item 10: when a `gateway = true` worker's
job ends, send `DELETE {[gateway].url}/gateway/v1/jobs/{job_id}` so the
endpoint frees the slots it holds for the job. Before this, no code sent it
and the endpoint kept a finished job's slot for its hold time (600 s as
deployed) while a waiting request gave up after 210 s (task AB-2347's
measurement; not in the tree). Split from AB-83, which keeps leases, the
preflight and `inference_unavailable`. Follows
[the gateway env entry](2026-12-13-gateway-env.md).

## What landed

- `crates/autobahn-client/src/gateway.rs`: `end_job` sends the call with the
  token as a bearer and `X-Autobahn-Job: <job id>`. A 2xx or 404 ends it; a
  connection failure, a timeout or a 5xx is tried again, up to 3 tries of
  3 s, 0.5 s apart; any other answer fails at once.
- `Spec.gateway` (`jobfiles.rs`) records `[gateway]`'s url and token file
  for a gateway worker at dispatch (`dispatch.rs`). The token is not in the
  spec.
- `end_gateway_job` (`supervisor.rs`) runs right after `sweep_leftovers` in
  `after_worker` (success, failure, timeout, cancel), in the stop path's
  worker stage (a signal to the supervisor), and in `recover_main` after
  the worker's group is killed or the watched worker exits. It sets
  `State.gateway_ended`, so a later recovery does not send it again. A
  failure other than a 404 goes to the log and the job's warnings.

## Decisions

- The live supervisor uses the token from the payload's `worker_env`, the
  value the worker was given. A recovery has no `worker_env`, so it reads
  the token file named in the spec. Putting the token in the spec was ruled
  out because the spec is on disk and holds no secrets.
- Sent after `sweep_leftovers`, so every process of the worker has ended and
  no later request takes a slot for the job. It is sent before the push and
  the release, so the slots are freed without waiting for git.
- `gateway_ended` is set whatever the answer. A recovery after a failed call
  does not retry it; the endpoint's hold time still frees the slot.
- Worst-case delay is about 10 s (3 x 3 s + 2 x 0.5 s), well under the
  210 s a waiting request allows.

## Ruled out

- Sending the call from `finish_job`, which every path reaches: it runs
  after the push and release, which can take minutes when the server is
  slow, and the slot stays held meanwhile. Reopen if a path is found that
  ends a worker without passing one of the four call sites.

## Left to do

- Take item 10 out of AB-83's body when this merges.

## Verification

`cargo test -p autobahn-client --test supervisor gateway`
(`crates/autobahn-client/tests/supervisor/gateway.rs`): the call arrives
once with the job id and token after the worker exited, for each end and
for recovery of a lost supervisor (worker exited before the recovery, and
watched by it); 404, 500 and no answer leave the job `succeeded`; a worker
without `gateway` sends nothing. Result: 4 passed, 38.5 s.

Each mutation below failed a test:

- skipping the call in `after_worker` when `worker_end` is `TimedOut`
  (`a_gateway_job_end_is_sent_for_every_end`, case `timed_out`);
- skipping the call in a recovery
  (`recovery_of_a_lost_gateway_job_sends_the_job_end`, case `exited`).
