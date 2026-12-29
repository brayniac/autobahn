---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3729
branch: task/ab-3729
prs: []
---
# Leads groom the backlog when they run out of non-blocked work

## Goal

A lead that finishes its reviews and the handoff's listed dispatches went
to the research inbox and suspended; `backlog` tasks are invisible to the
loop, so workable items sat parked until the owner hand-promoted them
(AB-3729, owner decision of 2026-12-28). No reason counts an
unproposed task for being in `backlog`: `lead_demand`'s `ready_dispatch`
reason takes a task from the newest handoff's "Next dispatches" only when
its state is `ready`
(`crates/autobahn-server/src/service/lead_demand.rs:384`). Give the lead
skills a grooming step that promotes `backlog` tasks nothing gates, and
parks the rest with their gate named.

## What shipped

- `plugins/autobahn-skills/skills/lead-resume/SKILL.md`: step 5 gains
  "Groom the backlog", after the listed dispatches and step 4's reviews
  and before the research inbox (now its own "The research inbox"
  subsection). `search_tasks` with `states: ["backlog"]`,
  `proposed: false` and `limit: 500`, skipping tasks whose recorded gate
  still stands; per task, a gate checklist (an unmerged dependency
  named in the body or project summary, an owner gate such as spend,
  hardware or the `needs-owner` label (a question or an action), phase
  ordering, an explicit decision to defer), citing what was checked. An
  ungated task is promoted with a `log_progress` note saying why it is
  workable now, then `update_task` with `state: "ready"`, and carried into
  the suspend handoff's "Next dispatches" with a worker suggestion. Every
  other task checked stays parked, listed under "Backlog, gated" with its
  gate, or as undecided, so the next session continues where this one
  stopped. At most five promotions or 20 tasks checked (a recorded gate
  checked again does not count) and three gate questions per session; never
  a `proposed` task; an undecidable gate goes to the owner instead. The tool
  table gains `log_progress`.
- `plugins/autobahn-skills/skills/lead-resume/references/unattended.md`:
  a "Grooming the backlog" section — same checklist, cap and proposed
  exclusion; an ambiguous gate gets an `ask_owner` question instead of a
  promotion; promoting is not dispatching, so a promoted task still rides
  the handoff (in a project with `ready_aged = true` it also becomes demand
  one threshold after the promotion since AB-3694; see Decisions). The may list names grooming so it does not read as a new
  line of work.
- `plugins/autobahn-skills/skills/lead-suspend/SKILL.md`: the handoff doc
  template gains "## Backlog, gated" (task, gate, what was checked;
  carried forward while gated or undecided), and "Next dispatches, in
  order" says to include the promoted tasks with a worker suggestion.
- `CHANGELOG.md`; autobahn-skills 0.4.25 in both plugin manifests.

## Decisions

- **Promotion is `update_task` with `state: "ready"`, after a
  `log_progress` note.** `log_progress` records a note without needing a
  lease and does not change `updated_at`
  (`crates/autobahn-server/src/service/tasks.rs:1149`), so the note does
  not change the task's place in lists ordered by `updated_at`.
- **Never promote a `proposed` task.** Accepting is a different act that
  needs `can_accept`, and the server enforces it: `update_task` on a
  proposed task refuses every state but `canceled`
  (`crates/autobahn-server/src/service/tasks.rs:663`). The search filters
  with `proposed: false` so these never enter the pass.
- **Promotions ride the handoff's "Next dispatches".** The server
  reports them as `ready_dispatch`, but after a clean suspend the client
  drops `ready_dispatch` reasons older than the suspend, and other
  reasons older than the session's launch (`effective_reasons`,
  `crates/autobahn-client/src/leads/decide.rs`), so they do not start a
  lead. The next lead, started for any other reason, dispatches them.
  AB-3694 changed this for a project with `ready_aged = true` in
  client.toml: a promoted task becomes `ready_aged` demand one threshold
  (`ready_aged_minutes`, default 45) after the promotion, which a lead's
  handoff does not move, so a promotion can start a later lead. The five
  promotions per session, `min_gap_minutes` and `max_sessions_per_day`
  bound it. Without the opt-in a promotion still starts no lead.
- **A cap of five promotions per session.** A large backlog is groomed
  incrementally, and a runaway pass cannot flood `ready` (the cap is the
  task's "say 5").
- **Gated tasks get their own handoff section, "Backlog, gated".** The
  next grooming pass starts from the recorded gates instead of re-deriving
  them. The section's heading is not one `lead_demand`'s `NEXT_DISPATCHES`
  parser reads (`lead_demand.rs:78`), so gated refs do not become demand.

## Ruled out

- Promoting into an immediate dispatch in the same session: unattended,
  dispatching a task the handoff does not name is on the may-not list
  (`references/unattended.md`, "start a new line of work"), and attended
  the handoff ordering already decides what runs next. Reopen if owners
  ask for groom-and-dispatch in one session.
- A `skill.rs` guard test for the grooming strings: AB-3729 scopes the
  change to skill text with no client/server code, and a Rust change would
  widen the review for text the existing body-size and tool-table tests
  already cover. Reopen when the grooming step next changes behaviourally.

## Left to do

- AB-3694 (ready-aged demand) landed separately: in a project with
  `ready_aged = true` a promotion starts a later lead one threshold after
  it (see Decisions); in any other project a promotion does not start a
  lead, and the next lead dispatches it from the handoff.

## Verification

`cargo test -p autobahn-client --test skill` compiles the skills in and
passes (tool table, body under 24,000 bytes — lead-resume's body is
23,850 — frontmatter, lease/unattended strings). `.autobahn/pre-handoff`
is clean.
