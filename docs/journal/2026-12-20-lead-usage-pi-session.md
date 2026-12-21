---
status: shipped
opened: 2026-12-20
updated: 2026-12-21
task: AB-2226
branch: task/ab-2226
prs: [254]
commits: [f00f0f24, 067bafb8, 8d4d9073, 7555e6e5, dccf3db1]
---
# record_lead_usage works for a lead session under pi

Corrected 2026-12-21 by
[2026-12-21-lead-usage-pi-session-id.md](2026-12-21-lead-usage-pi-session-id.md)
(AB-2241), before any release: this work took pi's `PI_SESSION_ID` and
`PI_SESSION_FILE` to be set in the environment of an MCP server, and a custom
session directory to have a subdirectory per working directory. Neither is
so in pi 1.5.0. The passages below marked AB-2241 are corrected.

## Goal

`record_lead_usage` (autobahn-client) only understood a Claude Code lead.
Under pi it failed twice over (AB-2226): the resolver looked only for
Claude Code's `<profile>/projects/*/<session id>.jsonl`, while pi writes
`<agent dir>/sessions/<cwd slug>/<time>_<session id>.jsonl`; and the line
reader counted only Claude's `type:"assistant"` lines with
`input_tokens`/`output_tokens`/`cache_read_input_tokens`, while pi writes
`"type":"message"` lines with `message.role` `assistant` and usage named
`input`/`output`/`cacheRead`/`cacheWrite`/`cost.total`. A pi lead's calls
recorded nothing, or errored on the missing transcript.

Prior work: [2026-12-10-lead-usage.md](2026-12-10-lead-usage.md) (windows,
marks, the 30-minute timer),
[2026-12-12-lead-usage-default-session.md](2026-12-12-lead-usage-default-session.md)
(the default session), [2026-12-13-lead-usage-ownership-search.md](2026-12-13-lead-usage-ownership-search.md)
(the ownership search). The per-harness usage extractor
(`autobahn_types::usage::extract`, `PI_SESSION`) already existed for worker
attempt transcripts.

## What changed

- `crates/autobahn-types/src/lead.rs` (f00f0f24): `LeadWindows` gains a
  private `Kind` (`Claude`/`Sidechain`/`Pi`) replacing the `sidechain`
  flag, and a `LeadWindows::pi(after)` constructor. A pi line's per-line
  usage comes from `usage::extract(Some(PI_SESSION), line)`, so no field
  mapping is duplicated; the mark, day split, model split and
  `message.id` dedup are unchanged, because pi writes its `timestamp` at
  the top level like Claude. A pi window's `cost_usd` sums pi's reported
  `cost.total` instead of the list-price table (pi model ids are not in
  it); a pi transcript reporting no cost leaves `cost_usd` `None`.
- `crates/autobahn-client/src/lead_usage.rs` (067bafb8):
  - `PiSessions`: the directory from `PI_CODING_AGENT_SESSION_DIR`, else
    `PI_CODING_AGENT_DIR/sessions`, else `~/.pi/agent/sessions`. It also
    held a `PI_SESSION_FILE` hint, removed by AB-2241. `from_env` answers
    `None` only when none of these and no `HOME` is set, so a Claude Code
    process whose session has no Claude transcript does look for a pi one.
  - `find_pi_session_transcript`: `<dir>/*/*_<id>.jsonl`, and since AB-2241
    also `<dir>/*_<id>.jsonl` when `<dir>` is
    `PI_CODING_AGENT_SESSION_DIR`, dropping a candidate whose first line
    (`{"type":"session","version":3,"id":...}`) names another id. Zero
    or several matches error, as for Claude.
  - `find_session_transcript_any(profile, id, pi)`: Claude layout first,
    pi second, and says which it found; several Claude transcripts stay
    an error and are not masked by a pi hit; a miss in both names both
    places.
  - `read_pi_windows`, and `record_one`/`record_stream` carry the layout
    from the resolver to the reader. The server call, marks, retry and
    background timer are untouched.
  - `record_lead_usage{,_default}` now read `PiSessions::from_env()`;
    `record_lead_usage_at`/`record_lead_usage_default_at` take them as an
    argument, so tests inject a layout without touching this process's
    environment.
