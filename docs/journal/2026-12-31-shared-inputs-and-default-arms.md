---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-4441
branch: task/ab-4441
prs: []
---

# Audit: what AB's paired checks share, and silent default arms

Source: the autobahn doc `research/ab-4384-common-mode-verification-failure`
(arXiv 2609.37603), "What to try", items 1 and 2. In that paper two checks
that imported the same constants agreed on a wrong count, and a default rule
put status codes nobody had classified into "still in orbit". Three of seven
published counts were wrong.

This entry records an audit and changes no code. No model was called. Item 3
of that doc (an experiment on a planted misreading) is not done here.

## 1. Shared inputs of the paired checks

A check "reads" an input when what it computes depends on that input. The
pairs are the four the research doc names.

| Pair | Inputs both read | What only one reads |
| --- | --- | --- |
| Worker's tests and the reviewer | The task title, body and acceptance text: the worker gets them through `TPL_HEAD`, `TPL_BODY` and `TPL_ACCEPTANCE` (`crates/autobahn-client/src/dispatch.rs:5449-5452`), and the reviewer runs "the acceptance criteria" (`plugins/autobahn-skills/skills/delegate/SKILL.md:194`). The worker's handoff, whose Done and Decisions claims the reviewer checks (`SKILL.md:192`, `:230`). Its "How to verify" commands, which the reviewer runs (`SKILL.md:194`). The worker's own tests: running them is the reviewer's test result. The constants and functions the tests import from the code under test, for example `RESEARCH_LABELS`, imported by `crates/autobahn-server/tests/stage.rs:14` and iterated at `:636`, so that test agrees with whatever the constant holds. `AGENTS.md`, and the spec docs the code cites (`docs/pipeline.md` for `stage.rs`). The same unpinned toolchain (no `rust-toolchain`, `rustfmt.toml` or `clippy.toml` in the tree). | The reviewer: the diff, read against the claims. At T1 it also mutation-checks each changed test (`plugins/autobahn-skills/skills/delegate/references/review-t1.md`, section 2). It also runs a merge check and the workspace fmt, clippy and test gates (section 3), which neither the worker nor the task names; the tests in that run include the worker's. T2, the default, is a full review whose steps the delegate skill does not list. The mutation step names "the behaviour the test claims to check, from its name and doc comment", which is the worker's reading again. |
| `.autobahn/pre-handoff` and rack-ci | `cargo fmt --all -- --check`, the same command in both (`.autobahn/pre-handoff`, `check_cargo`; `.rack-ci.toml` `[checks.lint]`). Clippy with `-D warnings` and the same lint set: rustfmt's and clippy's defaults for the installed toolchain, edition 2024 (`Cargo.toml:9`), and the `#[allow]` attributes in the source. Pre-handoff runs `--workspace`; rack-ci runs `--workspace --exclude researcher` plus `-p researcher` in `[checks.researcher]`, which covers the same crates. | Pre-handoff alone checks the journal, `CHANGELOG.md` and the journal index. rack-ci ignores `CHANGELOG.md` and `docs/journal/**` in every check and has no rule of its own for them. rack-ci alone runs the tests and the web check. rack-ci's `[checks.pre-handoff]` runs `scripts/test-pre-handoff`, which tests the script against cases written with it. It is not a second check of a branch. So for the journal and CHANGELOG rules the pair is one check plus the reviewer. For fmt and clippy it is one check run twice; only the toolchain version can differ, and that is not pinned on either side. |
| Researcher judge's `criteria` and the leads' labels | The paper's title and abstract: the flag body holds them (`crates/researcher/src/post.rs:1386-1410`). The project's journal, README and docs: the profile is drafted from them (`crates/researcher/docs/profile-brief.md`, "Inputs"), and the lead triages "against the project's brief, open work and docs" (`plugins/autobahn-skills/skills/research/SKILL.md:144-147`). The labels themselves: "a rejection reason becomes an edit to that project's criteria" (`crates/researcher/docs/design-feedback.md`, "Profiles and autobahn projects"), so after such an edit the criteria were fitted to the labels they are measured against. Which papers get a label: only flagged papers are posted; the planned recall sample does not exist (`crates/researcher/docs/design-feedback.md:10`). | The judge's reason, mechanism sentence and matched problems: the flag body leaves them and the verdict out "so a lead's answer is not anchored to it" (`post.rs:1377-1379`). The verdict still reaches the lead through the task's priority, 2 for strong and 3 for weak (`post.rs:1351-1353`; `plugins/autobahn-skills/skills/research/SKILL.md:131`, "Take priority 2 (strong) first"; `crates/researcher/docs/design-feedback.md:435`). The research skill does not tell the lead to read the profile text; the judge does not read `project_brief`. |
| Worker's acceptance command and the reviewer | The acceptance text, the same string for both (`dispatch.rs:5452`; `SKILL.md:194`). The command it names, run on the same tree with the same toolchain. If the command checks the wrong thing, both runs pass. | The reviewer: the diff and the claim checks, as in the first row. At T1, also the mutation runs, the merge check and the workspace gates. |

