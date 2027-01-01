---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-4309
branch: task/ab-4309
prs: []
commits: [898de76c]
---

# researcher: revising a research flag's recorded verdict

## Problem

A `research-flag` answer was write-once. `run_feedback`
(`crates/researcher/src/post.rs`) read only posted tasks with no `feedback`
row under their ref, and `answer` took the newest accept or decline it found
on that first read. After that, nothing a lead did to the task reached the
researcher's `feedback` table, so a wrong answer stayed a wrong hand label
for `match labels --from-feedback` and `match eval`. This happens when a
lead declines on the abstract and a full reading later finds the paper
relevant, when the owner disagrees with an answer, and when two leads answer
one flag differently.

## Decision

A revision is a label edit, read by the researcher; the server is unchanged.

- The lead's calls: `log_progress` with the reason, then `update_task` with
  the task's labels minus the old verdict label, plus the new one and
  `verdict-revised` (`REVISED_LABEL`). The server already allows this: a
  trusted actor may edit the labels of a done or canceled task, proposed or
  not, and the edit is a `task_updated` event with `labels` `from` and `to`
  (`crates/autobahn-server/src/service/tasks.rs`, `update_task`, the
  `changed.insert("labels", ...)` branch). A held actor's label edit of a
  closed task is refused, and on an open task it sets `reproposed`
  (`tasks.rs`, the `held && text_changed` checks).
- `post::revision` reads one event: a `task_updated` event, not
  `reproposed`, whose `labels.to` has `verdict-revised` and exactly one of
  `relevant` and `not-relevant`, and that adds `verdict-revised` or changes
  which of the two is there. `answer` now takes the newest of the accepts,
  declines and revisions. Source, time and reason come from the event as for
  an accept: the actor, its time, and that actor's newest progress note at
  or before it. The accept or decline before it stays in the task's history.
- `run_feedback`, after the unanswered tasks, calls `read_revisions`. For
  each project that has a `feedback` row read from a task (`client` NULL,
  `source` not `missing`), it pages `search_tasks` with `label:
  verdict-revised` and `open_only: false`, and reads with `get_task` each
  task whose `updated_at` is after its row's `answered_at`. A label edit sets
  `updated_at` to the edit's time or later, and a progress note does not
  change it. When the answer differs from the row, the new write op
  `feedback.revise` (`crates/researcher/src/write.rs`) replaces the row's
  `source`, `answer`, `reason` and `answered_at`. `FeedbackReport::revised`
  counts these, and the command's summary prints `answers revised`.
- The row is updated in place. `feedback_task` stays unique on `task_ref`,
  so there is no schema change, and `answered_labels`, which takes a pair's
  newest answer, needs no change. The first answer is kept in autobahn's
  history, not in `feedback`.

### What a revision does to a linked row

Since AB-5484 (6b0e071d), a paper two profiles flag into one project has one
task. The second profile's `posted` row is `link:<profile>` with no
`task_ref`, and it has no `feedback` row
(`2026-12-31-researcher-cross-profile-link.md`, "Answers for both profiles:
not recorded"). `read_revisions` only looks at `feedback` rows, so a revision
of the shared task replaces the holder's row. The linked pair still has no
row and no hand label. Test:
`a_revision_of_a_shared_task_changes_only_its_holders_answer`.

## Ruled out

- A new server tool or event, such as `revise_verdict`. The label edit
  already records who changed the verdict and when, the progress note
  records why, and both stay in history. A new tool would mean a server
  deploy for something the history already holds. Reopen if a revision needs
  `can_accept`: a label edit needs only a trusted actor, not `can_accept`
  (see Limits).
- Reading a second `accept_task` or decline as a revision. `accept_task` on
  a declined flag reopens it into `backlog`, and an accepted flag cannot be
  declined: it is not proposed, and a cancel of it is not a decline
  (`tasks.rs`, `let declined = before.proposed && ...`). This would only work
  in one direction.
- Reading every answered flag on every run. That is one `get_task` for each
  posted task, every run, for ever. With the label, a run costs one
  `search_tasks` page per project, plus one `get_task` for each revised flag
  that changed since its answer.
- Keeping each revision as a new `feedback` row. This needs `feedback_task`
  to allow more than one row per `task_ref`, which is a schema change, and
  `run_feedback`'s pending query and the `CANDIDATES` raise branch would have
  to stop treating any row as "answered". History already keeps the earlier
  answers. Reopen if the local store must keep the earlier answers for
  audit.

## Deploy order

No autobahn-server change, so the researcher and the server can be deployed
in either order. Within the researcher, `match feedback` and `serve` must be
the same version. An older `serve` refuses `feedback.revise` as an unknown
operation, so the revision counts as failed, the run exits 1, and it is
tried again next run. The package restarts `serve` when it upgrades. An
older researcher ignores `verdict-revised`, so a revision a lead makes
before the upgrade is read at the first run after it.

## Limits

- Any trusted actor can revise, including one without `can_accept`, because
  a label edit does not check `can_accept`. The original accept and decline
  do check it.
- A revised flag on a proposed (declined) task may keep an `updated_at` one
  second after the event (`next_proposed_updated_at`). It is then read on
  every run, and nothing is written because the answer is the same.
- A flag whose project can no longer be searched fails the search on every
  run (counted in `failed`, exit 1), as a task in a gone project already
  does for unanswered flags.
- A web answer (`source = web`) and a `missing` row are never revised.

## Verification

Tests against the fake server (`crates/researcher/tests/autobahn.rs`):
`a_declined_flag_revised_relevant_replaces_its_recorded_answer`
(not-relevant to relevant; only the revised task is read; the hand label
follows; not read again once recorded),
`an_accepted_flag_revised_not_relevant_replaces_its_recorded_answer`
(relevant to not-relevant, after completion),
`a_revision_of_a_shared_task_changes_only_its_holders_answer`,
`a_revised_label_on_a_task_with_no_recorded_answer_is_not_read_twice`,
`a_web_answer_and_a_missing_task_are_not_revised` and
`a_failed_read_of_a_revised_flag_is_counted_and_tried_again`. Against the
real server in process (`tests/contract.rs`):
`a_revision_replaces_a_recorded_answer`, which flips one declined and one
accepted flag, shows the held researcher's edit is refused, and shows the
decline stays in history. Through `serve` (`tests/write.rs`):
`feedback_revise_is_written_through_serve`. Unit tests in `post.rs` cover
`revision`: after a decline or an accept, two revisions in turn, edits that
are not revisions (no label, both labels, neither label, `reproposed`), and
a revision of a flag answered by label and completion.

Results on Linux, on a machine at load average 135 from other jobs:

- `cargo test -p researcher --lib`: 259 passed.
- `cargo test -p researcher --no-fail-fast --test autobahn --test write
  --test contract --test missing --test labels`: `contract` 13 passed,
  `labels` 3, `missing` 2. `autobahn` 124 passed, 3 failed, 1 ignored; the
  3 that failed are the wall-clock deadline tests of `match post`
  (`a_run_past_its_deadline_starts_no_pair_and_exits_0`,
  `no_prepare_is_attempted_after_the_deadline`,
  `the_task_ref_gets_its_full_retry_past_the_deadline`), and all 3 passed
  when run alone. `write` 79 passed, 2 failed:
  `stop_closes_idle_connections_without_the_socket_file` (connection reset)
  passed alone, and `a_serve_that_never_answers_fails_the_write_after_retry_for`
  failed alone too. That is the wall-clock test
  `2026-12-31-researcher-cross-profile-link.md` also saw fail under load,
  and this change does not touch its code. Every new test passed.
