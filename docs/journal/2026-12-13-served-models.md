---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-82
branch: task/ab-82
prs: []
---

# Job id and served models on attempts

## Goal

Attempts say which model produced them. A routing endpoint can serve a model
other than the requested one, and the gateway's request records are tagged
with the dispatch job id (`docs/inference-gateway.md`, A1 item 2 and A3).

## What landed

- Migration `0017_attempt_job_and_served_models.sql`.
- `crates/autobahn-types/src/served.rs`: reads and caps `responseModel`.
- `attach_trajectory` in `crates/autobahn-client/src/dispatch.rs` sets
  `served_models`; `Sup::new_attempt` sets `job_id`.
- Export flags and label mapping in `crates/autobahn-server/src/dataset.rs`.

## Decisions

- Flagged attempts are exported, with the flag (owner, 2026-12-13).
  Downstream filtering decides what to drop.
- DPO pairs carry one flag per side (`chosen_model_mismatch`,
  `rejected_model_mismatch`) and each side's served models, so a filter can
  drop on either side.
- `served_models` is stored verbatim. pi copies the API's `model` string
  with no provider prefix (pi-ai `openai-completions.js`), so removing the
  first path segment would cut ids such as `Qwen/Qwen3-8B`. Only the
  requested model loses its `<provider>/` prefix.
- Too many or too long served ids are cut in the client and again on the
  server. A 400 is permanent to the client (`tracker.rs`), which would lose
  the whole attempt.
- The label mapping is a file, `/etc/autobahn/label-map`. `training-export`
  run through `autobahn-admin` does not load `server.env`, so an
  environment variable set there would not reach it.
- `--exclude-model` matches served models, from the column and from
  `responseModel` on pi turns.

## Ruled out

- A settings table in the database for the mapping: it needs commands to
  edit it. Reopen if the export is ever run somewhere the server's files are
  not.
- Filling `served_models` for old attempts from their stored trajectories at
  export: the task requires null for attempts from an older client. Reopen
  if those attempts need the flag.

## Limits

- A trajectory line over `MAX_USAGE_LINE` bytes is skipped, so a served
  model named only on such a line is missed.
- `labeled_by` and `corrected_by` are not renamed by the mapping.
- `dpo_handoff.jsonl` and `claims.jsonl` carry no mismatch flag.
- The client cannot produce two attempts with the same prompt (see
  "Exporting" in `docs/design.md`), so DPO pairs from client attempts are
  empty.

## Verification

`cargo test --workspace --all-targets`: 941 passed. New tests:
`a_served_model_that_differs_is_recorded_and_flagged` in the client's
`dispatch.rs`, and four in the server's `training.rs`. Each was seen to fail
with the code it covers broken.
