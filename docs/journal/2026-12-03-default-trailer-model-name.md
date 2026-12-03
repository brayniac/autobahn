---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-117
branch: task/ab-117
prs: []
---
# Default commit trailer `Co-Authored-By`, `{model}` and `model_name`

Status: shipped on branch task/ab-117.

## Goal

A worker's commit trailer should follow its model without editing a full
line. The owner decided on 2026-12-03 to make the default trailer
`Co-Authored-By` and to add a `model_name` worker key.
`docs/journal/2026-12-02-inkling-vs-qwen-pi-local.md` (the passage on the
`attribution` line) left the trailer text to the owner.

## What landed

- `model_name` in `WorkerConfig` (`crates/autobahn-client/src/config.rs`).
  `attribution_line()` uses `model_name`, else `model`, else `agent`. Unset
  `attribution` gives `Co-Authored-By: <name> <noreply@localhost>`; `""`
  turns it off; every `{model}` in `attribution` is replaced.
- `check()` validates the expanded line and refuses `{model}` when neither
  `model_name` nor `model` is set. A blank `model_name` counts as unset. A
  default line that fails validation reports
  `default trailer from model_name/model`.
- `model_name` is not written to `spec.json` when unset, so a 0.1.10 binary
  reads the spec.
- Docs in `docs/design.md` and `CHANGELOG.md` (upgrade notes).

## Decisions

- A Claude Code worker gets two `Co-Authored-By` lines, its own and the hook's,
  because `addIfDifferent` removes only exact repeats. Documented, with
  `attribution = ""` as the fix; no code change.
- The git hook mechanism in `src/shared_state.rs` is unchanged.

## Ruled out

- Removing the duplicate Claude Code trailer in code. Reopen if a Claude Code
  worker without `attribution = ""` is configured.

## Verification

`cargo test -p autobahn-client --lib config`: 16 passed. Removing the blank
`model_name` filter fails `blank_model_name_is_unset`; changing the default
trailer context fails `bad_default_trailer_names_model_keys`.

## Left to do

Nothing.
