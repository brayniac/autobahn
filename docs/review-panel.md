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

Before any panel code is built, a scripted experiment decides whether the
panel is worth building (follow-up task 1):

- Inputs: about 30 attempts that already have a review, plus copies of them
  with known planted defects (a defect written into the diff that the original
  did not have, with its location recorded). Only attempts from projects whose
  effective training setting is in (see "Privacy") are used.
- Arms: each reviewer alone on the originals and on the copies (every reviewer
  run twice on the copies to measure run-to-run noise), and the full panel
  (two reviewers plus the exchange, no tiebreaker) on the same inputs.
- Measures: planted defects caught, false rejects on the unmodified originals,
  flips and whether each flip moved toward the planted truth, and tokens and
  wall time per arm. The existing single reviews are compared with the panel
  on the originals (agreement on verdict and on findings).
- GO: the panel catches at least 20% more planted defects than the best single
  reviewer, at no more than 3 times that reviewer's cost.
- NO-GO: below either bar, the panel shape is rethought before any later task
  starts. Results of the first runs (including a null result) are written to
  the docs of the project.
- Prediction stated before running: round 2 catches defects that one reviewer
  missed only if the other reviewer's evidence changes a verdict. If flips
  without cited evidence are the main source of extra catches, the gain is
  capitulation and the GO decision must not count it.

Non-goals: ranking human reviewers; training reviewer models (the export only
produces labels); a cost-aware bandit reward (deferred); a server-side
orchestrator; changing how a worker is dispatched other than the post-verdict
redispatch below.

## Decisions

Recorded from the owner, 2026-12-01.

- Where it runs: version 1 runs from the per-project interactive session, the
  same lifetime dispatch has today. A long-running local runner that owns
  dispatch and panels and outlives sessions is a separate task and is the path
  to autonomy. The panel logic is written so it can move there (see "Where it
  runs").
- Experiment first, with the GO bar above.
- Canaries (planted defects) are core, allowed only where the project's
  effective training setting is in. The setting is customer-level opt-in,
  overridable per project in either direction (a separate task). brayniac is an
  ordinary customer.
- After the verdict: accept completes the task; reject redispatches with the
  findings; after 3 rejected rounds the task escalates to the owner. The panel
  holds the task while it runs.
- An unmatched blocking finding with agreeing verdicts goes to the exchange to
  be confirmed.
- With one strong model available, the panel runs two instances with different
  reviewer prompt versions and is recorded as a same-model panel.
- Minor findings: only confirmed ones enter the label; unconfirmed ones are
  recorded.
- A flip without new evidence is recorded, not refused.
- Scope: every change gets a panel for the first 50 panels; then a size
  threshold set from their cost data.
- Privacy: one rule for findings and claim evidence (see "Privacy"). It
  tightens today's claim handling.
- Tiebreaker: Claude Opus until there is data, then rotated by measured
  accuracy; never the tiebreaker for a panel it reviewed in.
- Audit: panels that agreed after a flip are sent to the tiebreaker at a
  sampled rate, and about 5% of unanimous accepts are as well.
- Misses: a miss counts only on a revert or on a fix task that names the
  earlier task. Blame-only links are ignored. No routine human task.
- A human review that comes first suppresses nothing: the panel still runs in
  the background and is scored against the human verdict.
- The bandit reward is deferred and not designed here.

## Terms

- Reviewer: a (model, prompt template version, prompt sections) triple, plus the
  agent that runs it. Two runs of one triple are one reviewer.
- Change: the attempt under review: the diff from `base_commit` to `commit_sha`,
  the task and the worker's handoff.
- Finding: one claimed problem with a file and line range, a failure scenario
  and evidence. A claim check (`ClaimCheck`, `crates/autobahn-types/src/lib.rs:255`)
  is a finding of kind `claim` with `supported=false` as the problem.
- Member: one of the reviewers in a panel, slot `a`, `b` or `tiebreak`.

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

Verdict comparison is `a.verdict == b.verdict`. No model is involved.

Finding matching decides which findings of A and B name the same defect.

Code only matches a pair when both findings have kind `defect`, the same file,
the same `class` and identical `(line_start, line_end)`, or both have kind
`claim` and identical claim text after whitespace and case normalisation.
Findings on nearby but not identical lines are never merged by code: two
defects can sit on adjacent lines. Everything else is unmatched.

The light model, when present, gets candidate pairs (same file, ranges within 5
lines of each other or overlapping, any class; any two claim findings) and
answers one question per pair, "do these two findings describe the same defect,
yes or no", with a one-line reason. It never sees verdicts and never produces
one. Without the light model (version 1) nothing beyond the exact rule above
matches, and the exchange resolves the rest. The exchange does not need
matching: a stance names the other reviewer's finding by id.

Severity within a matched pair: the pair exists as one finding; its severity is
`blocking` only when both rated it blocking. A split rating (one blocking, one
minor) makes the pair a disputed finding, which is a dispute like an unmatched
blocking finding.

Agreement after round 1: the verdicts are equal and every blocking finding of
either reviewer is in a matched pair rated blocking by both. Unmatched minor
findings do not force an exchange; they are recorded as unconfirmed and stay
out of the label. Unmatched claim findings do not force an exchange either (see
"Claim handling").

An unmatched blocking finding forces the exchange even when both verdicts are
`reject`. Two reviewers that reject for different real bugs therefore keep both
bugs: each checks the other's bug in round 2.

### 3. Exchange

Each reviewer gets a fresh job with the diff, the handoff, its own round 1 review
and the other reviewer's structured review (verdict, and for each finding id,
severity, file, lines, summary, scenario, evidence and repro; not prose,
confidence language, model name or prompt). It may revise once. Only evidence
is visible to respond to, which is the main control against capitulation.

