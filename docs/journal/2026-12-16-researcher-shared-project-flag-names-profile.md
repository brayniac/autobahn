---
status: shipped
opened: 2026-12-16
updated: 2026-12-16
task: AB-589
branch: task/ab-589
prs: []
---

# A flag names its profile when several profiles post to one project

## Goal

The feedback design assumes one profile per autobahn project, so that a lead's
answer labels exactly one profile
(`crates/researcher/docs/design-feedback.md`, "Profiles and autobahn
projects"). Since 2026-12-15 two profiles post to the project AB: the project's
own and the research tool's. The duplicate guard is keyed on (paper, profile)
(`posted`, `crates/researcher/src/db.rs`), so a paper both profiles flag makes
two tasks with the same title and the same question, "Is this paper relevant to
AB, and if so, to which of its problems?". The answer goes to the right profile,
but the lead is asked about the whole project, which weakens the label for the
research tool's profile.

## What changed

- `PostPlan::names_profile` (`crates/researcher/src/post.rs`) returns the
  profile when more than one profile of the run's plan posts to the flag's
  project, and None otherwise. `run_post` passes it to `create`, which passes
  it to `task_title` and `task_body`.
- With two profiles in a project, the title is `research: [<profile>] <paper
  title>` and the question is "Is this paper relevant to KEY (profile
  `<profile>`), and if so, to which of its problems?". With one profile per
  project the title and the question are as before.
- Tests: `post::tests::a_shared_project_is_named_in_the_question` (unit, in
  `src/post.rs`) and `a_project_two_profiles_post_to_names_the_profile`
  (`crates/researcher/tests/autobahn.rs`, the fake `/mcp` server), which also
  checks a project of one profile in the same run.
- `crates/researcher/docs/design-feedback.md`, "Task shape", describes the
  shape as sent.

## Decisions

- The profile goes between the `research: ` prefix and the paper title, not at
  the end. The prefix is what `find` uses to recognise a lost task
  (`crates/researcher/src/post.rs`), so keeping it means recovery is unchanged,
  and the title is cut to 120 characters from the end, so the profile is the
  part kept.
- The question names the profile in place of nothing: "relevant to KEY (profile
  `paging`), and if so, ...", keeping the one-profile sentence exactly as it
  was, so a lead sees no change unless a project is shared.
- The test that checks the shared project reads the profile back from the task's
  labels rather than hard-coding it, so it does not pass by repeating the
  implementation's wording.

## Ruled out

- Keying the duplicate guard on (paper, project) instead: it would drop one of
  the two flags, and each profile's answer labels only its own profile, which
  is the point of the per-profile label. Reopen only if a shared project stops
  using per-profile feedback labels and treats all profiles posting to it as
  one judge target.

## Left to do

Nothing in the code. The recall sample (design build order step 7) uses the same
shape and must name the profile the same way when it is built.

## Open questions

None from this change.

## How to verify

- `cargo test --locked -p researcher`: all tests pass, including
  `post::tests::a_shared_project_is_named_in_the_question`,
  `post::tests::titles_are_cut_to_fit`,
  `a_project_two_profiles_post_to_names_the_profile`,
  `recovery_does_not_take_another_pairs_task`, and
  `each_flag_becomes_one_task_in_its_profiles_project`.
- Mutation-check: with `names_profile` always returning `None`, `names_profile`
  using `>= 1`, `task_body` ignoring `named`, or `task_title` ignoring `named`,
  both `a_shared_project_is_named_in_the_question` and
  `a_project_two_profiles_post_to_names_the_profile` fail (and
  `titles_are_cut_to_fit` also fails when `task_title` ignores `named`). Passing
  `None` instead of `named` on the `Action::Recover` `create` call fails
  `recovery_does_not_take_another_pairs_task`.
