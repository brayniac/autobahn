---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-5484
branch: task/ab-5484
prs: []
---

# researcher: one task per paper and project across profiles

Follow-up of `2026-12-31-researcher-profile-noise.md` (AB-5353). That entry
recorded 77 exact duplicate pairs in the `AB` research inbox over three triage
passes, from `researcher` and `autobahn` flagging the same paper.

## Problem

`posted` is keyed by `(paper_id, profile)`, so each profile that flags a paper
creates its own task, even when two profiles post to the same project.

## Decision

Before `create_task` for `(paper, P)` into project `K`, `post::create` looks
for a `posted` row of kind `flag` for the same paper under another profile
whose `task_ref` is in `K` (`project_holder`; the project is the ref's key).
If there is one, no task is created. P's row, already inserted with a NULL
`task_ref`, becomes kind `link:<holder profile>` (`posted.link`, a new write
op) and keeps P's verdict and prompt hash.

- Chosen: keep `task_ref` unique and record the link in `posted.kind`. The
  unique indexes `posted_task` and `feedback_task` and `task_ref_holder` stay
  as they are, so there is no schema bump and no migration. A feedback answer
  is stored once per task, under the holder's pair.
- Ruled out: migrating both indexes off global `task_ref` uniqueness. It needs
  a schema 13, a table rebuild on a 3 GB database, and a per-pair reading of
  every `task_ref` join in `api.rs`, `papers.rs` and `portal.rs`. Reopen if a
  profile needs its own feedback row for a shared task.
- Ruled out: a separate link table. It adds a join to the candidate query for
  what one column already says.

If P's verdict is strong, the holder's `posted.verdict` is weak and the holder
task has no feedback, the existing task is raised through `raise` (as for a
weak flag that turns strong). The link row is written weak first, so a failed
raise is retried by the candidate query's raise branch, which now reads the
holder's ref for a link row (`coalesce(x.task_ref, h.task_ref)`). A successful
raise marks both rows strong. `PostReport::linked` counts the links.

## Limits

- A link row has a NULL `task_ref`, so the portal and API lists that join on
  `task_ref IS NOT NULL` do not show the linked pair as having a task, and
  its feedback is attributed to the holder's profile.
- Links are not made for tasks posted before this change in a project the
  second profile already created its own task in; those pairs stay as they
  are.
- The holder is the oldest `flag` row with a task in the project. A holder
  whose task a lead moved to another project is not found by key.

## Verification

`cargo test --locked -p researcher`: new tests in `tests/autobahn.rs`
(`two_profiles_flagging_one_paper_into_one_project_share_a_task`,
`a_stronger_second_profile_raises_the_existing_task_when_it_links`,
`two_profiles_flagging_one_paper_into_different_projects_get_two_tasks`).