No pair is free of shared inputs. In the first and last rows the reviewer's
independent inputs are reading the diff and, at T1, the mutation runs, the
merge check and the workspace gates (`review-t1.md`, sections 2 and 3). The
other commands the reviewer runs come from the worker or from the task text.
In the second row the two runs of fmt and clippy are one check. Only the
third row was designed to keep one input apart, and it does so in part: the
flag body leaves out the judge's output, but the task's priority shows
whether the verdict was strong or weak. The labels also feed the criteria, so
a label-based measure of a judge that has been edited from those labels is
not independent.

This is an inventory, not a measurement: no failure rate is claimed.

## 2. Default arms over task, attempt and job states

Task states are the `TaskState` enum (`crates/autobahn-types/src/lib.rs:46`)
and the `tasks.state` CHECK constraint
(`crates/autobahn-server/migrations/0001_init.sql:63`). A new state needs a
migration and a new variant. `parse_task_state_db`
(`crates/autobahn-server/src/service/tasks.rs:146-159`) refuses an unknown
string, and an exhaustive `match` on `TaskState` would fail to compile. Most
code, though, matches `state` as a string (`task.state`, JSON
`["state"]`, SQL), and the compiler checks none of it. The list below covers
those matches, found with
`grep -rnE '"(backlog|ready|in_progress|review|blocked|done|canceled)"'`, a
scan for `_ =>` and `other =>` arms under a `match` on a state, phase,
outcome or verdict, and `grep -n 'CASE\|ELSE\|state.*IN ('` over the
server's SQL. Tests are left out.

Also left out:

- equality filters that name one state (`t.state = 'review'` in
  `attention.rs` and `lead_demand.rs`), which a new state does not match;
- `phase != Phase::Done` in the client, where a new phase counts as not over;
- the client's tests of a group's state
  (`crates/autobahn-client/src/groups.rs:1252`, `:1265`, `:1644`, `:1851`);
- the web frontend, which has no default over task states but has badge
  defaults over triage status and flag verdict (`web/src/lib/research.ts`,
  `triageClass` and `verdictClass`).

`scripts/` has none.

In the table, `X` is a new task state, unless the row says it is a new group
state, slot state, job phase, attempt outcome or review verdict.

### Silent defaults: a new value gets a meaning with no error

