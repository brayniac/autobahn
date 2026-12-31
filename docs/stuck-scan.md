# The stuck-state scan

A periodic pass that looks for the shapes a state-machine bug leaves behind
in projects, leads and jobs, files what it finds, and clears each finding
once its shape goes away (AB-4879). The owner asked for it on 2026-12-30,
after one afternoon's stall sweep found six separate wedges, each found by
hand. This note answers where the scan runs, what it does about a finding,
and how its thresholds and per-project silences are set. The reasoning and
what was ruled out are in
[journal/2026-12-31-stuck-state-scan.md](journal/2026-12-31-stuck-state-scan.md).

Each push reaches the owner's phone, so the scan is built to push a stuck
shape once, and not to push what is not stuck.

## Where it runs

The scan has two halves, because each side sees only part of the state.

**The server detects and files.** It holds every task, lease, attempt, group,
lead lease and client row, so a detector that needs only tracker state is
a query or two per project there. `autobahn-server serve` runs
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

### Cost

For each active project, a scan reads the project's silences, its
`lead_demand` and lead lease (lead-enabled projects only), its lead lease
again for `attempt_untouched`, and runs three detector queries
(`ready_undemanded`, `attempt_untouched`, `group_idle`) on indexed columns.
`demand_unserved` adds the capable-client check only when it is past its
threshold. Then it opens one write transaction for the project: it reads
the project's open findings, inserts the new ones, moves `seen_at` of the
rest with one `UPDATE`, clears the gone ones (one `UPDATE` each) and writes
at most one `stuck_found` and one `stuck_cleared` event. A project with
nothing open and nothing found commits an empty transaction. Last, one read
looks for findings not pushed yet. `check_lead_alerts` already calls
`lead_demand` for every project every minute, so the reads of a scan every
5 minutes are less than that loop's; the writes are one short transaction
per project per scan.

## Detectors

Each detector has a threshold in minutes; the defaults are in
`DEFAULT_THRESHOLDS` in `stuck.rs`. The first two run only in a project whose
`lead.enabled` is true.

