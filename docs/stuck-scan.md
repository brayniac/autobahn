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
shape once, and not to push what is not stuck. "What is pushed again, and
what is not pushed" below lists the exceptions.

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

For each active project, a scan reads the project's silences and lead
lease, its `lead_demand` (lead-enabled projects only), and runs three
detector queries
(`ready_undemanded`, `attempt_untouched`, `group_idle`) on indexed columns.
`demand_unserved` adds the capable-client check only when it is past its
threshold. Then it opens one write transaction for the project: it reads
the silences, the lead lease and the matched tasks' leases again and the
project's open findings,
inserts the new ones, moves `seen_at` of the rest with one `UPDATE`, clears
the gone ones (one `UPDATE` each) and writes at most one `stuck_found` and
one `stuck_cleared` event. A project with nothing open and nothing found
commits an empty transaction. Last, one more write transaction looks for
findings not pushed yet and, if there are any, queues their push.
`check_lead_alerts` already calls `lead_demand` for every project every
minute, so the reads of a scan every 5 minutes are less than that loop's;
the writes are two short transactions per project per scan.

## Detectors

Each detector has a threshold in minutes; the defaults are in
`DEFAULT_THRESHOLDS` in `stuck.rs`. The first two run only in a project whose
`lead.enabled` is true.

