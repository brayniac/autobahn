# The stuck-state scan

A periodic pass that looks for the shapes a state-machine bug leaves behind
in projects, leads and jobs, files what it finds, and clears each finding
once its shape goes away (AB-4879). The owner asked for it on 2026-12-30,
after one afternoon's stall sweep found six separate wedges, each found by
hand. This note answers where the scan runs, what it does about a finding,
and how its thresholds and per-project silences are set. The reasoning and
what was ruled out are in
[journal/2026-12-31-stuck-state-scan.md](journal/2026-12-31-stuck-state-scan.md).

## Where it runs

The scan has two halves, because each side sees only part of the state.

**The server detects and files.** It holds every task, lease, attempt, group,
lead lease and client row, so a detector that needs only tracker state is
one query per project there. `autobahn-server serve` runs
`Service::stuck_scan` (`crates/autobahn-server/src/service/stuck.rs`) on its
own tokio interval, next to the one-minute sweep loop in
`crates/autobahn-server/src/main.rs` that already runs
`sweep_expired_leases`, `sweep_expired_lead_leases` and `check_lead_alerts`.
The server cannot see a tmux pane or a process, and it does not act on a
session.

**The client acts on its own machine's sessions** (not built yet; see "Left
for the client" below). The leads loop (`crates/autobahn-client/src/leads/`)
already reads its sessions' panes (`tmux.rs`, `capture-pane`), stops a
session (`leads stop`, `cli.rs`) and keeps the operator notices
(`current_notices`, `leads/mod.rs`). Detectors 3, 4 and 5 of AB-4879 (an
inert session, a session whose process is gone, a stale notice) need that
view, so they belong there.

A scan reads each active project's lead demand and runs three indexed
queries per project. `check_lead_alerts` already calls `lead_demand` for
every project every minute, so a scan every 5 minutes adds less than that
does.

## Detectors

Each detector has a threshold in minutes; the defaults are in
`DEFAULT_THRESHOLDS` in `stuck.rs`. The first two run only in a project whose
`lead.enabled` is true.

