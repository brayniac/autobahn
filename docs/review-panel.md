# Review panel

Status: design (AB-43). Nothing here is implemented. It builds on AB-42
(`prompt_template` and `prompt_template_version` on attempts and reviews,
merged). References of the form `path:line` are to origin/main at the time of
writing (6509be4). Bare names: `dispatch.rs`, `mcp.rs`, `config.rs` and `main.rs`
are in `crates/autobahn-client/src`; `tasks.rs`, `training.rs`, `dataset.rs`,
`metrics.rs` and `service/mod.rs` are in `crates/autobahn-server/src` (`tasks.rs`
and `training.rs` under `service/`).

Today one reviewer, usually the dispatching interactive session, follows the
`delegate` skill and records one `review_attempt` (`crates/autobahn-server/src/service/training.rs:521`).
The training export labels an attempt by its newest review
(`crates/autobahn-server/src/dataset.rs:132`). One review has no error
estimate, cannot be compared with another model on the same change, and its
misses are not measured. The panel replaces it with a procedure that produces a
verdict, findings backed by a second reviewer or by reproduction, and data on
which (model, prompt) pairs review well on which kinds of change.

## Success criterion and non-goals

Before any panel code is built, a scripted experiment (follow-up task 1)
decides whether the panel is worth building:

- Inputs: about 30 attempts that already have a review, from projects whose
  effective training setting is in, plus copies with known planted defects (a
  defect written into the diff, with its location recorded).
- Arms: each reviewer alone on originals and copies (each run twice on the
  copies, for the run-to-run noise), and the panel (two reviewers plus the
  exchange, no tiebreaker) on the same inputs.
- Measures: planted defects caught, false rejects on originals, flips and
  whether each moved toward the planted truth, tokens and wall time per arm,
  and agreement of the panel with the existing single reviews on originals.
- GO: the panel catches at least 20% more planted defects than the best single
  reviewer at no more than 3 times its cost.
- NO-GO: below either bar the panel shape is rethought before any later task
  starts. A null result is written to the project docs.
- Written before running: the panel's extra catches are credited only if they
  follow cited evidence. If flips without evidence produce most of the gain, the
  gain is capitulation and does not count toward GO.

Non-goals: scoring human reviewers as reviewer arms; training reviewer models
(the export produces labels only); a cost-aware bandit reward; a server-side
orchestrator; changing dispatch other than the redispatch after a reject.

The owner's decisions of 2026-12-01 are applied in the sections below. The bandit
reward is deferred and not designed here.

## Terms

A reviewer is a (model, prompt template version, prompt sections) triple plus the
agent that runs it. The change is the attempt under review: the diff from
`base_commit` to `commit_sha`, the task and the worker's handoff. A finding is
one claimed problem with a file and line range, a failure scenario and evidence;
a claim check (`ClaimCheck`, `crates/autobahn-types/src/lib.rs:255`) is a finding
of kind `claim` with `supported=false` as the problem. A member is one reviewer
in a panel, in slot `a`, `b` or `tiebreak`.

## Procedure

```
attempt id exists ──► tag, select A and B (selection record)
A and B review independently, in parallel                       round 1
  ├─ same verdict, every blocking finding matched by both ──► agreed
  └─ otherwise each sees the other's structured review once      round 2
       ├─ judge (light model) matches reworded findings
       ├─ code decides agreement ──► agreed
       └─ not agreed ──► tiebreaker T decides the disputed items round 3
result = verdict + union of confirmed findings
```

### 1. Independent reviews

A and B run as separate jobs (see "Reviewer jobs") at `commit_sha`. Neither sees
the other's output. They differ in model where two are available and neither is
the model that wrote the attempt where an alternative exists. The server cannot
enforce this: its self-review check compares the caller with `attempts.actor_id`
only (`training.rs:597`), so model avoidance is client selection logic. With one
strong model available the panel runs it twice with different reviewer prompt
versions and records `same_model=true`; agreement rates for such panels are
reported separately, since agreement between two runs of one model is weaker
evidence.

Each review is structured; the client re-asks once if it is malformed:

