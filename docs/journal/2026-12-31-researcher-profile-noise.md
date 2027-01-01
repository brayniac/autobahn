---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-5353
branch: task/ab-5353
prs: []
---

# Researcher profile noise and cross-profile duplicates

Shipped for the `researcher` profile: a stricter text, not the draft below, was
committed on 2026-12-31 (2fef907 in the private profiles repository), and the
service is to pull it before the daily run of 2027-01-01. On pairs already
answered it flags 77 of 181 not-relevant papers (138 before) and 85 of 125
relevant ones (121 before). The `autobahn` profile is unchanged. The duplicates
are AB-5484 (AB-5395 was closed as its duplicate).

## Problem

In the 2026-12-30/31 triage of the research inbox, the `researcher` profile
flagged generic LLM-as-a-judge, annotation and calibration papers from
unrelated single domains (clinical, ecology, crash narratives, moral judgment,
education, materials/climate, speech, social media, codebook UIs). The
`autobahn` profile had 13/13 and 3/3 direct hits at p2, with a few vertical
leaks (DAO governance, medical billing, clinical events, patent drafting,
Pali translation). Both profiles post to `AB`, giving 56 exact duplicate
pairs (task text; counts not in the tree).

## What was applied

The live profiles are in git, in a private repository the worker could not
reach. The lead compared the drafts with them: the draft `criteria` would have
replaced a longer text and dropped existing rules (recall estimated from
sampled labels, judges of generated answers as weak, `none` for serving and
retrieval papers), so its points were added to the existing text instead. Two
versions were measured before a choice:

- mild: the draft's topics as one more `exclude` entry, and added criteria. A
  single-domain study still counts when it names a way to measure or correct a
  judge's errors that works in another domain.
- strict: the same without that exception, and a rule ahead of the strong and
  weak lists: a paper that judges, grades or annotates the material of one
  subject domain, and tests its method only there, is `none`, even when it
  reports calibration, label sampling or rubric effects. Screening papers for
  a review is not covered by the rule.

`researcher profile check` passed on both (criteria of 517 and 521 words, the
limit is 600).

Measured with the service's own judge model on a scratch database, on 306 of
the pairs of this profile that leads had answered: all 125 relevant ones and
181 of the 1,832 not-relevant ones (175 drawn at random, and the 6 of the
task's 7 sample misses that the draw had left out):

| | Before | Mild | Strict |
| --- | --- | --- | --- |
| Not relevant, flagged (of 181) | 138 | 118 | 77 |
| Not relevant, flagged strong | 20 | 6 | 5 |
| Relevant, flagged (of 125) | 121 | 104 | 85 |
| Relevant, lost and not flagged by `autobahn` either | - | 3 | 15 |
| The 7 sample misses now `none` | - | 1 | 7 |

The 5 sample hits stay flagged in both. The owner chose strict
(`AB-5353#q2`).

The labels, the verdicts and the profile texts are not in this tree, so these
figures cannot be reproduced from it; `AB-5353#q2` has the main ones.

Limits: the texts were adjusted on these same pairs, so expect somewhat less on
new papers. The pairs also hold a larger share of relevant papers than the
daily flags do (125 of the profile's 1,957 answered flags were relevant by
2026-12-31, about 1 in 16), so most daily flags may still be not relevant. A
second run of the unchanged text moved 23 of the 181 not-relevant pairs and 1
of the 125 relevant ones between flagged and `none`.

The `autobahn` draft was measured on 140 of its answered pairs (70 relevant and
70 not, drawn at random): not relevant flagged 58 before and 54 after, of 70. A
second run of the unchanged text moved 6 of these 70, so it shows no effect
beyond noise. Each edited profile makes the service judge about 22,000 papers
again, those since 2026-12-02; that was accepted for `researcher` and not for
this draft.

Reopen:

- the strict text, if the share of relevant papers among the profile's answered
  flags does not rise above 1 in 16 after 2027-01-01, or if a lead finds a
  relevant paper that the domain rule dropped and no other profile flags. The
  mild text is the first alternative in the second case;
- the `autobahn` line, when that profile is edited for another reason, since
  the papers are then judged again anyway.

## Draft: `researcher.toml` (not applied as written)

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

## Draft: `autobahn.toml` (not applied)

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

- One task for a paper that two profiles flag: AB-5484 (AB-5395 was closed
  as its duplicate); see `2026-12-31-researcher-cross-profile-link.md`.