The revision returns the verdict (may change), for each own finding keep or
withdraw with a reason, for each of the other's findings agree, disagree or
cannot_verify with evidence (file:line, command and output), new findings, and
for each changed item the new evidence that caused the change.

Every change is a row in `panel_changes` (a verdict change, a withdrawn own
finding, an `agree` on a finding the reviewer had not raised), with whether new
evidence was cited. A change with no new evidence is flagged and recorded. It is
not refused in version 1. Each (model, prompt, sections) gets a flips report
later (task 11); version 1 records the rows.

### 4. Judge

After the exchange a light model re-runs the matching question over the revised
findings and answers, for each stance, "does this stance address that finding".
Code then decides:

- agreed: verdicts equal; every blocking finding is matched, agreed by the other
  reviewer (stance `agree`), or withdrawn by its author;
- not agreed: verdicts differ, a `disagree` stance was kept by its author, or a
  blocking finding has only `cannot_verify` stances.

`cannot_verify` on a minor finding leaves it unconfirmed. The judge returns
match decisions only. Malformed output is retried once, then counted as "no
matches", which can only add disputes and so a tiebreaker, never a false
agreement.

### 5. Tiebreaker

T decides the disputed items only: the verdict if it differs, and each disputed
finding (uphold or reject, with evidence and an attempt to reproduce). T sees
both final reviews and the exchange record. T is Claude Opus until there is
accuracy data, then chosen among eligible strong reviewers by measured accuracy
(rotation), and is never a member of the panel it decides. T's output follows
the same consistency rule. T is not ground truth: its decisions are recorded as
`upheld` or `refuted` and scored the same way as any reviewer's later.

### 6. Result

- verdict: the shared verdict if agreed, else T's;
- findings: the union of confirmed findings (matched in round 1, agreed in round
  2, or upheld by T), each with the reviewers that stand behind it. Unconfirmed
  minor findings are recorded and are not in the label;
- corrected handoff: one reviewer (the one with the most confirmed claim
  findings, else A) writes it from the confirmed set; recorded with
  `corrected_by`.

The result lives in `panels`, not in a `reviews` row: it has no single reviewer
and no model.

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
- 3 rejected rounds on one task (counting panels whose result is `reject`
  since the task last entered `in_progress` from a human action): the task is
  not redispatched. It escalates to the owner. No attention list exists at
  origin/main (a search for "attention" in the code and docs finds none), so the
  escalation sets the task `blocked` with a note linking the three panels until
  one exists (open question 1).
- `needs_human` (see "Failure handling"): the task stays in `review` and the
  lease is released with a note.

## Where it runs

