# Review panel

Status: design (AB-43). Nothing here is implemented. It builds on AB-42
(`prompt_template` and `prompt_template_version` on attempts and reviews).
The owner approved the shape of the panel and of the reviewer tracking; the
rest is a proposal, and the places where it needs a decision are collected
under "Open questions".

Today one reviewer, usually the dispatching interactive session, follows the
`delegate` skill and records one `review_attempt`. That review is the label
the training export uses (`docs/design.md`, "Reviewing" and "Exporting"). A
single reviewer has no error estimate, cannot be compared with another model
on the same change, and its misses are not measured. The panel replaces the
single review with a procedure that produces a verdict, a set of findings
each backed by more than one party or by reproduction, and data on which
(model, prompt) pairs review well on which kinds of change.

Terms:

- Reviewer: a (model, prompt template version, prompt sections) triple, plus
  the agent that runs it. Two runs of the same triple are the same reviewer.
- Change: the attempt under review, that is the diff from `base_commit` to
  `commit_sha`, the task, and the worker's handoff.
- Finding: one claimed problem, with a file and line, a failure scenario and
  evidence. A claim check (the existing `claims`) is a finding of kind
  `claim`: the claim is the subject and `supported=false` is the problem.

## Procedure

```
change ──► tag (paths, light model)
       ──► select reviewers A, B   (selection record)
A, B review independently, in parallel                      round 1
  ├─ code: same verdict, and no unmatched blocking finding? ──► agreed
  └─ otherwise: each sees the other's structured review      round 2
       ├─ light judge matches reworded findings; code decides agreement
       ├─ agreed ──► result
       └─ not agreed ──► tiebreaker T decides the disputed items
result = verdict + union of confirmed findings
```

### 1. Independent reviews

A and B run as separate headless jobs in separate read-only worktrees at
`commit_sha`. Neither sees the other's output or knows who the other is. They
differ in model where the configuration allows it. The panel also avoids the
model that wrote the attempt where it can, because a model reviewing its own
output is the case most likely to share the author's blind spots. When only
one model is available, the same model runs twice; the record then shows
`same_model=true` and the agreement rate for those panels is reported
separately, since agreement between two runs of one model is weaker evidence.

Each review is structured, and the client rejects and re-asks once if it is
malformed:

```
verdict:   accept | reject
findings:  [{ kind: defect | claim,
              severity: blocking | minor,
              file, line_start, line_end,
              summary, scenario,            # failure scenario: inputs -> wrong result
              evidence,                     # what was read or run, and what it showed
              repro: { command, output } ?, # optional
              reproduced: true | false | null,   # self-reported
              claim: text, supported: bool } # kind=claim only
```

Consistency rule, checked by code: `reject` requires at least one blocking
finding, and `accept` allows none. A violation is re-asked once, then the
review is recorded as invalid and the member is counted as failed (see
"Failure handling").

`corrected_handoff` stays an optional field on the review, produced by one
reviewer after the result is known (below).

### 2. Agreement, computed by code

Verdict comparison is `a.verdict == b.verdict`. No model is involved.

Finding matching decides which findings of A and B name the same defect. It
runs in two stages:

1. Code proposes candidate pairs: same `file` and line ranges within 5 lines
   of each other (or overlapping). Claim checks match on exact claim text
   first.
2. A light model gets every candidate pair and every finding that has no
   candidate, and answers one question per pair: "do these two findings
   describe the same defect, yes or no". It returns yes/no with a one-line
   reason and nothing else. It never sees verdicts and never produces one.

A matched pair is a confirmed finding (two reviewers found it independently;
this is a stronger signal than agreement reached after an exchange, and is
recorded as such). An unmatched finding is unconfirmed.

Agreement after round 1 means: verdicts are equal, and no blocking finding is
unconfirmed. Minor findings that are unconfirmed do not force an exchange;
they enter the result as `unconfirmed` and are listed separately from the
confirmed set (see open question 3).

Why unconfirmed blocking findings count as a dispute even when both verdicts
are `reject`: reviewers do not comment on each other's findings in round 1,
so an unmatched finding has had one pair of eyes on it. The owner's
requirement is that two reviewers who reject for different real bugs lose
neither bug; the exchange is what establishes that each is real.

### 3. Exchange

If round 1 did not agree, each reviewer gets a fresh job with the diff, the
handoff, its own round 1 review and the other reviewer's review, and may
revise once. Fresh job rather than resuming the session: it works for every
agent type including local models, and the record of what the reviewer saw is
exactly the input recorded. A resumed session would be cheaper in tokens for
agents that support it; that is an optimisation for later.

What the reviewer sees of the other review is structured fields only:
verdict, and each finding's severity, file and lines, summary, scenario,
evidence and repro. It does not see the other's free prose, confidence
language, model name or prompt. This is the main control against
capitulation: the only thing a reviewer can respond to is evidence.

The revision returns:

```
verdict:    accept | reject                       # may change
own:        for each of own findings: keep | withdraw, with reason
other:      for each of the other's findings: agree | disagree | cannot_verify,
            with evidence (file:line, command and output)
new:        findings found while checking, same schema as round 1
new_evidence_for_changes: required, per changed item, the file:line or
            command output that caused the change
```