```
verdict:   accept | reject
findings:  [{ kind: defect | claim,
              severity: blocking | minor,
              class: correctness | concurrency | resource | security |
                     error_handling | api | test | docs | other,
              file, line_start, line_end,
              summary, scenario,             # inputs -> wrong result
              evidence,                      # what was read or run, and what it showed
              repro: { command, output } ?,
              reproduced: true | false | null,   # self-reported
              claim: text, supported: bool } # kind=claim only
```

Consistency rule, checked by code: `reject` requires at least one blocking
finding and `accept` allows none. A violation is re-asked once, then the review
is recorded as invalid and the member counts as failed.

### 2. Agreement, computed by code

Verdict comparison is `a.verdict == b.verdict`; no model is involved.

Finding matching decides which findings of A and B name the same defect. Code
matches a pair only when both are `defect` findings with the same file, the same
`class` and identical `(line_start, line_end)`, or both are `claim` findings with
identical claim text after whitespace and case normalisation. Findings on nearby
but different lines are never merged by code, because two defects can sit on
adjacent lines. Everything else is unmatched.

The light model, when present, receives candidate pairs (same file with ranges
overlapping or within 5 lines, any class; any two claim findings) and answers one
question per pair, "do these two findings describe the same defect, yes or no",
with a one-line reason. It never sees verdicts and never produces one. Without it
(version 1) only the exact rule matches and the exchange resolves the rest; the
exchange needs no matching, since a stance names the other reviewer's finding by
id.

Severity within a matched pair: the pair is one finding and is `blocking` only
when both rated it blocking. A split rating is a disputed finding, a dispute like
an unmatched blocking finding.

Agreement after round 1: verdicts are equal and every blocking finding of either
reviewer is in a matched pair rated blocking by both. Unmatched minor findings
and unmatched claim findings do not force an exchange; they are recorded as
unconfirmed (see "Claim handling"). An unmatched blocking finding forces the
exchange even when both verdicts are `reject`, so two reviewers that reject for
different real bugs keep both: each checks the other's bug in round 2.

### 3. Exchange

Each reviewer gets a fresh job with the diff, the handoff, its own round 1
review and the other's structured review (verdict; for each finding its id,
severity, file, lines, summary, scenario, evidence and repro; no prose,
confidence language, model name or prompt), so evidence is all it can respond
to. It revises once: the verdict (may change); for each own finding keep or
withdraw with a reason; for each of the other's findings agree, disagree or
cannot_verify with evidence (file:line, command and output); new findings; and
for each changed item the new evidence that caused it.

Every change is a `panel_changes` row (a verdict change, a withdrawn own finding,
an `agree` on a finding the reviewer had not raised) with whether new evidence
was cited. A change without new evidence is recorded, not refused.

### 4. Judge

After the exchange a light model re-runs the matching question over the revised
findings and answers, for each stance, "does this stance address that finding".
It returns match decisions only; malformed output is retried once and then
counted as no matches, which can add disputes and so a tiebreaker but not a false
agreement. Code decides:

- agreed: verdicts equal; every blocking finding is matched, agreed by the other
  reviewer (stance `agree`), or withdrawn by its author;
- not agreed: verdicts differ, a `disagree` stance was kept by its author, or a
  blocking finding has only `cannot_verify` stances. `cannot_verify` on a minor
  finding leaves it unconfirmed.

### 5. Tiebreaker

T decides the disputed items only: the verdict if it differs, and each disputed
finding (uphold or reject, with evidence and an attempt to reproduce). It sees
both final reviews and the exchange record, follows the same consistency rule,
and is Claude Opus until there is accuracy data, then rotated among eligible
strong reviewers by measured accuracy. It is never a member of the panel it
decides. Its decisions are recorded as `upheld` or `refuted` and scored later
like any reviewer's; T is not ground truth.

### 6. Result

- verdict: the shared verdict if agreed, else T's;
- findings: the union of confirmed findings (matched in round 1, agreed in round
  2, or upheld by T) with the reviewers that stand behind each; unconfirmed minor
  findings are recorded and not in the label;
- corrected handoff: written by one reviewer (the one with the most confirmed
  claim findings, else A) from the confirmed set, recorded with `corrected_by`.

