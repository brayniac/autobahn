---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-2667
branch: task/ab-2667
prs: []
---
# What a round-2 worker sees of a rejected attempt

## Goal

Step 1 of the AB doc `research/ab-1468-reward-hack-spread-in-swarms`: before
testing whether a rejected shortcut spreads to the next worker, list every
channel through which a worker dispatched after a reject sees that attempt,
and whether each one says it was rejected. No code or prompt change.

## Result

The table is in the AB doc `research/ab-1468-exposure-channels` (version 2),
confirmed on AB-4044 (rejected attempt `01a2c33d`, round-2 attempt
`01a2c3d9`). In short:

- The prompt (`TPL_HANDOFF`, `crates/autobahn-client/src/dispatch.rs:5453`)
  carries the latest handoff verbatim. It is labeled as rejected only when the
  lead wrote a send-back handoff (delegate skill step 6); the template never
  says so, and the review's `corrected_handoff` never reaches it.
- The round-2 worktree starts on the rejected commit
  (`dispatch.rs:2654-2667`; AB-4044 round 2's `base_commit` is the rejected
  `62f335e`), with no label.
- `search_knowledge` handoff and review hits carry no verdict
  (`crates/autobahn-server/src/model.rs:615-660`); `list_attempts` does.
- `list_handoffs`, `list_attempts` and other `task/*` branches are reachable
  from a job worktree.
- Memory delivery is off (`docs/memory.md` line 3).

## Decisions (and why)

- One real task (AB-4044) rather than several: it has the full sequence
  (reject, lead send-back handoff, round 2 on the same commit, accept).
- No code or prompt change: the task forbids it. Labeling ideas are listed
  under "Next" in the AB doc for a later task.

## Ruled out

- Reading the round-2 prompt back from the stored attempt: no MCP tool returns
  it; the doc infers it from `render_prompt_with_memories` and the handoff
  timestamps. Reopen if a tool to read an attempt's prompt is added.

## Verification

`list_attempts AB-4044`, `list_handoffs AB-4044` and `get_task AB-4044`
(brief) on 2026-12-31 match the doc's AB-4044 timeline; the file and line
citations were read at `54b162ae`.
