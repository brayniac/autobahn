---
status: shipped
opened: 2026-12-13
updated: 2026-12-13
task: AB-190
branch: task/ab-190
prs: []
commits: [c08857e]
---
# The lead-usage ownership search reads the whole transcript, follows subagent callers, and the timer moves

## Goal

Three follow-ups deferred from the review of AB-179 ([the lead-usage default
follows the session making the call](2026-12-12-lead-usage-default-session.md),
4abeab0), all in the `record_lead_usage` ownership search in
`crates/autobahn-client`:

1. The search read only each candidate transcript's last 256 KiB. The line
   holding the call's `tool_use` block can be pushed out of that window by
   the tool results written after the call, and the call then recorded the
   default session, which is the bug AB-179 fixed.
2. The MCP handler's timer wiring (`follow` in place of `set`) had no test
   that could see it: replacing `follow` with `set` left the suite green.
3. A call a Claude Code subagent made holds its `tool_use` in
   `<session>/subagents/agent-*.jsonl`, which the search did not read.

Prior work: [2026-12-11-review-usage.md](2026-12-11-review-usage.md) (the
subagent transcripts and per-(session, agent) marks),
[2026-12-10-lead-usage.md](2026-12-10-lead-usage.md) (what the tool sends).

## What changed

- `crates/autobahn-client/src/lead_usage.rs`: `TAIL_BYTES` became
  `OWNER_TAIL` (256 KiB) with a new `OWNER_SCAN_MAX` (64 MiB).
  `holds_tool_use` reads the file's end in windows that grow fourfold each
  time (`window = (window * 4).min(OWNER_SCAN_MAX)`), up to 64 MiB or the
  start of the file, and searches only complete lines (`buf_holds_tool_use`),
  so a line a window cut is left to the next window. A transcript shorter
  than the tail is read as before, in one window.
- `transcripts_holding_tool_use` reports a session once: its own transcript
  when that holds the call, else the first subagent transcript under it that
  does, labelled with the parent session's id.
- `crates/autobahn-client/src/mcp.rs`: no production change for the timer;
  the handler already called `LeadCadence::follow` after the review. The
  test added here is what keeps it that way.

Tests, each checked to fail under the mutation it names:

| Test | Mutation that turns it red |
| --- | --- |
| `a_call_more_than_a_tail_back_is_still_found` (`tests/lead_usage.rs`: 400 KiB of sibling tool results after `toolu_many`, and one 1 MiB line after `toolu_big`) | reading only `OWNER_TAIL` bytes: `while buf.len() < OWNER_TAIL.min(len)` |
| `a_call_held_by_a_subagent_switches_to_its_parent_session` (the call's `tool_use` in `lead-2/subagents/agent-a.jsonl`) | removing the `subagent_transcripts` loop in `transcripts_holding_tool_use` |
| `mcp::tests::a_call_that_switches_moves_the_timer_off_the_default` | `follow(asked, &session, &project)` → `set(&session, &project)` in `start_lead_cadence` |

The third test drives the handler in-process (`Mcp::record_lead_usage` with
a `RequestMetaObject` carrying `claudecode/toolUseId`) against a real
`autobahn_server` on a random port, and asserts on the server-side cadence
state: after the switching call, `lead_cadence.project("lead-1", 1)` is
`None` and `project("lead-2", 2)` is `Some("WEB")`. With `set` it is
`Some("WEB")` for the default, i.e. two timers recording one project. It
sets `CLAUDE_CONFIG_DIR` and `CLAUDE_CODE_SESSION_ID` for the duration and
removes them after; no other test in the crate reads either variable.

`cargo test --locked -p autobahn-client`: 229 lib tests pass (one added),
`--test lead_usage` 13 pass (three added).

- Docs: CHANGELOG under Unreleased/Fixed; `docs/design.md`'s lead-usage
  section now describes the growing window and the subagent transcripts.

## Decisions

- **A growing window, not a larger fixed tail.** The window starts where
  the old search stopped reading (256 KiB), so the common case is unchanged
  and no constant pretends to bound a transcript's size. Reading to the
  start of the file is the only way to be sure, and the search only runs
  when a call is being attributed, not per message.
- **A subagent's call is attributed to the parent session, not to the agent
  transcript.** The server stores lead usage per session, and
  `record_lead_usage` for a session already reads that session's whole
  `subagents/` directory, so the parent is the session whose recording
  covers the subagent's usage. Naming the agent file as a session would
  have created a second recording for a fraction of the same usage.
- **One transcript per session is reported.** A session whose own transcript
  and subagent transcript both hold the id is reported once, under its own
  transcript, so the "several transcripts hold this call" case stays about
  distinct sessions.

## Ruled out

- **Search subagent transcripts as independent sessions.** Reopen if the
  server ever stores lead usage per (session, agent) for this path; the
  per-(session, agent) marks of AB-181 are for review usage, not lead usage.
- **Read the whole file always.** Rejected only on cost, not correctness:
  it would read every candidate transcript's full size, where the growing
  window usually reads one window.

## Left to do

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

The three mutations in the table above; each was applied and reverted.