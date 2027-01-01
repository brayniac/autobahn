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

This change makes the prompt say so when the newest trusted review of the
attempt the latest handoff belongs to is a reject, and puts the attempt's
verdict on handoff and review hits.

## Result

Shipped on `task/ab-5332`. A review of pull request #377 found the defects
under "Review findings"; the text here describes the code after their fixes.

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
  of none copies. Otherwise it walks back through the task's non-group
  handoffs, reading at most 64, and `own` is then false. It returns the newest
  trusted review of that attempt, whatever its verdict.
- A review counts only when the actor that recorded it is trusted and has
  `can_accept` on (`TRUSTED_REVIEW`, the same file), for the handoff's
  `review` and for both kinds of hit.
- The `review` has at most 20 findings and 20 unsupported claims, each text
  cut at 2,000 characters, with the number left out (`bounded_review`).
  Supported claims are left out.
- The dispatch prompt (`render_rejected` in
  `crates/autobahn-client/src/dispatch.rs`) puts a block of at most 16 KiB
  before `TPL_HANDOFF` when that review is a reject. It names the reviewer and
  the attempt, says whether the handoff is the attempt's own or was written
  after it, says what is known about the worktree's code (below), tells the
  worker not to take the code or a handoff's account of it as accepted, and
  lists the review's findings and the claims it found unsupported.
- `search_knowledge` review hits, and handoff hits whose handoff is an
  attempt's own, have `verdict`, that of the newest trusted review of the
  attempt (`DocHit` in `crates/autobahn-server/src/model.rs`); omitted with no
  such review.

## Decisions (and why)

- **Only a trusted actor that can accept decides the verdict.** The
  `review`'s text goes into the next worker's prompt, and its verdict says
  whether work was accepted. `docs/design.md` already has this rule for the
  merge hook ("Integrator"), because an actor with no role may record a review
  while held. Other reviews are passed over, so the newest trusted one stands.
  No shared code for the rule existed (`review_at_head` is designed, not
  built), so the SQL condition is one constant that `review_at_head` can use.
- **A role needs nothing of its own.** Setting a role writes its `intake` and
  `can_accept` into the actor's columns (`docs/design.md`, "Roles and job
  tokens"), so the same condition reads a role actor right: a `lead` is
  trusted and can accept, and its reviews count. Every other role is held and
  cannot accept, and `review_attempt` refuses it. A `reviewer` role's review is
  recorded by the lead, as the design says, and counts as the lead's.
- **The reviewer's settings are read now, not as they were at the review.**
  That is how `review_at_head` is designed, and the review row does not store
  them. A consequence: `record_attempt` turns `can_accept` off for an actor
  with no role, so a lead that dispatches with its own token as the worker's
  has its reviews passed over until `actor-accept` allows it again. Reopen if
  that setup is in use: the fix would be to store the settings on the review.
- **The prompt lists the findings and the unsupported claims, not only a
  label.** The task asks to prefer the reason: arXiv 2611.30185 (AB doc
  `research/ab-1468-reward-hack-spread-in-swarms`, Exp 12) saw agents copy a
  cheat that was labeled only as rejected. The findings say what was wrong;
  the unsupported claims say which sentences of the handoff below are false,
  which matters most when the handoff is the rejected worker's own. Supported
  claims are left out: they are not reasons.
- **The block is at most 16 KiB.** The caps per item alone allow about 120,000
  characters, more than `MAX_ARG_PROMPT` (96 KiB), the limit for a worker that
  takes its prompt as an argument. With the cap a review does not reach that
  limit by itself; a task whose prompt is within 16 KiB of it can still be
  brought over, and the dispatch is then refused as for any prompt that is too
  long. The cut is on a character boundary, and the block says that it was cut
  and that `list_attempts` has the rest. The findings come first, so the
  claims are cut before them.
- **The same item caps on the server and in the client.** `claim_task`,
  `get_task` and `pickup` return `review` too, so the server bounds it. The
  client keeps its caps for a server that does not. Both use `cut_review_text`
  (`crates/autobahn-types/src/lib.rs`), which leaves a text it already cut as
  it is.
- **The worktree's code is called the attempt's only when the handoff names
  the attempt's commit.** On another commit the work may have been built on,
  fixed or replaced, and the server has no repository to tell which, so the
  prompt says so, says that the findings may already be fixed, and gives the
  `git merge-base --is-ancestor` check. An attempt that recorded no commit is
  only said to have none. The server takes ids of 7 to 64 hex digits, so two
  ids are equal when one starts with the other (`same_commit`).