| Detector | AB-4879 | Default | Stuck shape (matches) | Since | Filed only while |
| --- | --- | --- | --- | --- | --- |
| `demand_unserved` | 1 | 120 | `lead_demand` (without the client's opt-ins) says `needed`, and its oldest reason is older than the threshold. | the oldest reason's `since`, with a `ready_dispatch` reason dated from its task's last update | no lead lease is held, none has been for the threshold, `lead_demand`'s own `oldest_since` is that old too, and a capable client is alive |
| `ready_undemanded` | 2 | 360 | A task that is `ready`, not proposed, held by no one, in no running group and not labelled `needs-owner`, dated as `ready_aged` dates it (`lead_demand.rs`, AB-4157), older than the threshold. One finding per task. | that date | the project's demand has no reasons and its lead lease is not held |
| `attempt_untouched` | 6 | 720 | A task's newest attempt, older than the threshold, has no review and is in no running group; its task is not done, canceled or blocked and is held by no one; and nothing but the job's own events is on the task since the attempt. | the attempt's creation | no lead lease is held and none has been for the threshold, or the attempt is three thresholds old |
| `group_idle` | 7 | 30 | An `open` or `abandoning` attempt group whose task is held by no one has no running slot, and nothing has happened on it for the threshold: no creation or update of the group, no slot claim, and no event on its task. A `claimed` slot whose task has been unheld for 12 hours is not running. | the last of those | as for `attempt_untouched` |

### Matching and filing are separate

The rule for every detector: whether a subject matches depends only on the
subject, and whether it may be filed now depends on leads, clients and
time. A detector reports every subject (task, group or project) that
matches its stuck shape, with a `since` that no lead's start or end moves, and
says for each whether the scan may file it now (the last column). A
subject that matches but may not be filed now keeps its open finding and
raises none. A finding clears only when its subject no longer matches,
when its detector is silenced, when leads are turned off for its project
(the first two), or when its project stops being active.

This is what keeps a finding from flapping. The first version cleared a
`ready_undemanded` finding whenever a lead ran or other demand appeared,
and filed it again, with a push, when the lead ended: ten old tasks over
five lead sessions gave five pushes and 90 events. The next counted
`attempt_untouched` and `demand_unserved` from the later of the subject and
the last lead's end, so each lead session that left the shape alone moved
`since`, cleared the finding and filed it again 12 hours later: three
sessions gave four pushes. Now `since` never moves when a lead starts or
ends, and a lead session that leaves the shape as it was changes nothing
(`each_detector_pushes_once_across_three_lead_sessions`,
`crates/autobahn-server/tests/stuck.rs`).

`lead_demand` dates a `ready_dispatch` reason from the latest of the task's
update, the end of its newest attempt group and the handoff doc that names it,
and every lead writes that doc anew.
The scan takes the task's own `updated_at` there and the minimum over the
reasons itself (`demand_since`), or each lead that names the same waiting task
would cause a push
(`demand_unserved_is_pushed_once_while_each_lead_rewrites_its_handoff`).
`lead_demand`'s own answer is unchanged, because clients use it. The scan still
waits until that answer is past the threshold as well, so a doc written outside
a lead lease that names an old task is filed two hours after it was written, not
at once
(`a_handoff_naming_an_old_task_is_filed_two_hours_after_it_was_written`).

The lead's end is the newest of its release, its recorded expiry, and the
expiry of a lease past its time that the sweep has not cleared yet, so a
scan that runs between the expiry and the sweep (at a server restart, say)
does not read the lead as long gone
(`a_lease_expired_but_not_swept_counts_as_the_lead_s_end`). Only the
project's unscoped lead lease counts. A scoped (topic) lead lease holds
nothing back: it leads one topic, not the project's queue.

Waiting for leads is capped for `attempt_untouched` and `group_idle`: once
the subject has matched for three thresholds (36 hours and 90 minutes by
default) it may be filed whenever no lead holds the lease, so leads that
keep coming and going without touching it do not hide it for good
(`attempt_untouched_waits_for_leads_three_thresholds_at_most`).
`demand_unserved` has no cap: leads that keep coming back are serving the
demand.

When an open finding's subject matches from a later `since` than the one filed,
the old shape is gone: the finding clears as `resolved` and a new one is filed
(with a push, when it may be filed now). Claiming and releasing a ready task
does this to its `ready_undemanded` finding: the claim clears it and the count
starts again from the release
(`claiming_and_releasing_a_ready_task_restarts_its_count`).

`demand_unserved` is about a whole project, and its `since` moves later each
time the oldest reason is served. So it restarts only when the oldest reason
left began after the open finding was filed (`found_at`). The owner was told of
everything older, so until then the finding stays open and quiet, even when the
oldest reason left is still younger than the threshold: six reviews finished one
by one give one push (`a_backlog_finished_one_by_one_is_pushed_once`). A project
that always has some demand still gets a new finding for demand that began after
the last one was filed.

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
  files nothing while the project's lead lease is held, and it waits 12
  hours after the last lead's end: a lead that saw the attempt and left it gets
  12 hours more. Once the attempt is 36 hours old it is filed as soon as no lead
  holds the lease; a lead that holds the lease without a break delays it for as
  long as it does.
- `attempt_untouched` and the job's own events. A supervisor releases the
  task before it records the attempt, so the release can be on either side
  of the `attempt_recorded` event. The job's own events are those its actor
  records from its last `task_claimed` before the attempt up to and
  including its first `task_released` after that claim. Every later event
  with an actor is a touch, so a send-back by a lead that shares the job's
  token, or an `update_task`, is seen. With no such release (the job's
  lease ran out), only another actor's event after the attempt is a touch.
  Events with no actor (the lease sweep) never are. An attempt with no
  `attempt_recorded` event is placed after the task's last event at or
  before its creation.
- `group_idle` is the server's view of the client's `needs_lead`
  (`GroupView::needs_lead`, `crates/autobahn-client/src/groups.rs`). That
  field exists only on the client, which knows why the next slot waits: the
  resume pass stopped, start failures, or `[resume] interval_minutes = 0`.
  The server knows only that no slot runs and nothing has moved. It waits
  for the lead as `attempt_untouched` does: a lead that is pausing groups
  is working them. A slot the client never ended (its job died and the
  client with it) stays `claimed`; once the slot's task has been unheld
  for 12 hours (since its lease ran out or its last event) the slot counts
  as not running
  (`group_idle_finds_a_claimed_slot_whose_task_is_unheld_12_hours`).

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
   notification (`queue_lead_alert_in`) for that project's open findings
   with no notification yet and not quiet, and links them to it, in one
   write transaction: a push is never queued without its mark, so a failed
   mark cannot push again (`a_failed_mark_does_not_push_again`).
   It reads the table, not what the scan just raised, so a push lost to an
   error is sent by the next scan
   (`a_lost_push_is_sent_by_the_next_scan`). The push links to `/activity`,
   which lists the `stuck_found` events (they are catch-up kinds); the
   inbox shows no findings. A finding is filed *quiet*, with no push, in two
   cases:
   - by the project's first successful scan (no `stuck_scanned_projects`
     row yet), which files everything that matches, whether or not it may
     be filed now. After a deploy, that scan finds every old shape at once,
     and a push for each project would page the owner about state that was
     already there. A project whose first scan failed gets its quiet scan
     the next time (`a_project_s_first_successful_scan_files_quietly`).
     `autobahn-server stuck` marks them "not pushed".
   - when a finding with the same detector, subject and `since` was cleared
     before, in any project, and was pushed or quiet then: the same stuck
     shape seen again, after a silence is lifted or a project merge (a
     merge keeps the task's id, its `updated_at` and its attempts). One
     whose push was never queued is pushed when filed again
     (`a_push_that_was_never_queued_does_not_make_a_refiling_quiet`).
     For `demand_unserved` the subject is the project, so a cleared finding of a
     project merged into this one, directly or through others, counts as well
     (`merged_demand_is_not_pushed_again`). Because its oldest reason may have
     been served since, a finding that was cleared with its demand still there
     (by a silence, a merge, a pause or leads turned off) also counts for any
     demand that began by its filing. The quiet finding keeps that filing's
     `found_at`, so demand that began after it is pushed once it is the oldest
     (`demand_seen_again_after_a_silence_is_quiet_up_to_its_filing`).

   So each stuck shape is pushed once, with the exceptions in the next
   section. A new shape on the same subject is pushed again.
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

## What is pushed again, and what is not pushed

"Once" is per stuck shape, and what makes a shape new is its start. So the
owner can hear of one piece of work more than once:

- Editing a task, or claiming and releasing it, moves its `updated_at`. That
  restarts its `ready_undemanded` count. It restarts `demand_unserved` too, when
  no other demand from before the filing is left. Any event on a group's task
  restarts `group_idle`. Each is pushed again after a full threshold.
- Demand that went away and came back is new, unless its oldest reason has the
  `since` the finding was filed with.
- Two detectors can each find the same task. An unreviewed attempt on a task in
  `review` is `demand_unserved` after 2 hours and `attempt_untouched` after 12.

Some stuck work gets no push of its own:

- What a project's first scan finds.
- Demand that began before the open `demand_unserved` finding was filed,
  including demand that a merge brings in. That finding says that the project
  needs a lead.
- Demand that began after that filing, while one reason from before it is still
  unserved. One review left alone, followed by a new review a day, is one push
  until the first is served.
- After a silence, a merge, a pause or a time with leads off, an old ready task
  that a lead names for the first time. It is dated from its own update, so it
  looks like demand the owner was told of. This ends once a scan has seen the
  demand from before go away
  (`demand_after_a_silence_or_leads_off_is_pushed_once_the_old_was_served`).
  When all of it was served while the detector was off, no scan saw that, and
  such a task stays quiet, and with it newer demand while the task waits.

The scan reads a project before its write transaction. Inside the transaction it
reads the silences, the lead lease and the leases of the matched tasks again, so
a silence, a lead or a claim that came in between is honored
(`a_silence_a_lead_or_a_claim_during_the_scan_is_honored`). It does not read the
rest again: a task finished, reviewed or edited in that moment, or demand whose
only task was claimed then, can still be filed and pushed. The next scan clears
it.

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
  for `update_project`, and so is a job's worker. The scan reads the
  silences again inside its write transaction, so a silence set while it
  ran is honored.
- A project merge carries the source's silences to the destination, keeping the
  destination's own (`a_merged_project_s_finding_is_not_pushed_again`). A
  silence covers a whole project, so one carried from a parked source turns the
  detector off for the destination's own tasks too, and can hide stuck work
  there. The merge's report does not say so: look at `stuck_findings` for the
  destination after a merge, and lift the silence (`stuck_silence` with
  `silenced: false`) if it should not hold there.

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