The result is a `panels` row, not a `reviews` row: it has no single reviewer or
model.

### Claim handling

A claim finding with `supported=false` found by one reviewer is not dropped when
the other reviewer did not report it. The attempt stays out of `sft.jsonl`
(today's rule is no unsupported claim, `dataset.rs:153`) unless the claim
finding is refuted: the other reviewer disagreed with it with evidence in round
2 and its author withdrew it, or T rejected it. Claim text is never matched
exactly across reviewers to decide this; the exchange puts every unconfirmed
unsupported claim in front of the other reviewer when an exchange happens, and
otherwise it stays unrefuted. The cost is lost SFT positives, not wrong labels.

### Post-verdict actions

- accept: the panel completes the task with `complete_task` (state `done`).
- reject: the panel records a handoff on the task listing the confirmed
  findings (the corrected handoff text plus the findings), releases the lease and
  redispatches (the dispatch prompt includes the latest handoff,
  `crates/autobahn-client/src/dispatch.rs:560`). The worker is chosen by the
  session's `dispatch_policy`. The attempt that was rejected is not touched.
- After the third panel on a task with result `reject`, the task is not
  redispatched and escalates to the owner. No attention list exists at
  origin/main (a search for "attention" in the code and docs finds none), so
  the escalation sets the task `blocked` with a note naming the three panels
  until one exists (open question 1).
- `needs_human` (see "Failure handling"): the task stays in `review` and the
  lease is released with a note.

## Where it runs

Version 1: in autobahn-client, started by a `review_panel` tool call from the
per-project interactive session, as a background task of the client process. The
client already holds job state in memory for dispatch (`dispatch.rs:317`) and
resumes pending uploads at start (`main.rs:90`); a panel has the same lifetime and
resume rule: at start the client reads `running` panels from the server and
continues from the last completed round, since each round's reviews are already
posted.

The server stores and validates; it does not compute agreement or choose
reviewers. Both are pure functions in a new crate, `autobahn-panel` (depends on
`autobahn-types`), behind traits for launching a reviewer, calling the judge and
reading the clock. Tests use scripted reviewers and a scripted judge, and the
long-running runner can call the same code unchanged: all panel state is on the
server, so the runner needs no data model change.

Attempts come only from dispatch today: `record_attempt` is called by the
client's upload after a job ends (`dispatch.rs:980`) and by nothing else in the
client. `review_panel` therefore takes the attempt id of a dispatched job.

### Trigger and pending uploads

The attempt id exists only after the upload succeeds. A job stays `running` until
the upload succeeds or its tries end (`dispatch.rs:978`), and a failed upload
leaves `attempt.pending.json` (`dispatch.rs:58`), retried at the next client start
(`dispatch.rs:1021`). The panel is triggered when `wait_job` reports the job
succeeded with an `attempt` id. A job without one gets no panel and no `panels`
row (`panels.attempt_id` is `NOT NULL`): `review_panel` refuses it, says the
upload is pending, and the session calls it again with the id from `job_status`
once the pending file is uploaded. The task stays in `review` without a lease
meanwhile.

A second panel on an attempt with a panel in `running`, `agreed` or `tiebroken` is
refused. A re-run after `failed` or `needs_human` is a new panel row; the earlier
one stays.

### Task ownership

Dispatch releases the task to `review` with no lease when the worker finishes
(`dispatch.rs:1337`). `claim_task` works on a task in `review` and keeps the state
(`tasks.rs:331`). The panel claims the lease as a dedicated panel actor (token in
the client's `[panel]` config), renews it each round, and releases it in the
post-verdict action. While it is held, `complete_task` from another actor is
refused (`tasks.rs:486`), and so is `release_task` without `force=true`
(`tasks.rs:425`). `dispatch` refuses a leased task (`dispatch.rs:331`), so the
panel releases the lease before redispatching. If the client stops, the lease
expires after 30 minutes (`tasks.rs:21`), the task stays in `review`, and the next
session resumes the panel.

### Reviewer jobs

A reviewer job reuses dispatch's process handling (process group, timeout,
environment allowlist, billing policy, token resolution; `config.rs:101`) and
differs from a worker job as follows:

- No `claim_task`: the panel holds the lease. No branch, no push, no handoff
  file, no attempt upload.
- Several jobs run on one task at once: dispatch's one-job-per-task check
  (`dispatch.rs:317`) covers workers; reviewer jobs are keyed by (panel, slot).
- A detached worktree at `commit_sha` with the remotes removed, source files made
  read-only, and build output directed to the job directory (for example
  `CARGO_TARGET_DIR`). When the job ends the client checks `git status
  --porcelain` for tracked changes; a modified tree makes the review invalid.
- The reviewer writes its structured review to a file named in the prompt, as a
  worker writes its handoff; the client validates it and posts it under the
  reviewer's own actor token.

The client renders the reviewer prompt from a template, so its version follows
the AB-42 rule for client-rendered prompts (`docs/design.md:595`): the sha256 of
the render for sentinel values (each input present, absent or padded), each
render length-prefixed, every sentinel containing every placeholder. The general
prompt and each section have their own name and version; the review records the
general one in `prompt_template`/`prompt_template_version` and the sections in
`prompt_sections`. A reviewer that is not client-rendered (a session following a
skill) uses the file-hash rule at `docs/design.md:798`.

### Reviewer guard

`AUTOBAHN_WORKER` makes the client refuse `pickup`, `checkpoint` and `dispatch`
(`mcp.rs:169,203,254`). Reviewer jobs get `AUTOBAHN_WORKER=<job id>` too, and the
guard is extended to also refuse `review_panel`. The client cannot stop an agent
calling the HTTP server's tools with the token its own profile holds
(`docs/design.md:467`). Server-side limits close the cases that matter:

- `complete_task` and `release_task` on the panel's task from any actor other
  than the lease holder are already refused (`tasks.rs:486`, `tasks.rs:425`;
  `release_task` accepts `force=true`, so the panel actor's token must stay out
  of reviewer environments). `write_handoff` by a non-holder is refused unless that actor was the last
  claimant with no successor (`service/handoffs.rs:253-262`), and the panel
  actor is the successor.
- While a panel is `running` on an attempt, the server refuses a
  `review_attempt` on that attempt from any non-human actor that is not that
  panel's member, and refuses a member's review without the member's panel id.
- Panel writes go through new tools (`record_panel`, `record_panel_review`), not
  new optional fields on `review_attempt` (see "Compatibility").

### Failure handling

- A reviewer job fails or times out: retry once; then replace with another
  eligible reviewer and record the substitution (`panel_members.replaced`). Fewer
  than two valid round 1 reviews: `needs_human`.
- A rate limit or outage that fails every reviewer of one provider: the
  substitute is a reviewer of a different provider when one is eligible,
  otherwise the panel goes to `needs_human` after the one retry. The client has
  no rate limit or queue of its own (`dispatch.rs` has none), so provider limits
  surface as job failures.
- A round 2 job fails (after its retry): the member's round 1 review stays its
  final one, with no stances, so the other reviewer's findings it did not
  address stay unconfirmed. A tiebreaker job failing twice: `needs_human`.
- A client crash mid-panel: see the resume rule above. Reviews already posted
  are not re-requested.
- Panel status: `running`, `agreed`, `tiebroken`, `needs_human`, `failed`.

### Compatibility

- New client, old server: panel writes call tools the old server lacks and fail
  loudly. `NewReview` ignores unknown fields (`autobahn-types/src/lib.rs:267`
  has no `deny_unknown_fields`), so a field added to `review_attempt` would be
  stored as an ordinary review and corrupt labels; hence the new tools.
- Old client, new server: unchanged.
- New client config keys (`[reviewers.*]`, `[panel]`) on an old client: `Config`
  is `deny_unknown_fields` (`config.rs:75`), so the old client fails at start.
  Upgrade clients before adding the keys.
- Rollback of migration 0007: it only adds nullable or defaulted columns and
  tables, so the old server's inserts still work. The migrator (`service/mod.rs:79`)
  may refuse a database with an applied migration the binary lacks; this was not
  tested. The path that does not depend on it is restoring the pre-migration
  backup, which loses panel rows written since.

## Change tags and prompts

Each attempt is tagged when its panel starts and can be re-tagged later.
Languages come from file extensions and paths by a versioned table in code
(`lang_map_version`), without a model: every language with at least 10% of
changed lines, else the top one; a docs-only change is `docs`. Domain tags
(concurrency, network protocol, storage, frontend, algorithm, build/CI, docs)
come from a light model given the task title, file list, diffstat and the first
300 changed lines; it returns tags from the closed set with a one-line reason,
and anything outside the set is dropped and counted. Both are stored in
`change_tags` under the `classifications` row that produced them (source, model,
prompt template and version, `lang_map_version`, time). A reclassification is a
new row and the old one stays, so the two can be compared. A cell is a
(language, domain) pair; a change belongs to every cell its tags form, and
outcomes are attributed to cells at query time.

Prompts: one general reviewer prompt (`review/general`) and one appended section
per domain tag (`review/section/<tag>`), each with its own version, both
recorded on the review. Each section is A/B-tested against the general prompt
alone for the same model within its cells, against an A-vs-A noise floor, with
precision and miss rate reported separately. That analysis is task 12; the
review records the sections from day one.

## Outcomes recorded from day one

Per finding, as append-only `finding_outcomes`: `reproduced` / `not_reproduced`
with a source (`self`, the weakest; `peer`, the other reviewer or T; `client`, a
later re-run of `repro.command`); `confirmed` with basis `independent` (matched
in round 1) or `exchange` (not equal strength); `upheld` / `refuted` by T;
`human_upheld` / `human_refuted` by a human review.

Misses (a defect in code the panel passed) need a link from a later event to the
attempt:

- `attempts.landed_sha` and `landed_at` hold the commit on the default branch
  that contains the change (the squash commit for a squash merge). The client
  records them when the task completes or when it sees the branch merged.
  Without them a later event cannot be mapped to an attempt.
- A `miss` outcome is written only for a revert whose message `This reverts
  commit X` names a commit in the attempt, or a fix task whose handoff or
  description names the earlier task or attempt. Blame-only overlaps are not
  recorded. A post-merge CI failure at `landed_sha` is recorded as `ci_failure`
  and counts as a miss only together with one of those two.
- Credit is derived: every member whose final verdict was `accept` missed it; on
  a rejected attempt, the members that did not report a finding at the lines the
  fix touches.
- An accepted attempt is clean after a maturity window with no miss (30 days
  after `landed_sha`, a guess); before then its outcome is pending.

The miss rate is a lower bound: a defect nobody finds produces no event, and a
fix is linkable only if the project runs its fixes through autobahn.

## Capitulation

A flip is a `panel_changes` row. `toward_final` is set later from the first
available truth: a human review, T's decision, a later miss, or a clean maturity
window; a flip toward it is right, away from it wrong, unknown until a truth
exists. Per (model, prompt version, sections) the report (task 11) shows flips
with and without cited evidence and their right and wrong counts. If
unsupported flips are usually wrong, a later version refuses them.

Only panels that failed to agree reach T, so T-based truth covers hard cases
only. Flips that produced agreement are measured by sending a sampled share of
panels that agreed after a flip to T (`panels.audit=1`), and about 5% of
unanimous accepts, which also measures shared misses before the maturity window
closes. Both rates are config values.

## Selection

The client picks A and B from the configured reviewers. Always: A and B differ in
model if two are available; neither is the attempt's worker model if an
alternative exists; neither uses the worker's actor. Every selection is a
`selections` row with the policy, cell, each candidate's probability and the
seed, so choices can be audited and evaluated off-policy later.

Version 1 is `uniform` over eligible reviewers. A bandit (Thompson sampling per
tag cell, a floor of uniform exploration so thin cells keep being sampled, a
prior from the parent cell, and a minimum sample count before data decides) is
task 13 and is switched on per cell once the cell has enough closed panels. Its
reward is deferred and not designed here.

## Data model

Migration `0007_review_panel.sql`. Timestamps are Unix milliseconds. Existing
columns are unchanged.

Columns added to existing tables:

- `reviews`: `panel_id` (null outside a panel), `round` (1, 2 or 3), `revises`
  (the member's earlier review), `prompt_sections` (JSON `[{name, version}]`),
  `content_notes` (JSON array, default `'[]'`).
- `attempts`: `landed_sha`, `landed_at`.

New tables (ids are text; every table has `created_at` unless it is a join
table):

| Table | Columns beyond ids and references |
| --- | --- |
| `panels` | `attempt_id`; `status` in (`running`, `agreed`, `tiebroken`, `needs_human`, `failed`); `agreement` in (`independent`, `exchange`, `tiebreak`); `result_verdict`; `same_model`; `audit` (sent to T although agreed); `policy` (JSON: thresholds, code version); `started_at`, `finished_at`, `heartbeat_at` |
| `panel_members` | `panel_id`, `slot` in (`a`, `b`, `tiebreak`), `actor_id`, `agent`, `model`, `prompt_template`, `prompt_template_version`, `prompt_sections`, `selection_id`, `replaced`, `input_tokens`, `output_tokens`, `duration_ms` |
| `findings` | `review_id`, `ordinal`, `kind`, `severity`, `class`, `file`, `line_start`, `line_end`, `summary`, `scenario`, `evidence`, `repro` (JSON), `reproduced` (self-reported), `claim`, `supported` |
| `finding_clusters` | `panel_id`; `status` in (`confirmed`, `upheld`, `refuted`, `disputed`, `unconfirmed`); `basis` in (`independent`, `exchange`, `tiebreak`, `human`, `none`) |
| `finding_cluster_members` | `cluster_id`, `finding_id`, `matched_by` (`code` or `light:<model>:<template version>`) |
| `finding_stances` | `review_id` (the round 2 review), `finding_id`, `stance` in (`agree`, `disagree`, `cannot_verify`), `evidence` |
| `panel_changes` | `panel_id`, `member_id`, `subject` in (`verdict`, `withdrew_own`, `agreed_other`), `finding_id`, `from_value`, `to_value`, `new_evidence` (null: none cited), `toward_final`, `truth_basis` (`human`, `tiebreak`, `outcome`) |
| `finding_outcomes` | `finding_id` (null for an attempt-level outcome), `attempt_id`, `kind` in (`reproduced`, `not_reproduced`, `confirmed`, `upheld`, `refuted`, `human_upheld`, `human_refuted`, `miss`, `ci_failure`), `source`, `ref` (JSON) |
| `classifications` | `attempt_id`, `source` (`paths`, `model`), `model`, `prompt_template`, `prompt_template_version`, `lang_map_version`, `output` |
| `change_tags` | `classification_id`, `attempt_id`, `kind` (`language`, `domain`), `tag`, `weight` (share of changed lines, languages only) |
| `selections` | `attempt_id`, `role`, `policy` (`uniform`, `fixed`, `thompson`), `cell`, `candidates` (JSON `[{arm, probability}]`), `seed` |

Member reviews are `reviews` rows with a `panel_id`, so `list_attempts`
(`training.rs:501`) keeps returning them. `reviews.findings` (a JSON array of
strings) stays and is filled with the summaries; `findings` exists because a
finding needs an identity to be matched, disputed and scored. `list_attempts`
returns the new columns, and the `delegate` skill is updated to read the panel
result before the newest review.

Metrics. `autobahn_reviews_total` counts every row of `reviews` for an attempt
(`crates/autobahn-server/src/metrics.rs:75-93`; its help text says "an attempt
can have several"). With panels each member review would add to it and the
series would jump with no change in review practice. Its query gains
`WHERE r.panel_id IS NULL`, so it keeps counting reviews outside panels, and a
new `autobahn_panels_total` series (by status and agreement path) and
`autobahn_panel_changes_total` (flips with and without cited evidence) are added
with the same label rule and project exclusion as the existing series
(`metrics.rs:19`).

## Privacy

One rule for findings and claim evidence. Summaries (finding `summary`, claim
text, `supported`, severity, class, file and line range) are stored for every
customer, as `reviews.findings` and `claims` are today. Code-quoting text
(`evidence`, a `scenario` that quotes code, `repro.output`, claim `evidence`) is
stored only when the project's effective training setting is in; otherwise it is
dropped and `reviews.content_notes` (new; `reviews` has none today,
`0003_training.sql`) records what was dropped.

This tightens today's handling: claim `evidence` is stored for every customer now
(`training.rs:610` inserts it without checking the customer). Existing rows keep
their text; the export reads opted-in customers only and is unaffected. Until the
per-project setting exists the effective setting is the customer's
(`customers.training_opt_in`, `training.rs:360`). Tags, selections, outcomes and
member rows carry no code and are stored for every customer. Planted-defect
canaries run only where the effective setting is in.

## Human review

A human review is a `review_attempt` from an actor whose `actors.kind` is `human`
(`0001_init.sql:14`); no `human` column. Today `review_attempt` requires an agent
with a model (`training.rs:531`); that check is relaxed for human actors.

- Label authority for an attempt: the newest human review, else the panel
  result, else the newest review without a panel id. This replaces "the newest
  review" at `dataset.rs:132` (see "Training labels").
- Override: the human verdict is the label. The panel result is not rewritten
  and no `overridden` status is added; "overridden" is derived by comparing the
  panel's verdict with the newest human review.
- Scoring: the human verdict is truth for the panel verdict and outranks T. A
  human review that passes structured findings (the `findings` shape above)
  gives `human_upheld` for panel findings it repeats, `human_refuted` for ones it
  rejects, and a miss (`source=human`) for findings it adds that no member
  raised. A human review with free-text findings only scores the verdict.
- A human review that arrives first does not suppress the panel: it runs in the
  background and is scored against the human verdict.
- `needs_human` is set when a panel cannot finish (fewer than two valid reviews,
  T failing twice). The task stays in `review`.

## Cost and latency per change

No panel has been run; the experiment and the first 50 panels measure these
inputs. R: one full review. E: one exchange revision. J: one judge call. T: the
tiebreaker. C: tagging. p1: share of panels that reach round 2. p2: share that
then reach T.

```
cost    = C + 2R + J + p1 (2E + J) + p2 T  (+ audit shares of T)
latency = max(R_A, R_B) + J + p1 (max(E_A, E_B) + J) + p2 T_time
```

Reviews run in parallel, so the happy path is about twice the tokens of one
review at about the same wall time plus the judge call. A fresh job per exchange
puts E close to R. T is the largest call, so p2 matters most. Two Claude
reviewers bill the dispatching profile's subscription twice per change. Tokens
and duration per member are recorded in `panel_members`; the first 50 panels set
the size threshold that replaces "every change".

## Training labels

Today the export labels an attempt by its newest review (`dataset.rs:132`),
writes `labeled_by` as that review's reviewer model (`dataset.rs:146`), applies
`--exclude-model` to the reviewer's model only for `claims.jsonl`
(`dataset.rs:789`) and to the corrector's only for `dpo_handoff.jsonl`
(`dataset.rs:762`), and does not filter `labeled_by` (`dataset.rs:26-29`). None
of that changes for single reviews, and no existing field changes meaning.

- Label resolution replaces `latest()` with the order in "Human review". A
  review with a `panel_id` is never a label by itself; the panel result is.
- A panel label has `labeled_by` null (no single model) and new fields
  `label_source` (`human`, `panel`, `single`), `agreement` (`independent`,
  `exchange`, `tiebreak`, `human`) and `labeled_by_models` (every member that
  contributed). Consumers that read `labeled_by` see null for panel labels.
- `is_good` (`dataset.rs:153`) for a panel label: result `accept`, the handoff's
  claims checked, and no unrefuted unsupported claim finding.
- `claims.jsonl` from a panel is dropped by `--exclude-model` when any member
  that stood behind a claim finding is excluded, as for a single reviewer today.
  `dpo_handoff.jsonl` uses the corrector as today.
- New option `--min-agreement independent|exchange|tiebreak`; the default keeps
  everything.

Order of steps: the migration and the export change ship in one task (task 2),
before anything writes a member review, so `latest()` cannot pick a member
review. Panel writes use new server tools that an older server rejects (see
"Compatibility").

Further files (`findings.jsonl`, `misses.jsonl`, `exchange.jsonl`,
`panels.jsonl`) are task 14; their data is recorded from day one. Rows whose
truth is pending are counted under `pending` in the manifest. Label quality
order for a consumer: human, independent agreement, exchange agreement,
tiebreak.

## Minimum first implementation

After the experiment's GO, tasks 2, 3 and 4, with `landed_sha` recording from
task 7: tables and export change together; exact-match code matching only;
rounds 1 to 3, post-verdict actions and resume in the client; language tags by
path; uniform selection with the selection record; flip and outcome rows.

Left out and its cost: the light model (reworded findings become disputes, which
raises the share of panels that go to round 2 and T, a cost and not a wrong
result); domain tags; prompt sections and their A/B; the bandit; miss detectors;
the extra export files.

## Follow-up tasks

All depend on AB-42 (merged).

1. **Experiment.** Run the panel on about 30 reviewed attempts and
   planted-defect copies as in "Success criterion"; record GO or NO-GO in the
   project docs. Depends on: none.
2. **Schema, types and export labels.** Migration 0007, types, the new
   `record_panel` tools, `review_attempt` relaxed for human actors, label
   resolution, `label_source`, `--min-agreement`, the metrics change; tests that
   old reviews and existing exports are unchanged. Depends on: 1 (GO).
3. **`autobahn-panel` crate.** Consistency check, matching, agreement, result,
   flip detection; property tests with scripted reviewers, on the simulator
   (AB-41) when it exists. Depends on: 2.
4. **Client reviewer orchestrator.** `[reviewers.*]` and `[panel]` config,
   reviewer jobs and guard, rounds 1 to 3, failure handling, resume, the panel
   lease, `review_panel`, uniform selection, language tags, post-verdict actions.
   Depends on: 2, 3; escalation depends on the attention list (question 1).
5. **Per-project training setting** (separate task, already filed). Customer
   opt-in overridable per project in either direction. Depends on: none. Until it
   lands the privacy rule uses the customer setting and canaries wait.
6. **Canaries.** Planted-defect copies through the panel as a standing recall
   measure, opted-in projects only. Depends on: 4, 5.
7. **Landing and miss links.** `landed_sha`/`landed_at`, revert and fix-task
   detectors, the maturity window. Depends on: 4.
8. **Light models.** `light` role, match judge and post-exchange judge, decisions
   recorded with model and template version. Depends on: 3, 4.
9. **Local runner** (separate task, already filed). A long-running process that
   owns dispatch and panels and outlives sessions. Depends on: 4.
10. **Domain tagging.** Classifier, closed set, reclassification comparison.
    Depends on: 8.
11. **Flips and reviewer report.** `toward_final`, audit samples to T, per-(model,
    prompt) report and metrics. Depends on: 4; fuller truth with 7.
12. **Prompt sections and A/B.** Templates, composition, noise floor, comparison
    report. Depends on: 4, 10.
13. **Bandit selection.** Thompson policy per cell above a sample threshold; the
    reward is designed in this task. Depends on: 7, 10, 11, 12.
14. **Training export files.** `findings`, `misses`, `exchange`, `panels`.
    Depends on: 2, 7, 11.

## Open questions for the owner

1. Attention list. No such list exists at origin/main. What is it, and is
   `blocked` with a note an acceptable stand-in until it does?
2. Claim handling. The proposal keeps an attempt out of SFT whenever an unsupported
   claim finding is unrefuted, even if only one reviewer raised it, which trades
   SFT positives for label correctness. Acceptable, or should an unmatched
   unsupported claim force the exchange?
3. Planted defects. Who writes them (a model, by hand), and what rule keeps them
   from being easier to find than real defects? The GO bar depends on it.
4. Experiment budget. Which models are the two reviewers, and does the 3x cost
   limit include a tiebreaker (the experiment's panel arm excludes it)?
5. Redispatch worker. After a reject the session's `dispatch_policy` picks the
   worker, which can be the same worker that was rejected. Should the policy
   prefer a different one after a rejection?
6. Same-model panels need two reviewer prompt versions. Who writes the second
   version, and is one prompt with a changed review order enough to count as
   different?
7. Maturity window. 30 days is a guess. Set it from the first merged changes'
   fix-task latency instead?