Version 1: in autobahn-client, started by a `review_panel` MCP tool call from the
per-project interactive session, as a background task of the client process. The
client already holds job state in memory for dispatch
(`dispatch.rs:317`) and resumes pending uploads at start (`main.rs:90`); a panel
has the same lifetime and the same resume rule: at client start it reads panels
with status `running` from the server and continues from the last completed
round (each round's reviews are already posted).

The server stores and validates and does not compute agreement or choose
reviewers. Both are pure functions in a new crate, `autobahn-panel` (depends on
`autobahn-types`), driven through traits for launching a reviewer, calling the
judge and reading the clock, so tests use scripted reviewers and a scripted judge
and so the long-running runner can call the same code without change. The runner
path needs nothing in the data model: all state is already on the server.

Today attempts come only from dispatch: `record_attempt` is called by the
client's upload after a job ends (`dispatch.rs:980`); no other caller exists in
the client. So `review_panel` takes an attempt id from a dispatched job and has
no case for interactive-session work.

### Trigger and pending uploads

The attempt id exists only after the upload succeeds. A job stays `running`
until the upload succeeds or its tries end (`dispatch.rs:978`), and a failed
upload leaves `attempt.pending.json` (`dispatch.rs:58`) that the client retries at
the next start (`dispatch.rs:1021`). The panel is triggered when `wait_job`
reports the job succeeded with an `attempt` id. A job with no attempt id gets no
panel and no `panels` row (`panels.attempt_id` is `NOT NULL`); `review_panel`
refuses it and says the upload is pending. After the pending file is uploaded the
session calls `review_panel` with the id from `job_status`.

A second panel on an attempt that has a panel in `running`, `agreed` or
`tiebroken` is refused. A re-run after `failed` or `needs_human` is allowed and
is a new panel row; the earlier one stays.

### Task ownership

Dispatch releases the task to `review` with no lease holder when the worker
finishes (`dispatch.rs:1337`). `claim_task` works on a task in `review` and keeps
the state (`tasks.rs:331`). The panel claims the lease as a dedicated panel actor
(token in the client's `[panel]` config), renews it with every round, and
releases it in the post-verdict action. While it is held, `complete_task` from
another actor is refused by the server (`tasks.rs:486`), and so is
`release_task` without `force=true` (`tasks.rs:425`).
`dispatch` refuses a leased task (`dispatch.rs:331`), which is why the panel
releases the lease before redispatch. A client that stops leaves the lease to
expire (30 minutes, `tasks.rs:21`); the task stays in `review` and the panel is
resumed by the next session.

### Reviewer jobs

A reviewer job reuses dispatch's process handling (process group, timeout,
environment allowlist, billing policy, token resolution; `config.rs:101`) and
differs from a worker job as follows:

- No `claim_task`: the panel holds the lease. No branch, no push, no handoff
  file, no attempt upload.
- Several jobs run on one task at once. Dispatch's one-job-per-task check
  (`dispatch.rs:317`) is for workers; reviewer jobs are keyed by (panel, slot).
- A detached worktree at `commit_sha` with the remotes removed, source files made
  read-only, and build output directed to the job directory (for example
  `CARGO_TARGET_DIR`). When the job ends the client checks `git status
  --porcelain` for tracked changes; a modified tree makes the review invalid.
- The reviewer writes its structured review to a file named in the prompt, as a
  worker writes its handoff; the client validates it and posts it under the
  reviewer's own actor token.

The reviewer prompt is rendered by the client from a template, so its version
follows the AB-42 rule for client-rendered prompts (`docs/design.md:595`): the
sha256 of the render output for sentinel values (title, file list, diff,
handoff each present, absent or padded), each render length-prefixed, every
sentinel containing every placeholder. The general prompt and each domain
section have their own name and version; a review records the general one in
`prompt_template`/`prompt_template_version` and the sections in
`prompt_sections`. A reviewer that is not client-rendered (a session following
a skill) uses the file hash rule at `docs/design.md:798`.

### Reviewer guard

`AUTOBAHN_WORKER` makes the client refuse `pickup`, `checkpoint` and `dispatch`
(`mcp.rs:169,203,254`). Reviewer jobs get `AUTOBAHN_WORKER=<job id>` too, and the
guard is extended to also refuse `review_panel`. The client cannot stop an agent
calling the HTTP server's tools with the token its own profile holds
(`docs/design.md:467`). Server-side limits close the cases that matter:

- `complete_task` and `release_task` on the panel's task from any actor other
  than the lease holder are already refused (`tasks.rs:486`, `tasks.rs:425`;
  `release_task` accepts `force=true`, so the panel actor's token must stay out
  of reviewer environments). `write_handoff` by a non-holder is refused while
  a live lease exists (`service/handoffs.rs:253-262`).
- While a panel is `running` on an attempt, the server refuses a
  `review_attempt` on that attempt from any non-human actor that is not that
  panel's member, and refuses a member's review without the member's panel id.
- Panel writes go through new tools (`record_panel`, `record_panel_review`), not
  new optional fields on `review_attempt` (see "Compatibility").

### Failure handling

- A reviewer job fails or times out: retry once; then replace with another
  eligible reviewer and record the substitution (`panel_members.replaced`). Fewer
  than two valid round 1 reviews: `needs_human`.
- A rate limit or outage failing every reviewer of one provider: the substitute
  must be a different provider when one is eligible. If none is, the panel
  waits at most one retry delay and then goes to `needs_human`; a same-provider
  retry is not repeated beyond the one retry. There is no client-side rate limit
  or queue today (`dispatch.rs` has none), so provider limits surface only as
  job failures.
- A round 2 job fails: that member keeps its round 1 review as its final one,
  and the panel proceeds as if the member had changed nothing and agreed with
  nothing. A tiebreaker job failure is retried once, then `needs_human`.
- A client crash mid-panel: see the resume rule above. Reviews already posted
  are not re-requested.
- Panel status: `running`, `agreed`, `tiebroken`, `needs_human`, `failed`.

### Compatibility

- New client, old server: panel writes call tools the old server does not have
  and fail loudly. `NewReview` ignores unknown fields (no `deny_unknown_fields`,
  `autobahn-types/src/lib.rs:267`), so a field added to `review_attempt` would be
  stored as an ordinary review and corrupt labels; hence the new tools.
- Old client, new server: unchanged; `review_attempt` keeps its meaning.
- New client config keys (`[reviewers.*]`, `[panel]`) on an old client: `Config`
  is `deny_unknown_fields` (`config.rs:75`), so the old client fails at start.
  Upgrade clients before adding the keys.
- Rollback of migration 0007: the migration only adds nullable columns, defaulted
  columns and tables, so the old server's inserts still work. The migrator
  (`service/mod.rs:79`) can refuse a database with an applied migration the
  binary lacks; this has not been tested. The tested path is to restore the
  pre-migration backup, which loses panel rows written since.

## Change tags

Each attempt is tagged when its panel starts and can be re-tagged later.

- Languages: from file extensions and paths by a versioned table in code
  (`lang_map_version`). No model. Every language with at least 10% of changed
  lines is a tag, else the top language. A docs-only change is tagged `docs` by
  code.
- Domain tags: concurrency, network protocol, storage, frontend, algorithm,
  build/CI, docs. A light model gets the task title, file list, diffstat and
  the first 300 changed lines and returns zero or more tags from the closed set
  with a one-line reason; anything outside the set is dropped and counted.
- Both are stored in `change_tags` under the `classifications` row that produced
  them (source, model, prompt template and version, `lang_map_version`, time). A
  reclassification is a new row; the old one stays so the two can be compared.

A cell is a (language, domain) pair. A change belongs to every cell its tags
form. Outcomes are recorded once per finding and attributed to cells at query
time.

## Prompts

One general reviewer prompt (`review/general`) plus one appended section per
domain tag (`review/section/<tag>`), each with its own version. A review
records both. Each section is A/B-tested against the general prompt alone for
the same model within the cells where its tag applies; the comparison needs an
A-vs-A noise floor and reports precision and miss rate separately. That
analysis is a later task (12); from day one the review records which sections
were in the prompt so the data exists.

## Outcomes recorded from day one

Per finding, as append-only `finding_outcomes`:

- `reproduced` / `not_reproduced`, with a source: `self` (the reviewer's claim,
  weakest), `peer` (the other reviewer or T), `client` (a later re-run of
  `repro.command`);
- `confirmed`, with basis `independent` (matched in round 1) or `exchange`
  (agreed after seeing it); the two are not equal strength;
- `upheld` / `refuted` by T; `human_upheld` / `human_refuted` by a human review.

Misses (a defect in code the panel passed) need a link from a later event to the
attempt. What is recorded now:

- `attempts.landed_sha` and `landed_at`: the commit on the default branch that
  contains the change (the squash commit for a squash merge). The client records
  them when the task completes or when it sees the branch merged. Without them a
  later event cannot be mapped to an attempt.
- A `miss` outcome is written only for (a) a revert commit whose message
  `This reverts commit X` names a commit in the attempt, or (b) a fix task
  whose handoff or description names the earlier task or attempt. Blame-only
  overlaps are not recorded as misses. Post-merge CI failures at `landed_sha`
  are recorded as `ci_failure` rows but count as a miss only with (a) or (b).
- Credit is derived, not stored: every member whose final verdict was `accept`
  missed it; for a rejected attempt, the members that did not report a finding
  at the lines the fix touches.
- An accepted attempt counts as clean after a maturity window (30 days after
  `landed_sha`, a guess) with no miss; before then its outcome is pending.

The miss rate is a lower bound: a defect nobody finds produces no event, and a
fix is linkable only if the project runs its fixes through autobahn.

## Capitulation

A flip is a `panel_changes` row. `toward_final` is set later from the first
available truth: a human review, T's decision, a later miss, or a clean maturity
window. A flip toward the final truth is right; away from it is wrong; unknown
until one exists. Per (model, prompt version, sections) the report (task 11)
shows flips with and without cited evidence and the right and wrong counts of
each. If unsupported flips are usually wrong, a later version refuses them.

Only panels that failed to agree after the exchange reach T, so T-based truth
covers only the hard cases. To measure flips that produced agreement, a sampled
share of panels that agreed after a flip is also sent to T (`panels.audit=1`),
and about 5% of unanimous accepts, to measure shared misses before the maturity
window closes. Both rates are config values; the first 50 panels set the cost.

## Selection

For each change the client picks A and B from the configured reviewers.
Constraints that always apply: A and B differ in model if two are available;
neither is the attempt's worker model if an alternative exists; neither uses the
worker's actor. Every selection is a `selections` row: policy, cell, candidates
with the probability of each, and the seed, so choices can be audited and
evaluated off-policy later.

Version 1 policy is `uniform` over eligible reviewers. A bandit policy
(Thompson sampling per tag cell, with a floor of uniform exploration so thin
cells keep being sampled, a prior borrowed from the parent cell, and a minimum
sample count before the data decides) is a later task (13). It is switched on
per cell only once the cell has enough closed panels. The reward is deferred
and is not designed here; the data it needs is the outcomes above.

## Data model

Migration `0007_review_panel.sql`. Timestamps are Unix milliseconds. Existing
columns are unchanged.

```sql
ALTER TABLE reviews  ADD COLUMN panel_id        TEXT REFERENCES panels(id);
ALTER TABLE reviews  ADD COLUMN round           INTEGER;      -- 1, 2, 3
ALTER TABLE reviews  ADD COLUMN revises         TEXT REFERENCES reviews(id);
ALTER TABLE reviews  ADD COLUMN prompt_sections TEXT;         -- JSON [{name, version}]
ALTER TABLE reviews  ADD COLUMN content_notes   TEXT NOT NULL DEFAULT '[]';
ALTER TABLE attempts ADD COLUMN landed_sha      TEXT;
ALTER TABLE attempts ADD COLUMN landed_at       INTEGER;

CREATE TABLE panels (
    id             TEXT PRIMARY KEY,
    attempt_id     TEXT NOT NULL REFERENCES attempts(id),
    status         TEXT NOT NULL CHECK (status IN
                     ('running','agreed','tiebroken','needs_human','failed')),
    agreement      TEXT CHECK (agreement IN ('independent','exchange','tiebreak')),
    result_verdict TEXT CHECK (result_verdict IN ('accept','reject')),
    same_model     INTEGER NOT NULL DEFAULT 0,
    audit          INTEGER NOT NULL DEFAULT 0,   -- sent to T although agreed
    policy         TEXT NOT NULL,                -- JSON: thresholds, code version
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER,
    heartbeat_at   INTEGER
);

CREATE TABLE panel_members (
    id TEXT PRIMARY KEY,
    panel_id TEXT NOT NULL REFERENCES panels(id),
    slot TEXT NOT NULL CHECK (slot IN ('a','b','tiebreak')),
    actor_id TEXT NOT NULL REFERENCES actors(id),
    agent TEXT NOT NULL, model TEXT NOT NULL,
    prompt_template TEXT, prompt_template_version TEXT, prompt_sections TEXT,
    selection_id TEXT REFERENCES selections(id),
    replaced INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER, output_tokens INTEGER, duration_ms INTEGER
);

-- reviews.findings (JSON strings) stays and is filled with the summaries.
CREATE TABLE findings (
    id TEXT PRIMARY KEY,
    review_id TEXT NOT NULL REFERENCES reviews(id),
    ordinal INTEGER NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('defect','claim')),
    severity TEXT NOT NULL CHECK (severity IN ('blocking','minor')),
    class TEXT NOT NULL,
    file TEXT, line_start INTEGER, line_end INTEGER,
    summary TEXT NOT NULL,
    scenario TEXT, evidence TEXT,
    repro TEXT,                    -- JSON {command, output}
    reproduced INTEGER,            -- self-reported
    claim TEXT, supported INTEGER
);

CREATE TABLE finding_clusters (
    id TEXT PRIMARY KEY,
    panel_id TEXT NOT NULL REFERENCES panels(id),
    status TEXT NOT NULL CHECK (status IN
        ('confirmed','upheld','refuted','disputed','unconfirmed')),
    basis TEXT NOT NULL CHECK (basis IN
        ('independent','exchange','tiebreak','human','none'))
);
CREATE TABLE finding_cluster_members (
    cluster_id TEXT NOT NULL REFERENCES finding_clusters(id),
    finding_id TEXT NOT NULL REFERENCES findings(id),
    matched_by TEXT NOT NULL,      -- 'code' | 'light:<model>:<template version>'
    PRIMARY KEY (cluster_id, finding_id)
);

CREATE TABLE finding_stances (   -- round 2: one reviewer on the other's finding
    review_id TEXT NOT NULL REFERENCES reviews(id),
    finding_id TEXT NOT NULL REFERENCES findings(id),
    stance TEXT NOT NULL CHECK (stance IN ('agree','disagree','cannot_verify')),
    evidence TEXT,
    PRIMARY KEY (review_id, finding_id)
);

CREATE TABLE panel_changes (     -- every changed position
    id TEXT PRIMARY KEY,
    panel_id TEXT NOT NULL REFERENCES panels(id),
    member_id TEXT NOT NULL REFERENCES panel_members(id),
    subject TEXT NOT NULL CHECK (subject IN
        ('verdict','withdrew_own','agreed_other')),
    finding_id TEXT REFERENCES findings(id),
    from_value TEXT, to_value TEXT,
    new_evidence TEXT,             -- NULL: none cited
    toward_final INTEGER,          -- NULL until a truth exists
    truth_basis TEXT,              -- human | tiebreak | outcome
    created_at INTEGER NOT NULL
);

CREATE TABLE finding_outcomes (
    id TEXT PRIMARY KEY,
    finding_id TEXT REFERENCES findings(id),
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    kind TEXT NOT NULL CHECK (kind IN
        ('reproduced','not_reproduced','confirmed','upheld','refuted',
         'human_upheld','human_refuted','miss','ci_failure')),
    source TEXT NOT NULL,          -- self|peer|client|independent|exchange|tiebreak|human|revert|fix_task|ci
    ref TEXT,                      -- JSON: fix attempt id, commit, CI run id
    created_at INTEGER NOT NULL
);

CREATE TABLE classifications (
    id TEXT PRIMARY KEY,
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    source TEXT NOT NULL CHECK (source IN ('paths','model')),
    model TEXT, prompt_template TEXT, prompt_template_version TEXT,
    lang_map_version TEXT,
    output TEXT,
    created_at INTEGER NOT NULL
);
CREATE TABLE change_tags (
    classification_id TEXT NOT NULL REFERENCES classifications(id),
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    kind TEXT NOT NULL CHECK (kind IN ('language','domain')),
    tag TEXT NOT NULL,
    weight REAL,                   -- share of changed lines; languages only
    PRIMARY KEY (classification_id, kind, tag)
);

CREATE TABLE selections (
    id TEXT PRIMARY KEY,
    attempt_id TEXT NOT NULL REFERENCES attempts(id),
    role TEXT NOT NULL,            -- a | b | tiebreak
    policy TEXT NOT NULL,          -- uniform | fixed | thompson
    cell TEXT,
    candidates TEXT NOT NULL,      -- JSON [{arm, probability}]
    seed INTEGER, created_at INTEGER NOT NULL
);
```

Member reviews are `reviews` rows (with `panel_id`) so `list_attempts`
(`training.rs:501`) keeps returning them and every reader that already works on
`reviews` still sees them. `findings` exists because a finding needs an identity
to be matched, disputed and scored; `reviews.findings` is a JSON array of
strings with nothing to point at. `list_attempts` returns the new columns and
the `delegate` skill is updated to read the panel result before the newest
review.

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
customer, as `reviews.findings` and `claims` are today. Code-quoting evidence
(`evidence`, `scenario` text that quotes code, `repro.output`, claim `evidence`)
is stored only when the project's effective training setting is in; otherwise it
is dropped, and a line in `reviews.content_notes` (new, `NOT NULL DEFAULT '[]'`;
`reviews` has none today, `0003_training.sql`) says what was dropped.

This tightens today's handling: claim `evidence` is stored for every customer
now (`training.rs:610` inserts it without checking the customer). Rows written
before the change keep their text; the export (opted-in customers only) is
unaffected.

Until the per-project setting exists the effective setting is the customer's
(`customers.training_opt_in`, `training.rs:360`). Tags, selections, outcomes and
member rows carry no code and are stored for every customer. Planted-defect
canaries are allowed only where the effective setting is in.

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
- Scoring: findings the human keeps are `human_upheld`, findings it drops are
  `human_refuted`, and findings it adds that no member raised are misses for the
  members (`source=human`). It outranks T as truth.
- A human review that arrives first does not suppress the panel: it runs in the
  background and is scored against the human verdict.
- `needs_human` is set when a panel cannot finish (fewer than two valid reviews,
  T failing twice). The task stays in `review`.

## Cost and latency per change

No panel has been run; the figures are formulas with unmeasured inputs, and the
experiment measures them. R: one full review. E: one exchange revision. J: one
light judge call. T: the tiebreaker. C: tagging. p1: share of panels that reach
round 2. p2: share that then reach T.

```
cost    = C + 2R + J + p1 (2E + J) + p2 T  (+ audit shares of T)
latency = max(R_A, R_B) + J + p1 (max(E_A, E_B) + J) + p2 T_time
```

Reviews run in parallel, so the happy path costs about twice the tokens of one
review and about the same wall time plus the judge call. A fresh job per
exchange puts E close to R. T is the largest single call, so p2 matters most.
Two Claude reviewers bill the dispatching profile's subscription twice per change
(workers bill the dispatching profile's subscription, `docs/design.md` and the
per-profile token rule). The first 50 panels set p1, p2, R and the latency
distribution, and the size threshold after them. Per-member tokens and duration
are recorded in `panel_members` for this.

## Training labels

Today the export reads the newest review of each attempt (`dataset.rs:132`),
writes `labeled_by` as that review's reviewer model (`dataset.rs:146`), and
`--exclude-model` reads the reviewer's model only for `claims.jsonl`
(`dataset.rs:789`) and the corrector's only for `dpo_handoff.jsonl`
(`dataset.rs:762`); it does not filter `labeled_by` (`dataset.rs:26-29`). None
of that changes.

Added behaviour:

- Label resolution replaces `latest()` with the authority order in "Human
  review". Reviews with a `panel_id` are never read as a label by themselves:
  the panel result (`panels.result_verdict` and the finding clusters) is.
- For a panel label the existing fields keep their names. `labeled_by` is
  null (no single model). New fields: `label_source` (`human`, `panel`,
  `single`), `agreement` (`independent`, `exchange`, `tiebreak`, `human`) and
  `labeled_by_models` (every member whose review contributed).
- `is_good` (`dataset.rs:153`) for a panel label: result `accept`, the handoff's
  claims checked, and no unrefuted unsupported claim finding.
- `claims.jsonl` from a panel: excluded by `--exclude-model` when any member
  that stood behind a claim finding is an excluded model, the same rule as
  today's single reviewer. `dpo_handoff.jsonl` uses the corrector as today.
- A new `--min-agreement independent|exchange|tiebreak` option; the default
  keeps everything, so existing invocations produce the same records for single
  reviews.

Ordering between steps: the export change and the migration ship in the same
task (task 2), before anything writes a member review. Until then no `reviews`
row has a `panel_id`, so `latest()` cannot pick a member review. The panel
writes go through the new tools, which an older server rejects (see
"Compatibility").

Further training files (`findings.jsonl` of findings with a label, `misses.jsonl`
of accepted attempts with the revert or fix that links to them, `exchange.jsonl`
of revisions that held or changed on evidence, `panels.jsonl` for selection
replay) are a later task (14). The data they need is the tables above, written
from day one. Rows whose truth is pending are counted under `pending` in the
manifest and not exported as clean or missed.

Label quality order for any consumer: human, independent agreement, exchange
agreement, tiebreak.

## Minimum first implementation

After the experiment's GO: tasks 2 to 7 below. Tables, columns and the export
change land together; `autobahn-panel` with exact-match code matching only; the
client orchestrator with rounds 1 to 3 and the post-verdict actions; language
tags by path; uniform selection with the selection record; the flips and
outcome rows.

Left out and the cost: the light model (differently worded findings become
disputes and send more panels to round 2 and T, which raises cost, not wrong
results); domain tags; prompt sections and their A/B; the bandit; miss linking
beyond recording `landed_sha`; the extra export files.

## Follow-up tasks

All depend on AB-42 (merged).

1. **Experiment.** Script and run the panel on about 30 reviewed attempts and
   planted-defect copies, as described under "Success criterion"; write the
   GO / NO-GO to the project docs. Depends on: none (uses the existing
   reviews). Needs the planted-defect projects to be opted in; with only
   customer-level opt-in that is the customer's setting.
2. **Schema, types and export labels.** Migration 0007, types, the new
   `record_panel` tools, `review_attempt` relaxed for human actors, label
   resolution, `label_source`, `--min-agreement`, metrics change. Tests:
   migration on an existing database, old reviews and existing exports
   unchanged. Depends on: 1 (GO).
3. **`autobahn-panel` crate.** Consistency check, matching, agreement, result,
   flip detection; property tests with scripted reviewers and the simulator
   (AB-41) when it exists. Depends on: 2 (types).
4. **Client reviewer orchestrator.** `[reviewers.*]` and `[panel]` config,
   reviewer jobs and guard, rounds 1 to 3, failure handling, resume, the panel
   lease, `review_panel` tool, uniform selection, language tags, post-verdict
   actions (accept, redispatch, escalation). Depends on: 2, 3. The escalation
   depends on the attention list (open question 1).
5. **Per-project training setting.** Customer opt-in overridable per project in
   either direction; the effective setting is read by the privacy rule and by
   canaries. Separate task, already filed. Depends on: none. Task 2's privacy
   rule uses the customer setting until this lands; canaries wait for it.
6. **Canaries.** Planted-defect copies run through the panel as a standing
   recall measure, opted-in projects only. Depends on: 4, 5.
7. **Landing and miss links.** Record `landed_sha`/`landed_at`; revert and fix-task
   detectors; the maturity window. Depends on: 4.
8. **Light models.** `light` role; match judge and post-exchange judge; match
   decisions recorded with model and template version. Depends on: 3, 4.
9. **Local runner.** A long-running local process that owns dispatch and panels
   and outlives sessions. Separate task, already filed. Depends on: 4 (it calls
   `autobahn-panel` and the same tools).
10. **Domain tagging.** Light-model classifier, closed tag set, reclassification
    comparison. Depends on: 8.
11. **Flips and reviewer report.** Sets `toward_final`, audit samples to T,
    per-(model, prompt) report and metrics. Depends on: 4; fuller truth with 7.
12. **Prompt sections and A/B.** Section templates, composition, noise floor and
    comparison report. Depends on: 4, 10.
13. **Bandit selection.** Thompson policy per cell, switched on per cell above a
    sample threshold; reward designed in that task. Depends on: 10, 11, 12, 7.
14. **Training export files.** `findings`, `misses`, `exchange`, `panels`.
    Depends on: 2, 7, 11.

Dependency order: 1 → 2 → 3 → 4 → {6, 7, 8, 9, 11}; 5 before 6; 8 → 10 → 12;
13 needs 10, 11, 12, 7; 14 needs 2, 7, 11.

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
8. Bandit reward. Deferred by decision; listed so it is not forgotten when task
   13 starts.
