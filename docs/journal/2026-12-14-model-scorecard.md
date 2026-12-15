---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-543
branch: task/ab-543
prs: []
commits: [296403d, fa3389a, af44284, 7767128]
---

# Model scorecard: acceptance, speed and cost by model and task kind

## Goal

Report which models have been tried and which are accepted on which kinds of
task, so worker choice rests on the recorded attempts and reviews. The usage
report covered spend and tokens only.

## What shipped

`Service::model_scorecard` (`service/scorecard.rs`), the `model_scorecard`
MCP tool, and a section on `/usage` (`web/src/lib/Scorecard.svelte`,
`scorecard` in `/usage.json`). The definitions are in `docs/design.md` under
"Rollups".

Verified with `cargo test -p autobahn-server --test scorecard --test web`
and `npm run ci` in `web/`; both passed on 2026-12-14. The rendered table was
not viewed in a browser.

## Decisions

- The unit is one task for one worker and model. A per-attempt rate counts a
  task rejected twice and then accepted as 1 of 3.
- `from` selects units by their first attempt and keeps all their attempts.
  Filtering attempts by date would report a retry as a first attempt.
- Cost and tokens count attempts only. Review usage depends on who reviewed.
- Attempts with no review are left out of the rates and run times, as the task
  asked, and counted.
- Failed attempts are counted and shown in a `failed` column, and are not
  treated as rejections: many are infrastructure failures (cancels, 503s from
  an engine host, reboots). This raises the rates of a worker whose jobs often
  fail, which the column shows.
- Cost and tokens per accepted task sum all attempts on the row's tasks,
  reviewed, unreviewed and failed. Summing reviewed attempts only, as 296403d
  did, understates what a task cost.
- A workstream fallback row is marked `kind_source: workstream`, since a
  workstream slug can equal a label name.

## Ruled out

- Adding the scorecard to the project page and `/p/KEY/usage.json`: the task
  asked for the Usage page. Reopen if a per-project view is wanted in the web
  UI; the MCP tool already takes a project.
- A JSON API route (`/api/...`): nothing asked for one. Reopen when a client
  other than MCP and the web UI needs the figures.

## Left

Ranking models by paired comparison (Bradley-Terry over `select_attempt`
tiers and the earlier twin pairs), to be filed as its own task once AB-540's
`groups.jsonl` export is merged.
