# Engineering journal

One in-repo record per non-trivial effort: the goal, the decisions, what was
ruled out and why, what shipped, and what is left. The convention follows the
`journal` skill in brayniac/custom-skills (`skills/journal/SKILL.md` and
`skills/journal/references/entry-format.md`). Entry frontmatter is authoritative for state;
this index is kept by hand and is checked against the entries when either
changes.

This repository is public. An entry must not name a client, an employer or an
engagement. Describe workloads generically.

## When to write an entry

Write one for a feature, investigation, refactor or migration that a later
reader would need the reasoning for. Skip it for a typo, a lint fix, a version
bump or a single-file mechanical change. Before starting, search for prior
work:

```sh
grep -rli '<topic words>' docs/journal/
grep -rl '^status: no-go' docs/journal/ | xargs grep -li '<topic>'
```

If an open entry covers the effort, continue it. If a terminal entry covers it,
open a new entry that links the old one.

## Path and frontmatter

`docs/journal/YYYY-MM-DD-<slug>.md`, dated by the day the entry was opened.

```yaml
---
status: open            # open | shipped | no-go | superseded
opened: YYYY-MM-DD
updated: YYYY-MM-DD
task: AB-N              # autobahn task key
branch: task/ab-n
prs: [123]           # pull requests in this repository
commits: [abc1234]   # optional; commits that shipped the work
---
```

A retrospective entry is dated, and its `opened` set, to the merge date of the
work it records; its first line says it was reconstructed and on what date.

`superseded_by: <slug>` is required with `superseded`. `issues: [N]` is
optional.

| State | Required in the body |
| --- | --- |
| `open` | The current result or "outcome open". If paused or blocked, the blocker and the condition for restarting. |
| `shipped` | What landed, the PR or commit, and the verification command and result. |
| `no-go` | What was tried, the mechanism it failed by, the numbers, and a concrete reopen condition. |
| `superseded` | `superseded_by` naming an entry that exists, and how it replaces this one. |

A terminal entry is never reopened in place. A NO-GO or a ruled-out hypothesis
is never deleted: if a later claim replaces it, mark it refuted and say what
replaced it.

## Rules

- Every claim cites a PR, commit, file or a command with its result. If a
  figure is not in the tree, say so.
- Record ruled-out options (alternatives that were considered) under "Ruled
  out", with the reason and a reopen condition. A defect found in a rejected
  attempt goes under "Review findings" and needs no reopen condition.
- An entry closes in the change that ships the work: set the state, update
  `updated`, and update the index row in the same change. `prs` is filled by
  whoever opens the pull request.
- An entry reconstructed from history says so in its first line.
- Entries seeded from history before the repository was public cite the public
  squash commit and give the earlier PR number only as it appears in that
  commit's subject, e.g. "937b1f5 (subject `(#31)`)". Those pull requests are in
  a private repository, so a claim sourced only to one says "from the pull
  request body (not public)". `prs:` lists only pull requests in this
  repository.
- No separate backlog file is kept. Every entry uses the heading "Left to do"; that section and the
  `no-go` entries are the backlog.

## Entries

Newest first. Entries dated 2026-11-30 are retrospective, reconstructed on
2026-12-01.