Every change is recorded in `panel_change` (data model below): a verdict
change, a withdrawn finding, an `agree` on a finding the reviewer had not
raised. Each row stores whether `new_evidence_for_changes` was given. A
change with no new evidence is flagged `unsupported`. The client does not
refuse unsupported changes in v1; it records them, because whether they are
usually wrong is a measured question (see "Capitulation").

### 4. Judge, after the exchange

A light judge model re-runs the matching question over the revised findings
(wording changes in round 2) and over each `other` stance: "does this stance
address that finding". Code then decides:

- agreed: verdicts equal, and every finding is confirmed (matched, or stance
  `agree` by the other reviewer) or withdrawn by its author;
- not agreed: verdicts differ, or some finding has a `disagree` stance that
  its author kept, or a blocking finding has only `cannot_verify` stances.

`cannot_verify` on a minor finding does not block agreement; the finding is
kept as unconfirmed.

The judge's output is a list of match decisions and stance-addresses-finding
decisions. The agreement decision and the verdict are code over those. A
judge that returns malformed output is retried once, then treated as "no
matches", which can only produce more disputes and so a tiebreaker, never a
false agreement.

### 5. Tiebreaker

If not agreed, a third reviewer T decides the disputed items only: the
verdict if it differs, and each disputed finding (uphold or reject, with
evidence and an attempt to reproduce). T sees both final reviews and the
exchange record in structured form, plus the diff. T is a strong model, a
configured choice (not a bandit arm in v1), different from A and B where
possible. T's output has the same consistency rule: the verdict it gives must
agree with the findings it upholds.

T is not ground truth. Its decisions are recorded as outcomes of kind
`upheld` / `refuted`, and its own misses are measured the same way as any
reviewer's. A and B scores against T inherit T's error rate; this is stated in
reports.

### 6. Result

- verdict: the shared verdict if agreed, else T's;
- findings: the union of confirmed findings (matched in round 1, agreed in
  round 2, or upheld by T), each with the list of reviewers that stand behind
  it; plus unconfirmed minor findings, marked as such;
- claims: a claim is unsupported if the finding for it is confirmed; the
  worker's `corrected_handoff` is written by one reviewer (the one with the
  most confirmed claim findings, else A) from the confirmed set, and recorded
  with `corrected_by`.

Two reviewers that both reject for different bugs: round 1 is not agreed
(unconfirmed blocking findings), round 2 each checks the other's bug and
marks `agree` with evidence; the result carries both. If one cannot verify the
other's finding it goes to T, which can uphold it.

The result is a row in `panel`, not a `reviews` row: it has no single
reviewer and no model, and `--exclude-model` needs a model on every review row
it reads. The export resolves an attempt's label as described under "Human
review" and "Training labels".

## Where it runs

In autobahn-client, as an orchestrator that starts reviewer jobs the same way
`dispatch` starts workers. Reasons:

- The client already creates worktrees, checks out `commit_sha`, runs agents
  under the billing policy (`headless`, `billing`, the environment allowlist),
  and holds each worker's token. The server holds no model credentials, no
  checkout, and no billing policy.
- The panel must run without a person: this is the autonomy direction. The
  dispatching session is interactive, holds its own context window, and may
  not be running when the job ends. The session only needs the result.

Triggers: automatically when a dispatched job succeeds and the task moves to
`review`; and a `review_panel` MCP tool on the client for an attempt by id
(attempts from interactive sessions, or re-reviews). The client is
rate-limited by its worker configuration, so panels queue behind it.

The server stores everything and validates shape. It does not compute
agreement, and it does not choose reviewers: both are pure functions in a
library crate (`autobahn-panel`, depends only on `autobahn-types`) so that the
simulator (AB-41) can drive them deterministically with scripted reviewers
and a scripted judge, and so the client and any later server-side recompute
use the same code.

Reviewer configuration is in `client.toml` next to `[workers.*]`: a
`[reviewers.<name>]` table with the worker it runs through (agent, model,
billing, token), its role eligibility (`reviewer`, `tiebreaker`, `light`), and
prompt template. The light judge and the tagger are `light` entries (for
example the local Qwen on `pi-local`, or a Haiku-class model). Every reviewer
posts its own review under its own actor, which keeps "an actor cannot review
its own attempt" meaningful: a reviewer actor that is also the worker actor is
excluded from the panel by the client.

### Failure handling

- A reviewer job fails or times out: retry once with the same reviewer; then
  replace with another eligible reviewer and record the substitution. A panel
  with fewer than two valid round 1 reviews goes to `needs_human`.
- The client restarts mid-panel: jobs die with the client. A panel is
  `running` with the last heartbeat; on start, the client resumes panels from
  the last completed round, which is recoverable because each round's reviews
  are already posted.
- Panel status is `running`, `agreed`, `tiebroken`, `needs_human`, `failed`.
  The task stays in `review` until the panel finishes; the dispatching
  session sees the result in `list_attempts`.

## Change tags

Each attempt is tagged when its panel starts (and can be re-tagged later).

- Languages: from file extensions and paths of the diff, by a table in code
  (`.rs` Rust, `.py` Python, `.ts` `.tsx` TypeScript, `Dockerfile` and
  `*.yml` under `.github/` build/CI, `*.md` docs, and so on). No model. The
  table is versioned (`lang_map_version`) so a change in it is visible.
  A change gets every language that has at least 10% of changed lines, or the
  top language if none does.
