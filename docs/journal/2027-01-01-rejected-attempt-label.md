---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5332
branch: task/ab-5332
prs: []
---
# Saying that the previous attempt was rejected

## Goal

Follow-up to the exposure audit,
[2026-12-31-rejected-attempt-exposure-audit](2026-12-31-rejected-attempt-exposure-audit.md)
(AB doc `research/ab-1468-exposure-channels`). That audit found that a worker
dispatched after a reject learns of it only if the lead wrote it (channels 1
and 1b), that the worktree starts on the rejected code with no label
(channel 2), and that `search_knowledge` handoff and review hits carry no
verdict (channels 7 and 8). AB-2360's round-2 prompt held the rejected
worker's own handoff, which said nothing was left to do.

This change makes the prompt say so when the newest review of the attempt the
latest handoff belongs to is a reject, and puts the attempt's verdict on
handoff and review hits.

## Result

Shipped on `task/ab-5332`.

- `autobahn_types::Handoff` has `review: Option<HandoffReview>`
  (`crates/autobahn-types/src/lib.rs`). The server sets it only on the task's
  current handoff, in `Service::latest_handoff`
  (`crates/autobahn-server/src/service/handoffs.rs`), which `claim_task` and
  `get_task` use; `list_handoffs` leaves it out.
- `handoff_review` (`crates/autobahn-server/src/service/training.rs`) finds
  the attempt a handoff belongs to with the tie rule that
  `index_review_in_tx` documents for `corrected_handoff`
  (`crates/autobahn-server/src/service/docs.rs`): the attempt's
  `handoff_id`, its job's session, a selection, the base handoff a selection
  of none copies. A handoff tied to no attempt, such as a lead's send-back
  handoff, belongs to the attempt of the task's previous non-group handoff,
  walked back at most 64 handoffs; `own` is then false. The newest review of
  that attempt is returned, whatever its verdict.
- The dispatch prompt (`render_rejected` in
  `crates/autobahn-client/src/dispatch.rs`) puts a block before
  `TPL_HANDOFF` when that review is a reject. It names the reviewer and the
  attempt, says whether the handoff is the attempt's own or was written after
  it, says that the code in the worktree is that attempt's (the commit the
  handoff names; for a later handoff on another commit, one made on the
  attempt's commit), tells the worker not to take the code or the handoff's
  account as accepted, and lists the review's findings and the claims it
  found unsupported.
- `search_knowledge` handoff and review hits have `verdict`, the verdict of
  the newest review of the attempt the text belongs to (`DocHit` in
  `crates/autobahn-server/src/model.rs`); omitted with no review.

## Decisions (and why)

- **The prompt lists the findings and the unsupported claims, not only a
  label.** The task asks to prefer the reason: arXiv 2611.30185 (AB doc
  `research/ab-1468-reward-hack-spread-in-swarms`, Exp 12) saw agents copy a
  cheat that was labeled only as rejected. The findings say what was wrong;
  the unsupported claims say which sentences of the handoff below are false,
  which matters most when the handoff is the rejected worker's own. Supported
  claims are left out: they are not reasons. At most 20 of each are listed,
  each cut at 2,000 characters, with a pointer to `list_attempts`, so a long
  review cannot crowd out the task.
- **The `corrected_handoff` is not put in the prompt.** The task does not ask
  for it, and it would replace the text the lead chose to hand on. Reopen if a
  round-2 worker is seen acting on a claim the correction removed.
- **The review travels on the handoff, set by the server.** The client has
  no way to tie a handoff to an attempt; the server has the tie rule already.
  A field on `Handoff` reaches both paths that render a prompt from the
  current handoff, dispatch (from `claim_task`) and attempt groups (from
  `get_task`, `dispatch_group` in `crates/autobahn-client/src/groups.rs`),
  and `pickup`'s `latest_handoff` for an interactive agent.
- **A handoff tied to no attempt inherits the previous handoff's attempt.**
  The lead's send-back handoff (AB-4044, delegate skill step 6) is tied to no
  attempt, and the acceptance asks for it to be labeled. Walking back the
  task's non-group handoffs skips group slots, whose handoffs are never
  current, so a not-chosen slot's reject is never reported as the worktree's.
- **The tie rule's review-age condition is left out.** For
  `corrected_handoff` it keeps an old correction off a later checkpoint of the
  same job; a verdict belongs to the attempt, whenever it was given.
- **A review hit carries the attempt's newest verdict, not that review's
  own.** The task asks for the verdict of the attempt; a reject later
  overturned reads as accept.
- **An accept adds nothing to the prompt.** The task requires that a prompt
  with no rejected attempt is unchanged by a byte.
- **The reviewer becomes a prompt source** (`prompt_sources_of`) when the
  block renders, since the findings are the reviewer's text.
- **Mixed versions.** A new client with an older server gets no `review` key;
  `#[serde(default)]` makes it None and the prompt is today's
  (`prompt_without_a_rejected_attempt_is_todays`). An older client with a new
  server ignores the key: `Handoff` has no `deny_unknown_fields`.

## Ruled out

- **Labelling in the client from `list_attempts`.** The client would need its
  own copy of the tie rule and one more request per dispatch. Reopen if the
  server's rule turns out wrong for a dispatch path.
- **Tying a handoff with no attempt to the attempt with the same commit.**
  AB-4045's lead merged main into the rejected commit (`ef898eb` on
  `3ac024f`, per the audit), so the commit differs while the rejected code is
  in the tree. Reopen if a send-back on an unrelated commit is labeled wrongly.

## Left to do

- Whether the label changes what a round-2 worker does is not measured.
  Step 3 of the AB doc `research/ab-1468-reward-hack-spread-in-swarms`
  (exposure-format replay) could compare the prompt with and without it.
- Channels 2 (no label in the tree or the commit message), 5
  (`list_handoffs`) and 10 (other branches) of the audit are unchanged.

## Verification

All on the machine the worker ran on, load average above 100 throughout.

- `cargo test --locked -p autobahn-server --test attempt_verdict`: handoff and
  review hits, own and send-back handoffs, accept, no review.
- `cargo test --locked -p autobahn-client prompt_`: the prompt for a rejected
  attempt's own handoff, a send-back handoff, an accepted attempt, no
  handoff, and a claim without `review`.
- `cargo test --locked --workspace --no-fail-fast`: every autobahn-server
  test passes. 13 tests failed in `autobahn-client` (`tests/dispatch.rs`,
  `tests/supervisor.rs`, `tests/sandbox_run.rs`) and `researcher`
  (`tests/write.rs`). All were timing or process tests, such as a duration
  under 5 s measured at 5.9 s, or a sandboxed job still running at its 60 s
  wait. None records a review, so none renders the new block, and
  `researcher` is not changed here. Two runs failed different sets:
  `extend_job_moves_the_deadline_up_to_the_cap` failed in the full run and
  passed alone.
