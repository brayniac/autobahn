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
  `{attempt, from, to, reason, by}`. `by` is `$AUTOBAHN_ADMIN_BY` (set by the
  wrapper from `$SUDO_USER`, else `logname`, else `root`), else `$SUDO_USER`,
  else `$USER`, else `admin`. An empty or untrimmed model, an empty reason or
  either over 256 bytes returns `Invalid`; an unknown id returns `NotFound`;
  both write nothing.
- Tests in `crates/autobahn-server/tests/training.rs`:
  `set_attempt_model_changes_the_model_and_records_an_event` (list and SFT
  export return the new model for that attempt only; exactly one event with
  the old and new model, reason and actor) and
  `set_attempt_model_refuses_unknown_attempt`.
- Test `set_attempt_model_validates_its_arguments`: eight bad argument
  pairs, each `Invalid`, no change to the model, no event.
- Mutation checks, run with `cargo test -p autobahn-server --test training
  set_attempt_model` after each edit to `service/training.rs`, then reverted:
  - UPDATE without the new model: first test red.
  - event kind renamed: first test red.
  - `by` removed from the event: first test red (reviewer).
  - COALESCE keeping the old model (reviewer): first test red.
  - `NotFound` replaced with a default (reviewer, and rerun by me as
    `.ok_or_else(..)?` to `.unwrap_or_default()`): missing-id test red.
  - empty-model check replaced by `if false`: validation test red.
  - untrimmed-model check replaced by `if false`: validation test red.
  - empty-reason check replaced by `if false`: validation test red.
  - `check_len("model", ..)` removed: validation test red.
  - `check_len("reason", ..)` removed: validation test red.

## Review findings

- The first version, written by the pi-local worker, made `model` optional, so
  a forgotten argument could clear the model. Fixed by making it a required
  argument.
- An empty model cleared the model and an empty reason was accepted. Fixed by
  the validation above.

## Scope

- Only `attempts.model` changes. Models on trajectory turns and
  `handoffs.model` keep their values, so `--exclude-model` still matches a
  corrected attempt whose turns name the old model.
- Metrics: the attempt's counts move to the new `model` label, which
  Prometheus reads as a counter reset on the old label.

## Decisions

- `model` is a required argument. An optional one let a forgotten argument
  clear the model, so clearing is not supported.
- The event is customer-scoped and `model_changed` is not in
  `CATCH_UP_KINDS` (`service/attention.rs`), so `catch_up` does not report it.
  No tool or endpoint returns it; the old model is read with SQL on `events`.
- Event kind `model_changed`, matching `training_changed` from
  `project-training`.
- No migration: `attempts.model` already exists.

## Ruled out

- An MCP tool or HTTP endpoint. The admin CLI works on the database directly
  and has no token actor, as with `project-training`. Reopen if a
  non-operator needs to correct models.

## Left to do (lead, after release and a database backup)

Back up the database, then upgrade the server and run:

- Attempt 01a23af3-fe54-75aa-912a-8cfafb1547ed (started
  07:09:58Z), to `inkling-2-mini`.
- Attempt 01a23cc9-6b59-76e1-a293-b49ef304e711 (created 16:42:42Z),
  to `inkling-2-mini`.

Both are recorded as `local-mac/qwen3.8-27b`; the engine on :8081 served only
inkling-2-mini from 2026-12-03T06:41:24Z (task body). I did not confirm the
exact model id the engine reported; `inkling-2-mini` is the name used in
`docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md`. Check it against a
correctly labelled attempt before running. Record the commands here, and set
the entry to shipped with the PR.