| Detector | AB-4879 | Default | Stuck shape |
| --- | --- | --- | --- |
| `demand_unserved` | 1 | 60 | `lead_demand` (without the client's opt-ins) says `needed`, no lead lease is held, a capable client is alive, and this has held for the threshold, counted from the later of the oldest reason's `since` and the last lead's end. |
| `ready_undemanded` | 2 | 360 | A task that is `ready`, not proposed, held by no one, in no running group and not labelled `needs-owner`, dated as `ready_aged` dates it (`lead_demand.rs`, AB-4157), older than the threshold, in a project whose demand has no reasons and whose lead lease is not held. One finding per task. |
| `attempt_untouched` | 6 | 180 | A task's newest attempt was recorded more than the threshold ago and has no review. It is in no running group, and its task is not done, canceled or blocked and is held by no one. No actor other than the attempt's has recorded an event on the task since the attempt's `attempt_recorded` event. |
| `group_idle` | 7 | 30 | An `open` or `abandoning` attempt group has no `claimed` slot, and nothing has happened on it for the threshold: no creation or update of the group, no slot claim, and no event on its task other than the scan's own. |

Notes on each:

- `demand_unserved` skips a project with no capable client alive. The
  no-capable-client alert (`check_lead_alerts`,
  `crates/autobahn-server/src/service/clients.rs`) already files that case,
  after `--no-lead-alert-minutes`. The server cannot see a client's
  `max_sessions_per_day` or `min_gap_minutes`, so "launches available" is
  read as "a capable client is alive". A project that has used its day's
  launches is filed. That is still demand nobody served, and the filing says
  so.
- `ready_undemanded` reads demand without `ready_aged_minutes`, because
  `ready_aged` is a client opt-in the server does not know about. A project
  with `ready_aged` on starts a lead for such a task, and the lead dispatches
  it, asks the owner or moves it to `backlog` (AB-3694#q2). Any of those
  changes the task's `updated_at`, so the detector stays quiet when
  `ready_aged` works, as AB-4879 asks. The task's `updated_at` stays the
  same only when the lead leaves the task as it was, and that is the case
  this detector files.
- `attempt_untouched` counts only events by an actor other than the
  attempt's. The job's own release, written by the attempt's actor, does not
  count as a touch. Events with no actor do not count either: the lease
  sweep and the scan itself write those.
- `group_idle` is the server's view of the client's `needs_lead`
  (`GroupView::needs_lead`, `crates/autobahn-client/src/groups.rs`). That
  field exists only on the client, which knows why the next slot waits: the
  resume pass stopped, start failures, or `[resume] interval_minutes = 0`.
  The server knows only that no slot runs and nothing has moved.

## Response ladder

1. **Self-heal**, where the fix is the service's own act. The server makes
   none: every fix for the four tracker detectors changes a task, a group or
   a lead session, and a person or a lead has to choose which. The client's
   detectors are where self-heal belongs. Stopping an inert session with the
   existing wind-down (`leads stop`) and dropping a notice whose gate no
   longer holds are both acts of the leads service on its own state.
2. **File.** Each new finding gets a `stuck_findings` row and a
   `stuck_found` event naming the detector, with `action: "filed"`. The scan
   queues one `lead_alert` notification per project per scan for the
   findings it raised (`queue_lead_alert`), so a flood from one project is
   one push. The finding clears itself with `stuck_cleared` and a reason
   (`resolved`, `silenced`, `lead_disabled`, `project_inactive`) when its
   shape goes away. A wedge that keeps coming back therefore leaves a trail of events. That
   trail is the evidence for filing it as a bug.
3. **`ask_owner`**, only when a person must decide. The scan never asks: a
   filed finding is something to look at, not yet a question with options.

The rule that nothing writes to a task a running job holds stands. No
detector changes a task. Every task-keyed detector matches only unheld tasks.
`raise_finding` and `clear_finding` attach the event to the task only when no
live lease holds the task, checked in the same transaction. Otherwise the
event goes on the project alone. The test
`attempt_untouched_files_a_finished_job_nobody_reviewed`
(`crates/autobahn-server/tests/stuck.rs`) checks that a finding cleared
because a job claimed the task leaves no event on that task.

## Thresholds and silences

- `--stuck-scan-minutes N` (`AUTOBAHN_STUCK_SCAN_MINUTES`, default 5; 0 turns
  the scan off) sets the interval.
- `--stuck-threshold DETECTOR=MINUTES` (repeatable, or comma-separated in
  `AUTOBAHN_STUCK_THRESHOLDS`) overrides one detector's threshold. An unknown
  detector, or a value outside 1 to 43200, stops the server at start.
- The thresholds are set per server, not per project. A project that should
  not be scanned by one detector silences it instead.
- `stuck_silence` (MCP) silences one detector for one project, with a reason
  (a parked project trips `ready_undemanded` by design). A silenced detector
  does not run for that project, and its open findings clear at once with
  reason `silenced`. `silenced: false` lifts the silence. Each change records
  `stuck_silenced` or `stuck_unsilenced`. A held actor is refused, as it is
  for `update_project`.

## Seeing the findings

- `stuck_findings` (MCP) and `GET /api/stuck?project=KEY&include_cleared=true`
  return the last scan (`started_at`, `finished_at`, `projects`, `open`,
  `raised`, `cleared`), the open findings the caller can see, the newest 50
  cleared findings when asked, and the silences.
- `autobahn-server stuck [--project KEY] [--cleared] [--json]` prints the
  same report from the local database, over every project.
- Each filing's `lead_alert` push reaches the owner the way the no-lead alert
  does.

## Left for the client

These detectors need what only the client sees:

- **3, an inert lead session**: a live lead lease, no tracker event from its
  actor for hours, and the pane shows a wait (for example "waiting on 1
  shell"). The server part, "no event from the holder since T", is cheap,
  but the response, `leads stop`, is the client's. The client should run the
  detector, wind the session down and record a progress note that names it.
- **4, a listed session whose process is gone**: the pane shows the exit
  epitaph while `leads` lists the session as current. This is the same
  family as the lead-lease-liveness task.
- **5, a stale operator notice**: a keeps-dying notice whose question was
  withdrawn, or whose project has since run clean sessions.
  `current_notices` already drops one after a reset or while a session
  runs (AB-4263). The rest of the check is to drop it once the question is
  no longer open.

When those land, each self-heal should record its event through the tracker
(`log_progress` on the lead's handoff task, or a new project-level event), so
it is in the same trail as the server's filings.
