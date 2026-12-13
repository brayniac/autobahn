---
status: no-go
opened: 2026-12-13
updated: 2026-12-13
task: AB-196
branch: task/ab-196
prs: []
---
# A ~17 GB "autobahn-client" process on the owner's Mac

## Goal

On 2026-12-13 the owner killed a process that Activity Monitor showed as
autobahn-client at about 17 GB real memory and 400+ GiB "Memory". The task
says about 09:00 PST; the unified log puts the kill at about 09:14 PST (see
"When the process was killed"). The machine was short of memory, and the Claude Code
`UserPromptSubmit` hook (`autobahn-client notices --hook claude`, 10 s
timeout) was timing out. The Mac rebooted at 17:32Z (09:32 PST), and the
5-minute RSS sampler's log in `/private/tmp` was lost with the reboot. The
task: find the process type and code path that grew, then fix it with a
bounded-memory test, or record why no fix is needed.

Outcome: no fix. No long-running autobahn-client 0.1.25 process (a session's
MCP client or a job supervisor) can be shown to have been the process killed.
The MCP client's tool-call paths measured below do not grow under load; the
background loops were mostly not exercised (see "What was measured"). A
footprint of 400+ GiB with about 17 GB resident means the process wrote about
400 GiB that compressed well, which fits a runaway test binary (a large zeroed
buffer, or allocation in a loop) better than a slow leak in a long-lived
client. Which process it was is not known.

## What the evidence shows

All checks below were made on the owner's Mac on 2026-12-13, after the reboot,
from files that survived it. No process from before the reboot was running.

### What the 400+ GiB figure is

Activity Monitor has no virtual-size column. Its memory column titles, in
`ActivityMonitor.loctable` on macOS 27.2.1 (the English localizations), are Memory, Real Memory, Real
Private Memory, Real Shared Memory, Purgeable Memory and Compressed Memory.
The owner read "Memory", which is the process's physical footprint
(`phys_footprint`: dirty memory, including what is compressed or swapped out).
Real Memory is the resident set.

So the killed process had dirtied about 400 GiB, and over 380 GiB of it was
compressed or swapped out while about 17 GB stayed resident. No
dynamic_pager or swapfile line appears in the unified log between 06:00 and
09:32 PST, so the ~380 GiB was not swapped out as ordinary data. It was held
by the compressor, which needs data that compresses very well, such as
zero-filled pages. The task body's
"repeated large allocations" fits this. A slow leak of small objects in a
long-lived client does not: it would fill pages with ordinary data, and the
footprint would stay close to the resident size.

(An earlier version of this entry said the 400+ GiB was the virtual size,
which is about 466 GiB for every process on the Mac by `ps -Ao vsz=`. That
was wrong: Activity Monitor does not show virtual size.)

### When the process was killed

The unified log (`log show`, read after the reboot) gives this sequence, all
times PST:

- 09:04:53: jetsam idle-exits begin.
- 09:06:34: modelmanagerd receives a memory-pressure "warning".
- 09:07:18: bluetoothd logs memory pressure going from 0 to 2.
- About 09:08: the last log entries from test-built autobahn-client binaries
  (09:06:24 for job 6b1ecde9's target, 09:08:41 and one at 09:09:05 for a
  review session's scratch target).
- 09:13:40: Activity Monitor (pid 8649) comes to the front, with activity at
  09:13:45-56 and 09:14:11.
- 09:14:16-09:14:42: iTerm2, Adobe Desktop Service and bluetoothd log
  pressure dropping to 1.
- 09:15:33 (17:15:33Z): the owner tells the lead session "I killed one that
  had like 400+ GiB as Memory with real mem being like 17GB".

So the kill was at about 09:14:11 PST, the last Activity Monitor clicks
(09:14:10.786-09:14:10.907), and the
pressure that started at 09:06-09:07 ended with it.

What was running at 09:04-09:09, from the job and session transcripts:

- Job 6b1ecde9 (AB-192) ran `cargo test --workspace` from 09:01:59 to about
  09:07:37 (944 passed, 0 failed). Its supervisor (pid 34277) ended the job at
  09:08:19 and removed 10.5 GiB of build output; its `supervisor.log` has no
  warning about processes left running after the job-end kill.
- A review session ran repeated runs of one dispatch test
  (`a_worker_that_keeps_printing_runs_past_its_idle_timeout`) from the
  `target-ab140` scratch directory until 09:09:16. At 09:10:04 it listed
  processes matching that directory and found none, then deleted it.
- Jobs 6b1ecfa1 and 6b1ecfa3 (another repository) ran `cargo test
  --workspace` until 09:08:55 and 09:09:09. Their binaries are not named
  autobahn-client.

The pressure lasted five minutes after the last of these test runs ended.
The unified log records only when a test binary starts (one "Retrieve User by
ID" line), not how long it lived, so it cannot show a process alive between
09:10 and 09:14. Two sets of runs were checked for leftovers:

- the `target-ab140` runs, by the review session's process search at
  09:10:04;
- job 6b1ecde9's tests, by its supervisor's job-end sweep: detached
  supervisors its tests started inherit `AUTOBAHN_WORKER`, because
  `start_detached` does not clear the environment.

Test runs from review sessions' other scratch target directories belong to
no job, so no sweep covers a process they leaked. Their last launches were
`t82` at 08:58:49, `ab82r2-target` at 08:46:09, `target190r2` at 08:36:42,
and `target-r2`, `target-r2m` and `target-main` at about 08:32. Nothing shows
whether those processes exited. So no test run found here is named as the
killed process, and those unchecked runs are not ruled out. The log does not record which PID Activity Monitor
killed: it sends a signal directly, and only launchd-managed services get an
exit line.

### No job supervisor was killed

Every job supervisor that was alive at 09:00 PST either ended normally or kept
writing its `supervisor.log` until 17:32Z. The jobs that recovery marked
`supervisor_lost` at 17:34Z all have `stopped_by: SIGTERM` with sender
`/sbin/launchd` (pid 1) in `state.json`, meaning the reboot stopped them.
The source is `~/.local/state/autobahn/supervisors/*/state.json` and
`supervisor.log` for the jobs whose state changed between 08:00 and 10:00 PST.

A supervisor killed at 09:00 would not have shown as `supervisor_lost` before
the reboot anyway. Recovery runs only when a client starts, and the session
clients had run since 06:10Z. So the task body's "no job lost its supervisor
at the 09:00 kill" was not evidence either way. The `stopped_by` records are.
Two more jobs are `terminated` at 17:32:12Z, the reboot.

### No session MCP client was killed

Claude Code logs each MCP server's lifecycle in
`~/Library/Caches/claude-cli-nodejs/<cwd>/mcp-logs-autobahn-client/*.jsonl`.
Between 16:30Z and 17:30Z, every autobahn-client server in those logs that
ended did so in one of three ways: "STDIO connection closed (cleanly)" when a
job's worker exited; "Sending SIGINT … exited cleanly" at 17:14:26Z, when one
lead session reconnected its servers; or "exited cleanly" at 17:32:00Z, the
reboot. None ended with an error or a signal. Two did not end cleanly, and
neither was the killed process:

- The infra lead session's server restart at 17:14:26Z failed at 17:14:56Z
  with `Connection failed (CONNECT_TIMEOUT) ... timed out after 30000ms`. The
  old server had exited cleanly; the new one took over 30 s to start, which is
  evidence of the pressure at 09:14, not of a killed client.
- Job 6b1ecd1a's log ends at 17:27:48Z with no lifecycle line; the reboot
  came four minutes later.

Codex was not used that day: the newest session under `~/.codex/sessions/` is
`2026/12/11/rollout-2026-12-11T13-57-41-*.jsonl` (`logs_2.sqlite` stopped
recording on 2026-12-07, so it is not the evidence). The owner's interactive pi sessions start
`autobahn-client --agent pi` from pi's `mcp.json`, and the last of those
sessions ended on 2026-12-12 at 22:09 PST.

The shutdown-stall spindump written at 09:32 PST
(`/Library/Logs/DiagnosticReports/shutdown_stall_2026-12-13-093211_*.shutdownStall`,
decoded with `spindump -i`) lists 13 autobahn-client processes still alive.
Each had a footprint of 5-7 MB.

### Thousands of test binaries named autobahn-client ran that morning

The unified log (`log show --predicate 'process == "autobahn-client"'`) has
17,338 distinct autobahn-client PIDs between 06:00 and 09:31 PST. That is up
to about 400 new processes a minute. The rate was close to 300 a minute from
07:12 to 07:31. Two windows were broken down by image path:

- In 07:20-07:21, 283 entries came from one job's
  `target/debug/autobahn-client` and 136 from two scratch target directories.
  Only 4 came from the installed `~/.cargo/bin/autobahn-client`.
- In 08:30-09:05, 2,839 entries came from test builds in two job target
  directories and eight scratch target directories. Only 90 came from the
  installed binary.

These are the end-to-end tests that workers and review sessions ran, and they
spawn the client binary. One worker (AB-140, job 6b1eb4df) ran stress loops of
the dispatch and supervisor suites from about 07:20 to 08:55 PST. Load
averages of 150-250 are in that worker's transcript. Activity Monitor shows a
test build under the same name as the installed client. The task's "installed
0.1.25" is therefore not established.

At 17:31Z, the lead session recorded in its transcript that the owner was not
sure the killed process was autobahn-client. syspolicyd, which checks each new
unsigned executable before it runs, was making launches stall. syspolicyd
crashed with SIGSEGV at 07:15 PST that morning
(`syspolicyd-2026-12-13-071517.ips`). This entry does not establish whether
syspolicyd grew.

### What was measured in the MCP client

Each path below was measured on a release build of 9ac41e4 (version 0.1.25,
the installed version):

- Tool calls, with the background loops running. `scripts/mcp-rss.py` drove
  the stdio server for 600 s. It used a copy of the state directory's 1,148
  finished jobs (`supervisors/` only), an empty config and an unreachable
  server. Each round called a `job_status` listing (a 122 KB reply),
  `job_status` for one job with `detail: full`, `wait_job` with a 1 s
  timeout, and `list_workers`. Result: 48,452 calls. RSS was 14,400 KB at
  start, rose to 19,136 KB at 50 s and 19,856 KB at 291 s, and was still
  19,856 KB at 596 s. `footprint` at the end gave a phys_footprint of
  9,281 KB with a peak of 9,585 KB. A 60 s run gave the same shape (14,048
  to 18,944 KB, peak footprint 9,185 KB). A review rerun of 120 s (6,236
  calls) went from 15.0 MB to 21.4 MB and was still rising slowly at the end.
  These are single runs. The driver then counted error replies as calls; it
  now exits on the first one.
- The hourly job-directory sweep. `autobahn-client gc --dry-run` over the
  real state directory (1,482 job directories, 11 GB, 1,388 paths it would
  remove) took 58 s, with a maximum RSS of 15,056,896 bytes and a peak
  footprint of 7,373,352 bytes (`/usr/bin/time -l`). The MCP client runs the
  same `gc::sweep`.
- The 30-minute lead-usage recording. `lead_usage::read_windows` reads a
  transcript line by line. A probe binary called it on the two largest
  transcripts on the Mac, 151 MB and 147 MB. The peak footprints were
  4,375,032 and 8,339,960 bytes, and the maximum RSS was 8.6 and 12.6 MB.
  Subagent transcripts go through the same reader (`read_subagent_windows`).
- `notices --hook claude`: 0.03 s and a 10 MB peak RSS, measured by the lead
  before the reboot (task body).

What the `mcp-rss.py` run did not exercise:

- The 30-minute lead-usage timer. Only a `record_lead_usage` call starts it
  (`start_lead_cadence`, `crates/autobahn-client/src/mcp.rs:302-324`); the run
  made no such call, lasted 600 s against a 30-minute interval, and had no
  reachable server. Its reader was measured separately (above); the timer
  loop was not.
- gc ran once at startup, over `supervisors/` only.
- The kept-release sender and `resume_pending_attempts` had nothing to send.
- `wait_job` was called only on a finished job, so the running-job path (the
  progress probe, log tails, waits of about 110 s) was not exercised.

The client's file reads were checked by reading the code. Most reads of a
file that can grow are bounded:

- `take(limit)` or a tail seek: `read_regular_limited` and `tail_regular` in
  `dispatch.rs`, `shared_state.rs` (`MAX_RECORD_BYTES`), and the progress
  probe (`RESULT_READ_BYTES`).
- A per-line cap: `feed_lines` (`MAX_USAGE_LINE`).
- A size check: lead usage (`MAX_LEAD_TRANSCRIPT_BYTES`).

Two reads of files that can grow are not bounded:

- `subagent_usage` (`crates/autobahn-client/src/review_usage.rs:140`) reads a
  whole subagent transcript with `read_to_string`. The largest subagent
  transcript on the Mac was 15.5 MB.
- During Dispatching, dispatch reads all of `supervisor.log`
  (`crates/autobahn-client/src/dispatch.rs:1313-1314`) to report why a
  supervisor refused a job. The largest `supervisor.log` was 69 KB.

Neither can reach 17 GB from files of those sizes, and neither is called in a
loop. The other whole-file reads are of small files the client writes itself
(state, spec, pending release and attempt, notices `.seen`, checkpoint
records). On the Mac the largest of those directories was `notices/`, at
284 KB.

## Ruled out

- **A session MCP client of 0.1.25.** The Claude Code logs show none of them
  killed. Its tool-call paths measured above hold at about 20 MB RSS. Reopen
  if a session client's footprint (Activity Monitor's Memory, or `footprint
  -p`) is seen far above its real memory, or above 100 MB.
- **A job supervisor of 0.1.25.** Every supervisor alive at 09:14 ran until
  the job ended or the reboot's SIGTERM. Reopen on the same condition, for a
  `run-job` process.
- **The gc sweep, the lead-usage reader and `notices --hook`, as run.**
  Their peak footprints were 4-10 MB on the largest real inputs. Reopen if
  one of them is seen to grow.

## Not established

- Which process was killed. No surviving log names it. Activity Monitor shows
  process names, not paths: a debug build and the bin's unit-test binary
  (`autobahn_client-<hash>`) look like the installed client. The footprint
  points at a process that allocated a lot of compressible memory quickly,
  such as a test that allocates without a bound. None of the autobahn-client
  test runs that were checked (`target-ab140`, job 6b1ecde9) was still running
  after 09:10; runs from other review scratch directories were not checked.
- Why the machine was short of memory before 09:07. Several workers were
  running test suites in parallel, at load averages of 150-250 earlier that
  morning.
- The 30-minute lead-usage timer, the kept-release sender and `wait_job` on a
  running job were not measured under load.

## Left to do

Nothing in the client. If the growth is seen again, record before killing
the process:

- `ps -o pid,ppid,rss,etime,command -p <pid>`, for the path and arguments;
- `footprint -p <pid>`, and whether its footprint is far above its RSS;
- `vmmap -summary <pid>` or `heap <pid>`.

`scripts/mcp-rss.py` reproduces the session-client tool-call load against a
build, as described above.
