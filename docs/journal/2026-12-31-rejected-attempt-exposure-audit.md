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

The table is in the AB doc `research/ab-1468-exposure-channels`. The task
channels were checked on AB-4044 (rejected attempt `01a2c33d`, next attempt
`01a2c3d9`) and AB-2360; the rest were read in the code. In short:

- The prompt carries the task body and then the latest handoff, verbatim
  (`TPL_BODY` and `TPL_HANDOFF`, `crates/autobahn-client/src/dispatch.rs`).
  The template never says that an attempt was rejected. The worker is told
  only if the lead wrote a send-back handoff (delegate skill step 6, as on
  AB-4044) or put the findings in the task body. On AB-2360 the lead did the
  second: the handoff in the prompt was the rejected worker's own, with no
  label. The review's `corrected_handoff` never reaches the prompt.
- The round-2 worktree starts on the commit the latest handoff names
  (`dispatch.rs:2654-2667`), with no label. That is the rejected commit
  (AB-4044, `62f335e`) or a lead's commit on top of it (AB-4045: `ef898eb`
  merges main into the rejected `3ac024f`).
- `search_knowledge` handoff and review hits carry no verdict
  (`crates/autobahn-server/src/model.rs:615-660`); `list_attempts` does.
- `list_handoffs`, `list_attempts` and other `task/*` branches are reachable
  from a job worktree.
- Memory delivery is off (`docs/memory.md` line 3).

## Decisions (and why)

- Two real tasks. AB-4044 has the full sequence (reject, send-back handoff,
  round 2 on the same commit, accept). AB-2360 has the other path: findings
  in the task body and no send-back handoff.
- No code or prompt change: the task forbids it. Labeling ideas are listed
  under "Next" in the AB doc for a later task.

## Ruled out

- Reading the round-2 prompt back from the stored attempt: no MCP tool returns
  it; the doc infers it from `render_prompt_with_memories` and the handoff
  timestamps. Reopen if a tool to read an attempt's prompt is added.

## Left to do

Nothing here. Labeling ideas are under "Next" in the AB doc, not filed.

## Verification

`list_attempts`, `list_handoffs` and `get_task` for AB-4044 and AB-2360 on
2026-12-31 match the timelines in the doc; the file and line citations were
read at `54b162ae`. No stored prompt was read back.
