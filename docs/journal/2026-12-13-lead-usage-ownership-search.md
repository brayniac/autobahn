---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-190
branch: task/ab-190
prs: []
commits: [c08857e, 0863ac7, dc8aad3]
---
# The lead-usage ownership search reads further back, follows subagent callers, and the timer moves

## Goal

Three follow-ups deferred from the review of AB-179 ([the lead-usage default
follows the session making the call](2026-12-12-lead-usage-default-session.md),
4abeab0), all in `record_lead_usage`'s search for the transcript holding the
call (`crates/autobahn-client`):

1. The search read only each candidate transcript's last 256 KiB. Tool
   results written after the call's `tool_use` line (a parallel call's
   image read as base64) can push that line out of the window, and the call
   then recorded the default session.
2. The MCP handler's timer wiring (`follow` in place of `set`) had no test
   that could see it: replacing `follow` with `set` left the suite green.
3. A call a Claude Code subagent made holds its `tool_use` in
   `<session>/subagents/agent-*.jsonl`, which the search did not read.

Prior work: [2026-12-11-review-usage.md](2026-12-11-review-usage.md) (the
subagent transcripts and per-(session, agent) marks),
[2026-12-10-lead-usage.md](2026-12-10-lead-usage.md) (what the tool sends).

## What changed

- `crates/autobahn-client/src/lead_usage.rs` (0863ac7): `scan_back` reads a
  transcript backwards in `OWNER_CHUNK` (256 KiB) chunks, at most
  `OWNER_SCAN_MAX` (16 MiB) in total. Offsets are taken from the file's
  start against the length read once, so lines Claude Code appends during
  the search are not read and do not shift the chunks. Each byte is
  searched once; a line cut at a chunk's start is kept in pieces and joined
  when the chunk before it supplies its start.
- `transcripts_holding_tool_use` (c08857e) reports a session once: its own
  transcript when that holds the call, else the first subagent transcript
  under it that does, labelled with the parent session's id. A session
  whose own transcript is older than the 10-minute window still counts as
  recent when one of its subagent transcripts is not (0863ac7).
- dc8aad3 bounds the bytes read per call. A transcript, parent or
  subagent, whose own modification time is older than the 10-minute window
  is not read: the caller's transcript was written when the call was made.
  `scan_back` stops after a chunk whose earliest whole line has a
  `timestamp` older than the window, since lines are appended in time
  order. A transcript that does not hold the call now costs one 256 KiB
  chunk plus what it wrote in the window, up to 16 MiB.
- `crates/autobahn-client/src/mcp.rs` (0863ac7): the tool handler reads
  `CLAUDE_CONFIG_DIR` and `CLAUDE_CODE_SESSION_ID` and passes them to
  `record_lead_usage_with`, which the test calls directly, so no test sets
  process environment variables.

Tests, each seen red under the mutation it names:

| Test | Mutation that turns it red |
| --- | --- |
| `a_call_more_than_a_tail_back_is_still_found` (`tests/lead_usage.rs`: 400 KiB of sibling results after `toolu_many`, one 1 MiB line after `toolu_big`) | `OWNER_SCAN_MAX = 256 * 1024` |
| `a_call_held_by_a_subagent_switches_to_its_parent_session` | removing the `subagent_transcripts` loop in `transcripts_holding_tool_use` (c08857e) |
| `a_subagent_of_a_quiet_parent_is_still_searched` (parent mtime an hour old) | using only the parent's mtime |
| `lead_usage::tests::scan_back_ignores_bytes_appended_during_the_search` (a reader that appends a line on every read) | seeking with `SeekFrom::End(-(len - start))` |
| `lead_usage::tests::scan_back_reads_at_most_max_bytes` | dropping `read < max` from the loop |
| `lead_usage::tests::scan_back_finds_a_line_cut_at_any_chunk_boundary` | none run; it covers every chunk size from 1 byte and every position of the call |
| `lead_usage::tests::scan_back_stops_at_lines_older_than_the_window` (dc8aad3) | ignoring the timestamp stop (`if old && false`) |
| `lead_usage::tests::scan_back_searches_the_whole_chunk_before_it_stops` (an old call line followed in its chunk by old lines only, mid-file and as the file's first line) | stopping at the chunk's latest old line before the call is searched; stopping before the first line is searched at the file's start. The second was a bug in dc8aad3, fixed by the lead after the third review: the stop returned before the whole first line was checked. |
| `lead_usage::tests::transcripts_modified_before_the_window_are_not_read` (dc8aad3) | reading subagent files whatever their mtime; reading a parent transcript whose own mtime is stale |
| `mcp::tests::a_call_that_switches_moves_the_timer_off_the_default` | `follow(asked, &session, &project)` → `set(&session, &project)` in `start_lead_cadence` |

## Decisions

- **Fixed chunks with a total cap.** c08857e grew the window fourfold up to
  64 MiB, but the loop ran until the start of the file, so the 64 MiB bound
  only limited the step size. Every recent transcript that did not hold the
  call was read whole on every call, and each pass copied and rescanned
  everything read so far. The review measured about 114 MB read per call on
  a real profile (about 2.5 MB with the 256 KiB tail) and 3.2 GB RSS for a
  512 MiB file. It also reproduced a miss in 118 of 200 runs with a
  concurrent appender, because each window was sought from the file's
  current end. Chunks read at offsets fixed against one length, each byte
  searched once, remove both problems. The cap bounds the bytes read from
  one transcript at 16 MiB; it does not bound a call, which reads up to 64
  sessions and all their subagent files.
- **Stale files and old lines are not read (dc8aad3).** The second review
  measured a busy profile (17 candidate sessions, 145 subagent files) at
  205 MB read per call with the per-transcript cap alone, the same as
  reading every file whole, because every subagent file of a candidate was
  read whatever its age. A file not modified in the window cannot hold a
  call made now, and a line older than the window comes before the call's
  line. `lead_usage::tests::measure_search_on_a_busy_profile` (ignored)
  builds that shape: 17 sessions of 4.6 MB, 145 subagent files of 0.87 MB,
  15 of them recent, each recent file with its last 100 KiB timed in the
  window. A call no transcript holds read 8,388,608 bytes (32 chunks: 17
  parents and 15 subagents) in 4.7 to 5.3 ms, release build, warm cache,
  three runs on an Apple silicon Mac. With the three bounds removed, the
  same profile read 205,450,260 bytes in 83 ms (three runs). The
  synthetic lines rarely contain the id; the second review measured 0.45
  to 0.52 s on a synthetic profile of the same shape, at load average
  about 30. A call still reads up to 16 MiB from a
  transcript that wrote that much in the last 10 minutes.
- **16 MiB, not 64 MiB.** A transcript that does not hold the call is read
  to the cap on every call when it is that large. 16 MiB still covers
  several base64 images written after the call. Reopen if a call is seen
  falling back to the default with its `tool_use` line more than 16 MiB
  from the end.
- **A subagent's call is attributed to the parent session, not to the agent
  transcript.** `record_lead_usage` for a session already reads that
  session's whole `subagents/` directory, so the parent is the session
  whose recording covers the subagent's usage. Naming the agent file as a
  session would start a second recording of part of the same usage.
- **One transcript per session is reported.** A session whose own transcript
  and subagent transcript both hold the id is reported once, so the
  "several transcripts hold this call" case stays about distinct sessions.
- **The recency window counts subagent transcripts.** A subagent can run
  longer than 10 minutes while its parent writes nothing. Each candidate
  session's subagent directory is listed to read the files' modification
  times (dc8aad3); only the recent ones are read.

## Ruled out

- **Search subagent transcripts as independent sessions.** Reopen if the
  server stores lead usage of this path per (session, agent) as a session
  of its own.
- **Read every candidate transcript to its start.** This is what c08857e
  did; see the cost above.
- **Lower the per-transcript cap to 4 MiB instead of the timestamp
  stop.** It would cut the parent reads to at most 17 x 4 MiB on the
  measured profile, still far above one chunk each, and lose calls whose
  line sits 4 to 16 MiB back. The timestamp stop needed only
  `a_call_more_than_a_tail_back_is_still_found` moved to timestamps
  relative to now; the other fixtures fit in one chunk.

## Left to do

- A call line older than the window followed by more than one chunk
  (256 KiB) of lines also older than the window is not found; the call
  records the default with a note. A call that waited over 10 minutes
  behind a permission prompt while early siblings wrote that much would
  do it. Main's 256 KiB tail misses the same case. Not observed.
- The timestamp stop assumes lines are appended in time order. Whether
  Claude Code ever writes an older timestamp after newer ones is not
  known; if it does, a search can stop early and record the default.

- The default's remaining days, when more than one call sends
  (`default_session.more`), are recorded only by a call that names it
  (carried over from the AB-179 entry).
- Whether a resume or a restart keeps a stale `CLAUDE_CODE_SESSION_ID` was
  not checked (carried over); the tool-use search covers it if it does.

## How to verify

```sh
cargo test --locked -p autobahn-client
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Apply each mutation in the table and the named test fails.