| # | File:line | Chain | A new state becomes |
| --- | --- | --- | --- |
| 1 | `crates/autobahn-server/src/service/stage.rs:468` | `derive`, the last row of the stage table | Stage `backlog`, or `research` (`:459-462`) with a research label. That holds unless the task is proposed (`inbox`, `:398`), a live lease or group makes it `development` or `research` (`:417`), or an open question makes it `needs-you` (`:434`). A new terminal state shows as backlog. `derive`'s doc says "Total over every (state, signals) combination"; it is total because of this default. |
| 2 | `stage.rs:383` | `closed = matches!(state, "done" \| "canceled")` | Open: a `needs-owner` label sets `needs_owner` on it. |
| 3 | `stage.rs:554`, read at `:308` | `accepted: v == "accept"` | A new review verdict counts as not accepted: the merge gate stays shut and the detail says "rejected ..., awaiting rework". |
| 4 | `stage.rs:548` | `succeeded: outcome == "succeeded"` | A new attempt outcome counts as failed (the `ready` detail says "newest attempt failed"). |
| 5 | `stage.rs:593-594`, `:295` | `live` = `open` or `abandoning`, `abandoned` = `abandoned` | A new group state is neither live nor abandoned, so it reads as `finished`: "group finished, no attempt chosen". |
| 6 | `crates/autobahn-client/src/supervisor.rs:1309-1313` | `release_state` | `ready`: a job that fails to start gives the task back as `ready`, not in state `X`. |
| 7 | `supervisor.rs:1321-1325` | `lost_state` | `ready` (as for `backlog` today, which is intended). |
| 8 | `crates/autobahn-client/src/dispatch.rs:1605-1608` | `release_prior` when a dispatch fails after the claim | `ready`. |
| 9 | `dispatch.rs:2114-2117` | Release when the supervisor did not start | `ready`. |
| 10 | `crates/autobahn-client/src/lease.rs:197-206` | `stage1_states`, the states a stage-1 owner may have released into | `ready`, mirroring rows 6 and 7. It agrees with them today; if they are changed to release into `X` and this is not, the stage-1 fallback misses that release. |
| 11 | `dispatch.rs:2143-2153` | The start wait's match on `Phase` | A new job phase (or `Phase::Unknown`, `crates/autobahn-client/src/jobfiles.rs:96`) returns the job's view as if the worker had started. `Queued`, `Finishing` and `Uploading` reach this arm today on purpose. |
| 12 | `crates/autobahn-server/src/web/mod.rs:767` | `status_badge`, last rule | "Quiet". The `open` sum at `:753-757` counts `X` as open, so the reason reads "N in backlog, nothing started", where N counts only backlog. |
| 13 | `web/mod.rs:915-920` | Overview row columns | Not shown: the row has fixed fields for five states, so a task in `X` is in no column. |
| 14 | `web/mod.rs:85-91` | `BOARD_STATES`, the board's columns | No column: the task is not on the board. |
| 15 | `crates/autobahn-server/src/service/tasks.rs:1632-1633` | `search_tasks` order, `CASE ... ELSE 5` | Sorted with `done` and `canceled`, after `backlog`. |
| 16 | `tasks.rs:1194-1195` | The claim's `CASE WHEN state IN ('backlog','ready','review')` | The claim takes the lease and leaves the state at `X`, as for `blocked` today. The expiry at `tasks.rs:1142-1143` and `:1597-1598` then keeps `X`. |
| 17 | `tasks.rs:698`, `:707` | A held actor's edit guards | Allowed: `X` is neither closed nor `review` or `blocked`, so the edit re-proposes the task into `backlog`. |
| 18 | `crates/autobahn-server/src/service/accounting.rs:673-677` | Review verdict tally, `_ => {}` | A new verdict counts in `reviews` but in neither `accepted` nor `rejected`. |
| 19 | `crates/autobahn-server/src/service/groups.rs:422-435` | Group re-check, `_ => Ok(())` | A new group state does nothing, but not through this arm: `live_group` (`:117`) selects only `open` and `abandoning`, so the function returns at `:418-420`. The arm serves `open`. |
| 20 | `crates/autobahn-server/src/service/groups.rs:75`, `:158`, `:193` | `GroupState::parse(..).unwrap_or(GroupState::Abandoned)` | A new group state reads as `abandoned`. |
| 21 | `groups.rs:101` | `slot_state`, `SlotState::parse(..).unwrap_or(SlotState::Replaced)` | A new slot state reads as `replaced`. |
| 22 | `crates/autobahn-server/src/service/training.rs:1420` | `GroupState::parse(..).unwrap_or(GroupState::Open)` | A new group state is exported as `open`, where row 20 reads it as `abandoned`. |
| 23 | `training.rs:187-191` | `if verdict == "accept"`, else `Reject` | A new review verdict is returned as `reject`. |
| 24 | `training.rs:207-213` | `parse_outcome` | A new attempt outcome becomes `failed`. |
| 25 | `crates/autobahn-server/src/service/selections.rs:664-675` | Outcome and verdict of a group's attempts | As rows 23 and 24. |
| 26 | `accounting.rs:628`, `:715`, `crates/autobahn-server/src/service/scorecard.rs:318` | `verdict == "accept"` | A new verdict counts as not accepted. |
| 27 | 28 closed-or-open predicates, listed below | `NOT IN ('done', 'canceled')` and `matches!(state, "done" \| "canceled")` | Open, everywhere: in counts, attention, lead demand, the edit guards, memory and selection checks, and the researcher's `answer`. |

The predicates in row 27, 10 in SQL and 18 in Rust:

- SQL: `crates/autobahn-server/src/service/mod.rs:96`, `mod.rs:121`,
  `lead_demand.rs:387`, `projects.rs:21`, `workstreams.rs:14`,
  `tasks.rs:1198`, `tasks.rs:1716`, `attention.rs:392`, `questions.rs:926`,
  `merge.rs:177` (all under `crates/autobahn-server/src/service/`).
- Rust: `crates/autobahn-client/src/checkpoints.rs:262`, `checkpoints.rs:309`,
  `crates/autobahn-client/src/groups.rs:495`,
  `crates/researcher/src/post.rs:1451`,
  `crates/autobahn-client/src/maintain/collect.rs:898`,
  `crates/autobahn-server/src/web/mod.rs:755`, and under
  `crates/autobahn-server/src/service/`: `stage.rs:383`, `questions.rs:585`,
  `groups.rs:693`, `groups.rs:865`, `memories.rs:880`, `selections.rs:349`,
  `handoffs.rs:327`, `tasks.rs:168`, `tasks.rs:698`, `tasks.rs:1353`,
  `tasks.rs:1362`, `tasks.rs:1525`.

So there are 26 rows of silent defaults, plus one shared default ("anything
not done or canceled is open") at 28 sites. Three sites are in both counts:
`stage.rs:383` (row 2), `tasks.rs:698` (row 17) and `web/mod.rs:755` (row
12). A new task state would mean editing these by hand, and only
`parse_task_state_db` and the `TaskState` matches would fail loudly. This is
the paper's `GONE` default: every predicate names the closed set, so an added
terminal state counts as open.

### Defaults that are loud, or that cannot see a new state

These are not silent, and are listed so the count above can be checked.

- `crates/autobahn-server/src/service/tasks.rs:146-159` (`parse_task_state_db`)
  errors on an unknown state.
- `crates/autobahn-server/src/service/groups.rs:534`, `:906` (slot state) and
  `crates/autobahn-server/src/service/questions.rs:828`, `:880` (question
  state) return `Conflict` for any other state (a slot state that
  `SlotState::parse` does not know arrives there as `replaced`, row 21, so the
  error names the wrong state).
- The CHECK constraints in `migrations/0018_attempt_groups.sql:23`, `:46`, on
  `attempts.outcome` and on `reviews.verdict`
  (`migrations/0003_training.sql:17`, `:48`) keep new values out of the
  database without a migration. `GroupState::parse` and `SlotState::parse`
  (`crates/autobahn-server/src/model.rs:994`, `:1037`) return `None` for an
  unknown string, but their callers replace it with a default: rows 20 to
  22.
- `tasks.rs:915` (`accept_task`) and `tasks.rs:1481` (`complete_task`) name
  the target states they allow, so a new one is refused there.
- `dispatch.rs:1465-1468` passes the current state through unchanged; the
  default `ready` is only for a missing state.

## Decisions

- The audit lists string matches and SQL, not `match` on a typed enum with
  no `_` arm, because the compiler already checks the latter. A typed
  `match` with a `_` arm (rows 11 and 19) is listed.
- The 28 closed-set predicates are one row, not 28: they share one rule, and
  one change (a shared `is_open` helper, or a `TaskState::is_closed` used
  everywhere) would fix them all.
- No code is changed, as the task says. Turning any row into an error, or
  adding a total-function test, is left to a follow-up task.

## Ruled out

- Counting `matches!(..., "done" | "canceled")` as correct because the
  database cannot hold a new state today. The CHECK constraint stops a stray
  value, but not a planned migration that adds a state. That is the case
  the paper's audit check is for. Reopen if task states are frozen by an
  owner decision.

## Left to do

- A total-function check, the paper's cheapest transferable check: one test
  that, for every `TaskState` variant, checks each string chain above
  classifies it on purpose. Or move the 28 predicates onto one helper. This
  needs a task.
- Item 3 of the research doc (the planted-misreading experiment) is not
  started.
- Worker and reviewer models were not inventoried. Whether a task's reviewer
  is the same model as its worker is a shared input not checked here.

## How to verify

Each row cites a file and line at commit 54b162ae, the one audited; later
changes move them. At that commit, re-run the searches named at the top of
section 2, and
`grep -rnE "NOT IN \('done', ?'canceled'\)|\"done\" \| \"canceled\"|TaskState::Done \| TaskState::Canceled" crates/*/src`
(10 SQL and 16 Rust lines, tests left out). It does not match the two sites
spelled with `==` or `!=`: `maintain/collect.rs:898` and `web/mod.rs:755`.
