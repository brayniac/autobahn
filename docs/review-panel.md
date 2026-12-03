# Review panel

Status: design (AB-43). Nothing here is implemented. It builds on AB-42
(`prompt_template` and `prompt_template_version` on attempts and reviews,
merged). References of the form `path:line` are to origin/main at 3920717. Bare
names: `dispatch.rs`, `mcp.rs`, `config.rs` and `main.rs` are in
`crates/autobahn-client/src`; `tasks.rs`, `training.rs` and `handoffs.rs` are in
`crates/autobahn-server/src/service`; `dataset.rs` and `metrics.rs` are in
`crates/autobahn-server/src`.

Today one reviewer, usually the dispatching interactive session, follows the
`delegate` skill and records one `review_attempt` (`training.rs:521`), and the
export labels an attempt by its newest review (`dataset.rs:132`). One review has no
error estimate, cannot be compared with another model on the same change, and its
misses are not measured. The panel produces a verdict, findings confirmed by a second
reviewer, by exchange evidence or by a tiebreaker ruling, and data on which (model, prompt) pairs review well
on which kinds of change.

## Success criterion and non-goals

Before any panel code is built, a scripted experiment (task 1) decides whether
the panel is worth building. Its baseline is fresh single reviewers run on the
experiment's inputs, not the stored reviews: those cover originals only, come from
other models and prompts, and say nothing about planted defects.

Inputs:

- About 30 originals: accepted attempts with a review, from projects whose
  effective training setting is in.
- At least 40 planted-defect copies: an original with one defect written into the
  diff. The primary set is real defects that reviews confirmed in rejected worker
  attempts (the AB-33, AB-35, AB-40 and AB-42 rounds, for example), re-inserted
  into the accepted version of the task; each copy's note records its source
  review and finding and how it was re-inserted (file, hunk). It is topped up with
  defects written by Claude Opus from a fixed class list (missing check,
  off-by-one, wrong error path, race, doc/code mismatch), each a bug a test could
  catch. When a real defect is re-inserted, the regression test the accepted
  version added for it is removed and the per-copy note says so, because a real
  defect arrives without a test that catches it. The result records the count of
  each origin.
- Isolation: each original and copy is reviewed in a fresh single-commit
  repository holding the changed tree, with no remote and no history containing
  the original, so a reviewer cannot diff against the clean version. The
  experiment gives each reviewer the base-to-change diff as a file named in the
  prompt, since the repository has no base. Reviewers run with no tracker access
  (no token, no MCP registration: an empty HOME or a profile without autobahn),
  no network tools (no gh, web fetch or git remotes; the model API is the only
  network use), and a prompt with task references and titles removed and a
  neutral description of the change. The handoff is kept with its task and
  branch references removed, so its claims can be checked; for a re-inserted
  real defect its description of that fix and of the removed test are also
  removed, and the per-copy note records the edit. Otherwise a reviewer could look the defect
  up in the tracker or on public GitHub. Canaries (task 6) run the same way.
- Prompts: the adversarial round 1 prompt and the exchange prompt come from task
  1 (see "Reviewer prompts"); production Opus and Sonnet panels run the same
  adversarial prompt, so the result covers the default panel.
- Reviewers: Claude Opus and Claude Sonnet, both with the adversarial method
  prompt, so the single arms compare models, not methods. The checklist method
  is for same-model panels and is not measured here.

Arms. Each reviewer reviews every original and copy three times (runs 1 to 3):

- single: one reviewer's round 1 transcript from the panel arm. The round 1 prompt
  is the single reviewer's prompt, so the arms differ only after round 1;
- control: the two reviewers' round 1 reviews of one run combined without an
  exchange (union of findings; reject if either rejects);
- panel: the same round 1 reviews plus the exchange, no tiebreaker.

Scale: about 70 changes x 2 reviewers x 3 runs, about 420 round 1 reviews, plus up
to 420 exchange reviews. The experiment matches by exact range only (the version 1
rule in "Agreement"), so most copies reach round 2. Bar d depends on
which single reviewer is best: a cheaper one makes the 3x limit harder.

Measures, per run:

- Caught: a copy is caught when the arm's final result has a finding in the
  planted file whose line range, in the new file's numbering at the copy's
  `commit_sha`, overlaps the planted range. A defect made by deleting lines is
  located at the line before and the line after the deletion in the new file; a
  finding overlapping either counts. For the panel the finding must be confirmed;
  for a single reviewer or the control any finding counts. A copy whose panel is
  still disputed after the exchange (no tiebreaker) is not caught, and neither is
  a copy whose review in the single or control arm is invalid or failed.