- `crates/autobahn-client/src/mcp.rs` (067bafb8): the handler's default
  session is `CLAUDE_CODE_SESSION_ID`. It fell back to `PI_SESSION_ID`
  until AB-2241; under pi `session_id` must now be passed. The tool
  description names the pi places and the reported cost.
- Tests: unit tests in `lead_usage.rs` (resolver, header
  check, env precedence, fixture read and mark, layout precedence);
  `lead.rs` unit tests (day/model split, dedup, missing cost, the two
  readers on the two layouts); `tests/lead_usage.rs`: e2e record of a pi
  session with no Claude profile, second call sends nothing, third only
  the appended message. The tests that set `PI_SESSION_ID` or
  `PI_SESSION_FILE` on the client were replaced by AB-2241.
- Docs: CHANGELOG (Unreleased/Fixed); `docs/design.md`
  "Lead-session usage" names the pi file, line shape and reported cost.

## Decisions

- Route pi lines through the existing `usage::extract(PI_SESSION)` rather
  than teaching the Claude line shape more names. The extractor already
  serves worker attempt transcripts of pi sessions; the two readers now
  share it (`LeadWindows::feed` in `lead.rs`).
- `cost_usd` for a pi window is pi's own `cost.total` sum. pi model ids
  are arbitrary strings from provider configs; the list-price table would
  leave every pi window costless. The column already mixes a notional
  list-price figure with a reported one nowhere else, so the note in the
  tool description says "the cost pi reports".
- Refuted by AB-2241: a `PI_SESSION_FILE` hint, trusted when its file name
  held the session id asked for, on the reasoning that the variable describes
  the session the client was started with. pi sets it only for commands of
  its shell tool, so on a client it was inherited from another session.
- The session-header check exists because a `<time>_<id>.jsonl` name is
  pi's only link between a file and a session id; the header is what pi
  writes at creation. A header that cannot be parsed does not reject the
  file: pi wrote the first line, and rejecting on a short read would
  break the common case.
- No server or schema change: pi windows are ordinary `lead_usage` rows;
  only the `model` string and a non-null reported `cost_usd` differ.

## Ruled out

- Resolve only from `PI_SESSION_FILE`. pi does not set it for an MCP server
  (AB-2241). Reopen if pi sets it there.
- Count pi's `reasoning` tokens somewhere new. They are inside
  `output`'s budget for pi's own cost; nothing records them today.
  Reopen if the server grows a reasoning column.
- Search pi transcripts in the ownership search
  (`transcripts_holding_tool_use`). pi sends no `claudecode/toolUseId`,
  so the default path never reaches it for a pi call. Reopen if pi gains
  a call id in `_meta`.

## Left to do

- Two files with the same session id under the directory searched are an
  error that lists both paths; the call has no way to pick one (AB-2241
  removed the `PI_SESSION_FILE` hint).
- `subagent_transcripts` knows only Claude's
  `<session>/subagents/agent-*.jsonl`. pi writes no such files today; if
  it does, `record_one` needs a pi subagent layout and a per-layout
  reader there.
- The ownership search still reads only the Claude layout (above).

## How to verify

```sh
cargo test -p autobahn-types
cargo test -p autobahn-client
cargo clippy --locked --workspace --all-targets -- -D warnings
```

Mutations each turning a test red (checked 2026-12-20): routing pi lines
through the Claude extractor (`lead.rs`, pi unit tests); dropping the
session-header check (`finds_a_pi_session_transcript_by_session_id`);
reading a pi file with the Claude reader in `record_from_mark`
(`a_pi_lead_session_is_recorded_and_never_counted_twice`). Two more covered
the hint and the `PI_SESSION_ID` fallback, which AB-2241 removed with their
tests.
