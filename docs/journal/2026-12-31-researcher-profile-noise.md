---
status: open
opened: 2026-12-31
updated: 2026-12-31
task: AB-5353
branch: task/ab-5353
prs: []
---

# Researcher profile noise and cross-profile duplicates

Outcome open: the live profiles are not in git and were not reachable from the
worker's sandbox, so the edits below are drafted, not applied or checked.

## Problem

In the 2026-12-30/31 triage of the research inbox, the `researcher` profile
flagged generic LLM-as-a-judge, annotation and calibration papers from
unrelated single domains (clinical, ecology, crash narratives, moral judgment,
education, materials/climate, speech, social media, codebook UIs). The
`autobahn` profile had 13/13 and 3/3 direct hits at p2, with a few vertical
leaks (DAO governance, medical billing, clinical events, patent drafting,
Pali translation). Both profiles post to `AB`, giving 56 exact duplicate
pairs (task text; counts not in the tree).

## Draft: `researcher.toml`

Add to `exclude`:

```toml
exclude = [
  # ... existing entries ...
  "Single-domain LLM-as-a-judge, rubric, annotation or calibration case studies with no general mechanism for automated arXiv screening or judge calibration: clinical, medical, biomedical; ecology, biodiversity; police or crash narratives; moral judgment, computational ethics; K-12 or exam grading, classroom observation; materials or climate literature mapping; speech, prosody, interpreting, emotion recognition; social media, content moderation, news framing; qualitative codebook web UIs",
]
```

Replace `criteria` (under the 600-word limit):

```toml
criteria = """
Strong: the mechanism applies directly to automated literature or arXiv
relevance screening, to prompt sensitivity of typed decision models (option
name polarity), to unjudged-item or reranking bias in evaluation, to a shift
of a judge's operating point from prompt tone, or to judge version shift and
calibration transfer.
Weak: a general statistical or multi-judge mechanism that researcher's judge or
evaluation suite can use directly: prevalence or base-rate effects on
precision transfer, slice-wise non-regression certification, run-to-run
consistency versus validity against a corpus.
None: a single-domain benchmark, rubric or annotation UI whose contribution is
domain-specific rather than a transferable judging, calibration or screening
mechanism; and topics the autobahn profile owns (agent handoffs, coding-agent
execution traces, repo memory invalidation, code-review merge gates).
"""
```

## Draft: `autobahn.toml`

Keep `criteria`. Add to `exclude`:

```toml
  "Vertical-domain case studies (DAO governance, medical billing, clinical event timelines, patent drafting, classical-language translation) unless the paper contributes a transferable harness, verification or gating mechanism",
```

## Cross-profile deduplication

Checked in `crates/researcher/src/post.rs` and `db.rs`: a flag is keyed by the
pair `(paper_id, profile)` in `posted` (`db.rs:280`), and
`PostPlan::names_profile` (`post.rs:107-120`) names the profile in the title
(`post.rs:1365`) and the `## Question` line (`post.rs:1388-1404`) when several
profiles post to one project (`research-<profile>` is always attached as a
label). No code checks for a task already posted for the same paper by another
profile into the same project, so two profiles flagging one paper post two
tasks.

Design constraints in the current schema:
- `crates/researcher/src/db.rs:282` enforces `CREATE UNIQUE INDEX posted_task
  ON posted (task_ref);`, and `task_ref_holder` / `posted_set_task_ref`
  (`post.rs:478-501`) return a `Conflict` error if two `(paper_id, profile)`
  rows share a `task_ref`.
- `crates/researcher/src/db.rs:294` enforces `CREATE UNIQUE INDEX feedback_task
  ON feedback (task_ref);`, so feedback from one shared task cannot be stored
  separately for both profiles without a schema/feedback change.

Design for a follow-up: before creating a task for `(paper_id, profile P)` into
project `K`, look for a `posted` row for the same paper under another profile
whose project is `K`. If one exists, create nothing and record the link either
(a) by migrating `posted_task` and `feedback_task` off global `task_ref`
uniqueness and relaxing `task_ref_holder`, or (b) by keeping `task_ref` unique
and recording the cross-profile link in a separate column or table. If P's
verdict is stronger than the existing one, raise the existing task, as the
weak-to-strong path does now (`post.rs:1058`). Count the case in `PostReport`.
Cheaper stop-gap: map only one of the two profiles to `AB` in the post plan.

## Left to do

- Apply the drafts to the live profiles, run `researcher profile check` on
  each, and `match` / dry-run against AB-5204, 4929, 4969, 5003, 5127, 5137,
  5248 (expect `none`) and AB-4896, 4912, 5153, 5186, 5230 (expect flagged).
  Restart the timer only after that.
- File the dedup follow-up task.