- False rejects: originals on which the arm's verdict is reject, plus originals
  on which the panel has no verdict (still disagreeing after the exchange, no
  tiebreaker) or the review is invalid or failed. Unresolved originals count as
  false rejects in every arm.
- Cost: input, output, cache read and cache write tokens per arm in USD at list
  price on the run date (cache at its own rates; prices recorded). Panel cost is
  both round 1 runs plus the exchange runs.
- Also reported: wall time, flips and the evidence each cited. "Cites evidence"
  is mechanical: a non-empty `evidence` field containing a `path:line` that exists
  in the change's tree, or a non-empty structured `repro` (`command` and
  `output`). Nothing else counts. Findings and stances both carry `repro`.

Noise, per measure (caught, false rejects, cost): the largest spread (highest
minus lowest of the 3 runs) over all arms, with a floor of 1 for the two counts.
Means are over the 3 runs. The best single reviewer S has the higher mean caught
(tie: lower mean cost); K is the control and P the panel. GO requires all of:

- a. caught(P) >= 1.2 x caught(S), and caught(P) - caught(S) exceeds the caught
  noise;
- b. false rejects(P) <= false rejects(S) plus the false reject noise;
- c. false rejects(P) is below false rejects(K) by more than the false reject
  noise, and caught(P) >= caught(K) minus the caught noise;
- d. cost(P) <= 3 x cost(S) plus the cost noise.

Any bar missed is NO-GO: the panel shape is rethought before any later task
starts, and the null result is written to the project docs.

