# Review panel

Status: design (AB-43). Nothing here is implemented. It builds on AB-42
(`prompt_template` and `prompt_template_version` on attempts and reviews,
merged). References of the form `path:line` are to origin/main at 6509be4. Bare
names: `dispatch.rs`, `mcp.rs`, `config.rs` and `main.rs` are in
`crates/autobahn-client/src`; `tasks.rs`, `training.rs` and `handoffs.rs` are in
`crates/autobahn-server/src/service`; `dataset.rs` and `metrics.rs` are in
`crates/autobahn-server/src`.

Today one reviewer, usually the dispatching interactive session, follows the
`delegate` skill and records one `review_attempt` (`training.rs:521`). The
training export labels an attempt by its newest review (`dataset.rs:132`). One
review has no error estimate, cannot be compared with another model on the same
change, and its misses are not measured. The panel replaces it with a procedure
that produces a verdict, findings backed by a second reviewer or by
reproduction, and data on which (model, prompt) pairs review well on which kinds
of change.

## Success criterion and non-goals

Before any panel code is built, a scripted experiment (follow-up task 1) decides
whether the panel is worth building. Its baseline is fresh single reviewers run
on the experiment's inputs, not the stored reviews. This departs from the first
plan, which compared with the stored reviews: those cover originals only, come
from other models and prompts, and say nothing about planted defects.

Inputs:

- About 30 originals: accepted attempts with a review, from projects whose
  effective training setting is in.
- At least 40 planted-defect copies: an original with one defect written into
  the diff and its location (file, line range) recorded. The primary set is real
  defects that reviews confirmed in rejected worker attempts (the AB-33, AB-35,
  AB-40 and AB-42 rounds, for example), re-inserted into the accepted version of
  the task. It is topped up with defects written by Claude Opus from a fixed
  class list (missing check, off-by-one, wrong error path, race, doc/code
  mismatch), each one a bug a test could catch. The result records the count of
  each origin.
- Reviewers: Claude Opus and Claude Sonnet.

Arms. Each reviewer reviews every original and copy twice (run 1, run 2):

- single: one reviewer alone, per reviewer and run;
- control: the two reviewers' independent reviews of one run combined without an
  exchange (union of findings; reject if either rejects);
- panel: the same two round 1 reviews plus the exchange, no tiebreaker.

Control and panel share round 1 transcripts per run, so their difference is the
exchange. Matching is exact-match code only (the version 1 rule in "Agreement").

Measures:

- Caught: a copy is caught when the arm's final result has a finding at the
  planted location (same file, line range overlapping the planted range). For the
  panel the finding must be confirmed; for a single reviewer or the control any
  finding counts.
- No verdict: when the panel's reviewers still disagree after the exchange it
  has no verdict. Its unconfirmed findings do not count as caught, and an
  original with no verdict is not a false reject; it is reported as unresolved.
- False rejects: originals on which the arm's verdict is reject.
- Cost: input, output, cache read and cache write tokens per arm, converted to
  USD at the provider's list price on the run date, with cache reads and writes at
  their own list rates; the prices are recorded. Panel cost is both round 1 runs
  plus the exchange runs.
- Noise: the larger absolute difference between run 1 and run 2 of any arm, in
  caught count and in false rejects. Also reported: wall time per arm, flips and
  the evidence each cited.

The best single reviewer is the one with the higher mean caught count over its
two runs. GO requires all of:

- a. the panel's mean caught count is at least 20% above the best single
  reviewer's, and the difference exceeds the noise;
- b. the panel's false rejects on the originals are no higher than the best
  single reviewer's;
- c. the panel's mean caught count beats the control's by more than the noise;
- d. the panel's cost is at most 3 times the best single reviewer's.

Any bar missed is NO-GO: the panel shape is rethought before any later task
starts, and the null result is written to the project docs.

Capitulation rule, in the experiment and later: a stance or verdict change
confirms a finding only when it cites evidence (a file and line, or a command and
its output). An `agree` or a flip without evidence is recorded in
`panel_changes` and confirms nothing, so a reviewer's confidence cannot create a
catch.

Non-goals: scoring human reviewers as reviewer arms; training reviewer models
(the export produces labels only); a cost-aware bandit reward; a server-side
orchestrator; changing dispatch other than the redispatch after a reject.

## Terms

A reviewer is a (model, prompt template version, prompt sections) triple plus the
agent that runs it. The change is the attempt under review. A finding is one
claimed problem with a file and line range, a scenario and evidence. A claim check
(`ClaimCheck`, `crates/autobahn-types/src/lib.rs:255`) is a verdict on one handoff
claim; an unsupported one is also raised as a finding of kind `claim`. A member is
one reviewer in a panel, in slot `a`, `b` or `tiebreak`. The light model is the
cheap model that matches findings and classifies changes.

## Procedure

