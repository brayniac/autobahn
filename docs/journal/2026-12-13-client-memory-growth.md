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

On 2026-12-13 at about 09:00 PST the owner killed a process that Activity
Monitor showed as autobahn-client at about 17 GB real memory and 400+ GiB
"Memory". The machine was short of memory, and the Claude Code
`UserPromptSubmit` hook (`autobahn-client notices --hook claude`, 10 s
timeout) was timing out. The Mac rebooted at 17:32Z (09:32 PST), and the
5-minute RSS sampler's log in `/private/tmp` was lost with the reboot. The
task: find the process type and code path that grew, then fix it with a
bounded-memory test, or record why no fix is needed.

Outcome: no fix. No long-running autobahn-client 0.1.25 process (a session's
MCP client or a job supervisor) can be shown to have been the process killed.
The MCP client's periodic and tool-call paths do not grow under load. The
killed process was most likely one of the thousands of test-built
autobahn-client binaries that workers ran that morning, or a process that was
not autobahn-client at all. Which one is not known.

## What the evidence shows

All checks below were made on the owner's Mac on 2026-12-13, after the reboot,
from files that survived it. No process from before the reboot was running.

### The 400+ GiB figure carries no information

Every process on the Mac has a virtual size of about 466 GiB. Measured with
`ps -Ao vsz=` on 2026-12-13: 750 of 750 processes were at 380 GiB or more,
including `/bin/bash` at 2.5 MB RSS (VSZ 488,781,968 KB) and the installed
autobahn-client MCP clients at 7-14 MB RSS (VSZ about 488,840,000 KB). The
syspolicyd crash reports of 12-07, 12-10 and 12-13 list a 385.0 GiB `Guard`
region in an ordinary process. So the 400+ GiB value says nothing about the
killed process. The task body's inference that it "suggests repeated large
allocations or many mapped files" is refuted. The only real signal is the
17 GB resident figure.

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

### No session MCP client was killed

Claude Code logs each MCP server's lifecycle in
`~/Library/Caches/claude-cli-nodejs/<cwd>/mcp-logs-autobahn-client/*.jsonl`.
Between 16:30Z and 17:30Z, every autobahn-client server in those logs ended in
one of three ways: "STDIO connection closed (cleanly)" when a job's worker
exited; "Sending SIGINT … exited cleanly" at 17:14:26Z, when one lead session
reconnected its servers; or "exited cleanly" at 17:32:00Z, the reboot. None
ended with an error or a signal. Codex was not used that day: its
`logs_2.sqlite` ends on 2026-12-07. The owner's interactive pi sessions start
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

### The MCP client's paths do not grow under load

Each path was measured on a release build of 9ac41e4 (version 0.1.25, the
installed version):

- Tool calls, with the background loops running. `scripts/mcp-rss.py` drove
  the stdio server for 600 s. It used a copy of the state directory's 1,148
  finished jobs (`supervisors/` only), an empty config and an unreachable
  server. Each round called a `job_status` listing (a 122 KB reply),
  `job_status` for one job with `detail: full`, `wait_job` with a 1 s
  timeout, and `list_workers`. Result: 48,452 calls. RSS was 14,400 KB at
  start, rose to 19,136 KB at 50 s and 19,856 KB at 291 s, and was still
  19,856 KB at 596 s. `footprint` at the end gave a phys_footprint of
  9,281 KB with a peak of 9,585 KB. A 60 s run gave the same shape (14,048
  to 18,944 KB, peak footprint 9,185 KB). These are single runs.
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

The client's file reads were checked by reading the code. Every read of a
file that can grow is bounded:

- `take(limit)` or a tail seek: `read_regular_limited` and `tail_regular` in
  `dispatch.rs`, `shared_state.rs` (`MAX_RECORD_BYTES`), and the progress
  probe (`RESULT_READ_BYTES`).
- A per-line cap: `feed_lines` (`MAX_USAGE_LINE`).
- A size check: lead usage (`MAX_LEAD_TRANSCRIPT_BYTES`).

The whole-file reads are of small files the client writes itself (state,
spec, pending release and attempt, notices `.seen`, checkpoint records). On
the Mac the largest of those directories was `notices/`, at 284 KB.

## Ruled out

- **A session MCP client of 0.1.25.** The Claude Code logs show every one of
  them ending cleanly, and none at 09:00. Its tool-call paths and background
  loops hold steady at about 20 MB RSS (see above). Reopen if an RSS series
  shows a session client above 100 MB.
- **A job supervisor of 0.1.25.** Every supervisor alive at 09:00 ran until
  the reboot's SIGTERM. Reopen on the same condition, for a `run-job`
  process.
- **The hourly gc sweep, the lead-usage reader and `notices --hook`.**
  Their peak footprints were 4-10 MB on the largest real inputs. Reopen if
  one of them is seen to grow.
- **"Repeated large allocations or many mapped files."** The inference rested
  on the 400+ GiB figure, which is every process's virtual size on this Mac.

## Not established

- Which process was killed. Most likely candidates: a test-built
  autobahn-client from one of the job or scratch target directories, or a
  process that was not autobahn-client. No surviving log names it. Activity
  Monitor shows process names, not paths, and a debug build has the same name
  as the installed one.
- Why the machine was short of memory. Several workers were running test
  suites and stress loops in parallel, at load averages of 150-250.

## Left to do

Nothing in the client. If the growth is seen again, record before killing
the process:

- `ps -o pid,ppid,rss,etime,command -p <pid>`, for the path and arguments;
- `footprint -p <pid>`;
- `vmmap -summary <pid>` or `heap <pid>`.

`scripts/mcp-rss.py` reproduces the session-client load against a build, as
described above.