Result (AB-53, 2026-12-02): NO-GO. Over 30 originals and 40 planted copies,
three runs, means: caught single Opus 25.00, single Sonnet 20.33, control 26.67,
panel 8.33 (of 40); false rejects 12.67, 7.33, 13.33 and 12.00 (of 30); cost
$41.06, $9.45, $50.50 and $62.88. Noise: caught 4, false rejects 2, cost 1.92.
Bars a and c fail, b and d pass. Of 55 copy-runs a member caught and the panel
did not, 46 were disputed change-runs. In 34 of those, one member's finding on
the planted defect was confirmed; 21 of the 34 were disputed only over findings
outside the planted range, and 13 also over another finding at the planted range
(in 7, the other member's finding there was not confirmed). In the 46, each of
the 40 unconfirmed blocking findings had an `agree` stance whose evidence failed
the mechanical test. No aggregation of these two reviewers reaches bar a: their
round 1 union catches 26.67 against the 30.00 bar a needs. Measures, mechanism,
counterfactuals and spend ($206.21 against a $300 ceiling) are in
`docs/journal/2026-12-02-review-panel-experiment.md`. Follow-up task 2 and the
tasks that depend on it wait until the panel shape is rethought.

Budget: the experiment runs in batches of 10 changes and reports token usage and
USD after each. After the first the owner sets a ceiling; it stops and asks when
the projected total (mean batch cost x batches) exceeds it.

Non-goals: scoring human reviewers as reviewer arms; training reviewer models (the
export produces labels only); a cost-aware bandit reward; a server-side
orchestrator; changing dispatch other than the redispatch after a reject.

## Terms

A reviewer is a (model, prompt template version, prompt sections) triple plus the
agent that runs it. The change is the attempt under review. A finding is one
claimed problem with a file and line range, a scenario and evidence. A claim check
(`ClaimCheck`, `crates/autobahn-types/src/lib.rs:255`) is a verdict on one handoff
claim; an unsupported one is also a finding of kind `claim`. A member is one
(model, prompt) instance in a panel, in slot `a`, `b` or `tiebreak`. A strong model
is one marked `strong = true` in the client's `[reviewers.*]` config. The light
model is the cheap model that matches findings and classifies changes.

## Capitulation

A reviewer can change its vote because of the other's confidence rather than its
evidence. The rule, in the experiment and later: a stance or verdict change
confirms a finding only when it cites evidence (the mechanical test in "Success
criterion"). A flip or `agree` without evidence is a `panel_changes` row and
confirms nothing. A flip's `toward_final` is set later from the first available
truth (a human review, the tiebreaker, a later miss, or a clean maturity window):
toward it is right, away from it wrong. The report (task 11) shows, per (model,
prompt version, sections), flips with and without cited evidence and their right
and wrong counts. The tiebreaker only sees panels that failed to agree, so to
measure shared misses early every panel that agreed after a flip, and about 5% of
unanimous accepts, also go to it (`panels.audit=1`).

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
the attempt's model where an alternative exists; the server cannot enforce this
(its self-review check compares actors only, `training.rs:597`), so it is client
selection logic.

With one configured reviewer model the panel runs it twice with prompts of
materially different method: an adversarial "break this change" prompt and a checklist of
the handoff's claims and the failure modes of the change's language and files. Reordering instructions
does not count. The second prompt is written by a different model than the first;
each template records `method` and `written_by`, and the client refuses a
same-model panel whose templates share either. The prompts are in "Reviewer
prompts". The panel records `same_model=true`
and its agreement rates are reported separately.

Each review is structured; the client re-asks once if it is malformed:

```
verdict:   accept | reject
findings:  [{ kind: defect | claim, severity: blocking | minor,
              class: correctness | concurrency | resource | security |
                     error_handling | api | test | docs | other,
              file, line_start, line_end,
              summary,   # one line, no code (see Privacy)
              scenario,  # inputs -> wrong result
              evidence,  # what was read or run, and what it showed
              repro: { command, output } ?, reproduced: true | false | null }]
claims:    [{ claim, supported, evidence }]   # every handoff claim checked
corrected_handoff: text ?                     # see Result
```

Consistency rule, checked by code: `reject` requires at least one blocking
finding and `accept` allows none. A violation is re-asked once, then the review
is recorded as invalid and the member counts as failed.

### 2. Agreement, computed by code

Verdict comparison is `a.verdict == b.verdict`; no model is involved.

Code matches two findings only when both are `defect` findings with the same
file, the same `class` and identical `(line_start, line_end)`. Nearby but
different lines are never merged by code, because two defects can sit on adjacent
lines. Claim findings are never matched by their text (see "Claim handling").
Everything else is unmatched.

The light model, when present, receives candidate defect pairs (same file, ranges
overlapping or within 5 lines, any class) and answers one question per pair, "do
these two findings describe the same defect, yes or no", with a one-line reason;
it never sees or produces a verdict. Without it (version 1) reworded duplicates
stay as two clusters, each confirmed or not on its own. That inflates finding
counts in labels but not the planted-defect measure, which is by location. A
stance names the other reviewer's finding by id, so the exchange needs no matching.

Severity. A cluster (a matched pair or a lone finding) holds each author's
severity. After the exchange each author states a final severity for its own
finding, and a stance may propose one for the finding it addresses. The cluster is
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
cannot_verify with evidence and optionally a proposed severity; new findings; and
for each change the evidence that caused it. The round 2 review is a new `reviews`
row; a finding kept from round 1 is a new `findings` row in it that names the
round 1 row it carries, and round 1 rows are never changed. Every change is a
`panel_changes` row (see "Capitulation").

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
and each split severity. It sees both final reviews and the exchange record and
follows the same consistency rule. Its decisions are recorded as `upheld` or
`refuted` and scored later like any reviewer's; it is not ground truth.

It is never the same (model, prompt) as a member of the panel it decides.
Choice, in order:

1. a strong model that is not a member's model, from another provider than the
   members' where one is configured; where several are eligible, rotated by
   measured accuracy (Claude Opus is the default when it is not a member);
2. if every strong model is a member's, such as the default Opus and Sonnet pair
   (only Opus is strong), Opus with the third-method prompt. The panel records
   `tiebreak_same_model=true`; those decisions are reported separately, scored like
   any other, and always audited, meaning counted in the reviewer report against
   human and miss outcomes (no second tiebreaker run). This is the version 1
   default;
3. with no third-method prompt, the panel goes to `needs_human`.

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

The result is a `panels` row, not a `reviews` row: it has no single reviewer. Only
an `agreed` or `tiebroken` panel is a result, and at most one exists per attempt
(a second is refused while one is `running`, `agreed` or `tiebroken`).

### Claim handling

Every member review keeps all its claim checks in `reviews.claims`, as today:
`is_good` needs the handoff's claims checked (`dataset.rs:153-160`) and
`claims.jsonl` writes one row per check (`dataset.rs:784-800`). An unsupported
check is also a `claim` finding, so it can be disputed. One raised by a reviewer
forces the exchange and the other answers with a stance and evidence. The attempt
stays out of `sft.jsonl` (today's rule: no unsupported claim) unless the other
reviewer disagrees with evidence and the author withdraws it, or the tiebreaker
rejects it.

The claims member is the member whose final review has the most claim checks
(slot `a` on a tie); `panels.claims_review_id` names that review. `claims.jsonl`
takes rows from it only, so no claim appears twice and no text matching is
needed.

### Post-verdict actions

All run in the client with the panel's actor and token.

- accept: `complete_task` (state `done`).
- reject: record a handoff with the corrected handoff text, the confirmed
  findings in full (scenario and evidence), and the attempt's code reference
  (`CodeRef`: `repo`, `branch`, `commit`), so the redispatched worker starts from the
  rejected commit and its push fast-forwards the task branch; without a code
  reference dispatch starts from the default branch (`dispatch.rs:497-511`) and
  the push to `task/<id>` is refused. The handoff goes to every project, like any handoff
  today; the training opt-in rule governs only the panel's own stored evidence and
  exports. Release the lease to state `ready`, then redispatch; the
  dispatch prompt includes the latest handoff (`dispatch.rs:560`). The redispatch
  releases the lease first and `dispatch` proceeds as today: it builds its tracker
  from the worker's token and claims as the worker (`dispatch.rs:308-309`,
  `343-347`).
- The panel that redispatches also waits on that job and panels its attempt, until
  accept or escalation. The runner owns the chain, not the session. The rejecting
  panel keeps its status; its `redispatch` record has `next_panel` null, and its
  runner keeps the heartbeat, until a panel exists on the redispatched attempt, so
  resume finds an open chain like a `running` panel.
  A runner that does not have the job id finds the attempt with
  `list_attempts`; if the job failed (task back in `ready`, `dispatch.rs:1337`)
  or no attempt appears within the worker's timeout, it escalates with the job's
  error.
- Redispatch rule. `reject_count` is the number of result-`reject` panels on the
  task's attempts. First reject: the same worker. Second: the next stronger
  configured worker by an integer `rank` on `WorkerConfig` (`config.rs:102`) in the
  client's config (the lowest rank above the current one among headless-allowed
  workers; none: escalate). Third: escalate. Before acting the client records
  `panels.redispatch` (`reject_count`, `decision`, `worker`, `done`,
  `dispatched_at`, `next_panel`) in the same update as the reject result, so a
  crash cannot leave a reject with no record; creating the next panel and setting
  `next_panel` are one server operation. It sets `done`
  after `dispatch` returns a job id. A runner resuming a panel whose `redispatch` is
  recorded and not `done`, with the task still `ready` and no newer job, follows
  the recorded worker, and escalates if that worker is not in its local config.
- Escalation goes to the attention list, AB-44 (done), ordered before or alongside
  task 4. If it is absent when task 4 ships, the panel releases the task to
  `blocked` with a note naming the panels; no other channel is added.
- `needs_human`: the lease is released with `state=review` and a note, so the
  task is back in `review`.
- A human closes the task mid-panel: the runner checks the task state at each
  heartbeat and round boundary, stops its jobs and sets the panel to `superseded`,
  with no action. Its reviews stay and are scored against the human decision.

## Where it runs

Version 1: in autobahn-client, started by a `review_panel` tool call from the
per-project interactive session, as a background task of the client process. The
server stores and validates; it does not compute agreement or choose reviewers.
Both are pure functions in a new crate, `autobahn-panel`, behind traits for
launching a reviewer, calling the light model and reading the clock, tested with
scripted reviewers. The long-running runner (AB-51) calls the same code: all panel
state is on the server.

`review_panel` takes the attempt id of a dispatched job (attempts come only from
dispatch, `upload_attempt_with` in `dispatch.rs`). It refuses a failed attempt, a task not in
`review`, and an attempt with a panel `running`, `agreed` or `tiebroken`. A re-run
after `failed`, `needs_human` or `superseded` is a new row.

### Trigger and pending uploads

The attempt id exists only after the upload succeeds. A job stays `running` until
the upload succeeds or its tries end (`after_worker` in `supervisor.rs`); a failed
upload leaves `attempt.pending.json` in the job's control directory, retried at
the next client start (`resume_pending_attempts` in `dispatch.rs`, called from
`main.rs`). A job and its attempt id are in
the job's `state.json`, so after a restart `job_status` still reports the
attempt; a session that lost the job id finds the attempt with `list_attempts`
(`training.rs:501`): the newest with no panel and no review. Within one session,
`wait_job` reporting an `attempt` id is the trigger; with none, `review_panel`
refuses and says the upload is pending. A successful job's task is in `review`
with no lease (`finish` in `dispatch.rs`).

### One runner and resume

Panels store the repository identity (the task's repo remote URL, as dispatch
records on attempts and handoffs). A runner runs or takes over only panels whose
repository it has locally, matched by remote URL, and leaves the others.
`panels.runner` (a random token) and `panels.heartbeat_at` are set by
`record_panel`; the runner writes a heartbeat every minute. A client takes over a
`running` panel with one conditional update that succeeds when `runner` is null or
its own, or `heartbeat_at` is older than 5 minutes, so two clients on the panel
actor cannot both run it. At start it lists `running` panels, takes over stale
ones (and panels with an open redispatch chain, the same way) and continues from
the last completed round; a posted review is not requested
again.

### Task ownership and lease

`claim_task` moves a task in `review` to `in_progress`, and lease expiry returns
it to `review` (AB-50). The
panel claims the lease as a dedicated panel actor (token in the client's `[panel]`
config) for 60 minutes and renews it on a 10-minute timer for the whole panel, as
dispatch does (`dispatch.rs:70-71`, `751-753`), since a round with the tiebreaker
can outlast a lease. While it is held, `complete_task` from another actor is
refused (`tasks.rs:500`), and so is `release_task` without `force=true`
(`tasks.rs:439`). `dispatch` refuses a leased task (`dispatch.rs:331-333`), so the
panel releases before redispatching. If the client stops, the lease expires, the
sweeper returns the task to `review` and the next runner resumes the panel.

### Reviewer jobs

A reviewer job reuses dispatch's process handling: process group and environment
clearing (`dispatch.rs:627-643`), the allowlist (`BASE_ENV`, `dispatch.rs:40-55`;
`worker_env`, `dispatch.rs:290`) with `HOME` replaced by a reviewer profile that
has no autobahn MCP registration and can still bill, timeout, billing and token resolution, from an
entry shaped like `WorkerConfig` (`config.rs:102`). It differs from a worker job:
no `claim_task` (the panel holds the lease), branch, push, handoff file or upload;
jobs are keyed by (panel, slot), since dispatch allows one job per task
(`dispatch.rs:321-329`); it runs in a detached worktree at `commit_sha` with
remotes removed, source files read-only and build output in the job directory, and
a modified tracked tree (`git status --porcelain`) invalidates the review. Reviewer
jobs get the experiment's isolation: no tracker token or autobahn MCP registration
(they need none, since they only write a file), so neither member can read the
other's posted review before its own is done. The
reviewer writes its structured review to a file named in the prompt and the client
validates it and posts it with `record_panel_review` under the reviewer's own actor
token. Prompt versions follow "Reviewer prompts" (sha256 of the committed file);
the review records the general prompt in `prompt_template` and
`prompt_template_version` and the sections in `prompt_sections`.

### Reviewer guard

`AUTOBAHN_WORKER` makes the client refuse `pickup`, `checkpoint` and `dispatch`
(`mcp.rs:169,203,254`); reviewer jobs get it and it also refuses `review_panel`.
The client cannot stop an agent calling the server with its own profile's token
(`docs/design.md:472-474`), and today any actor can force `release_task`
(`tasks.rs:438-439`) and force `update_task` over a lease, including to `done`
(`tasks.rs:213-220`). Server rules for a task with a `running` panel:

- `release_task` and `update_task` with `force=true` are refused for every actor
  except the panel's actor and a human actor (`actors.kind`, `0001_init.sql:14`),
  checked where the flags are read (`tasks.rs:215`, `tasks.rs:439`).
- `review_attempt` on a panel's attempt is refused for non-human actors while the
  panel is `running`. Members post only through `record_panel_review`, which
  accepts a review from the actor registered for that slot; `record_panel` accepts
  only the panel actor.
- `write_handoff` by a non-holder is refused unless that actor was the last
  claimant with no successor (`handoffs.rs:255-270`); the panel actor is the
  successor.

A human-kind token is exempt and its reviews count as human, so the client refuses
to start a reviewer job whose token belongs to a human actor. The panel token stays
out of reviewer environments.

### Failure handling

- A reviewer job fails or times out: retry once, then replace it with another
  eligible reviewer and record it (`panel_members.replaced`). Fewer than two valid
  round 1 reviews: `needs_human`.
- A rate limit or outage on every reviewer of one provider: substitute another
  provider's reviewer if eligible, else `needs_human`. The client has no rate limit
  or queue, so provider limits surface as job failures.
- A round 2 job fails after its retry: that member's round 1 review stays final
  with no stances, so the other's blocking findings are disputed and go to the
  tiebreaker. A tiebreaker failing twice: `needs_human`.
- Status: `running`, `agreed`, `tiebroken`, `needs_human`, `failed`, `superseded`.

### Compatibility

- New client, old server: panel calls fail loudly. A field added to
  `review_attempt` would be stored as an ordinary review, since `NewReview` has no
  `deny_unknown_fields` (`autobahn-types/src/lib.rs:267`); hence the new tools.
- Upgrade clients first: `Config` and `WorkerConfig` are `deny_unknown_fields`
  (`config.rs:75`, `config.rs:101`), so new keys fail on an old client.
- Rollback of migration 0007 is restoring the pre-migration backup: sqlx refuses a
  database with an applied migration the binary lacks (`service/mod.rs:79-82`).
  Panel rows written since are lost.

## Reviewer prompts

Each is a committed file under `prompts/review/`, and its version is the sha256 of
the file as committed (not the dispatch-prompt sentinel rule, which is for
`render_prompt`). Task 1 writes the adversarial "break this change" round 1
prompt and the exchange prompt, because the experiment needs them; task 4 adds
the checklist prompt (the handoff's claims and the failure modes of the change's
language and files) for same-model panels and the third-method tiebreak prompt. The second method's prompt is written by a different model than
the first, and each file records `method` and `written_by`.

## Change tags and prompts

Each attempt is tagged when its panel starts and can be re-tagged. Languages come
from file extensions and paths by a versioned table in code (`lang_map_version`),
without a model: every language with at least 10% of changed lines, else the top
one; a docs-only change is `docs`. Domain tags (concurrency, network protocol,
storage, frontend, algorithm, build/CI, docs) come from the light model given the
task title, file list, diffstat and first 300 changed lines; tags outside the
closed set are dropped and counted. Tags are stored in `change_tags` under the
`classifications` row that produced them, and a reclassification is a new row, so
two can be compared. A cell is a (language, domain) pair; outcomes are attributed
to cells at query time.

Prompts: one general prompt (`review/general`) and one appended section per domain
tag (`review/section/<tag>`), each versioned and recorded on the review. Each
section is A/B-tested against the general prompt alone for the same model within
its cells, against an A-vs-A noise floor, with precision and miss rate reported
separately (task 12).

## Outcomes recorded from day one

Per finding, as append-only `finding_outcomes`: `reproduced` / `not_reproduced`
with a source (`self`, the weakest; `peer`; `client`, a later re-run of
`repro.command`); `confirmed` with basis `independent` or `exchange`; `upheld` /
`refuted` by the tiebreaker; `human_upheld` / `human_refuted`. Misses (a defect in
code the panel passed) need a link from a later event to the attempt:

- `attempts.landed_sha` and `landed_at` (migration 0007) hold the default-branch
  commit containing the change (the squash commit for a squash merge); the client
  records them when the task completes or the branch is seen merged (task 4).
- A `miss` is written only for a revert whose `This reverts commit X` names a
  commit in the attempt, or a fix task whose handoff or description names the
  earlier task or attempt. Blame-only overlaps are not recorded. A post-merge CI
  failure at `landed_sha` is a `ci_failure` and counts as a miss only with one of
  those two.
- Credit is derived: every member whose final verdict was `accept` missed it; on a
  rejected attempt, the members that did not report a finding at the lines the fix
  touches.
- An accepted attempt is clean after `maturity_days` (config, recorded on each
  label) with no miss: 30 days after `landed_sha` at first, later set from the
  observed time to a fix or revert. Until then the outcome is pending.

The miss rate is a lower bound: an unfound defect produces no event, and a fix is
linkable only if the project runs its fixes through autobahn.

## Selection

The client picks A and B from the configured reviewers: different models if two
are available, neither the attempt's worker model if an alternative exists,
neither using the worker's actor. Every selection is a `selections` row with the
policy, cell, each candidate's probability and the seed, so choices can be
evaluated off-policy. Version 1 is `uniform`. A bandit (Thompson sampling per
cell, a floor of uniform exploration, a prior from the parent cell, a minimum
sample count before data decides) is task 13; its reward is not designed here.

## Privacy

The project's effective training setting decides what is stored: its own
`projects.training` when set, else the customer's `training_opt_in` (AB-49;
`record_attempt` in `training.rs`).