| Detector | AB-4879 | Default | Stuck shape |
| --- | --- | --- | --- |
| `demand_unserved` | 1 | 120 | `lead_demand` (without the client's opt-ins) says `needed`, no lead lease is held, and this has held for the threshold, counted from the later of the oldest reason's `since` and the last lead's end. Filed only while a capable client is alive. |
| `ready_undemanded` | 2 | 360 | A task that is `ready`, not proposed, held by no one, in no running group and not labelled `needs-owner`, dated as `ready_aged` dates it (`lead_demand.rs`, AB-4157), older than the threshold. Filed only while the project's demand has no reasons and its lead lease is not held. One finding per task. |
| `attempt_untouched` | 6 | 720 | A task's newest attempt has no review, is in no running group, and its task is not done, canceled or blocked and is held by no one. Nothing but the job's own events is on the task since the attempt, and the later of the attempt and the last lead's end is past the threshold. Filed only while the lead lease is not held. |
| `group_idle` | 7 | 30 | An `open` or `abandoning` attempt group has no `claimed` slot, its task is held by no one, and nothing has happened on it for the threshold: no creation or update of the group, no slot claim, and no event on its task. |

### Matching and filing are separate

A detector reports every subject (task, group or project) that matches its
stuck shape, and says for each whether the scan may file it now. "Filed
only while" in the table is that second test. A subject that matches but
may not be filed now keeps its open finding and raises none. A finding
clears only when its subject no longer matches, when its detector is
silenced, when leads are turned off for its project (the first two), or
when its project stops being active.

This is what keeps a finding from flapping. The first version cleared a
`ready_undemanded` finding whenever a lead ran or other demand appeared,
and filed it again, with a push, when the lead ended: ten old tasks over
five lead sessions gave five pushes and 90 events. Now a lead session that
leaves the tasks as they were changes nothing
(`ready_undemanded_two_lead_cycles_push_once`,
`crates/autobahn-server/tests/stuck.rs`).

### Notes on each

- `demand_unserved` and the client's own holds. The client does not
  launch a lead for demand that is all leftover from a lead that ended
  cleanly, for `[leads] stale_demand_minutes` after that end (default 60,
  `DEFAULT_LEADS_STALE_DEMAND_MINUTES` in
  `crates/autobahn-client/src/config.rs`, AB-4263). It also waits
  `min_gap_minutes` (default 30) between launches and stops at
  `max_sessions_per_day` (default 6). The server sees none of these, so the
  default threshold of 120 minutes is the 60-minute hold, plus the 30-minute
  gap, plus a margin. A threshold below 60 would file every clean lead end
  that left demand behind. A project that has used its day's launches is
  still filed after two hours: that is demand nobody served, and the
  operator should know. The server reads "launches available" as "a
  capable client is alive". With none alive, the no-capable-client alert
  (`check_lead_alerts`, `crates/autobahn-server/src/service/clients.rs`)
  files the case after `--no-lead-alert-minutes`, and the scan keeps an
  open finding but files no new one.
- `ready_undemanded` reads demand without `ready_aged_minutes`, because
  `ready_aged` is a client opt-in the server does not know about. A project
  with `ready_aged` on starts a lead for such a task, and the lead dispatches
  it, asks the owner or moves it to `backlog` (AB-3694#q2). Any of those
  changes the task's `updated_at`, so the detector stays quiet when
  `ready_aged` works, as AB-4879 asks. Its text says only what the server
  knows: no lead handoff names the task and nothing else needs a lead.
- `ready_undemanded` and a task gated only in its text. A task whose body
  says it waits for another task, with no label, state or group to say so,
  is ready work to the server, and is filed after 6 hours. Move such a task
  to `backlog` (the lead's grooming step promotes it when its gate is met),
  or, for a project that keeps many of them, silence the detector there.
- `attempt_untouched` and reviews. A review here often takes more than 3
  hours, and a lead that reviews while attended, without a lease on the
  task, leaves no other sign, so the default is 12 hours, the detector
  files nothing while the project's lead lease is held, and it counts from
  the later of the attempt and the last lead's end: a lead that saw the
  attempt and left it gets 12 hours more.
- `attempt_untouched` and the job's own events. The job's own events are
  those its actor records from the attempt up to and including its
  `task_released`. After that release, any actor's event is a touch, so a
  send-back by a lead that shares the job's token is seen. With no such
  release (the job's lease ran out), only another actor's event is a touch.
  Events with no actor (the lease sweep) never are.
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
2. **File.** Each new finding gets a `stuck_findings` row. A scan records
   one `stuck_found` event on the project for the findings it raised there,
   with `action: "filed"`, a count, a text naming the first ten and, for
   each, its id, detector, subject and `since`. It clears a finding whose
   shape went away, with one `stuck_cleared` event per project and a reason
   (`resolved`, `silenced`, `lead_disabled`, `project_inactive`). A wedge
   that keeps coming back therefore leaves a trail of events. That trail is
   the evidence for filing it as a bug.
3. **Push.** After each project's filing the scan queues one `lead_alert`
   notification (`queue_lead_alert_linked`) for that project's open
   findings with no notification yet and not quiet, and links them to it.
   It reads the table, not what the scan just raised, so a push lost to an
   error is sent by the next scan
   (`a_lost_push_is_sent_by_the_next_scan`). The push links to `/activity`,
   which lists the `stuck_found` events (they are catch-up kinds); the
   inbox shows no findings. A finding is filed *quiet*, with no push, in two
   cases:
   - by the first scan the server runs (no `stuck_scans` row yet). After a
     deploy, that scan finds every old shape at once, and a push for each
     project would page the owner about state that was already there.
     `autobahn-server stuck` marks them "not pushed".
   - when a finding with the same detector, subject and `since` was cleared
     before, in any project: the same stuck shape seen again, after a
     silence is lifted or a project merge (a merge keeps the task's id and
     `updated_at`).
4. **`ask_owner`**, only when a person must decide. The scan never asks: a
   filed finding is something to look at, not yet a question with options.

The rule that nothing writes to a task a running job holds stands. No
detector changes a task, and the scan's events are on the project, never
on a task. The tests' `stuck_events` helper fails a test that finds a stuck
event on a task.

A project whose detectors fail (a query error) is logged, counted in the
scan's `failed`, and skipped; the scan goes on with the next project and
always writes its `stuck_scans` row
(`a_failing_project_is_counted_and_the_scan_goes_on`).

## Thresholds and silences

- `--stuck-scan-minutes N` (`AUTOBAHN_STUCK_SCAN_MINUTES`, default 5; 0 turns
  the scan off) sets the interval.
- `--stuck-threshold DETECTOR=MINUTES` (repeatable, or comma-separated in
  `AUTOBAHN_STUCK_THRESHOLDS`) overrides one detector's threshold. An unknown
  detector, or a value outside 1 to 43200, stops the server at start.
- The thresholds are set per server, not per project. A project that should
  not be scanned by one detector silences it instead.
- `stuck_silence` (MCP) silences one detector for one project, with a reason
  of 1 to 500 characters and no control characters (a parked project trips
  `ready_undemanded` by design). A silenced detector does not run for that
  project, and its open findings clear at once with reason `silenced`.
  `silenced: false` lifts the silence. Each change records
  `stuck_silenced` or `stuck_unsilenced`. A held actor is refused, as it is
  for `update_project`, and so is a job's worker.

## Seeing the findings

- `stuck_findings` (MCP) and `GET /api/stuck?project=KEY&include_cleared=true`
  return the last scan, the open findings the caller can see, the newest 50
  cleared findings when asked, and the silences. The last scan has
  `started_at`, `finished_at` and `open`, the open findings the caller can
  see. Only an admin also gets `projects`, `raised`, `cleared` and
  `failed`, which count over every customer's projects.
- `autobahn-server stuck [--project KEY] [--cleared] [--json]` prints the
  same report from the local database, over every project, with the count
  of failed projects when there are any.
- `/activity` in the web UI shows the scan's events with the rest.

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
