---
status: open
opened: 2026-12-29
updated: 2026-12-29
task: AB-3996
branch: task/ab-3996
prs: []
---
# A derived SDLC stage per task, and the pipeline view (design)

## Goal

The owner reads boards kanban-style and cannot see what stage work is in:
"Blocked for 'waiting for experiment' is bad. I want to see what's in
development, review, test, research, ci/cd... something more state machine
and workflow based" (owner direction on AB-3996, 2026-12-29). The task
states are the scheduling machine and must not change; design a derived
`stage` computed from data the server already holds, and a pipeline view
that replaces kanban-style reading.

## Done

Design written: `docs/pipeline.md`, linked from the task bullet of
`docs/design.md`'s "Data model". It covers the stage taxonomy and its
derivation table (12 rows, first match wins; working names inbox, idea,
research, queued, development, measuring, review, merge, needs-you,
waiting-external, done, canceled), the signals (all existing: state,
proposed, labels, `blocked_on` from migration 0032, leases, park lines via
`autobahn_types::experiment`, attempts and reviews, groups and selections,
owner questions), where derivation runs (server-side at read time in
`service/stage.rs`, `stage`/`stage_detail` fields on `get_task`,
`search_tasks` and `project_brief`; never stored), the park-line cache
column (`tasks.park_lines`, a cache of the newest handoff, not a second
source of truth), the web pipeline view (per-project section of `/p/KEY`
and a fleet-wide `/pipeline`, read-only, SDLC strip plus a Waiting band),
consistency rules (one stage per task, precedence pinned by table-driven
tests, stage never feeds back into behaviour), and the phase split (phase 1
needs no new writer; phase 2 gets CI from the Integrator's
`autobahn-park: ci` lines and an optional deploy stage behind a per-project
setting).

## Decisions

- Derive at read time, server-side, so MCP clients and the web agree; a
  stored stage column was ruled out as a staleness source
  (`docs/pipeline.md` section 8).
- Park lines mirrored to `tasks.park_lines` at handoff-record time, parsing
  both `systemslab` and (future) `ci` kinds, because reading newest handoff
  bodies per search page is the one expensive signal (section 3.1).
- Precedence: the state machine outranks stale text (review beats park
  lines); an explicit `blocked_on = person` outranks park lines; an open
  owner question outranks a live lease, per the owner's own taxonomy sketch
  (section 5, with a reopen condition).
- Deploy is not derived in phase 1 and its task is not filed until the
  owner answers Q3: the server has no release record to bind to
  (section 6).

## Ruled out

See `docs/pipeline.md` section 8 (stored stage column, new task states,
web-only derivation, a server-side CI poller, stage-driven behaviour), each
with a reopen condition there.

## Left to do

- The dispatching session files the five implementation tasks of
  `docs/pipeline.md` section 9 in the AB backlog and asks the four
  structured owner questions of section 10 with `ask_owner` on AB-3996
  (this worker ran without autobahn MCP tools, so it could not file or ask
  them itself).
- Implementation per those tasks; this entry moves to `shipped` when the
  phase 1 tasks land, or records the owner's redirections.

## How to verify

Read `docs/pipeline.md` against the signals it cites: `tasks` and
`blocked_on` (migrations 0001, 0032), park lines
(`crates/autobahn-types/src/experiment.rs`), reviews (migration 0003),
groups (migration 0018), owner questions (migration 0029), and the
"Experiments", "Parking on CI", "Lead demand" and "Web UI" sections of
`docs/design.md`. Docs-only change: no code to run.