Stored for every customer, none carrying code: finding `summary`, claim text,
`supported`, severity, class, file and line range, stance and proposed severity,
outcomes, tags, selections and member rows. The server refuses a `summary` with a
backtick or newline or over 300 characters; the prompt says not to quote code and
the client strips backticks.

Stored only when the setting is in: `evidence`, `scenario`, `repro.output`, claim
`evidence`, stance `evidence` and `corrected_handoff`. When it is out each is
dropped and `reviews.content_notes` (new, `0003_training.sql` has none) records the
field names. Code in free text is not detected. The redispatch handoff is outside
this rule and is stored like any handoff.

This tightens today's handling: claim `evidence` and `corrected_handoff` are
stored for every customer now (`review_attempt` in `training.rs`). Existing rows
keep their text and the export reads opted-in projects only (`training_attempts`
in `training.rs`). Experiment inputs and canaries come only from projects where
the setting is in.

## Human review

A human review is a `review_attempt` from an actor whose `actors.kind` is `human`
(`0001_init.sql:14`). Today `review_attempt` requires an agent with a model
(`training.rs:531`); that is relaxed for human actors.

- Label authority: the newest human review, else the panel result, else the newest
  review without a panel id (replacing `dataset.rs:132`). The panel result is
  never rewritten and has no `overridden` status; an override is derived by
  comparing verdicts.
