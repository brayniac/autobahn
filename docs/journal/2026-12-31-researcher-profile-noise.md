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

Checked in `crates/researcher/src/post.rs`: a flag is keyed by the pair
(paper, profile) in the `posted` table, and `PostPlan::names_profile` only
names the profile in the title when several profiles post to one project. No
code checks for a task already posted for the same paper by another profile
into the same project. So two profiles flagging one paper post two tasks.

Design for a follow-up: before creating a task for (paper, profile P) into
project K, look for a `posted` row for the same paper under another profile
whose project is K. If one exists, record a row for P that points at the
existing `task_ref` (kind `linked`) and create nothing; if P's verdict is
stronger than the existing one, raise the existing task, as the weak-to-strong
path does now. Count the case in `PostReport`. Cheaper stop-gap: map only one
of the two profiles to `AB` in the post plan.

## Left to do

- Apply the drafts to the live profiles, run `researcher profile check` on
  each, and `match` / dry-run against AB-5204, 4929, 4969, 5003, 5127, 5137,
  5248 (expect `none`) and AB-4896, 4912, 5153, 5186, 5230 (expect flagged).
  Restart the timer only after that.
- File the dedup follow-up task.