```
attempt id exists ──► tag, select A and B (selection record)
A and B review independently, in parallel                       round 1
  ├─ same verdict, every blocking finding matched by both ──► agreed
  └─ otherwise each sees the other's structured review once      round 2
       ├─ light model matches reworded findings
       ├─ code decides agreement ──► agreed
       └─ not agreed ──► tiebreaker decides the disputed items   round 3
result = verdict + union of confirmed findings
```

### 1. Independent reviews

A and B run as separate jobs (see "Reviewer jobs") at `commit_sha` and do not see
each other's output. They differ in model where two are available, and neither is
the model that wrote the attempt where an alternative exists. The server cannot
enforce this: its self-review check compares the caller with `attempts.actor_id`
only (`training.rs:597`), so model avoidance is client selection logic.

With one strong model the panel runs it twice with prompts of materially
different method: an adversarial "break this change" prompt and a checklist of
the handoff's claims and the failure modes of the change's class. Reordering the
same instructions does not count. The second prompt is written by a different
model than the first; each template file records `method` and `written_by`, and
the client refuses a same-model panel whose templates share either. The panel
records `same_model=true`, and its agreement rates are reported separately, since
two runs of one model agreeing is weaker evidence.

Each review is structured; the client re-asks once if it is malformed:

```
verdict:   accept | reject
findings:  [{ kind: defect | claim,
              severity: blocking | minor,
              class: correctness | concurrency | resource | security |
                     error_handling | api | test | docs | other,
              file, line_start, line_end,
              summary,                       # one line, no code (see Privacy)
              scenario,                      # inputs -> wrong result
              evidence,                      # what was read or run, and what it showed
              repro: { command, output } ?,
              reproduced: true | false | null }]   # self-reported
claims:    [{ claim, supported, evidence }]    # every handoff claim checked
corrected_handoff: text ?                      # see Result
```

Consistency rule, checked by code: `reject` requires at least one blocking
finding and `accept` allows none. A violation is re-asked once, then the review
is recorded as invalid and the member counts as failed.

### 2. Agreement, computed by code

Verdict comparison is `a.verdict == b.verdict`; no model is involved.

Code matches two findings only when both are `defect` findings with the same
file, the same `class` and identical `(line_start, line_end)`. Nearby but
different lines are never merged by code, because two defects can sit on adjacent
lines. Claim findings are never matched by their text anywhere in the design (see
"Claim handling"). Everything else is unmatched.

The light model, when present, receives candidate defect pairs (same file, ranges
overlapping or within 5 lines, any class) and answers one question per pair, "do
these two findings describe the same defect, yes or no", with a one-line reason.
It never sees verdicts and never produces one. Without it (version 1) only the
exact rule matches: reworded duplicates stay as two clusters, each confirmed or
not on its own, and the result lists both. That inflates finding counts in labels
but not the planted-defect measure, which is by location. A stance names the
other reviewer's finding by id, so the exchange needs no matching.

Severity. A cluster (a matched pair or a lone finding) holds each author's
severity. A stance may propose a severity for the finding it addresses; after the
exchange each author states a final severity for its own finding. The cluster is
blocking if every final rating is blocking and minor if every one is minor. A
mixed cluster stays disputed and goes to the tiebreaker, which rules blocking or
minor. Code never resolves a split severity.

Agreement after round 1: verdicts are equal and every blocking finding of either
reviewer is in a matched pair rated blocking by both. Unmatched minor findings do
not force an exchange; they are recorded as unconfirmed. An unmatched blocking
finding forces the exchange even when both verdicts are `reject`, so two
reviewers that reject for different real bugs keep both: each checks the other's
bug in round 2. An unmatched unsupported-claim finding also forces it.

### 3. Exchange

Each reviewer gets a fresh job with the diff, the handoff, its own round 1 review
and the other's structured review (verdict; each finding's id, severity, file,
lines, summary, scenario, evidence and repro; the claim checks; no prose,
confidence language, model name or prompt), so evidence is all it can respond to.
It revises once: the verdict; for each own finding keep or withdraw with a reason
and a final severity; for each of the other's findings agree, disagree or
cannot_verify with evidence (file:line, command and output) and optionally a
proposed severity; new findings; and for each change the evidence that caused it.

Every change (a verdict change, a withdrawn own finding, an `agree` on a finding
the reviewer had not raised) is a `panel_changes` row recording whether evidence
was cited. A change without evidence confirms nothing.

### 4. Check after the exchange

The light model re-runs the matching question over the revised defect findings
and answers, for each stance, "does this stance address that finding". It returns
match decisions only. Malformed output is retried once and then counted as no
matches, which can add disputes and so a tiebreaker but not a false agreement.
Code decides:

- agreed: verdicts equal; every blocking finding is matched, agreed by the other
  reviewer (stance `agree` with evidence), or withdrawn by its author; no cluster
  has a split severity; and if the verdict is reject, at least one cluster is
  confirmed and blocking.