- Scoring: the human verdict is truth for the panel verdict and outranks the
  tiebreaker. Structured human findings give `human_upheld` for panel findings
  repeated, `human_refuted` for ones rejected, and a miss (`source=human`) for
  findings no member raised. Free-text findings score the verdict only.
- A human review that arrives first does not suppress the panel; it runs in the
  background and is scored against the human verdict.

## Cost and latency per change

No panel has been run; the experiment and the first 50 panels measure these. Per
change: C tagging, 2R two reviews (parallel, so about one review's wall time),
L light model calls, p1 x (2E + L) the exchange (p1 is the share of panels
reaching round 2), p2 x B the tiebreaker (p2 the share then reaching it), ph x H
the corrected handoff (ph the share needing one, every reject), and the audit
share of B. Two Claude reviewers bill the dispatching profile's subscription twice
per change. Tokens and duration per member are recorded in `panel_members`; the
first 50 panels set the size threshold that replaces "every change".

## Training labels

Today the export labels by the newest review (`dataset.rs:132`), writes
`labeled_by` as its model (`dataset.rs:146`), applies `--exclude-model` to the
reviewer only for `claims.jsonl` (`dataset.rs:790`) and to the corrector only for
`dpo_handoff.jsonl` (`dataset.rs:762`), and does not filter `labeled_by`
(`dataset.rs:26-29`). None of that changes for single reviews.

- Label resolution replaces `latest()` with the order in "Human review"; a review
  with a `panel_id` is never a label by itself.
- A panel label has `labeled_by` null and new fields `label_source` (`human`,
  `panel`, `single`), `agreement` (`independent`, `exchange`, `tiebreak`, `human`)
  and `labeled_by_models`.
- `is_good` (`dataset.rs:153`) for a panel label: result `accept`, the claims
  member's `claims` non-empty when the handoff exists, and no unsupported claim
  finding that is confirmed or not cleared. `claims.jsonl` takes the claims
  member's rows and is dropped by `--exclude-model` for that member's model.
- New option `--min-agreement independent|exchange|tiebreak`; the default keeps
  everything. Rows with pending truth are counted under `pending` in the manifest.
  Quality order for a consumer: human, independent, exchange, tiebreak.

The migration and the export change ship in one task (task 2), before anything
writes a member review, so `latest()` cannot pick a member review. Further files
(`findings.jsonl`, `misses.jsonl`, `exchange.jsonl`, `panels.jsonl`) are task 14.

## Minimum first implementation

After the experiment's GO, tasks 2, 3 and 4 form a complete panel that runs
without the rest: tables and export together; exact-range code matching; rounds 1
to 3; post-verdict actions and redispatch; runner token and resume; `landed_sha`
recording; language tags by path; uniform selection with the selection record;
flip and outcome rows; `list_panels`; and the `delegate` skill change (read the
panel result before the newest review; call `review_panel`).

Left out, and its cost: the light model (reworded findings become disputes, which
raises the share reaching round 2 and the tiebreaker: a cost, not a wrong result);
domain tags; prompt sections; the bandit; miss detectors; the extra export files;
the flip report.

## Follow-up tasks

All depend on AB-42 (merged).

1. **Experiment** (arms, bars, budget above), including the adversarial round 1
   prompt, the exchange prompt and the isolation harness. Depends on: none.
2. **Schema, types, export.** Migration 0007 (detail below), types, `record_panel`,
   `record_panel_review`, `list_panels`, guard rules, human-actor relaxation, label
   resolution, `--min-agreement`, metrics, summary and privacy rules; old reviews
   and exports unchanged. Depends on: 1 (GO; AB-53 returned NO-GO).
3. **`autobahn-panel` crate.** Matching, agreement, severity, result, flips;
   property tests with scripted reviewers (AB-41 simulator when it exists).
   Depends on: 2.
4. **Client orchestrator.** `[reviewers.*]` (with `strong`), `[panel]`, `rank`,
   reviewer jobs and guard, rounds 1 to 3, failures, runner and resume, lease
   timer, `review_panel`, uniform selection, language tags, post-verdict actions,
   `landed_sha` recording, the third-method tiebreak prompt, repository identity
   on panels, the redispatch chain, `delegate` skill change. Depends on: 2, 3; AB-44 before
   or alongside.
5. **Per-project training setting** (AB-49, done). Depends on: none.
6. **Canaries** in fresh single-commit repositories, opted-in projects only.
   Depends on: 4, 5.
7. **Miss detectors**, maturity window and calibration. Depends on: 4.
8. **Light model.** `[light]`, matching, post-exchange check. Depends on: 3, 4.
9. **Long-running runner** (AB-51, filed). Depends on: 4.
10. **Domain tagging.** Depends on: 8.
11. **Flips and reviewer report**, audit samples, metrics. Depends on: 4; 7 for
    fuller truth.
12. **Prompt sections and A/B.** Depends on: 4, 10.
13. **Bandit selection**; the reward is designed here. Depends on: 7, 10, 11, 12.
14. **Export files** `findings`, `misses`, `exchange`, `panels`. Depends on: 2, 7, 11.

### Task 2 detail: data model and metrics

Migration `0007_review_panel.sql`. Timestamps are Unix milliseconds; ids are text;
new tables have `created_at`; existing columns are unchanged. Added to `reviews`:
`panel_id`, `round` (1, 2, 3), `revises`, `prompt_sections` (JSON), `content_notes`
(JSON array, default `'[]'`). Added to `attempts`: `landed_sha`, `landed_at`.
Member reviews are `reviews` rows, so `list_attempts` (`training.rs:501`) returns
them. `reviews.findings` (strings) stays and holds the summaries; `findings` gives
each finding an identity; `reviews.claims` keeps every check.

- `panels`: `attempt_id`, `status`, `agreement`, `result_verdict`, `same_model`,
  `tiebreak_same_model`, `claims_review_id`, `audit`, `redispatch` (JSON), `policy`,
  `repo` (matched with the client's URL normalisation, `dispatch.rs:1832-1840`),
  `runner`, `heartbeat_at`, `started_at`, `finished_at`; `panel_members`: `panel_id`,
  `slot`, `actor_id`, `agent`, `model`, prompt name, version and sections,
  `selection_id`, `replaced`, the four token counts, `duration_ms`.
- `findings`: `review_id`, `ordinal`, `carries`, `kind`, `severity`,
  `final_severity`, `class`, `file`, `line_start`, `line_end`, `summary`,
  `scenario`, `evidence`, `repro`, `reproduced`. `finding_clusters`: `panel_id`,
  `status` (confirmed, upheld, refuted, disputed, unconfirmed), `basis`
  (independent, exchange, tiebreak, human, none), `severity` (null while split);
  `finding_cluster_members` has `matched_by` (`code` or
  `light:<model>:<template version>`); `finding_stances`: `review_id` (round 2),
  `finding_id`, `stance`, proposed `severity`, `evidence`, `repro`.
- `panel_changes`: `panel_id`, `member_id`, `subject` (`verdict`, `withdrew_own`,
  `agreed_other`), `finding_id`, `from_value`, `to_value`, `new_evidence` (null:
  none cited), `toward_final`, `truth_basis`. `finding_outcomes`: `finding_id`
  (null for attempt-level), `attempt_id`, `kind` (as in "Outcomes"), `source`,
  `ref`.
- `classifications` (`attempt_id`, `source`, `model`, prompt name and version,
  `lang_map_version`, `output`), `change_tags` (`classification_id`, `attempt_id`,
  `kind`, `tag`, `weight`) and `selections` (`attempt_id`, `role`, `policy`,
  `cell`, `candidates` JSON, `seed`).

Metrics keep the project exclusion (`NOT_EXCLUDED`, `metrics.rs:19`).
`autobahn_reviews_total` (`metrics.rs:73-95`) gains `WHERE r.panel_id IS NULL`. The
claims counters (`metrics.rs:97-131`) gain `AND (r.panel_id IS NULL OR r.id IN
(SELECT claims_review_id FROM panels WHERE status IN ('agreed','tiebroken')))`, so a
panel adds its claims member's final review once. New: `autobahn_panels_total` (by
status and agreement path) and `autobahn_panel_changes_total` (flips with and
without cited evidence).

## Open questions for the owner

1. The experiment's cost ceiling: you set the figure after the first batch of 10
   changes reports its token usage.
2. Size threshold replacing "every change": proposed to be set from the first 50
   panels' cost and agreement rates and brought to you for approval, not fixed
   now.
