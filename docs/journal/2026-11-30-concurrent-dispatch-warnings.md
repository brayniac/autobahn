---
status: shipped
opened: 2026-11-30
updated: 2026-12-01
task: AB-35
branch: task/ab-35
prs: [34]
---
# Concurrent dispatches from separate processes stop warning about each other

Status: shipped. Retrospective entry, reconstructed from the body of PR #34 and
its commit message (6e358ba); opened is the merge date.

## Goal

Every dispatch writes `branch.<b>.remote` and `.merge` for its job branch into
the user repository's config. After the worker exits,
`Snapshot::changes_since` compares the shared repository state with the
snapshot taken before the job. Those keys were exempt only for branches in the
process's in-memory map, so a job in one autobahn-client process warned
"config: changed" whenever another process dispatched in the same repository
(PR #34 body).

## What landed

All from PR #34 (6e358ba):

- Each process writes a record file per job branch at
  `<git common dir>/autobahn-job-branches/<hex of branch>` and keeps the same
  values in memory.
- Entries that match this process's memory are silent.
- Entries that match only a record file are listed on their own line, apart
  from "Shared repository state changed".
- A record counts only if it is tied to its branch, its remote is a configured
  remote, and the branch did not exist before the job.
- An existing key that changes or disappears is "config: changed". A complete
  removal of another job's recorded entries goes on a separate "removed" line.
- The push target is computed with `push_target` at spawn. `finish` pushes to
  it and refuses to push if `git remote get-url` returns a different URL than
  at spawn, so the recorded CodeRef names the repository that holds the commit.
- Record files are read with `O_NONBLOCK|O_NOFOLLOW`, regular files only, at
  most 1 KiB, and written with `O_NOFOLLOW`.
- Job branch names over 120 bytes are refused before `git worktree add`.

Code: `crates/autobahn-client/src/shared_state.rs` (`classify_entry`,
`Snapshot::take`, `changes_since`, the record functions) and
`crates/autobahn-client/src/dispatch.rs`. Documented in `docs/design.md`.

## Decisions

- A record never makes a change silent, because the worker can write record
  files (PR #34 body). Only the process's own memory silences an entry.

## Ruled out

PR #34 body lists the failures that rejected worker attempts 1-6; each is a
design the final code does not use:

- A record for `main` that could redirect `git push` silently.
- A worker rewriting its own job's record.
- Upstreams planted on user branches.
- A `remote.pushDefault` regression.
- A FIFO record that hangs every snapshot (hence `O_NONBLOCK` and
  regular-files-only reads).
- A stale CodeRef URL (hence the URL check in `finish`).
- Noise for same-process `main-<id>` jobs.

The PR body gives no reopen conditions for these.

## Verification

From PR #34 body: the final review of 841527c said merge; its mutations were
all caught; the gates passed on the branch and on its merge with main
(c65fe62). I did not re-run them for this entry.

## Left to do

PR #34 body ("Not covered") lists three items and says they were filed as a
follow-up task; the task key is not in the PR body:

- `pushurl` and `pushInsteadOf` are read at push time and not compared, so a
  worker's change to them is reported but not refused. The same was true on
  main.
- A gap between the record-directory check and the open lets a worker swap the
  directory for a symlink. Impact is limited to a file named `<hex>.tmp`.
- With `extensions.worktreeConfig` and a remote URL set only for one worktree,
  the URL check may refuse every dispatch. Untested.
