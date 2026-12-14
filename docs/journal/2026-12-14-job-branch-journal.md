---
status: shipped
opened: 2026-12-14
updated: 2026-12-14
task: AB-193
branch: task/ab-193
prs: []
commits: [ae0942e]
---
# Two jobs in one repository no longer report each other's branch setup

Status: shipped.

## Goal

When two dispatched jobs run in one repository at once, each job's finish
warnings reported the *other* job's branch config as a change made during this
job: "Branch upstreams set during the job that match another autobahn job's
record: `task/ab-140 -> origin refs/heads/task/ab-140`", and the matching
"Job-branch upstreams removed ..." line when the other job cleaned up. Seen on
four jobs dispatched the same day.

The warning fired on every overlap, so it was read as noise and stopped saying
anything about the case it exists for: a worker that dispatched another job, or
rewired another job's branch.

## What landed

- `crates/autobahn-client/src/shared_state.rs`: an append-only journal at
  `<common>/autobahn-job-branches/journal`. `Note::{line,parse}` encode every
  field as hex, so no value can add a field; `append_note` writes one `O_APPEND`
  line and trims; `read_notes` reads it into every `Snapshot` (`notes`), and any
  failure to read leaves it empty, so nothing is silenced.
- `register_job_branch` appends `Note::Set`, `forget_job_branch` appends
  `Note::Removed`.
- `Snapshot::noted_since` returns the branches a line appended *between* the two
  snapshots accounts for; `record_only_since` and `removed_since` drop them.
  A `set` line accounts for a branch only when its remote and merge are the ones
  the config holds in the later snapshot, so a line another process wrote for a
  branch does not account for a value a worker changed on it.
- `docs/design.md` (job-branch entries and the watched-files list), CHANGELOG.
- Tests: `overlapping_jobs_do_not_report_each_others_branch_config` (extended:
  neither job's warnings name the other's branch),
  `a_worker_that_rewires_another_jobs_branch_is_reported` (new),
  `the_journal_round_trips_and_is_trimmed` (new), and the existing
  `a_complete_removal_is_informational_and_a_partial_one_is_a_change` now
  removes one branch's config without a journal line to prove an unexplained
  removal is still listed.

## Decisions

- Provenance by journal rather than by process id. The record files say what a
  job branch's entries are; they say nothing about when a process wrote them,
  and a record removed by a job's cleanup is gone by the time another job's
  finish looks, so no comparison of record files can tell the two apart. An
  append-only log of what each process did can.
- The journal is best effort and is not a security boundary. A worker can append
  to it, so this is a way of telling the two apart, not a proof — the same
  standing as the record files, which a worker can write too. It only ever drops
  a warning: an entry no line explains is reported exactly as before.
- Trimming keeps the last half of the lines past 64 KiB, the same limit the
  shared-state walk uses. A process that appends between the read and the rename
  loses its line; the worst that costs is one job warning about another job's
  branch it need not have, which is the old behaviour.
- `changes_since` is not filtered by the journal. A value that contradicts a
  record is "config: changed" whatever the journal says, which is what keeps a
  worker that rewires another job's branch reported.
- The `journal` file is not hex, so `read_job_branches` already skipped it as a
  record; the two tests that counted the files in that directory now filter it
  out by name.

## Ruled out

- Recording the writing pid in each record file and comparing pids: two
  supervisors of the same repository have different pids, which is the case that
  was reported, so a pid alone does not distinguish "another supervisor" from "a
  worker" — and a worker's pid is not comparable with the supervisor's at all.
  Reopen if the journal ever needs to name a process.
- Timestamps instead of an append-only log: the two snapshots' clock reads would
  have to bound the other process's write, and a record removed during a job is
  gone before the comparison, so there is nothing to timestamp. The journal keeps
  the ordering the snapshots need.
- Dropping the informational line altogether for another process's branch: that
  would also drop the case the line exists for (a worker that wrote the record
  and the config for a branch this process did not create). The journal drops
  only what a line explains.

## Verification

macOS, `GIT_CONFIG_*` unset. `cargo test -p autobahn-client --lib` 271 passed,
0 failed; `cargo test -p autobahn-client --test dispatch` 164 passed, 0 failed.

Both new dispatch tests were checked against the unfixed behaviour: with
`noted_since` stubbed to return nothing, `overlapping_jobs_do_not_report_each_others_branch_config`
fails with "the job task/web-1 was told about task/web-2: Branch upstreams set
during the job that match another autobahn job's record: task/web-2 -> origin
refs/heads/task/web-2" — the report AB-193 is about — and
`a_worker_that_rewires_another_jobs_branch_is_reported` fails too. The two
overlap tests passed 4 runs each after the restore.

`cargo fmt --all -- --check` passes, `cargo clippy --workspace --all-targets --
-D warnings` is clean, and `cargo test --workspace` reports 1011 passed, 0
failed, 7 ignored (clippy and the test run needed `RUSTC_WRAPPER=` unset: the
sccache server was unreachable from the job's environment).

## Left to do

- A worker can append a forged line to the journal and silence a warning about a
  branch of its own choosing. Nothing in the design protects against that, by
  design: the journal is a way of telling the two apart, not a proof. If a
  forgery is ever seen in practice, the anchor would have to be outside the
  repository's git directory.
- The journal grows with every dispatch and cleanup and is only trimmed when it
  crosses 64 KiB, so it is read in full at each of a job's two snapshots. The
  cost is one read of at most 64 KiB per snapshot; not measured against a busy
  repository.