- Domain tags: concurrency, network protocol, storage, frontend, algorithm,
  build/CI, docs. A light model gets the task title, the file list, the
  diffstat and the first 300 changed lines, and returns zero or more tags with
  a one-line reason each. The tag set is closed: output outside it is
  dropped and counted.
- Both are stored in `change_tag` with the `classification` that produced them
  (source, model, prompt template, version, `lang_map_version`, time). A later
  reclassification is a new `classification` row; the old one stays. Queries
  that need "the tags" take the newest classification per attempt and can
  compare the two to measure how often a model or prompt change moves tags
  (a report from day one, and the check before changing the tag model).
- `docs`-only changes (every file docs) are tagged `docs` by code, without the
  model, because the paths decide it.

A cell is a (language, domain) pair, so a Rust concurrency change belongs to
cell (rust, concurrency). A change with several tags belongs to every cell its
tags form; outcomes are recorded once per finding and attributed to cells at
query time, so cell definitions can change without rewriting data.

## Prompts

One general reviewer prompt, `review/general`, and one appended section per
domain tag, `review/section/<tag>` (a checklist of the failure modes of that
domain: for concurrency, lock ordering, shared state across tasks, cancel
safety; for storage, durability ordering and partial writes; and so on). A
reviewer's composed prompt is the general prompt followed by the sections for
the change's tags when the section is enabled for that cell.

Versioning follows AB-42: each file has its own `prompt_template_version` (the
sha256 of the committed file). A review records the general template and its
version in the existing columns, and the sections as
`prompt_sections`, a JSON array of `{name, version}`. The reviewer arm is
therefore (model, general version, sorted set of section versions).

A/B test of a section: within the cells where the tag applies, for the same
model, two arms: general alone, and general plus section. Selection (below)
assigns panels to the arms; the comparison is run on the per-finding outcomes
of each arm, with these checks from the repo's benchmarking practice:

- A-vs-A floor: the general-alone arm's outcomes are split at random into two
  halves many times, and the distribution of the difference between halves is
  the noise floor. A section is only called better when its difference
  exceeds the floor's 95th percentile and the posterior probability of being
  better is at least 0.95.
- A section that wins on precision but loses on miss rate is not a win.
  Both are reported; promotion needs neither to be worse.
- Sections are not bundled: a new section version is a new arm. A section edit
  restarts its comparison; the old version's data stays.

Section effects confound with the model and the tag mix. The comparison is
per (model, cell), and cells with too few samples report "insufficient".

## Outcomes and how misses are linked

Everything below is recorded from the first panel. Nothing is used to choose
reviewers until a cell has enough samples (see "Selection").

### Per-finding outcomes (known within the panel)

Each finding gets append-only `finding_outcome` rows:

- `reproduced` / `not_reproduced`: the reviewer's own claim (`self`), a
  reproduction by the other reviewer or T (`peer`), or a re-run of
  `repro.command` by the client in a clean worktree (`client`, later task).
  In v1 only `self` and `peer` exist; the doc keeps the source on the row
  because `self` is the weakest and reports must not mix them.
- `confirmed`: matched in round 1, or agreed in round 2. The source is
  `independent` (round 1 match) or `exchange` (agreed after seeing the
  finding); these are not equal strength.
- `upheld` / `refuted`: T's decision.
- `human_upheld` / `human_refuted`: a human review (below).

### Misses: a defect in code the reviewers passed

A miss is a defect that exists in an attempt the panel accepted, or a defect a
reviewer did not report in an attempt the panel rejected. Only the first is
measured automatically; the second is measured only through a later human
review or T's upholding something a reviewer left out.

Linking a later event to an attempt needs two things recorded now:

1. `landed_sha` on the attempt: the commit on the default branch that
   contains the attempt's change. For a squash merge it is the squash commit;
   otherwise the range of commits. The client records it when the task is
   completed or when it sees the attempt's branch merged (it already pushes
   the branch; the merge PR number is found with `gh pr list --search
   <sha>`). Without it a later blame points at a commit nobody can map to an
   attempt.
2. The set of lines the attempt changed: `passed_lines` per attempt, computed
   from the diff when the panel finishes: (file, line range in the post-image
   at `landed_sha`, adjusted when `landed_sha` is known).

Three event sources produce `finding_outcome` rows of kind `miss`, each with
a `link` kind that says how strong the evidence is:

| source | how it is detected | link | strength |
| --- | --- | --- | --- |
| Follow-up fix | A later attempt (a task, usually with a `fix` label or a body that names the earlier task) whose diff removes or modifies lines that `git blame` (with `-w -M -C`, at the fix attempt's `base_commit`) attributes to `landed_sha`. | `line_overlap` | strong when the fix task cites the earlier task or attempt; weak when found by blame alone |
| Revert | A commit whose message has `This reverts commit X` with X in the attempt's commits or `landed_sha`, or whose diff's patch-id equals the inverse of the attempt's patch-id. | `revert` | strong |
| Post-merge CI failure | A failing CI run on the default branch at `landed_sha` or the next N commits, where the run passed on its parent. A failure on `landed_sha` is attributed to the attempt; a failure a few commits later is attributed only when a following fix attempt's blame lands in this attempt's lines. | `ci_commit` | medium at `landed_sha`, weak after |

How the link is used:

- A `miss` row stores `attempt_id`, file and line range if known, the linking
  evidence (fix attempt id, fix commit, revert commit, CI run id), the
  `link` kind and strength, and `observed_at`. It is never attached to one
  reviewer. Credit is derived: every panel member whose final verdict was
  `accept`, and every member that did not report a finding overlapping the
  lines, missed it. With `ci_commit` links that have no lines, only the
  verdict-level miss exists, for members that accepted.
- An attempt has a maturity window (default 30 days after `landed_sha`) after
  which it counts as clean for scoring if no miss was recorded. Before then
  its reward is pending and excluded from posteriors. Attempts accepted but
  never landed (abandoned) are excluded.
- A strong-link miss is recorded automatically. A weak link is recorded as
  `candidate` and counted only after a person confirms it, or after a fix
  task's handoff names the earlier task. Blame alone confuses a bug fix with
  later unrelated work on the same lines; the confirmation requirement
  trades recall of misses for precision. The false-positive rate of weak links
  is measured from the sample a person confirms.

Known limits, stated so reports do not overclaim: a defect nobody finds
produces no event, so the miss rate is a lower bound; a fix task needs the
project to run its work through autobahn for the fix to be linkable; CI
failures are noisy (flaky tests, infrastructure) and `ci_commit` is the
weakest link kind that is counted automatically.

## Capitulation

A flip is a `panel_change` row. Fields: the member, the subject (verdict,
a finding of its own withdrawn, an other's finding agreed), from and to,
whether new evidence was cited, and, set later, whether the flip moved toward
the final truth. Truth is, in this order: a human review, T's decision, a
later miss or a clean maturity window on the attempt. A flip toward the
final truth is `right`; away from it is `wrong`; unknown until one of those
exists.

Per (model, prompt template version, sections) the report shows:

- exchanges seen and flips made;
- flips with and without new evidence;
- `right` and `wrong` counts for each of those two groups;
- the capitulation rate: flips without new evidence, divided by exchanges in
  which the other side held a different position;
- the stubbornness rate: positions held after exchange that T or a later
  outcome refuted, divided by held positions.

Capitulation is a flip with no new evidence that is `wrong`. The point of the
data is to learn whether unsupported flips are usually wrong; if they are, v2
refuses them (a revision without cited evidence is treated as "kept"); if
they are often right, the rule stays as a flag.

Selection bias to avoid: only panels that failed to agree after the exchange
reach T, so T-based truth covers the flips that did not produce agreement.
Panels that agree after a flip have no truth until a human or a later
outcome. An audit sample (default 10%) of panels that agreed after a flip is
sent to T anyway and the result recorded, so flips that produced agreement
are also measured. Without that audit the capitulation data would describe
only the hard cases.

## Selection

For a change, the client picks reviewers A and B (and records T, fixed in
v1). Candidates are the configured reviewers eligible for the role. Rules
that always apply, regardless of policy: A and B differ in model if two
models are available; neither is the attempt's worker model if an alternative
exists; neither is the worker's actor.

Every selection is recorded in `selection` with the policy name, the cell,
the candidates, the score or sampling probability of each, and the seed, so
the choice can be audited and, later, evaluated off-policy.

Policy `uniform` (v1): choose uniformly at random from eligible arms under
the rules above. It runs for every cell until the cell has data.

Policy `thompson`: per (cell, arm), keep a Beta posterior over "the
reviewer's work on this change was right". Right per panel and member means:
its final verdict matches the panel result, and none of its findings was
refuted; and if the result was accept, the attempt's maturity window has
closed without a recorded miss. Rewards still pending (accept results inside
the window) are left out of the posterior, so a reviewer cannot gain by
accepting quickly. Draw one sample per arm, take the highest for A, then the
highest among arms with a different model for B.

Thin cells keep being explored by three rules:

- an arm in a cell is not eligible for the Thompson policy until it has 30
  closed panels in that cell; below that the cell uses `uniform`;
- a cell with fewer than 30 panels in total borrows a prior from its
  domain-only parent cell and then the global cell, weighted at most as if
  it were 10 samples;
- 10% of selections in every cell are `uniform` whatever the data say.

Thompson sampling selects reviewers; it does not change the tiebreaker or the
light models. Cost is not in the reward. Arms have a cost tier in config and
the eligible set is limited by it (see "Cost"); a cost-aware reward is
listed as an open question.

The reward conflates precision (findings upheld) and catching (misses). The
posterior is on the combined binary above. When enough data exist, the report
shows both components, since a reviewer that reports nothing scores
"precision 1" and relies on the pending-reward rule and the miss data for its
penalty.

## Data model

One migration (`0007_review_panel.sql`) adds the tables below; names are
proposals. Timestamps are Unix milliseconds. Existing tables are unchanged
except where stated.

```sql
-- reviews: a panel member's review is a row here, so everything that reads
-- reviews (list_attempts, export) keeps working.
ALTER TABLE reviews ADD COLUMN panel_id        TEXT REFERENCES panels(id);
ALTER TABLE reviews ADD COLUMN round           INTEGER;         -- 1, 2, or 3 (tiebreak)
ALTER TABLE reviews ADD COLUMN revises         TEXT REFERENCES reviews(id);
ALTER TABLE reviews ADD COLUMN prompt_sections TEXT;            -- JSON [{name, version}]
ALTER TABLE reviews ADD COLUMN human           INTEGER NOT NULL DEFAULT 0;

-- attempts: needed to link later defects to this attempt.
ALTER TABLE attempts ADD COLUMN landed_sha  TEXT;
ALTER TABLE attempts ADD COLUMN landed_at   INTEGER;

CREATE TABLE panels (
    id             TEXT PRIMARY KEY,
    attempt_id     TEXT NOT NULL REFERENCES attempts(id),
    status         TEXT NOT NULL CHECK (status IN
                     ('running','agreed','tiebroken','needs_human','failed')),
    agreement      TEXT CHECK (agreement IN
                     ('independent','exchange','tiebreak')), -- how it ended
    result_verdict TEXT CHECK (result_verdict IN ('accept','reject')),
    same_model     INTEGER NOT NULL DEFAULT 0,
    policy         TEXT NOT NULL,        -- JSON: thresholds, versions of the code
    started_at     INTEGER NOT NULL,
    finished_at    INTEGER,
    heartbeat_at   INTEGER,
    audit          INTEGER NOT NULL DEFAULT 0   -- sent to T although agreed
);

CREATE TABLE panel_member (
    id                      TEXT PRIMARY KEY,
    panel_id                TEXT NOT NULL REFERENCES panels(id),
    slot                    TEXT NOT NULL CHECK (slot IN ('a','b','tiebreak')),
    actor_id                TEXT NOT NULL REFERENCES actors(id),
    agent                   TEXT NOT NULL,
    model                   TEXT NOT NULL,
    prompt_template         TEXT,
    prompt_template_version TEXT,
    prompt_sections         TEXT,           -- JSON
    selection_id            TEXT REFERENCES selection(id),
    replaced                INTEGER NOT NULL DEFAULT 0,
    input_tokens INTEGER, output_tokens INTEGER, duration_ms INTEGER
);

-- A finding as one review stated it. reviews.findings (text) stays and is
-- filled with the one-line summaries, so older readers still work.
CREATE TABLE finding (
    id           TEXT PRIMARY KEY,
    review_id    TEXT NOT NULL REFERENCES reviews(id),
    ordinal      INTEGER NOT NULL,
    kind         TEXT NOT NULL CHECK (kind IN ('defect','claim')),
    severity     TEXT NOT NULL CHECK (severity IN ('blocking','minor')),
    file         TEXT, line_start INTEGER, line_end INTEGER,
    summary      TEXT NOT NULL,
    scenario     TEXT, evidence TEXT,
    repro        TEXT,                       -- JSON {command, output}
    reproduced   INTEGER,                    -- self-reported; NULL unknown
    claim        TEXT, supported INTEGER
);

-- Findings that name the same defect.
CREATE TABLE finding_cluster (
    id        TEXT PRIMARY KEY,
    panel_id  TEXT NOT NULL REFERENCES panels(id),
    status    TEXT NOT NULL CHECK (status IN
                ('confirmed','upheld','refuted','disputed','unconfirmed')),
    basis     TEXT NOT NULL CHECK (basis IN
                ('independent','exchange','tiebreak','human','none'))
);
CREATE TABLE finding_cluster_member (
    cluster_id   TEXT NOT NULL REFERENCES finding_cluster(id),
    finding_id   TEXT NOT NULL REFERENCES finding(id),
    matched_by   TEXT NOT NULL,              -- 'code' | 'light:<model>:<template version>'
    PRIMARY KEY (cluster_id, finding_id)
);

-- Round 2 stances: reviewer R on a finding of the other reviewer.
CREATE TABLE finding_stance (
    review_id   TEXT NOT NULL REFERENCES reviews(id),   -- the round 2 review
    finding_id  TEXT NOT NULL REFERENCES finding(id),
    stance      TEXT NOT NULL CHECK (stance IN ('agree','disagree','cannot_verify')),
    evidence    TEXT,
    PRIMARY KEY (review_id, finding_id)
);

-- Every changed position.
CREATE TABLE panel_change (
    id           TEXT PRIMARY KEY,
    panel_id     TEXT NOT NULL REFERENCES panels(id),
    member_id    TEXT NOT NULL REFERENCES panel_member(id),
    subject      TEXT NOT NULL CHECK (subject IN
                   ('verdict','withdrew_own','agreed_other','dropped_dispute')),
    finding_id   TEXT REFERENCES finding(id),
    from_value   TEXT, to_value TEXT,
    new_evidence TEXT,                       -- NULL means none was cited
    toward_final INTEGER,                    -- NULL until truth exists; set by a job
    truth_basis  TEXT,                       -- 'human'|'tiebreak'|'outcome'
    created_at   INTEGER NOT NULL
);

-- Append-only outcome events, per finding or per attempt (misses).
CREATE TABLE finding_outcome (
    id          TEXT PRIMARY KEY,
    finding_id  TEXT REFERENCES finding(id),
    attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    kind        TEXT NOT NULL CHECK (kind IN
                  ('reproduced','not_reproduced','confirmed','upheld','refuted',
                   'human_upheld','human_refuted','miss','miss_candidate')),
    source      TEXT NOT NULL,   -- self|peer|client|independent|exchange|tiebreak|human|fix|revert|ci
    link        TEXT,            -- miss only: line_overlap|revert|ci_commit
    strength    TEXT,            -- strong|medium|weak
    ref         TEXT,            -- JSON: fix attempt id, commit, CI run id, file, lines
    created_at  INTEGER NOT NULL
);

CREATE TABLE classification (
    id               TEXT PRIMARY KEY,
    attempt_id       TEXT NOT NULL REFERENCES attempts(id),
    source           TEXT NOT NULL CHECK (source IN ('paths','model')),
    model            TEXT,
    prompt_template  TEXT, prompt_template_version TEXT,
    lang_map_version TEXT,
    output           TEXT,                   -- the model's raw tag output
    created_at       INTEGER NOT NULL
);
CREATE TABLE change_tag (
    classification_id TEXT NOT NULL REFERENCES classification(id),
    attempt_id        TEXT NOT NULL REFERENCES attempts(id),
    kind              TEXT NOT NULL CHECK (kind IN ('language','domain')),
    tag               TEXT NOT NULL,
    weight            REAL,                  -- share of changed lines, languages only
    PRIMARY KEY (classification_id, kind, tag)
);

CREATE TABLE selection (
    id          TEXT PRIMARY KEY,
    attempt_id  TEXT NOT NULL REFERENCES attempts(id),
    role        TEXT NOT NULL,               -- a | b | tiebreak
    policy      TEXT NOT NULL,               -- uniform | thompson | fixed
    cell        TEXT,                        -- the (language, domain) used
    candidates  TEXT NOT NULL,               -- JSON [{arm, score, probability}]
    seed        INTEGER, created_at INTEGER NOT NULL
);
```

Why not only extend `reviews`: a finding needs identity (it is matched,
disputed, confirmed and gets outcomes over time), and `reviews.findings` is a
JSON array of strings with nothing to point at. Why `reviews` rows stay: the
export, `list_attempts` and the self-review check already read them, and a
member's review is a review. The `round` and `revises` columns tie round 2 and
tiebreak reviews to round 1.

Privacy and training opt-in follow the existing rule: finding text (summary,
scenario, evidence, repro) is reviewer output about code. It is stored for
every customer, like `reviews.findings` today, but `repro.output`, and
`evidence` that quotes code, are stored only for opted-in customers and
dropped (NULL, with a `content_notes` entry) otherwise; `panel_member`,
outcomes, tags and selections are kept for every customer since they carry no
code. This is a decision for the owner to confirm (open question 8).

The server's existing metrics (`/metrics`) gain per-(model, prompt) counters
for panels, agreement path, flips, and outcomes, with the same public-metrics
rule as today (no task or customer names).

## Human review

A human review is a `reviews` row with `human=1` from a human actor, recorded
through the same `review_attempt`. How it fits:

- Authority: for an attempt's label, a human review beats a panel result,
  which beats a single non-panel review. Within a rank, the newest wins.
  This changes the export's `latest()` from "newest review" to "highest rank,
  then newest". A later human review replaces an earlier one.
- Override: the human verdict replaces the panel's. The panel is not
  rewritten; its result stays and is marked `overridden`. For scoring, every
  panel finding and verdict is compared with the human's: findings the human
  keeps are `human_upheld`, findings it drops `human_refuted`, findings the
  human adds that no member raised are misses for the members (with
  `source=human`). This is the best truth available and outranks T.
- Escalation: `needs_human` is set when a panel cannot finish (fewer than two
  valid reviews, T inconsistent after one retry) or, optionally, when T upholds
  nothing and the reviewers' verdicts both differed from T's. The task stays
  in `review` with the panel's record attached. No steering: the human is
  asked only in these cases.
- A person who reviews first (before a panel starts) suppresses the panel
  unless the project asks for both; the human review is then the label and
  the attempt is not scored for reviewers.
- Humans are not (model, prompt) pairs, so human reviews are excluded from
  reviewer selection but are used as truth.

## Cost and latency per change

No panel has been run. The figures below are formulas with unmeasured inputs;
the first implementation records the inputs so they become measurements.

Let R be the cost of one full review (reading the diff and the files it
touches, running tests, writing the structured review), E the cost of an
exchange revision, J the cost of one light-model judge call, T the cost of the
tiebreaker, C the tagging call. Let p1 be the fraction of panels that go to
round 2 and p2 the fraction that reach T after it.

```
cost    = C + 2R + J + p1 (2E + J) + p2 T  (+ audit sample * T)
latency = max(R_A, R_B) + J + p1 (max(E_A, E_B) + J) + p2 T_time
```

- Reviews run in parallel, so latency does not double with two reviewers.
- Compared with one reviewer, the happy path is about 2R + J: twice the
  tokens, about the same wall time plus the judge call.
- E is smaller than R when the exchange runs against cached input (the diff
  and files are the same) and larger when the job is a fresh process with no
  cache. A fresh job per exchange is the choice made above; E is then close
  to R. A resumed session is the optimisation if E turns out large.
- T is a strong model that also reproduces findings, so T is the largest
  single call. p2 is the term that matters most. If both p1 and p2 were high
  (say p1 above 0.5 and p2 above 0.2), the panel would cost about 3.5 reviews
  per change; this is a scenario to test, not an estimate.
- The light calls (C, J) are small relative to R and run on the local model
  where possible, so they bill nothing against a subscription.

Billing: reviewers run through configured workers and so follow the existing
policy (subscription or local; `api` refused unless allowed). Both Claude
profiles bill the profile that dispatches (see the per-profile token rule);
a panel with two Claude reviewers consumes the dispatcher's subscription
twice per change. That is a reason to keep a local model in the reviewer pool
and to cap panels per day in config.

Ways to lower cost, to be decided from data and not built first: skip the
panel for `docs`-only changes (one reviewer); run one reviewer plus the other
only when the change is large or tagged risky; skip the tiebreaker audit
sample.

The record per panel includes tokens and duration per member (the existing
usage fields on attempts are the model for this), the tagging and judge
calls, and the exchange rate, so p1, p2, R and the latency distribution are
read from the first fifty panels.

## Training labels

Today's export reads one label per attempt from the newest review. The panel
changes labels as follows, and adds files.

Attempt label (`sft.jsonl`, `dpo_attempts.jsonl`, `dpo_handoff.jsonl`,
`claims.jsonl`): resolved by authority (human, panel result, other). Records
gain `label_source` (`human`, `panel`, `single`), `agreement`
(`independent`, `exchange`, `tiebreak`, `human`), `reviewers` (list of
`{model, prompt_template, version, sections}`), and `labeled_by` becomes a
list of every model whose review contributed. `--exclude-model` drops a
record when any contributing reviewer's model matches, including T and the
light matcher. A new option `--min-agreement independent|exchange|tiebreak`
limits positives to labels with at least that agreement; the default keeps
all. SFT positives are better restricted to `independent` or human labels,
since tiebreak-only accepts are the least certain. `corrected_handoff`
pairs come from a confirmed-claims panel only.

New files:

| File | Record |
| --- | --- |
| `findings.jsonl` | One finding per line with the diff hunk it points at, scenario, evidence, and its label: `upheld` (confirmed independent, exchange, T, human, or reproduced by peer or client), `refuted`, or `missed_later` for defects found only afterwards. Train and evaluate finding precision. Opted-in only. |
| `misses.jsonl` | An accepted attempt's diff and the later fix or revert diff that links to it, with link kind and strength. Reviewer training data for "what should have been found". Strong links only by default. |
| `exchange.jsonl` | Round 1 reviews of both reviewers, the revision of one, whether each change cited evidence, and whether it moved toward the final truth. A preference signal for revising only on evidence: chosen is a revision that moved toward truth with evidence or held when right, rejected is a revision that capitulated and was wrong. |
| `panels.jsonl` | One panel per line: tags, reviewers, agreement path, result, cost. Not training text; for evaluation of reviewer selection and for offline bandit replay (with `selection`). |

Each record carries the reviewer's `prompt_template` and version so a model
trained on it can be traced to the prompt that elicited the label. Rows whose
truth is still pending (maturity window open) are not exported as `clean` or
`missed`; the manifest counts them under `pending`.

The label quality order for any consumer is human, then independent
agreement, then exchange agreement, then T. The export records it and does
not collapse it.

## Minimum first implementation

The smallest set that runs the owner-approved shape end to end and records
everything needed for the rest, with the least new machinery:

- structured findings and the migration (tables `panels`, `panel_member`,
  `finding`, `finding_cluster*`, `finding_stance`, `panel_change`,
  `finding_outcome`, `classification`, `change_tag`, `selection`) and the
  `reviews` columns; `review_attempt` accepts structured findings and a panel
  id;
- `autobahn-panel` crate: consistency check, verdict comparison, code-only
  finding matching (same file, line proximity, exact claim text), agreement
  decision, result computation, with simulator-driven tests;
- client orchestrator: two configured reviewers (fixed, or uniform random
  from the eligible set), one fixed tiebreaker, rounds 1, 2 and 3, resume
  after restart, posting each review under the reviewer's actor;
- language tags by path, stored in `classification`/`change_tag`;
- `uniform` selection with the `selection` record;
- export label by authority and `label_source`/`agreement`;
- `finding_outcome` rows for `peer` reproduction, `confirmed`, `upheld`,
  `refuted`, and the `panel_change` rows (flips) with `new_evidence`.

Left out of the first implementation, and what that costs: the light model
(code-only matching is conservative, so differently worded findings are
disputes and send more panels to round 2 and T; cost, not correctness);
domain tags; section prompts and A/B; Thompson sampling; miss linking
(recording `landed_sha` is cheap and goes in early so later linking has data);
`findings.jsonl`, `misses.jsonl`, `exchange.jsonl`; human override beyond the
authority order.

## Follow-up tasks

Dependencies are on other tasks listed here; all depend on AB-42 (merged).
The first implementation is tasks 1 to 6.

1. **Structured findings and panel schema.** Migration 0007, types, and
   `review_attempt` extensions (structured findings, panel id, round,
   revises). Keeps `reviews.findings` strings filled. Tests: migration on an
   existing database, old reviews still read, export unchanged.
   Depends on: none.
2. **`autobahn-panel` crate.** Pure functions: consistency check, matching
   candidates, agreement, result, flip detection. Property tests with
   scripted reviewers, run on the simulator (AB-41) when it exists. No I/O.
   Depends on: 1 (types).
3. **Language tagging.** Path and extension table with a version, a
   `classification` writer, a report of tag counts. Depends on: 1.
4. **Client reviewer orchestrator.** `[reviewers.*]` config, read-only
   worktrees at `commit_sha`, round 1 in parallel, structured output
   validation, posting under reviewer actors, `review_panel` MCP tool,
   auto-trigger on job success, resume after restart, failure replacement,
   `uniform` selection with the `selection` record. Depends on: 1, 2, 3.
5. **Exchange and tiebreaker.** Round 2 with structured views of the other
   review, stance and change recording (`panel_change`), round 3, result
   written to `panels`, `finding_cluster`, `finding_outcome` (`confirmed`,
   `upheld`, `refuted`, `reproduced` by peer). Depends on: 4.
6. **Export labels by authority.** `latest()` becomes rank then newest,
   `label_source`, `agreement`, `reviewers`, `--min-agreement`,
   `--exclude-model` over every contributing model, manifest counts. Depends
   on: 1, 5.
7. **Human review and escalation.** `human` flag on `review_attempt` for
   human actors, override and scoring rules, `needs_human` handling, human
   outcomes, task stays in `review` with the panel record. Depends on: 5, 6.
8. **Light models.** `light` role in config; finding-match judge and
   post-exchange judge with scripted tests; replaces code-only matching where
   candidates are ambiguous or absent; match decisions recorded with model
   and template version. Depends on: 2, 4.
9. **Domain tagging and reclassification.** Light-model classifier, closed
   tag set, `classification` history, tag-stability report between two
   classifications. Depends on: 3, 8.
10. **Prompt sections and A/B.** `review/general` and `review/section/<tag>`
    templates, composition, `prompt_sections` on reviews, arm definition,
    A-vs-A floor and comparison report. Depends on: 4, 9.
11. **Landing and miss linking.** Record `landed_sha`/`landed_at`;
    `passed_lines`; detectors for revert, follow-up fix by blame, and
    post-merge CI failure; `miss` and `miss_candidate` outcomes; maturity
    window job; confirmation path for weak links. Depends on: 5. The CI
    detector depends on a CI status source for the repository (GitHub checks
    through `gh`), which is part of this task.
12. **Capitulation and reviewer report.** Job that sets `toward_final` from
    truth (human, T, outcomes), the audit sample to T, per-(model, prompt)
    report and `/metrics` counters. Depends on: 5, 7, 11 for outcome truth;
    can ship with T-only truth after 5.
13. **Bandit selection.** `thompson` policy with cell backoff, thresholds,
    exploration floor, pending-reward rule, off-policy replay over
    `selection`. Switched on per cell only above the sample threshold.
    Depends on: 9, 10, 11, 12.
14. **Training export files.** `findings.jsonl`, `misses.jsonl`,
    `exchange.jsonl`, `panels.jsonl`. Depends on: 6, 11, 12.
15. **Seeded-defect canaries (optional).** Inject a known defect into a copy
    of a diff and check that reviewers find it, to measure recall directly
    without waiting for misses. Depends on: 5. Not in the approved design;
    see open question 6.

Dependency summary: 2 and 3 need 1; 4 needs 1, 2, 3; 5 needs 4; 6 needs
1, 5; 7 needs 5, 6; 8 needs 2, 4; 9 needs 3, 8; 10 needs 4, 9; 11 needs 5;
12 needs 5 (7 and 11 for fuller truth); 13 needs 9, 10, 11, 12; 14 needs 6,
11, 12; 15 needs 5.

## Open questions for the owner

1. Round 2 on unmatched blocking findings. I made an unconfirmed blocking
   finding force an exchange even when both verdicts are `reject`, so the
   union is confirmed rather than assumed. The cost is one more round on
   every panel where the reviewers found different bugs. The alternative is to
   take the union of both reviewers' blocking findings unconfirmed when the
   verdicts agree, and send only verdict disagreement to the exchange. Which?
2. Same-model panels. If only one strong model is available at a time (for
   example the local model is down), should the panel run two instances of
   one model, or one reviewer plus a fixed second model of lower quality, or
   wait?
3. Minor findings. Unconfirmed minor findings are in the result but marked.
   Should minor findings enter the result at all, or only confirmed ones?
4. Refusing unsupported flips. v1 records flips that cite no new evidence and
   does not stop them. Do you want them refused (treated as "kept") from the
   start, accepting that this removes the data on whether such flips are
   wrong?
5. Reward for the bandit. The posterior is on a combined "right" outcome with
   pending accepts excluded. Do you want cost in it (so a cheaper reviewer
   wins ties), and should false positives cost more than misses?
6. Canaries. Misses mature over about 30 days, so recall is the slowest
   measure and the only one with a built-in gap. Seeded defects would measure
   recall in days. Is injecting synthetic defects into copies of customer
   diffs acceptable, and should they be allowed on opted-out customers (the
   copies would not be stored)?
7. Panel scope. Run the full panel on every change, including docs-only and
   one-line changes, while there is no cost data? The first fifty panels
   would then be the measurement of p1, p2 and R. The alternative is a size
   threshold from the start.
8. Privacy of finding text. I proposed storing finding summaries for every
   customer (as `reviews.findings` today) and dropping code-quoting evidence
   and repro output unless the customer opted in. Is that the right line?
9. Tiebreaker choice. T is fixed in v1. Which model, and may it also be
   one of the reviewers in the pool (it would then be excluded from that
   panel)?
10. Audit sampling. A 10% sample of panels that agreed after a flip goes to T
    so flips are measured. Add a smaller sample of unanimous accepts to T to
    measure shared misses before the maturity window closes? It spends T on
    changes no one disputed.
11. Maturity window and weak links. 30 days is a guess. Weak blame-only links
    need a person's confirmation in this design; is that confirmation
    acceptable as the one routine human task, or should weak links be
    ignored until a fix task names the earlier task?
12. Human review before the panel. If a person reviews first, I suppress the
    panel and do not score reviewers. Should the panel still run in the
    background to collect reviewer data, with the human as truth?
