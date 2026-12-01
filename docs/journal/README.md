# Engineering journal

One in-repo record per non-trivial effort: the goal, the decisions, what was
ruled out and why, what shipped, and what is left. The convention follows the
`journal` skill in brayniac/custom-skills (`skills/journal/SKILL.md` and
`references/entry-format.md`). Entry frontmatter is authoritative for state;
this index is kept by hand and is checked against the entries when either
changes.

This repository is public. An entry must not name a client, an employer or an
engagement. Describe workloads generically.

## When to write an entry

Write one for a feature, investigation, refactor or migration that a later
reader would need the reasoning for. Skip it for a typo, a lint fix, a version
bump or a single-file mechanical change. Before starting, search for prior
work:

```sh
grep -rli '<topic words>' docs/journal/
grep -rl '^status: no-go' docs/journal/ | xargs grep -li '<topic>'
```

If an open entry covers the effort, continue it. If a terminal entry covers it,
open a new entry that links the old one.

## Path and frontmatter

`docs/journal/YYYY-MM-DD-<slug>.md`, dated by the day the entry was opened.

```yaml
---
status: open            # open | shipped | no-go | superseded
opened: YYYY-MM-DD
updated: YYYY-MM-DD
task: AB-N              # autobahn task key
branch: task/ab-n
prs: [123]
---
```

`superseded_by: <slug>` is required with `superseded`. `issues: [N]` is
optional.

| State | Required in the body |
| --- | --- |
| `open` | The current result or "outcome open". If paused or blocked, the blocker and the condition for restarting. |
| `shipped` | What landed, the PR or commit, and the verification command and result. |
| `no-go` | What was tried, the mechanism it failed by, the numbers, and a concrete reopen condition. |
| `superseded` | `superseded_by` naming an entry that exists, and how it replaces this one. |

A terminal entry is never reopened in place. A NO-GO or a ruled-out hypothesis
is never deleted: if a later claim replaces it, mark it refuted and say what
replaced it.

## Rules

- Every claim cites a PR, commit, file or a command with its result. If a
  figure is not in the tree, say so.
- Record ruled-out options with the reason and a reopen condition.
- An entry closes in the PR that ships the work: set the state, update
  `updated`, and update the index row in the same PR.
- An entry reconstructed from history says so in its first line.
- PR numbers in entries seeded from history are those in the commit subjects
  (`(#NN)`). They are not guaranteed to resolve to the same pull request in the
  public repository.
- No separate backlog file is kept. An entry's "Left to do" section and the
  `no-go` entries are the backlog.

## Entries

Newest first.

| Opened | Effort | Status | Result |
| --- | --- | --- | --- |
| 2026-12-01 | [Adopt an engineering journal](2026-12-01-adopt-journal.md) | shipped | Convention, `AGENTS.md` section, three seed entries; worker prompt change deferred |
| 2026-11-30 | [Per-attempt usage and a public `/metrics`](2026-11-30-usage-and-metrics.md) | shipped | Usage columns filled at ingest; unauthenticated `/metrics` behind a Host check, with a project exclusion list |
| 2026-11-30 | [Concurrent dispatches stop warning about each other](2026-11-30-concurrent-dispatch-warnings.md) | shipped | Job-branch record files plus in-memory entries; a record never makes a change silent |
| 2026-11-30 | [Retry and resume attempt uploads](2026-11-30-attempt-upload-retry.md) | shipped | Idempotency key, pending file, resume at client start; 188 tests passed |

## Follow-ups

The dispatched worker prompt does not yet mention the journal; the reason and
the open design question are in the AB-46 entry.
