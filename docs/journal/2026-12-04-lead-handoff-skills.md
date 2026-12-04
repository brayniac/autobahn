---
status: shipped
opened: 2026-12-04
updated: 2026-12-04
task: AB-127
branch: task/ab-127
prs: []
---
# Lead suspend and resume skills

## Goal

The owner ends and restarts lead sessions (the session that dispatches a
project's tasks to workers, reviews the results and merges them) and drove
each switch with two hand-written prompts: one to stop new work and write a
"Lead handoff <date>" project doc, one to read it and carry on (AB-127).
Make both procedures skills in `plugins/autobahn-skills`.

## What shipped

- `plugins/autobahn-skills/skills/lead-suspend/SKILL.md`: stop dispatch,
  pickup, checkpoint and merging; collect this project's jobs from
  `job_status`, tasks in `review`/`in_progress`, reviews in progress,
  unfiled decisions and the next dispatches; write
  `handoffs/lead-<YYYY-MM-DD>` with fixed sections.
- `plugins/autobahn-skills/skills/lead-resume/SKILL.md`: find the newest
  `handoffs/lead-*` doc, check each item it names plus every task in
  `review`/`in_progress` and every project job in `job_status`, review
  finished jobs per `delegate` section 2, then dispatch in the listed order.
- `crates/autobahn-client/tests/skill.rs` checks both new skills'
  frontmatter and tool tables. Mutations that turned it red: `list_docs`
  renamed `list_doc` in lead-suspend's table; `wait_job` renamed
  `wait_jobs` in lead-resume's table; lead-resume's frontmatter `name`
  changed to `lead-resum`.
- README, docs/agents.md (skill names, Codex links) and CHANGELOG.

## Decisions

- Doc path `handoffs/lead-<YYYY-MM-DD>`, as the 2026-12-04 hand-written
  handoff used. A second suspend on the same day writes a new version of
  that doc with `base_version`; the earlier version stays in the doc's
  history. Reopen if two lead sessions on one project run concurrently and
  need separate docs.
- Project-specific lead practice (how reviews are run and recorded, merge
  rules, release steps) lives in the doc's "How the lead works here"
  section and is carried forward by each suspend, so the plugin stays
  usable by other owners.
- Separate skills rather than one with two modes, so each one's
  description matches its own trigger phrases.
- `job_status` lists every job finished in the last 24 hours
  (`Dispatcher::jobs_with` in `crates/autobahn-client/src/dispatch.rs`),
  reviewed or not, and the server accepts several reviews per attempt.
  lead-resume therefore skips a job only when its task is done or
  canceled, a later job or attempt exists, or someone else holds the lease. A
  recorded verdict that was not acted on (for example an accept followed
  by a suspend before the merge) is carried out without a second review.
  A first draft skipped every task that had left `review`, which dropped
  failed jobs (their task returns to `ready`); the review of 931983e..d455ea9
  caught it.
- lead-suspend finds the tasks the session holds from its own pickups,
  checked against `whoami`, not `search_tasks` with `mine: true`: that
  filter matches every actor of the user (server `service/tasks.rs`), so it
  includes dispatched workers' leases, and another session under the same
  token is the same actor, so only the session's own pickups separate its
  leases. It allows one `checkpoint` with
  `release` for a held task with uncommitted work.
- Session renaming: a skill is instructions to the model, and Claude Code's
  `/rename` is a built-in command the model cannot run. `lead-resume` ends
  by giving the person the `/rename <KEY>` line. Reopen if Claude Code
  exposes a tool or hook that sets the session name.

## Verification

`cargo test -p autobahn-client --test skill --locked`: 3 passed. Workspace
gates in the PR.