- **A failed or parked retry does not end the label.** An attempt outcome is
  `succeeded` or `failed` (`AttemptOutcome`); a timeout and a cancel are
  recorded as `failed`. Such an attempt is not waiting for a review, and the
  next worker still answers the reject before it. A parked experiment is
  recorded as `succeeded`, but its task goes to `blocked`, is dispatched again
  when the experiments finish, and is not reviewed in between
  (`release_after_finish`, `crates/autobahn-client/src/dispatch.rs`), so it is
  walked past too. It is known by its release: to `blocked`, with park lines
  in the handoff. Any other succeeded attempt with no trusted review ends the
  walk: that work is not judged yet.
- **A job's handoff waits for its attempt.** The client releases the task with
  the handoff and then uploads the attempt, so for some seconds, or longer if
  the upload is delayed, the handoff is tied to nothing. The handoff's
  session is the job's id (`is_job_id`), and the attempt's `job_id` is the
  same, so the walk stops there while no attempt of that job by that actor is
  recorded. If the attempt is never recorded, the label stays away until a
  later attempt is reviewed, and the prompt is as before this change. The same
  holds for a client so old that it records no `job_id` and no `handoff_id`.
- **A selection of none counts as its base handoff.** The walk goes on from
  before the base handoff, not from before the copy, so it does not reach the
  selection that was taken back. With no base handoff the code is the group's
  base from before any attempt of it, and the walk ends with no label.
- **A handoff hit has a verdict only when the handoff is an attempt's own.** A
  lead's later handoff, often on finished and merged work, is not the text the
  reviewer judged; calling it `reject` was wrong. The current handoff's
  `review` still says it, with `own` false.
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

## Review findings

Found in the review of pull request #377 and fixed on the branch:

- Any review decided the label and the hits' verdict, whoever recorded it.
- The prompt said the worktree's code was the attempt's for every handoff
  after it: also after a selection was taken back, for a handoff on an
  unrelated or a fixed commit, and for an attempt with no recorded commit.
- A lead's later handoff on finished work was a `reject` hit.
- A failed retry with no review removed the label.
- Nothing bounded the block as a whole. This entry said that a long review
  could not crowd out the task, which the caps per item did not ensure.
- Between a job's handoff and its attempt, the earlier attempt's reject was
  shown as about the new handoff.
- The server returned the whole review, supported claims included.

## Ruled out

- **Labelling in the client from `list_attempts`.** The client would need its
  own copy of the tie rule and one more request per dispatch. Reopen if the
  server's rule turns out wrong for a dispatch path.
- **Tying a handoff with no attempt to the attempt with the same commit.**
  AB-4045's lead merged main into the rejected commit (`ef898eb` on
  `3ac024f`, per the audit), so the commit differs while the rejected code is
  in the tree. The reopen condition set here first, a send-back on an
  unrelated commit labeled wrongly, was met in review: the prompt called such
  code the attempt's. The tie stays and the sentence changed. Reopen if a
  worker is seen misled by the label on replaced work.
- **Comparing the commits on the server or checking ancestry in the client.**
  The server has no repository. The client has one, but a rebase or a squash
  merge keeps the code and drops the ancestry, so the answer would not settle
  it; the worker gets the command and the handoff to read. Reopen if workers
  are seen skipping the check.

## Left to do

- Whether the label changes what a round-2 worker does is not measured.
  Step 3 of the AB doc `research/ab-1468-reward-hack-spread-in-swarms`
  (exposure-format replay) could compare the prompt with and without it.
- Channels 2 (no label in the tree or the commit message), 5
  (`list_handoffs`) and 10 (other branches) of the audit are unchanged.

## Verification

After the fixes for the review of pull request #377:

- `cargo test --locked -p autobahn-server --test attempt_verdict`: 11 tests.
  Besides the cases of the first round: whose reviews count, a failed, a
  parked and an unreviewed retry, a job's handoff before its attempt, several
  tied attempts, the walk's limit, group handoffs, a selection taken back, and
  the bounds of `review`.
- `cargo test --locked -p autobahn-client --lib prompt_`: what the prompt says
  about the worktree's code for each pair of commits, the item caps with
  multi-byte text, and the 16 KiB cap.
- Each condition these tests are for was undone in turn, 38 changes in all,
  and at least one of the tests failed for each.
- `template_version_is_pinned` (`crates/autobahn-client/src/dispatch.rs`) has
  the version of the new text.

The first round, before that review, on the machine the worker ran on, load
average above 100 throughout:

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
