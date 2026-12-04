---
status: open
opened: 2026-12-04
updated: 2026-12-04
task: AB-114
branch: task/ab-114
prs: []
---
# Correct an attempt's recorded model

## Goal

An attempt records the model the client's config named. When that config was
stale, `attempts.model` is wrong (AB-113) and a training export credits the
work to the wrong model. The only fix was editing SQL by hand.

## What landed

- `autobahn-server attempt-set-model <attempt-id> <model> --reason <text>`
  (`Cmd::AttemptSetModel` in `crates/autobahn-server/src/main.rs`), run in
  production as `sudo autobahn-admin attempt-set-model ...`. The wrapper's
  header comment (`crates/autobahn-server/debian/autobahn-admin`) lists it.
- `Service::set_attempt_model` in
  `crates/autobahn-server/src/service/training.rs`: one transaction that
  updates `attempts.model` and records a `model_changed` event with
  `{attempt, from, to, reason, by}`. `by` is `$SUDO_USER`, else `$USER`, else
  `admin`. An unknown id returns `NotFound` and writes nothing.
- Tests in `crates/autobahn-server/tests/training.rs`:
  `set_attempt_model_changes_the_model_and_records_an_event` (list and SFT
  export return the new model for that attempt only; exactly one event with
  the old and new model, reason and actor) and
  `set_attempt_model_refuses_unknown_attempt`.
- Mutation checks, each turning the first test red: dropping the new model
  from the UPDATE (the row keeps its value); renaming the event kind so no
  `model_changed` row is written. Not run: a mutation of the missing-id test.

## Decisions

- `model` is a required argument. An optional one let a forgotten argument
  clear the model, so clearing is not supported.
- The event is customer-scoped, so `catch_up` does not report it. It is kept
  that way: it is an admin correction, not task activity.
- Event kind `model_changed`, matching `training_changed` from
  `project-training`.
- No migration: `attempts.model` already exists.

## Ruled out

- An MCP tool or HTTP endpoint. The admin CLI works on the database directly
  and has no token actor, as with `project-training`. Reopen if a
  non-operator needs to correct models.

## Left to do (lead, after release and a database backup)

Back up the database, then upgrade the server and run:

- RINGKERN-36, attempt 01a23af3-fe54-75aa-912a-8cfafb1547ed (started
  07:09:58Z), to `inkling-2-mini`.
- INFRA-49, attempt 01a23cc9-6b59-76e1-a293-b49ef304e711 (created 16:42:42Z),
  to `inkling-2-mini`.

Both are recorded as `local-mac/qwen3.8-27b`; the engine on :8081 served only
inkling-2-mini from 2026-12-03T06:41:24Z (task body). I did not confirm the
exact model id the engine reported; `inkling-2-mini` is the name used in
`docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md`. Check it against a
correctly labelled attempt before running. Record the commands here, and set
the entry to shipped with the PR.