- not agreed, any of: verdicts differ; a `disagree` stance kept by its author; a
  blocking finding with only `cannot_verify` stances or with no stance at all (a
  member's round 2 job failed, or it did not address the finding); a split
  severity; a reject verdict with no confirmed blocking cluster (both reject, for
  different bugs, and neither confirmed the other's). `cannot_verify` on a minor
  finding leaves it unconfirmed.

### 5. Tiebreaker

The tiebreaker decides the disputed items only: the verdict if it differs, each
disputed finding (uphold or reject, with evidence and an attempt to reproduce)
and each split severity. It sees both final reviews and the exchange record,
follows the same consistency rule, and is Claude Opus until there is accuracy
data, then rotated among eligible strong reviewers by measured accuracy. It is
never a member of the panel it decides. Its decisions are recorded as `upheld` or
`refuted` and scored later like any reviewer's; it is not ground truth.

If the only strong model is a member, the tiebreaker is that model with a third
prompt of a method neither member used, and the panel records
`tiebreak_same_model=true`; those decisions are reported separately. With no
third method the panel goes to `needs_human`.

### 6. Result

- verdict: the shared verdict if agreed, else the tiebreaker's. A reject result
  always has a confirmed blocking finding, by the agreement rule or because the
  tiebreaker upheld one; a tiebreaker reject with none makes the panel
  `needs_human`.
- findings: the union of confirmed findings (matched in round 1, agreed in round 2
  with evidence, or upheld by the tiebreaker) with the reviewers behind each.
  Unconfirmed minor findings are recorded and not in the label.
- corrected handoff: written by the claims member (see "Claim handling") from the
  confirmed set, recorded with `corrected_by`. It is written when a claim finding
  is confirmed or the result is reject (the redispatch needs it); an accept with
  all claims supported has none.

The result is a `panels` row, not a `reviews` row: it has no single reviewer or
model. Of several panels on an attempt only an `agreed` or `tiebroken` one is a
result, and at most one exists, since a second panel is refused while one is
`running`, `agreed` or `tiebroken`.

### Claim handling

Every member review keeps all its claim checks in `reviews.claims`, supported and
unsupported, as today: `is_good` needs the handoff's claims checked
(`dataset.rs:153-160`) and `claims.jsonl` writes one row per check
(`dataset.rs:787-800`). An unsupported check is also a `claim` finding, so it has
an id and can be disputed.

An unsupported-claim finding raised by one reviewer forces the exchange, like an
unmatched blocking finding, and the other reviewer answers it with a stance and
evidence. The attempt stays out of `sft.jsonl` (the rule today is no unsupported
claim) if the finding is confirmed or not disputed with evidence. It is cleared
only when the other reviewer disagrees with evidence and the author withdraws it,
or the tiebreaker rejects it.

The claims member is the member whose final review has the most claim checks
(slot `a` on a tie); `panels.claims_review_id` names that review. `claims.jsonl`
takes its rows from that review only, so no claim appears twice and no text
matching is needed. The other member's unsupported claims still keep the attempt
out of SFT through their finding status but get no `claims.jsonl` row.

### Post-verdict actions

All run in the client with the panel's actor.

- accept: `complete_task` (state `done`).
- reject: record a handoff on the task listing the confirmed findings (corrected
  handoff text plus the findings), release the lease with `release_task` to state
  `ready`, and redispatch. The state must be `ready`: `claim_task` moves only
  `backlog` and `ready` tasks to `in_progress` and leaves any other state
  (`tasks.rs:332`). The dispatch prompt includes the latest handoff
  (`dispatch.rs:560`).
- Redispatch is a fixed rule, recorded as `panels.redispatch` (reject count so
  far, decision, worker). First reject: the same worker. Second reject: the next
  stronger configured worker, by an explicit integer `rank` on `WorkerConfig`
  (`config.rs:102`; higher is stronger; next is the lowest rank above the current
  one among headless-allowed workers; with none, escalate). Third reject: escalate
  without redispatching.
- Escalation goes to the attention list, AB-44 (attention and catch-up queries,
  ready). Until it exists the panel releases the task to `blocked` with a note
  naming the panels.
- `needs_human` (see "Failure handling"): the task stays in `review` and the
  lease is released with a note.
- A human closes the task (`done` or `canceled`) mid-panel: the runner checks the
  task state at each heartbeat and round boundary, stops its jobs and sets the
  panel to `superseded`, with no post-verdict action. Its reviews stay and are
  scored against the human decision.

## Where it runs

Version 1: in autobahn-client, started by a `review_panel` tool call from the
per-project interactive session, as a background task of the client process. The
server stores and validates; it does not compute agreement or choose reviewers.
Both are pure functions in a new crate, `autobahn-panel` (depends on
`autobahn-types`), behind traits for launching a reviewer, calling the light
model and reading the clock. Tests use scripted reviewers and a scripted light
model. The long-running runner (AB-51) calls the same code unchanged: all panel
state is on the server.

Attempts come only from dispatch. `record_attempt` is reached by an HTTP POST
(`dispatch.rs:1204`, `upload_attempt`) from the job's end (`dispatch.rs:980`) and
from `resume_pending_attempts` (`dispatch.rs:1069`). `review_panel` therefore
takes the attempt id of a dispatched job.

### Trigger and pending uploads

The attempt id exists only after the upload succeeds. A job stays `running` until
the upload succeeds or its tries end (`dispatch.rs:978`); a failed upload leaves
`attempt.pending.json` (`dispatch.rs:58`), retried at the next client start by
`resume_pending_attempts` (`dispatch.rs:1021`, started at `main.rs:90-96`). Jobs
are in memory (`dispatch.rs:208`), so after a restart `job_status` knows nothing
of the job. The session then finds the attempt with `list_attempts` on the task
(`training.rs:501`): the newest attempt with no panel and no review. Within one
session, `wait_job` reporting success with an `attempt` id is the trigger. A job
with no attempt gets no panel (`panels.attempt_id` is `NOT NULL`): `review_panel`
refuses and says the upload is pending. A successful job's task is in `review`
with no lease (`dispatch.rs:1337`; a failed job goes to `ready`).

A second panel on an attempt with a panel in `running`, `agreed` or `tiebroken` is
refused. A re-run after `failed`, `needs_human` or `superseded` is a new row; the
earlier one stays.

### One runner and resume

`panels.runner` holds a random token and `panels.heartbeat_at` a time, both set by
`record_panel`. The runner writes a heartbeat every minute. A client takes over a
`running` panel with one conditional update that succeeds when `runner` is null or
its own, or `heartbeat_at` is older than 5 minutes, and sets its token; two
clients on the same panel actor cannot both run it. At start the client lists
`running` panels, takes over stale ones and continues from the last completed
round. A posted review is not requested again.

### Task ownership and lease

`claim_task` works on a task in `review` and leaves the state (`tasks.rs:332`).
The panel claims the lease as a dedicated panel actor (token in the client's
`[panel]` config) for 60 minutes and renews it on a 10-minute timer for the whole
panel, as dispatch does (`dispatch.rs:70-71`; `log_progress` in the select loop,
`dispatch.rs:751-753`), not once per round: a round with the tiebreaker can
outlast a lease. While it is held, `complete_task` from another actor is refused
(`tasks.rs:486`), and so is `release_task` without `force=true` (`tasks.rs:425`).
`dispatch` refuses a leased task (`dispatch.rs:331-333`), so the panel releases
before redispatching. If the client stops, the lease expires, the task stays in
`review`, and the next runner resumes the panel.

### Reviewer jobs

A reviewer job reuses dispatch's process handling: process group and environment
clearing (`dispatch.rs:627-643`), the allowlist (`BASE_ENV`, `dispatch.rs:40-55`;
`worker_env`, `dispatch.rs:290`), timeout, billing policy and token resolution,
from an entry shaped like `WorkerConfig` (`config.rs:102`). It differs from a
worker job:

- No `claim_task` (the panel holds the lease), branch, push, handoff file or
  attempt upload.
- Several jobs run on one task: dispatch's one-job-per-task check
  (`dispatch.rs:321-329`) covers workers; reviewer jobs are keyed by (panel, slot).
- A detached worktree at `commit_sha` with remotes removed, source files
  read-only, and build output in the job directory (for example
  `CARGO_TARGET_DIR`). At the end the client checks `git status --porcelain` for
  tracked changes; a modified tree makes the review invalid.
- The reviewer writes its structured review to a file named in the prompt; the
  client validates it and posts it with `record_panel_review` under the
  reviewer's own actor token.

Client-rendered reviewer prompts take their version by the AB-42 rule
(`docs/design.md:592-600`); a reviewer that is a session following a skill uses the
file-hash rule (`docs/design.md:798-806`). The general prompt and each section have
their own name and version; the review records the general one in `prompt_template`
and `prompt_template_version` and the sections in `prompt_sections`.

### Reviewer guard

`AUTOBAHN_WORKER` makes the client refuse `pickup`, `checkpoint` and `dispatch`
(`mcp.rs:169,203,254`). Reviewer jobs get it too, and the guard is extended to
refuse `review_panel`. The client cannot stop an agent calling the server with the
token its own profile holds (`docs/design.md:467-469`), and `HOME` is in the
allowlist (`dispatch.rs:42`). Today any actor can force `release_task`
(`tasks.rs:424-425`) and force `update_task` over a lease, including to `done`
(`tasks.rs:213-220`). Server rules for a task with a `running` panel:

- `release_task` and `update_task` with `force=true` are refused for every actor
  except the panel's own actor and a human actor (the `actors.kind` of the token's
  actor, `0001_init.sql:14`). The check sits where the two force flags are read
  (`tasks.rs:215`, `tasks.rs:425`).
- `review_attempt` on a panel's attempt is refused for every non-human actor
  while the panel is `running`. Members post only through `record_panel_review`,
  which accepts a review from an actor registered as the member of that slot.
  `record_panel` (status, heartbeat) accepts only the panel actor.
- `write_handoff` by a non-holder is refused unless that actor was the last
  claimant with no successor (`handoffs.rs:253-262`); the panel actor is the
  successor.

Gaps that remain: a human-kind token is exempt, so a reviewer profile configured
with a user token bypasses these rules and its reviews count as human; reviewer
profiles must hold agent tokens (`docs/design.md:24`). The panel actor's token
must stay out of reviewer environments. After a client death the lease expires and
any actor can claim the task; reviewer jobs die with the client, so the exposure
is a reviewer profile used outside a job.

### Failure handling

- A reviewer job fails or times out: retry once, then replace it with another
  eligible reviewer and record the substitution (`panel_members.replaced`). Fewer
  than two valid round 1 reviews: `needs_human`.
- A rate limit or outage failing every reviewer of one provider: substitute a
  reviewer of another provider if eligible, else `needs_human`. The client has no
  rate limit or queue of its own, so provider limits surface as job failures.
- A round 2 job fails after its retry: the member's round 1 review stays final,
  with no stances, so the other's blocking findings are disputed and go to the
  tiebreaker. A tiebreaker failing twice: `needs_human`.
- Status: `running`, `agreed`, `tiebroken`, `needs_human`, `failed`, `superseded`.

### Compatibility

- New client, old server: panel writes call tools the old server lacks and fail
  loudly. `NewReview` has no `deny_unknown_fields`
  (`autobahn-types/src/lib.rs:267`), so a field added to `review_attempt` would be
  stored as an ordinary review and corrupt labels; hence the new tools.
- Old client, new server: unchanged. New client config keys (`[reviewers.*]`,
  `[panel]`, `rank`) on an old client fail at start, since `Config` and
  `WorkerConfig` are `deny_unknown_fields` (`config.rs:75`, `config.rs:101`);
  upgrade clients first.
- Rollback of migration 0007: the migration only adds nullable or defaulted
  columns and tables, but the server runs `sqlx::migrate!` at start
  (`service/mod.rs:79-82`) and sqlx refuses a database with an applied migration
  the binary lacks (`VersionMissing`). The old binary does not start on a migrated
  database; rollback is restoring the pre-migration backup, which loses panel rows
  written since.

## Change tags and prompts

Each attempt is tagged when its panel starts and can be re-tagged. Languages come
from file extensions and paths by a versioned table in code (`lang_map_version`),
without a model: every language with at least 10% of changed lines, else the top
one; a docs-only change is `docs`. Domain tags (concurrency, network protocol,
storage, frontend, algorithm, build/CI, docs) come from the light model given the
task title, file list, diffstat and the first 300 changed lines; anything outside
the closed set is dropped and counted. Tags are stored in `change_tags` under the
`classifications` row that produced them (source, model, prompt template and
version, `lang_map_version`), and a reclassification is a new row, so two can be
compared. A cell is a (language, domain) pair; outcomes are attributed to cells at
query time.

Prompts: one general reviewer prompt (`review/general`) and one appended section
per domain tag (`review/section/<tag>`), each with its own version, both recorded
on the review. Each section is A/B-tested against the general prompt alone for the
same model within its cells, against an A-vs-A noise floor, with precision and miss
rate reported separately (task 12); the review records the sections from day one.

## Outcomes recorded from day one

Per finding, as append-only `finding_outcomes`: `reproduced` / `not_reproduced`
with a source (`self`, the weakest; `peer`, the other reviewer or the tiebreaker;
`client`, a later re-run of `repro.command`); `confirmed` with basis
`independent` (matched in round 1) or `exchange`; `upheld` / `refuted` by the
tiebreaker; `human_upheld` / `human_refuted` by a human review.

Misses (a defect in code the panel passed) need a link from a later event to the
attempt:

- `attempts.landed_sha` and `landed_at` hold the commit on the default branch that
  contains the change (the squash commit for a squash merge). The client records
  them when the task completes or when it sees the branch merged.
- A `miss` is written only for a revert whose message `This reverts commit X`
  names a commit in the attempt, or a fix task whose handoff or description names
  the earlier task or attempt. Blame-only overlaps are not recorded. A post-merge
  CI failure at `landed_sha` is recorded as `ci_failure` and counts as a miss only
  together with one of those two.
- Credit is derived: every member whose final verdict was `accept` missed it; on a
  rejected attempt, the members that did not report a finding at the lines the fix
  touches.
- An accepted attempt is clean after a maturity window with no miss. The window
  starts at 30 days after `landed_sha`; once the first merged panel changes have
  aged it is set from the observed time to a fix task or revert. It is the config
  key `maturity_days`, and each label records the value used. Until then the
  outcome is pending.

The miss rate is a lower bound: a defect nobody finds produces no event, and a fix
is linkable only if the project runs its fixes through autobahn.

## Capitulation

A flip is a `panel_changes` row. `toward_final` is set later from the first
available truth (a human review, the tiebreaker, a later miss, or a clean maturity
window): toward it is right, away from it wrong. Per (model, prompt version,
sections) the report (task 11) shows flips with and without cited evidence and
their right and wrong counts. Only panels that failed to agree reach the
tiebreaker, so its truth covers hard cases only; a configured share of panels that
agreed after a flip, and about 5% of unanimous accepts, are also sent to it
(`panels.audit=1`), which measures shared misses before the maturity window closes.

## Selection

The client picks A and B from the configured reviewers: different models if two
are available, neither the attempt's worker model if an alternative exists,
neither using the worker's actor. Every selection is a `selections` row with the
policy, cell, each candidate's probability and the seed, so choices can be
evaluated off-policy later. Version 1 is `uniform`. A bandit (Thompson sampling per
cell, a floor of uniform exploration, a prior from the parent cell, a minimum
sample count before data decides) is task 13; its reward is not designed here.

## Data model

Migration `0007_review_panel.sql`. Timestamps are Unix milliseconds. Existing
columns are unchanged. Added to existing tables:

- `reviews`: `panel_id` (null outside a panel), `round` (1, 2 or 3), `revises`
  (the member's earlier review), `prompt_sections` (JSON `[{name, version}]`),
  `content_notes` (JSON array, default `'[]'`).
- `attempts`: `landed_sha`, `landed_at`.

New tables (ids are text; each has `created_at` unless it is a join table):

| Table | Columns beyond ids and references |
| --- | --- |
| `panels` | `attempt_id`; `status` in (`running`, `agreed`, `tiebroken`, `needs_human`, `failed`, `superseded`); `agreement` in (`independent`, `exchange`, `tiebreak`); `result_verdict`; `same_model`; `tiebreak_same_model`; `claims_review_id`; `audit`; `redispatch` (JSON `{reject_count, decision, worker}`); `policy` (JSON: thresholds, code version); `runner`, `heartbeat_at`; `started_at`, `finished_at` |
| `panel_members` | `panel_id`, `slot` in (`a`, `b`, `tiebreak`), `actor_id`, `agent`, `model`, `prompt_template`, `prompt_template_version`, `prompt_sections`, `selection_id`, `replaced`, `input_tokens`, `output_tokens`, `cache_read_tokens`, `cache_write_tokens`, `duration_ms` |
| `findings` | `review_id`, `ordinal`, `kind`, `severity`, `final_severity`, `class`, `file`, `line_start`, `line_end`, `summary`, `scenario`, `evidence`, `repro` (JSON), `reproduced` (self-reported) |
| `finding_clusters` | `panel_id`; `status` in (`confirmed`, `upheld`, `refuted`, `disputed`, `unconfirmed`); `basis` in (`independent`, `exchange`, `tiebreak`, `human`, `none`); `severity` (null while split) |
| `finding_cluster_members` | `cluster_id`, `finding_id`, `matched_by` (`code` or `light:<model>:<template version>`) |
| `finding_stances` | `review_id` (the round 2 review), `finding_id`, `stance` in (`agree`, `disagree`, `cannot_verify`), `severity` (proposed), `evidence` |
| `panel_changes` | `panel_id`, `member_id`, `subject` in (`verdict`, `withdrew_own`, `agreed_other`), `finding_id`, `from_value`, `to_value`, `new_evidence` (null: none cited), `toward_final`, `truth_basis` (`human`, `tiebreak`, `outcome`) |
| `finding_outcomes` | `finding_id` (null for an attempt-level outcome), `attempt_id`, `kind` in (`reproduced`, `not_reproduced`, `confirmed`, `upheld`, `refuted`, `human_upheld`, `human_refuted`, `miss`, `ci_failure`), `source`, `ref` (JSON) |
| `classifications` | `attempt_id`, `source` (`paths`, `model`), `model`, `prompt_template`, `prompt_template_version`, `lang_map_version`, `output` |
| `change_tags` | `classification_id`, `attempt_id`, `kind` (`language`, `domain`), `tag`, `weight` (share of changed lines, languages only) |
| `selections` | `attempt_id`, `role`, `policy` (`uniform`, `fixed`, `thompson`), `cell`, `candidates` (JSON `[{arm, probability}]`), `seed` |

Member reviews are `reviews` rows with a `panel_id`, so `list_attempts`
(`training.rs:501`) keeps returning them and returns the new columns.
`reviews.findings` (a JSON array of strings) stays and holds the summaries;
`findings` exists because a finding needs an identity to be matched, disputed and
scored. `reviews.claims` keeps every claim check.

Metrics. Three existing series change, keeping the project exclusion
(`NOT_EXCLUDED`, `metrics.rs:19`):

- `autobahn_reviews_total` counts every `reviews` row (`metrics.rs:73-95`; its help
  text says "an attempt can have several"), so member reviews would make it jump
  with no change in review practice. Its query gains `WHERE r.panel_id IS NULL`.
- `autobahn_claims_checked_total` and `autobahn_claims_unsupported_total`
  (`metrics.rs:97-131`) sum `json_each(r.claims)` over every review, so two members
  and round 2 revisions would count each claim several times. The query gains
  `AND (r.panel_id IS NULL OR r.id IN (SELECT claims_review_id FROM panels))`: a
  panel contributes its claims member's final review once.
- New: `autobahn_panels_total` (by status and agreement path) and
  `autobahn_panel_changes_total` (flips with and without cited evidence), with the
  same label and exclusion rules.

## Privacy

The project's effective training setting decides what is stored. Until the
per-project setting exists (AB-49) it is the customer's
(`customers.training_opt_in`, `training.rs:360`).

Stored for every customer: finding `summary`, claim text, `supported`, severity,
class, file and line range, stance and proposed severity, outcomes, tags,
selections and member rows. None carries code. The testable rule for `summary`:
the server refuses one that contains a backtick or a newline or exceeds 300
characters; the reviewer prompt says to describe the defect without quoting code,
and the client strips backticks before posting. A test posts summaries with and
without those characters and checks the stored value.

Stored only when the setting is in: `evidence`, `scenario`, `repro.output`, claim
`evidence`, stance `evidence` and `corrected_handoff`. When it is out each is
dropped and `reviews.content_notes` (new; `reviews` has none today,
`0003_training.sql`) records the field names. No attempt is made to detect code in
free text. The redispatch handoff the panel writes carries summaries and locations
only, so it is stored for every customer like any handoff.

This tightens today's handling: claim `evidence` and `corrected_handoff` are
stored for every customer now (`training.rs:622-623`). Existing rows keep their
text; the export reads opted-in customers only (`training.rs:713`) and is
unaffected. Planted-defect canaries run only where the setting is in.

## Human review

A human review is a `review_attempt` from an actor whose `actors.kind` is `human`
(`0001_init.sql:14`); there is no `human` column. The kind is the token's actor's,
so a session running on a user's own token makes its reviews human, outranking the
panel and bypassing the reviewer guard; sessions should use agent tokens. Today
`review_attempt` requires an agent with a model (`training.rs:531`); that check is
relaxed for human actors.

- Label authority: the newest human review, else the panel result, else the newest
  review without a panel id. This replaces "the newest review" (`dataset.rs:132`).
- Override: the human verdict is the label. The panel result is not rewritten and
  no `overridden` status exists; it is derived by comparing the panel's verdict
  with the newest human review.
- Scoring: the human verdict is truth for the panel verdict and outranks the
  tiebreaker. A human review with structured findings gives `human_upheld` for
  panel findings it repeats, `human_refuted` for ones it rejects, and a miss
  (`source=human`) for findings it adds that no member raised. Free-text findings
  score the verdict only.
- A human review that arrives first does not suppress the panel; it runs in the
  background and is scored against the human verdict.
- `needs_human` is set when a panel cannot finish; the task stays in `review`.

## Cost and latency per change

No panel has been run; the experiment and the first 50 panels measure these
inputs. R: one full review. E: one exchange revision. L: one light model call. B:
the tiebreaker call. H: the corrected handoff. C: tagging. p1: share of panels
reaching round 2. p2: share then reaching the tiebreaker. ph: share needing a
corrected handoff.

```
cost    = C + 2R + L + p1 (2E + L) + p2 B + ph H  (+ audit shares of B)
latency = max(R_A, R_B) + L + p1 (max(E_A, E_B) + L) + p2 B_time + ph H_time
```

Reviews run in parallel, so the happy path is about twice the tokens of one review
at about the same wall time plus L. The tiebreaker is the largest call, so p2
matters most. H is paid on every reject and confirmed claim finding, including
panels with no exchange. Two Claude reviewers bill the dispatching profile's
subscription twice per change. Tokens, cache tokens and duration per member are
recorded in `panel_members`; the first 50 panels set the size threshold that
replaces "every change".

## Training labels

Today the export labels an attempt by its newest review (`dataset.rs:132`), writes
`labeled_by` as that review's model (`dataset.rs:146`), applies `--exclude-model`
to the reviewer's model only for `claims.jsonl` (`dataset.rs:789`) and to the
corrector's only for `dpo_handoff.jsonl` (`dataset.rs:762`), and does not filter
`labeled_by` (`dataset.rs:26-29`). None of that changes for single reviews, and no
existing field changes meaning.

- Label resolution replaces `latest()` with the order in "Human review". A review
  with a `panel_id` is never a label by itself; the panel result is.
- A panel label has `labeled_by` null and new fields `label_source` (`human`,
  `panel`, `single`), `agreement` (`independent`, `exchange`, `tiebreak`, `human`)
  and `labeled_by_models` (every contributing member). Consumers reading
  `labeled_by` see null for panel labels.
- `is_good` (`dataset.rs:153`) for a panel label: result `accept`, the claims
  member's `claims` non-empty when the handoff exists, and no unsupported claim
  finding that is confirmed or not cleared.
- `claims.jsonl` from a panel takes the claims member's rows and is dropped by
  `--exclude-model` when that member's model is excluded. `dpo_handoff.jsonl`
  uses the corrector as today.
- New option `--min-agreement independent|exchange|tiebreak`; the default keeps
  everything.

The migration and the export change ship in one task (task 2), before anything
writes a member review, so `latest()` cannot pick a member review. Further files
(`findings.jsonl`, `misses.jsonl`, `exchange.jsonl`, `panels.jsonl`) are task 14;
their data is recorded from day one. Rows whose truth is pending are counted under
`pending` in the manifest. Label quality order for a consumer: human, independent
agreement, exchange agreement, tiebreak.

## Minimum first implementation

After the experiment's GO: tasks 2, 3 and 4, with `landed_sha` recording from
task 7. Tables and export change together; exact-match code matching only; rounds
1 to 3, post-verdict actions, the redispatch rule, runner token and resume in the
client; language tags by path; uniform selection with the selection record; flip
and outcome rows.

Left out, and its cost: the light model (reworded findings become disputes, which
raises the share reaching round 2 and the tiebreaker, a cost and not a wrong
result); domain tags; prompt sections; the bandit; miss detectors; the extra export
files; the `delegate` skill change (until task 15 the session reads panel results
from `list_attempts` by hand).

## Follow-up tasks

All depend on AB-42 (merged).

1. **Experiment.** Run the arms in "Success criterion"; record GO or NO-GO in the
   project docs. Depends on: none.
2. **Schema, types and export labels.** Migration 0007, types, `record_panel` and
   `record_panel_review`, the reviewer guard rules, `review_attempt` relaxed for
   human actors, label resolution, `label_source`, `--min-agreement`, the metrics
   changes, the summary and privacy rules; tests that old reviews and existing
   exports are unchanged. Depends on: 1 (GO).
3. **`autobahn-panel` crate.** Consistency check, matching, agreement and severity
   rules, result, flip detection; property tests with scripted reviewers, on the
   simulator (AB-41) when it exists. Depends on: 2.
4. **Client reviewer orchestrator.** `[reviewers.*]` and `[panel]` config, worker
   `rank`, reviewer jobs and guard, rounds 1 to 3, failure handling, runner token
   and resume, lease timer, `review_panel`, uniform selection, language tags,
   post-verdict actions, the redispatch rule. Depends on: 2, 3; escalation uses
   `blocked` until AB-44.
5. **Per-project training setting** (AB-49, already filed). Customer opt-in
   overridable per project either way. Depends on: none. Until it lands the privacy
   rule uses the customer setting and canaries wait.
6. **Canaries.** Planted-defect copies through the panel as a standing recall
   measure, opted-in projects only. Depends on: 4, 5.
7. **Landing and miss links.** `landed_sha`/`landed_at`, revert and fix-task
   detectors, the maturity window and its calibration. Depends on: 4.
8. **Light model.** `[light]` config, matching and the post-exchange check,
   decisions recorded with model and template version. Depends on: 3, 4.
9. **Long-running runner** (AB-51, already filed). Owns dispatch and panels and
   outlives sessions. Depends on: 4.
10. **Domain tagging.** Classifier, closed set, reclassification comparison.
    Depends on: 8.
11. **Flips and reviewer report.** `toward_final`, audit samples to the
    tiebreaker, per-(model, prompt) report and metrics. Depends on: 4; fuller truth
    with 7.
12. **Prompt sections and A/B.** Templates, composition, noise floor, comparison
    report. Depends on: 4, 10.
13. **Bandit selection.** Thompson policy per cell above a sample threshold; the
    reward is designed here. Depends on: 7, 10, 11, 12.
14. **Training export files.** `findings`, `misses`, `exchange`, `panels`.
    Depends on: 2, 7, 11.
15. **Delegate skill.** Read the panel result before the newest review; call
    `review_panel`. Depends on: 4.

## Open questions for the owner

1. Until AB-44 lands, escalation is `blocked` with a note. Is that visible enough,
   or should the panel also notify another way?
2. The `rank` order is a client config integer. Should the server hold worker
   strength so that two machines' clients agree?
3. When only one strong model exists the tiebreaker is that model with a third
   method. Acceptable, or `needs_human` instead?