| Opened | Effort | Status | Result |
| --- | --- | --- | --- |
| 2026-12-13 | [Recovery finishes a dead supervisor's job (job supervisors, stage 2)](2026-12-13-recovery-finishes-jobs.md) | open | Design written (`docs/design.md`, stage 2 of job supervisors) and revised for review rounds 1 and 2; lease ownership from the task history; an unreachable server leaves the job for the next recovery; state.json schema 2; reviewed in three rounds and agreed by the owner 2026-12-13; implementation in progress |
| 2026-12-13 | [Gateway config and worker environment](2026-12-13-gateway-env.md) | shipped | `[gateway]`, per-worker `gateway`/`needs_lease`, gateway env vars and `AUTOBAHN_TASK`; pi headers use a `!printf` command |
| 2026-12-13 | [a_worker_that_keeps_printing_runs_past_its_idle_timeout fails under load](2026-12-13-chatty-worker-idle-flake.md) | open | Not reproduced at normal (141 loaded runs) or utility (33) priority; 14 of 57 at background QoS, from CPU starvation; one background-QoS failure was the worker starved; a timed-out progress check (baseline or at the deadline) was not ruled out (AB-194); timing unchanged, failure report added |
| 2026-12-13 | [Job id and served models on attempts](2026-12-13-served-models.md) | shipped | `job_id` and `served_models` columns; export flags mismatches; label mapping file |
| 2026-12-13 | [Refuse push configuration a worker can leave behind, at spawn](2026-12-13-push-config-at-spawn.md) | shipped | A push URL other than the job remote's fetch URL (including through `remote.pushDefault`), or a repository-scope `core.sshCommand` or `receivepack`, is refused at spawn unless client.toml's `[push]` lists it; the two keys are also compared before each push; fetch-URL changes left behind remain open; mutation-checked |
| 2026-12-13 | [Anchor a dispatched job's remote to the project's repository URL](2026-12-13-fetch-url-anchor.md) | shipped | A task with no handoff pushes to the remote fetching from the project's `repo`, refused when none does; a queued job rechecks at spawn; projects without `repo` and proxy/credential-helper keys remain open; failing-on-main and mutation-checked |
| 2026-12-13 | [Dispatch compares push URLs and resolves records from an open directory](2026-12-13-dispatch-push-hardening.md) | shipped | Every push URL compared on both push paths; `*at` calls for job records; push target read in the job worktree |
| 2026-12-12 | [The lead-usage default follows the session making the call](2026-12-12-lead-usage-default-session.md) | shipped | A `record_lead_usage` call with no `session_id` records the one transcript holding the call's `tool_use` (Claude Code sends its id in `_meta["claudecode/toolUseId"]`), after the default's own new messages, and the 30-minute timer moves to it; recency was ruled out because it recorded a concurrent session in the same directory |
| 2026-12-12 | [Do not re-report a failure the lead already received from wait_job or job_status](2026-12-12-notices-already-reported.md) | shipped | A client that returns a failed job through `wait_job`/`job_status`/`cancel_job` adds its profile to `reported_profiles` in `state.json`; `notices` leaves the job out for that profile only, so the `Stop` hook does not block a lead that already has the failure and another profile's read silences nothing; mutation-checked |
| 2026-12-12 | [End the processes a worker orphaned outside its group](2026-12-12-job-end-orphans.md) | shipped | At each job end, kill processes with `AUTOBAHN_WORKER=<id>`, and empty- or unreadable-environment processes in the job directory started after the worker, with no terminal and whose nearest ancestor with a readable environment, if any, is the job's; warnings name them and the others left in the directory; read-only scan and a test scope keep tests from signalling outside their tmpdir; first worker killed by its own `ps \| grep \| xargs kill`; mutation-checked |
| 2026-12-12 | [Store attempt trajectories and diffs zstd-compressed](2026-12-12-compress-attempt-content.md) | shipped | Same TEXT columns hold zstd BLOBs (level 3), read by magic bytes; new rows compressed at ingest, old rows by `serve` in 16-row batches or `attempts-compress`; production copy 1,563 MB of text to 317 MB in 11.2 s, file 1,644 MB to 397 MB after VACUUM; CHANGELOG backups move to `/srv/autobahn/backups/` (written by `VACUUM INTO` on local disk, then copied; no SQLite on NFS) with a free-space check and keep-2 prune; tests mutation-checked |
| 2026-12-11 | [Prune uploaded jobs' directories](2026-12-11-prune-uploaded-jobs.md) | shipped | Sweep rule 7: a done job with its attempt and whole trajectory on the server, nothing pending, no park line or note and no extra trajectory files loses `trajectory/` and `prompt.txt` after `[gc] uploaded_retention_days` (1), and its directory too when `worker.log` is empty and no left branch awaits rule 5; ignored cargo target dirs removed; worktrees with work kept and reported; dry run on one Mac: 1,191 paths, 4.5 GiB; mutation-checked |
| 2026-12-11 | [A running client resumes parked experiment tasks](2026-12-11-experiment-resume-loop.md) | shipped | Loop in the MCP client (at start, then every `[resume] interval_minutes`, default 5) runs `resume` for projects in client.toml's `[resume.projects]`, each with its own `worker` and `repo`, using the session's token; `resume` CLI defaults to the table; reverses the 2026-12-08 ruled-out client check; test mutation-checked three ways |
| 2026-12-11 | [Review usage that is hard to omit, and subagents in lead usage](2026-12-11-review-usage.md) | shipped | Client `review_attempt` with `reviewer_agent_id` records the agent's usage since its last review; `record_lead_usage` reads `<session>/subagents/`; per-(session, agent) marks on the server, a review deletes the lead windows it covers; back-fill by lead usage, not run; migration 0016; mutation-checked |
| 2026-12-11 | [Stop a worker's tool calls in other process groups](2026-12-11-stop-tool-calls.md) | shipped | `procs::outside_groups` finds the worker's descendants' groups at the SIGTERM; they get SIGTERM and SIGKILL with the worker's group, and SIGKILL on cancel; supervisor and ancestor groups excluded; Claude Code 2.1.345 forwards SIGTERM to its tool call; background-child progress rule kept; mutation-checked |
| 2026-12-10 | [Web UI on Svelte + Vite + TypeScript: build, embedding, first page](2026-12-10-web-ui-svelte.md) | shipped | `web/` app (npm, Node 26.15.0 pinned); built `web-dist/` committed and embedded by `build.rs`, so cargo needs no Node; one shell per page with JSON data block; ts-rs types with a staleness test; `/inbox` ported, `/inbox.json`; CSP `style-src 'self'`; `web` rack-ci check downloads a checksummed Node; follow-up tasks per page; mutation-checked |
| 2026-12-11 | [Web UI: the project page `/p/KEY` on the Svelte app](2026-12-11-web-ui-project.md) | shipped | `ProjectData`, `Project.svelte`, `UsageTables.svelte` shared with `/usage`; `?ws=` cases and truncation pinned by router tests; `static/` and the vendored Chart.js removed; cost heatmap now rounds half to even |
| 2026-12-11 | [Web UI: the overview `/` on the Svelte app](2026-12-11-web-ui-overview.md) | shipped | `OverviewData`, `/overview.json`, `Overview.svelte`, `Heatmap.svelte` (three heatmaps, cost/tokens toggle); badge and relative-time rules stay in Rust; old and new pages compared on two seeded databases; `charts.js` kept for `/p/KEY` |
| 2026-12-10 | [Web UI: `/usage` on the Svelte app](2026-12-10-web-ui-usage.md) | shipped | `Report` served as the page data (JSON unchanged), `Usage.svelte`, `UsageChart.svelte` with Chart.js from npm; vendored script kept for `/` and `/p/KEY` |
| 2026-12-10 | [Web UI: `/p/KEY/about` and `/d/KEY/path` on the Svelte app](2026-12-10-web-ui-markdown-pages.md) | shipped | `AboutData`, `DocData`, two JSON endpoints; server-rendered markdown through `{@html}`, allowed on two lines |
| 2026-12-10 | [Web UI: `/activity` on the Svelte app](2026-12-10-web-ui-activity.md) | shipped | `ActivityData`/`ActivityItem`, `/activity.json`, `Activity.svelte`; askama template removed; `?hours=` clamp, 400 and the two notices pinned by router tests; mutation-checked |
| 2026-12-10 | [Web UI: dark mode and responsive layout through one theme stylesheet](2026-12-10-web-ui-theme.md) | shipped | `web/src/theme.css` built as its own hashed asset, linked by every Svelte shell (Vite plugin) and by base.html (`THEME_CSS_PATH` from build.rs); light set as before, dark set under `prefers-color-scheme`; every text-over-colour pair ≥4.5:1, tested; tables scroll below 1100 px, board stacks, heatmaps scroll, 44 px tap targets; no hex outside the theme; mutation-checked |
| 2026-12-10 | [Web UI: usage and activity pages, daily heatmaps](2026-12-10-web-usage-pages.md) | shipped | `/usage`, a usage section on `/p/KEY`, spend column and heatmaps on `/`, per-attempt cost on `/t/REF`; JSON at `/usage.json`, `/heatmaps.json`, `/p/KEY/usage.json`; `usage_in_period` and `activity_by_day` (events and completions per day); Chart.js 4.6.3 vendored, heatmaps hand-written SVG; CSP adds `script-src 'self'`, data embedded since there is no `connect-src`; tests mutation-checked |
| 2026-12-10 | [Lead-session usage: project-level windows, attribution, usage per day](2026-12-10-lead-usage.md) | shipped | Migration 0015 `lead_usage`; client `record_lead_usage` reads the session transcript after the last recorded message, per UTC day and model, every 30 min; attributed to a task only when one of its leases alone overlaps; `usage_by_day` |
| 2026-12-09 | [Read-only web UI: server-rendered status pages](2026-12-09-web-ui.md) | shipped | askama pages at `/`, `/p/KEY`, `/inbox`, `/t/KEY-N`, `/d/KEY/path`, `/activity`, outside the token layer behind the `/metrics` Host check; fixed in-memory admin viewer; `--ui-exclude-project` defaulting to the metrics list, alias-aware, 404 for hidden; markdown with raw HTML escaped and a `default-src 'none'` CSP; no htmx; tests mutation-checked; overview status badge, relative last activity and row order (AB-161); workstream labels, `?ws=` board filter and legend (AB-162); Needs you narrowed to owner decisions, With lead badge (AB-173); an open question on a task in review counts toward With lead (AB-175), also when claimed from review (AB-176); Needs you only for proposed tasks and tasks labelled `needs-owner` that are not blocked, every other open question With lead, a blocked task counts for neither, lead skills ask the owner (AB-180) |
| 2026-12-09 | [Per-actor intake gate: held actors' tasks wait for acceptance](2026-12-09-intake-gate.md) | shipped | Migration 0014: `actors.intake` (existing actors `trusted`) and `tasks.proposed`; a held actor's task is created proposed in `backlog`, refused by claim, release and complete, and its state is frozen for held actors; trusted `accept_task` or decline via `canceled` (stays proposed); `attention` kind `proposed`; `token-create --held`, `actor-intake`; second round: a held actor's text edit re-proposes the task, held actors cannot change state or use force, `accept_task` takes the `updated_at` read, `actors.can_accept` (false for actors with attempts; `--worker`, `actor-accept`); third round: task writes never move `updated_at` back, held label edits re-propose, held edits refused in review and blocked, `record_attempt` clears `can_accept`, `actors.can_claim` (`--no-claim`, `actor-claim`); fourth round: `complete_task` by a held or `can_claim`-off actor needs its own lease; each check mutation-checked; AB-156: project, workstream and customer writes refused for held actors; done/canceled by a held or `can_claim`-off actor refused outside a live-lease `complete_task`; AB-157: declining a proposed task (`update_task` state `canceled`) needs `can_accept`, for every actor |
| 2026-12-09 | [Refuse a timer dispatch when a worker's `env` variable is unset](2026-12-09-worker-env-unset.md) | shipped | `resume` and `maintain` refuse before claiming when a name in the worker's `env` is absent from their environment; the MCP `dispatch` tool warns, since a default-profile session has no `CLAUDE_CONFIG_DIR` by design; experiment prompt puts the doc text in the handoff when write_doc is unavailable; test mutation-checked |
| 2026-12-08 | [Keep .autobahn-handoff.md out of a worker's commits and pushes](2026-12-08-handoff-file-out-of-commits.md) | shipped | The old check looked at the tip only, which the client's commit had cleaned; now `/.autobahn-handoff.md` goes in `info/exclude` at worktree creation and every commit from `base_commit` is checked before pushing, failing the job with the commits named; commits already on the push remote are not counted, so a rebase onto a main with an earlier leak still pushes; moving the file out of the worktree ruled out (Codex `workspace-write`); tests mutation-checked |
| 2026-12-08 | [Experiment tasks: SystemsLab questions that park and get a method review](2026-12-08-experiment-tasks.md) | shipped | `experiment` label and skill, `autobahn-experiment` prompt template, park lines in an experiment job release to `blocked`, `autobahn-client resume` re-dispatches when every experiment is terminal and exits 1 on unreadable states; pilot AB-152 parked, resumed and reviewed, $1.83 over two attempts; resume without the worker's env variables is AB-154 |
| 2026-12-07 | [Maintainer: a scheduled sweep of a project's repos into tasks](2026-12-07-maintainer-sweep.md) | shipped | `autobahn-client maintain`: `projects.repos` on the server, local cursor per project and repo, diff in a `maintain-sweep` task with the skill copied in, triage dispatched only for a non-empty diff, skipped while the last sweep task is in progress and redispatched while it is ready, at most once per interval and 3 times before it is blocked; the triage worker is refused unless it runs `claude` with no built-in tools, no settings files, and only allowlisted tools of the autobahn HTTP server, its job pushes nothing, and GitHub text is fenced |
| 2026-12-07 | [Token accounting: per-turn usage, review usage, rollups](2026-12-07-token-accounting.md) | shipped | Per-turn breakdown stored at ingest; review usage from subagent transcripts; task and worker rollups; Claude totals now sum every result line; lead usage deferred |
| 2026-12-07 | [Brief tool results: no echoes, `detail` on read tools](2026-12-07-brief-tool-results.md) | shipped | Write tools return acknowledgements; `detail` brief/full on get_task, search_tasks, project_brief, job_status, pickup; breaking for parsers |
| 2026-12-07 | [A running client sends kept releases](2026-12-07-running-client-kept-releases.md) | shipped | Every 60 s while a `release.pending.json` exists, 10 s budget per pass; a release already applied is reported as released |
| 2026-12-07 | [Dispatch: push a head that does not fast-forward its task branch](2026-12-07-non-fast-forward-push.md) | shipped | `finish` fast-forwards, replaces the task branch leased on the base commit when nobody else pushed, after keeping the old tip on `<side>-replaced`, or pushes to `<branch>-<job id>`; code names what was pushed; redispatch after a failed finish already started from `base_code` (now tested) |
| 2026-12-07 | [Client-start resumes skipped a job whose lock a forked child held](2026-12-07-resume-lock-forked-child.md) | shipped | Both resumes retry a held `supervisor.lock` for up to 1 s (`RESUME_LOCK_WAIT`); `retried()` removed; forked-child test fails with the old skip; supervisor binary 3/21 failing before, 0 resume failures in 28 runs after |
| 2026-12-07 | [exe_path_caps_a_long_executable_path read the child inside its execve](2026-12-07-exe-path-vfork-window.md) | shipped | glibc `posix_spawn` (`CLONE_VFORK`) releases the parent before the child switches mm, so `/proc/<pid>/exe` names the parent; 966-999/1000 reads on 1 CPU, 211/1000 on 2, 0/900 on 16 (AB-152: 2/3000), 0 with the poll or the fork path; test polls for a readable path that is not its own |
| 2026-12-07 | [Usage and /metrics follow-ups](2026-12-07-usage-followups.md) | shipped | client-extracted usage for trajectories over the upload cap, one read transaction per scrape, pi parse in `spawn_blocking` |
| 2026-12-07 | [a_failed_upload_is_retried_and_stored_once: the test's 200 ms retry budget ran out under load](2026-12-07-upload-retry-budget-flake.md) | shipped | The failure was the `job.attempt` assertion, not the warnings one; warning "the attempt was not recorded on the server: ... unreachable for 0.2 s (2 tries): POST /api/attempts: 503" on the `DropResponse` pass; test budget 200 ms to 30 s (5/212 to 0/212 loaded runs); AB-120's race explanation refuted |
| 2026-12-07 | [Concurrent dispatches: write the job branch's record before the branch](2026-12-07-job-branch-record-before-branch.md) | shipped | Supervisor writes the record before `worktree add -b`, closing the window where another job saw the branch with no record; preexisting-branch check kept (owner); removal counts once keys and branch are gone, record may remain |
| 2026-12-07 | [`complete` deletes a finished task's branches](2026-12-07-complete-deletes-task-branch.md) | shipped | Client `complete` calls `complete_task`, then deletes merged `task/<ref>` (fast-forward, squash via `merge-tree`, or PR head via `gh`), merged local job branches and clean job worktrees; unmerged work kept with a warning |
| 2026-12-07 | [Worker prompt: keep the job's CARGO_TARGET_DIR](2026-12-07-keep-job-target-dir.md) | shipped | Prompt line, docs for repositories that share a target dir; empty-target-dir check declined |
| 2026-12-07 | [A kept release's attempt records the handoff and the worker's outcome](2026-12-07-kept-release-attempt-handoff.md) | shipped | Completing `release.pending.json` at client start rewrites `attempt.pending.json`: `succeeded` when the release was the job's only failure (`worker_succeeded`), the recorded handoff's id when the worker wrote it (`workers_handoff`); the attempt waits for its release; control and mutation checked |
| 2026-12-07 | [A retried dispatch refused while the recovery still held the task lock](2026-12-07-retried-dispatch-task-lock.md) | shipped | Captured: a recovery writes `done` before it exits and closes the task lock, and step 2 reads only `done`; a settle-only wait (d6db8de, on the PR branch) was refuted (7/272); step 2 now retries a held task lock for up to 5 s when no job is unfinished; A/B in the same rounds 9/544 refused before, 0/544 after; tests mutation-checked |
| 2026-12-05 | [Record who sent SIGTERM/SIGINT to a supervisor](2026-12-05-signal-sender.md) | shipped | `SA_SIGINFO` capture of `si_pid`/`si_uid` plus the sender's executable path (no argv, 256-byte cap) in `state.json`, the error and the record-mode warning |
| 2026-12-05 | [Notices: tell the dispatching session first](2026-12-05-notices-dispatcher-first.md) | shipped | Dispatching session told at once; other sessions in the profile after 30 minutes if the dispatcher has not taken the notice; no recorded session keeps every-session behaviour |
| 2026-12-04 | [gc tests: a forked child held a done job's supervisor lock](2026-12-04-gc-lock-held-flake.md) | shipped | Rule 1 kept it: a child the test process forked (`pre_exec` spawn) held the `O_CLOEXEC` flock until exec; test `sweep` helper re-sweeps while a lock is held (amplifier 23/240 before, 0/240 after) |
| 2026-12-04 | [A supervisor started by a test hung in `finishing` for 17 h](2026-12-04-supervisor-stuck-in-finishing.md) | shipped | Cause: the debug `pause` hook in `finishing` waits for a file only the test creates, and the test binary died by a signal (a test-binary kill left a recovery running in 2 of 2 runs, none in 7 with the owner watch); release builds can still hang on `Snapshot::take`'s blocking read of a FIFO (AB-131); backstop kills a supervisor 4 h after its worker's end for recovery, which reports "killed by its after-worker limit"; debug `owner_pid` hook kills test supervisors when the test binary is gone; both tests mutation-checked |
| 2026-12-04 | [A FIFO in the git `info` directory held a supervisor in `finishing`](2026-12-04-fifo-in-git-info.md) | shipped | A FIFO or device at `info/attributes` or `info/exclude` now fails the job before any git command (checked with `O_NONBLOCK` + `fstat`, symlinks followed); `Snapshot::take` no longer blocks; other files git reads (config, hooks) not covered; 3 mutations checked; AB-134 added the check on the stop path, recovery and gc sweep, and made only FIFO and device files blocking (EACCES and directories warn) |
| 2026-12-04 | [No client.toml change needs a reconnect](2026-12-04-no-reconnect-for-client-toml.md) | shipped | `server` re-read per call; instructions static, `list_workers` returns the policy; values read from the client's environment (a `token_env` variable's value, the variables a worker's `env` names) need a restart |
| 2026-12-04 | [Correct an attempt's recorded model](2026-12-04-attempt-set-model.md) | shipped | `attempt-set-model <id> <model> --reason` updates `attempts.model` and records a `model_changed` event (old, new, reason, OS user) in one transaction; three pi-local attempts relabelled to inkling-2-mini in production |
| 2026-12-04 | [Make every autobahn-client tool call safe to interrupt](2026-12-04-interrupted-tool-calls.md) | shipped | Six suspected windows checked: dispatch, cancel and the shared-state snapshot already safe; checkpoint record completed at client start and deduped on retry; retried dispatch waits for the interrupted one's recovery; MCP-process git outlives the call; a lapsed release is still recorded as a handoff; fourteen tests, each mutation-checked |
| 2026-12-04 | [Workstreams and task labels](2026-12-04-workstreams.md) | shipped | Migration 0011: `workstreams`, `tasks.workstream_id`, `task_labels` (a table so the label filter uses an index); three workstream tools; `workstream`/`labels` on task tools and search; brief keeps `open_tasks` and adds ref groups by workstream, paused listed separately; cross-project workstream refused by the service and by triggers |
| 2026-12-04 | [Lead suspend and resume skills](2026-12-04-lead-handoff-skills.md) | shipped | `lead-suspend` writes `handoffs/lead-<date>` (jobs, reviews in progress, unfiled decisions, next dispatches, project practice); `lead-resume` reads the newest one, reviews finished jobs per `delegate`, then dispatches; a skill cannot rename the session |
| 2026-12-03 | [Bound the disk used by job directories](2026-12-03-job-dir-gc.md) | shipped | Workers build into `CARGO_TARGET_DIR=<job dir>/target`; job end removes scratch and ignored build dirs; a sweep (start, hourly, `autobahn-client gc [--dry-run]`) removes worktrees after 3 days and job dirs after 14, never unpushed work or a dir a process is in |
| 2026-12-03 | [Four intermittent autobahn-client tests](2026-12-03-flaky-client-tests.md) | open | Retry stub lost the response before rmcp ran the tool (27/200 to 0/200); tool-call test idle timeout 1 s to 3 s (7/25 to 0/25 under load); the two queue tests not reproduced at normal priority, diagnostics added |
| 2026-12-03 | [Report a job only to the Claude Code profile that dispatched it](2026-12-03-notices-profile.md) | shipped | `dispatcher.profile` written at dispatch; `notices` filters on it (`--profile`, `--any-profile`); records with no profile are not reported without `--any-profile`; session id recorded (see 2026-12-05 entry); state dir via `AUTOBAHN_STATE_DIR` |
| 2026-12-03 | [Stop a Claude Code worker at its final result when the process does not exit](2026-12-03-stop-after-result.md) | shipped | Cause: a pending `ScheduleWakeup` keeps `claude -p` alive after its result (reproduced); `result_grace_seconds` (60 s) then SIGTERM/SIGKILL, end from the result event; a result while `background_tasks_changed` lists a task is not final (captured); the stopped job's handoff says it was stopped |
| 2026-12-03 | [Default commit trailer `Co-Authored-By`, `{model}` and `model_name`](2026-12-03-default-trailer-model-name.md) | shipped | Default is `Co-Authored-By: <model_name, else model, else agent> <noreply@localhost>`; `{model}` in `attribution`; `model_name` left out of spec.json when unset |
| 2026-12-03 | [Release a failed, timed-out or canceled job into the state it was dispatched from](2026-12-03-release-dispatched-from-state.md) | shipped | One rule for every release of a job with a worker: `review` and `blocked` kept, else `ready`; never-started jobs still restore `backlog` |
| 2026-12-03 | [pi's request timeout and SSE errors against a stub endpoint](2026-12-03-pi-endpoint-timeouts.md) | shipped | pi 1.5.0: `retry.provider.timeoutMs` does not bound a request after headers arrive, a pinged 930 s hold completes; an SSE `error` keeps only its `message`, retried only if pi's pattern matches; endpoint errors get an `inference_unavailable: ` prefix |
| 2026-12-03 | [Stop a dispatched worker when it is idle, not at a fixed time](2026-12-03-worker-deadlines.md) | shipped | `idle_timeout_minutes` and `max_minutes`; progress from output, commits, the handoff and tool calls in their own process group; `extend_job`; SIGTERM then SIGKILL |
| 2026-12-03 | [Codex's model from tool-call metadata](2026-12-03-codex-model-metadata.md) | shipped | `pickup` and `checkpoint` record `x-codex-turn-metadata.model` in place of the `model` argument; test mutation-checked, no Codex run |
| 2026-12-03 | [SQLITE_BUSY answered with a 503 the client retries](2026-12-03-busy-503.md) | shipped | BUSY/LOCKED becomes 503 + `Retry-After` or a not-applied tool error; the client repeats it; tests mutation-checked |
| 2026-12-03 | [dispatch and list_workers read the current client.toml](2026-12-03-client-config-reload.md) | shipped | Re-read on each call; last good config kept on a parse error; warning when the session's instructions are stale |
| 2026-12-02 | [Tell the lead when a dispatched job fails or times out](2026-12-02-failure-notices.md) | shipped | `autobahn-client notices` from job records; Claude Code hooks (prompt, session start, `Stop` blocks once) and a pi extension with a 60 s idle timer; channels deferred; idle Claude Code lead waits for its next prompt |
| 2026-12-02 | [autobahn-client retries server calls across a server restart](2026-12-02-retry-server-calls.md) | shipped | Backoff retries for calls with no response; 60 s for tool calls, 15 min for supervisors; renewal off the worker loop; `release.pending.json` |
| 2026-12-02 | [rack-ci test check: ld OOM-killed linking autobahn-client test binaries](2026-12-02-ci-link-oom.md) | shipped | Test check builds with line-tables-only debug info; pi guest peak 3741 to at most 3104 of 3918 MiB, warm wall time ~870 s to ~580 s |
| 2026-12-02 | [Inkling 2 Mini against Qwen3.8-27B q8_0 for pi-local](2026-12-02-inkling-vs-qwen-pi-local.md) | shipped | Recommends switching pi-local to Inkling UD-Q4_K_XL, pending the owner: about 3x the decode rate, 3 of 5 replays accepted and 2 unsupported claims for each model |
| 2026-12-02 | [Review-panel experiment: planted defects](2026-12-02-review-panel-experiment.md) | no-go | Panel caught 8.33 of 40 against 25.00 for Opus alone; bars a and c fail. Disputes over unconfirmed findings drop member catches; $206.21 spent |
| 2026-12-02 | [pickup starts the task branch; checkpoint checks the lease first](2026-12-02-pickup-task-branch.md) | shipped | `pickup` with no handoff commit puts the tree on `task/<ref>`; `checkpoint` refuses before committing without the lease; Codex needs no `--add-dir` or network |
| 2026-12-02 | [SQLITE_BUSY on the token `last_used_at` update under concurrent requests](2026-12-02-sqlite-busy.md) | shipped | Busy timeout 5 s to 30 s; `last_used_at` written at most once a minute; the long lock holder is not identified |
| 2026-12-02 | [Codex profiles: approval mode, AUTOBAHN_WORKER, and the session id](2026-12-02-codex-connect-defaults.md) | shipped | connect-agent writes the approval mode and `env_vars`; the client records Codex's session id from tool-call metadata; `network_access` shown to be needed |
| 2026-12-02 | [One task end to end through Codex](2026-12-02-codex-round-trip.md) | shipped | `codex exec` handoff picked up by Claude Code; needed three overrides, six follow-up tasks (AB-69 to AB-74) |
| 2026-12-02 | [Claiming a task in review moves it to in_progress](2026-12-02-claim-from-review.md) | shipped | Claim moves review to in_progress; lease expiry returns it to review via `tasks.in_progress_from` |
| 2026-12-02 | [Per-project training setting](2026-12-02-project-training.md) | shipped | `projects.training` overrides the customer's opt-in either way; `project-training PROJECT in\|out\|inherit` |
| 2026-12-02 | [Rename a project's key](2026-12-02-project-rename.md) | shipped | `project-rename OLD NEW [--force]`; former keys kept as aliases and resolved everywhere; handoff branches kept |
| 2026-12-02 | [Design: inference endpoints, autobahn's client side](2026-12-02-inference-gateway.md) | open | Endpoint contract and client tasks in `docs/inference-gateway.md`, merged as 7d0924e; the gateway itself is in interchange |
| 2026-12-01 | [Job supervisors: jobs that outlive the MCP process](2026-12-01-job-supervisors.md) | shipped | Stage 1: a detached supervisor per job, state files, cancel from any client, queue, recovery; stage 2 is AB-52 |
| 2026-12-01 | [Attention and catch-up queries across projects](2026-12-01-attention-and-catch-up.md) | shipped | `attention` and `catch_up` MCP tools and JSON endpoints; `catch_up` replaces `recent_activity` as a tool, paged by event id; timeouts and cancels not distinguishable |
| 2026-12-01 | [Test hygiene: fail on leftovers, audit globals](2026-12-01-test-hygiene.md) | shipped | Shared `test-support/hygiene.rs` sandbox and exit check; git env cleared; CI runs 50 simulator seeds |
| 2026-12-01 | [Adopt an engineering journal](2026-12-01-adopt-journal.md) | shipped | Convention, `AGENTS.md` section, three seed entries; worker prompt change left to do |
| 2026-11-30 | [Per-attempt usage and a public `/metrics`](2026-11-30-usage-and-metrics.md) | shipped | Usage columns filled at ingest; unauthenticated `/metrics` behind a Host check, with a project exclusion list |
| 2026-11-30 | [Concurrent dispatches stop warning about each other](2026-11-30-concurrent-dispatch-warnings.md) | shipped | Job-branch record files plus in-memory entries; a record never makes a change silent |
| 2026-11-30 | [Retry and resume attempt uploads](2026-11-30-attempt-upload-retry.md) | shipped | Idempotency key, pending file, resume at client start |
