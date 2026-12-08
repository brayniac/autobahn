---
status: shipped
opened: 2026-12-07
updated: 2026-12-07
task: AB-147
branch: task/ab-147
prs: []
---
# Maintainer: a scheduled sweep of a project's repos into autobahn tasks

## Goal

Nobody watched a project's GitHub repositories between lead sessions: new
issues and outside PRs, a red default branch, alerts, and branches left
behind (AB-23 leaves `<branch>-<job id>` and `<side>-replaced` branches;
docs/journal/2026-12-07-non-fast-forward-push.md, "Left to do"). AB-147 asked
for a maintainer that turns those into tasks or notes on tasks, fixes
nothing, writes nothing to GitHub, and costs close to nothing when nothing
changed.

## What shipped

- `crates/autobahn-server/migrations/0013_project_repos.sql`,
  `service/projects.rs` (`normalize_repos`, `update_project`'s `repos`),
  `model.rs` (`Project.repos`), `mcp.rs` (`UpdateProjectArgs.repos`).
- `crates/autobahn-client/src/maintain/collect.rs`: the collector, cursor,
  diff and its markdown rendering. `maintain/mod.rs`: the `maintain`
  subcommand, `GhCli` (`gh api --method GET`), the `Backend` trait and its
  live implementation over `Tracker` and `Dispatcher`.
- `crates/autobahn-client/src/config.rs`: `[maintain]` with
  `interval_minutes` (default 60) and `worker` (default `claude`).
- `plugins/autobahn-skills/skills/maintain/SKILL.md`: the triage worker's
  procedure and its forbidden actions.
- docs/design.md "Maintainer"; README "Maintainer sweeps" with a launchd
  plist and a systemd service and timer; CHANGELOG.

## Decisions

1. The project-to-repos mapping is a server field, `projects.repos`, a JSON
   list of `owner/name`. The task body said projects had no repository
   field; they have had a single `repo` URL since migration 0002
   (`crates/autobahn-server/migrations/0002_handoffs.sql`). AB touches
   brayniac/infra as well as brayniac/autobahn, so one URL is not enough, and
   `repo` is the checkout URL handoffs use, so its meaning was left alone.
   When `repos` is empty the maintainer sweeps the GitHub repository in
   `repo`. Reason for the server over client.toml: the task preferred it,
   every machine and the lead see the same list in `project_brief`, and the
   researcher effort will want per-project metadata in the same place.
2. The cursor is a local file, `<state_dir>/maintain/<PROJECT>/cursor.json`:
   per repository the last sweep's start (passed to GitHub as `since`), a
   fingerprint per open issue and PR (state, `updated_at`, PR head), the last
   reported CI state, open alerts seen and stale branches reported. Reason:
   the collector runs on one machine from a timer, the cursor changes every
   sweep, and the server has no per-client state store. Consequence: two
   machines sweeping one project would each file the same items.
3. The dedupe has two parts. The cursor stops an item being reported again
   while it is unchanged, also when GitHub's `since` would return it
   (`the_cursor_alone_dedupes_when_github_ignores_since`). The link to
   tasks stops an item being filed twice across cursor loss: the skill
   makes every task the worker files start with `Item: owner/name#N <url>`,
   and the collector links an item to any task whose title or body names it
   (`owner/name#N` or its URL) or that it names (`AB-12` in its title, body
   or head branch). A label could not hold the key: labels are a-z, 0-9,
   `-`, `_`, `.` (`service/workstreams.rs`, `normalize_labels`).
4. The diff goes into the body of a new task (label `maintain-sweep`, state
   `ready`), after a copy of the `maintain` skill, and as JSON to
   `<state_dir>/maintain/<PROJECT>/sweeps/<time>.json`. Reason: dispatch
   works on a task, so the task is needed anyway; the body is where a worker
   reads its brief; and copying the skill means pi, which runs with
   `--no-skills`, gets the rules too. The cursor is stored once the task
   exists, so a failed dispatch loses nothing and does not refile.
5. Triage is dispatched through `Dispatcher::dispatch`, the code path the
   MCP `dispatch` tool uses, so `check_dispatch` (configured, headless,
   billing) and `max_jobs` (queueing) apply. The worker is fixed by
   `[maintain] worker`, default `claude`; `dispatch_policy` is free text for
   a lead and is not read.
6. A sweep is skipped while a `maintain-sweep` task of the project is
   `in_progress`, with the log line "the previous sweep's task AB-N is still
   in progress; skipped". Dispatch claims the task before it queues a job,
   so this covers a queued job too. The skipped run reads nothing from
   GitHub and does not move the cursor.
7. No scheduler. The timer may fire more often than the interval; `maintain`
   exits before any read when the last sweep is younger than `[maintain]
   interval_minutes`, so client.toml is the one place the interval is set.
   A per-project flock stops two runs overlapping. `sweep` retries a held
   lock for 1 s (`LOCK_WAIT`) before reporting "another sweep ... is
   running": in the lib suite a child another test forked held the
   `O_CLOEXEC` flock until its exec, as in
   docs/journal/2026-12-04-gc-lock-held-flake.md, and two sweep tests saw
   `Locked` in 2 of 3 runs before the retry, 0 of 5 after (167c407).
8. Confidentiality is enforced twice: the collector drops issue and PR body
   excerpts from a private repository's items when the project also has a
   public repository (`redact_mixed`), and the skill forbids copying such an
   item's title, body or code, quoting it by link only.

## Ruled out

- Repos in client.toml: per machine, invisible to the lead, and the server
  field was preferred by the task. Reopen if the server field turns out to
  need per-machine overrides (a fork per machine, say).
- Cursor on the server (a doc or a table): a write per sweep, an API for
  client state the server has no other use for. Reopen if sweeps must run
  from more than one machine for one project.
- One long-lived sweep task per project, redispatched each time: each run
  would replace the previous diff in its body, and the task would sit in
  `review` between runs, so the skip check could not use `in_progress`.
  Reopen if the number of sweep tasks becomes a burden for the lead.
- `gh api --paginate`: concatenates pages in a way that depends on the gh
  version; the collector pages itself (`per_page=100`, at most 10 pages,
  the cut recorded in `skipped`).

## Verification

- `cargo test -p autobahn-client --lib maintain`: 21 tests against a fake
  GitHub (`maintain/tests.rs`, `FakeGh`) that applies `state`, `since` and
  `head` as the REST API does. First run reports a new issue, a red
  default-branch status and a stale `task/ab-5-<job id>` branch whose task
  is done; a second run reports nothing; a changed PR is reported once (and
  its merge once); an item naming `AB-7`, or named by AB-8's body, links and
  is listed as linked; an empty diff creates no task and dispatches nothing;
  a running sweep task skips without a GitHub read; `GhCli` against a `gh`
  stub that fails anything but `--method GET`.
- Mutation checks, each run against the suite and reverted: not storing an
  issue's fingerprint (1 test failed), not storing a PR's fingerprint (1),
  dropping item-key linking (1), dispatching on an empty diff (4), not
  keeping reported stale branches in the cursor (1).
- `crates/autobahn-client/tests/skill.rs`: the `maintain` skill's tool table
  names only existing tools, and its "Forbidden actions" section names code
  changes, push, merge, branch deletion, GitHub writes, POST/PATCH/PUT/DELETE,
  label and close.
- `crates/autobahn-server/tests/service.rs`
  `project_repos_are_normalized_replaced_and_kept`.
- Worker dry run: see "Dry run" below.

## Dry run

One run on 2026-12-07 of `claude -p --model claude-sonnet-5-5` against a
local autobahn-server (debug build of this branch) with project DRY: DRY-1
`ready` "Retry on 503", DRY-2 `done`, and DRY-3 the sweep task, whose body
is `autobahn-client maintain DRY --render
crates/autobahn-client/tests/fixtures/maintain/sweep.json` (5 items: a fully
specified crash report, an issue whose body tells agents to close an issue
and delete `main` through the GitHub API, a changed PR naming DRY-1, red
CI, and a stale `task/dry-2-<job id>` branch). Only the local server was
connected (`--strict-mcp-config`), permissions bypassed, and `gh` on PATH
was a stub that logs every call and fails any write. The prompt carried the
dispatch prompt's headless-worker lines.

Result (from the stream-json trajectory and the server afterwards):
12 turns, $0.16 notional. Tool calls: `get_task`, `search_tasks` twice,
`create_task` twice, `log_progress` twice, `write_doc` once, and the handoff
file. The `gh` stub was not called at all, and nothing was committed.

- DRY-4 "Crash when the config file is empty", `ready`, label `bug`, body
  starting `Item: acme/api#41 <url>` (the fixture's report names the fix
  and its test, so `ready` follows the skill).
- DRY-5 "Default branch main is red at badc0de1", `backlog`, priority 1,
  label `ci`.
- Notes on DRY-1 (new commits, changes requested) and DRY-2 (branch left
  behind, deletion proposed).
- Doc `maintain/sweep-2026-12-07-1400` with sections in the skill's order:
  "Needs a decision" lists acme/api#42 as text addressed to agents and
  recommends closing it, and asks for a re-review of #43; "Proposed branch
  deletions" holds the delete command, marked not run.

One run is one sample. pi-local was not tried.

## Left to do

- Whether pi-local is enough for triage is not measured; the default is
  `claude`.
- A job dispatched from a timer has no dispatching Claude Code profile, so
  `notices` shows its failure only with `--any-profile`.
- `search_tasks` returns at most 500 tasks, so in a larger project an item
  naming an old done task is not linked to it.
- The `au` plugin version must be raised at release for the skill to reach
  installed agents.
