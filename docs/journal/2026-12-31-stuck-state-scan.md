---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-4879
branch: task/ab-4879
prs: []
---
# A periodic stuck-state scan that files what it finds

## Goal

On 2026-12-30 a stall sweep found six separate wedges in one afternoon,
each found by hand (AB-4879's body lists them). The owner asked for the
service to detect such states itself, unwedge what it safely can, and file
the rest. AB-4879 named seven detectors and asked first for the four that
read only tracker state: 1 (demand nobody acts on), 2 (ready work with no
demand), 6 (a finished job whose task nobody touched) and 7 (a group
waiting on its lead). It also asked for a design note covering where the
scan runs, the response ladder, and the threshold and silence settings.

## What shipped

- Design note: [docs/stuck-scan.md](../stuck-scan.md).
- `crates/autobahn-server/migrations/0036_stuck_scan.sql`: three tables.
  `stuck_findings` has at most one open row per (project, detector,
  subject). `stuck_silences` holds the per-project silences. `stuck_scans`
  keeps the newest 100 scans.
- `crates/autobahn-server/src/service/stuck.rs`: `Service::stuck_scan`
  with four detectors, `demand_unserved`, `ready_undemanded`,
  `attempt_untouched` and `group_idle`. The module also holds
  `stuck_report`, `stuck_report_admin`, `stuck_silence`, `StuckConfig`
  (defaults 60, 360, 180 and 30 minutes) and `format_report`.
  `clients.rs` gains `capable_client_alive`, and `system_actor` becomes
  `pub(crate)`.
- `autobahn-server serve` takes `--stuck-scan-minutes` (default 5, 0 off)
  and `--stuck-threshold DETECTOR=MINUTES`, and runs the scan on its own
  interval (`main.rs`). A new command, `autobahn-server stuck`, prints the
  report.
- MCP `stuck_findings` and `stuck_silence` (`mcp.rs`), and
  `GET /api/stuck` (`api.rs`).
- The event kinds `stuck_found`, `stuck_cleared`, `stuck_silenced` and
  `stuck_unsilenced` are in `catch_up` (`CATCH_UP_KINDS`, `attention.rs`)
  and have summaries (`event_summary.rs`).
- `docs/design.md` MCP tools table row; CHANGELOG.

Tests, in `crates/autobahn-server/tests/stuck.rs`. Each detector has a
test with the stuck shape, checked one minute before and at its threshold:

- `demand_unserved_files_demand_no_lead_has_acted_on_for_an_hour`
- `ready_undemanded_files_ready_work_no_demand_reports`
- `attempt_untouched_files_a_finished_job_nobody_reviewed`
- `group_idle_files_an_open_group_with_no_job_and_no_activity`

Each also has a test with the healthy shape next to it:

- `demand_unserved_is_quiet_while_a_lead_runs_or_no_client_is_alive`
- `ready_undemanded_is_quiet_with_demand_a_lead_or_leads_off`
- `attempt_untouched_is_quiet_once_reviewed_or_touched`
- `group_idle_is_quiet_while_a_slot_runs`

The other tests:

- `a_silenced_detector_is_honored_per_project` checks the silence, that
  it clears the open finding, that the other detectors still run, and
  that lifting it brings the detector back.
- `a_held_actor_cannot_silence`.
- `the_report_shows_the_last_scan_to_those_who_see_the_project`.
- `a_paused_project_has_its_findings_cleared`.
- Two threshold tests.
- `http::stuck_over_mcp_and_http`.

The filing test also checks the `stuck_found` event: its detector, its
`action`, and the one notification per project. The `attempt_untouched`
test checks that the event clearing a finding is not written to a task a
job has just claimed.

Verification is recorded under Verification below.

## Decisions

- **The server detects and files; the client is left to act.** The server
  has all the tracker state the four detectors need. It has no view of
  tmux or processes, and every fix for these shapes changes a task, a
  group or a lead session. A person or a lead has to choose which of those
  to make. The client's own sessions are where a self-heal is the
  service's own act. `docs/stuck-scan.md` has the ladder.
- **Filing is a `stuck_findings` row, a `stuck_found` event and one
  `lead_alert` notification per project per scan.** The row and the
  `stuck_cleared` event follow the pattern of `lead_alerts`
  (`check_lead_alerts`, `clients.rs`). Pushing once per project per scan
  keeps the first scan after a deploy from sending one push per task. The
  attention feed was not used, because a new attention kind changes the
  output of `attention` that every client reads. Reopen when the
  attention-feed blocked-kind task lands; it is the intended surface.
- **`demand_unserved` requires a capable client alive.** Otherwise
  `check_lead_alerts` already raises its no-capable-client alert, and
  filing the same thing twice would be noise. The server cannot read a
  client's daily cap, so a project that has used its day's launches is
  filed. That is still demand nobody served.
- **`demand_unserved` counts from the later of the oldest reason and the
  last lead's end.** A lead that ran and ended clean may have deferred the
  reason on purpose (AB-3981, AB-4263). The scan waits a full threshold
  after that end before it calls the demand unserved.
- **`ready_undemanded` reads demand without `ready_aged`.** The opt-in
  lives in client.toml, which the server does not see. Where `ready_aged`
  works, the lead it starts dispatches the task, asks about it or moves it
  to backlog, and each of those changes `updated_at`. So the detector
  finds nothing there, as AB-4879 expects.
- **`attempt_untouched` dates "touched" from the attempt's own
  `attempt_recorded` event id, not its time.** The first version
  compared times. With `>` it missed an edit in the same millisecond, and
  with `>=` it counted the task's creation in the same millisecond. The
  test clock showed both. The time is the fallback for an attempt with no
  such event, such as a backfill. Events with no actor (lease sweeps, the
  scan's own) and events by the attempt's actor (the job's release) do
  not count.
- **Blocked tasks are left out of `attempt_untouched`.** A blocked task
  waits on purpose. A parked experiment, for example, has an attempt and
  can wait for hours.
- **Thresholds are set per server; silences are set per project.** That
  matches the task ("threshold in config with a default, and a way to
  silence one per project"). Reopen if a project needs a different
  threshold, not just none.
- **An event goes on a task only if no live lease holds it, checked in the
  same transaction.** That keeps the standing rule even if the task is
  claimed between the scan's read and its write.

## Ruled out

- **Server-side self-heal for detector 6**, such as moving the task to
  `review` or releasing it. That is a state change a lead or a person
  should choose, and the AB-3841 tasks needed different fixes. Reopen if
  the filings show one response is always right.
- **Running the scan in the one-minute sweep loop.** Its interval is fixed,
  and the scan's should be configurable. It got its own interval.
- **One finding per project for `ready_undemanded`.** Per-task findings
  clear one by one and name the task, so an event can be attached to it.
  The notification is still one per project.

## Verification

`cargo test --locked -p autobahn-server --lib --test memory_schema --test
stuck`: 140, 14 and 15 passed.

`cargo test --locked --workspace --no-fail-fast` ran at a load average of
100 to 165. It found two failures of this branch's own: the count in
`event_summary::tests::every_recorded_kind_has_its_summary`, and the
rollback list in `memory_schema.rs`, which lacked its migration. Both are
fixed, and the run above passed after the fixes. Every other autobahn-server
test passed.

The run also failed tests in crates this branch does not change, and those
failures were not compared with main:

- autobahn-client `tests/dispatch.rs`: three sandboxed `gc_*` tests. A
  different pair failed in an earlier run.
- autobahn-client `tests/supervisor.rs`: 2 of 319.
- autobahn-client `tests/sandbox_run.rs`:
  `exit_status_and_signals_pass_through`, which passed when run alone.
- researcher `tests/write.rs`:
  `a_serve_that_never_answers_fails_the_write_after_retry_for`, a wall-clock
  budget ("took 2.68s"), which failed when run alone as well.

## Left to do

- Detectors 3 (inert lead session), 4 (a listed session whose process is
  gone) and 5 (a stale operator notice) in the client's leads loop, with
  their self-heals, as `docs/stuck-scan.md` "Left for the client"
  describes. Not started; follow-up tasks are to be filed by the lead.
- Show the findings in the web UI, and move them to the attention feed
  once its blocked-on-person or blocked-on-machine kind exists.
