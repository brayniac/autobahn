---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3818
branch: task/ab-3818
prs: []
---
# A released lead lease with no suspend handoff is not exited

## Goal

On the first unattended fleet night (2026-12-29), seven first-wave leads
called `release_lead` and were exited by the client ("typed /exit after
the lead released its lease" in the service journal, 01:43-01:55) without
running lead-suspend: no `handoffs/lead-2026-12-29` doc was written. The
design (`plugins/autobahn-skills/skills/lead-resume/references/unattended.md`)
assumed release happens only after lead-suspend; nothing enforced it. The
state only the doc carries — jobs in flight and what to check in their
reviews, held task leases, answers not yet applied — died with each CLI.
Finished jobs re-create review demand, so nothing is lost permanently,
but the next lead re-derives everything and `min_gap` adds dead time.
AB-3818 asks the client to refuse the exit until the doc exists, and the
skills to say so.

## What shipped

Commits d1543f9 (client enforcement) and the docs/skills commit of this
branch.

- `crates/autobahn-client/src/leads/mod.rs`: before typing `/exit` into a
  released session, `watch` requires the suspend handoff: the release
  named a `handoff_path` (`handed_off`), or `Loop::handoff_written` finds
  a `handoffs/lead-YYYY-MM-DD` doc version written at or after the
  session's start. Otherwise it types the suspend instruction (the
  idle-wind-down text) once, and kills the session
  `suspend_grace_minutes` after the nudge if the doc never appears, the
  kill reason naming the missing doc (it reaches the service journal via
  the round's `did` lines and the "died (...)" classification line). The
  clean classification in `finish` falls back to the same doc check, so a
  lead that suspends only when nudged still ends clean.
- `crates/autobahn-client/src/leads/server.rs`:
  `LeadServer::lead_handoffs` over `list_docs`, filtered by a client copy
  of the server's `is_lead_handoff_path`
  (`crates/autobahn-server/src/service/lead_demand.rs`).
- `crates/autobahn-client/src/leads/state.rs`: `Current.suspend_nudge_ms`
  (serde-default, so a running service's state files load across the
  upgrade); `crates/autobahn-client/src/leads/cli.rs`: `leads list` marks
  the session "released its lease with no suspend handoff, nudged at ...".
- Skills (au 0.4.23): unattended.md ("When to stop") and lead-suspend
  (step 5) state that releasing before the doc is an error the client
  enforces, and that in-flight dispatched jobs belong in the doc's "Jobs
  running" section; `crates/autobahn-client/tests/skill.rs` asserts the
  statements.
- docs/design.md "Lead sessions in tmux": the watch bullet and the clean
  classification.

## Decisions

- **The doc is the ground truth, read with `list_docs`, not only
  `release_lead`'s `handoff_path`.** The stored path is self-reported,
  and a repeated `release_lead` returns the stored release without
  updating it (`crates/autobahn-server/src/service/leads.rs`,
  `release_lead`), so a lead nudged after an empty release could never
  turn the demand's view green. `list_docs` also makes the check
  client-only: it works against the deployed 0.1.36 server, which already
  serves it. The demand's `handoff_path` is kept as the fast path (no
  extra call when the lead suspended properly).
- **The doc check runs only when the pane is idle or the nudge was
  already sent**, so a released-but-busy session does not cost a
  `list_docs` per round; the pre-existing twice-the-grace kill still
  bounds that state (`watch` in `crates/autobahn-client/src/leads/mod.rs`).
- **A `list_docs` failure skips the pass** (logged), like the loop's
  other server errors; the grace countdown starts only at the nudge, so a
  flaky server cannot shorten it.
- **A nudged-then-suspended end is clean, not a death**: the suspend did
  happen (doc written, usage recorded), and counting it a death would
  march a recovering lead toward the keeps-dying owner question.
- **The doc check accepts any `handoffs/lead-*` version written during
  the session**, not one by this session's actor specifically:
  `list_docs` names only the current version's author, and on an
  unattended client the running lead is the only writer of lead handoffs
  during its session. The task allowed the looser "this day, by this
  actor" form.

## Ruled out

- **A server-side refusal (or advisory) at `release_lead` time**: the
  deployed server is 0.1.36 and the task wants the fix to work against
  it; a server check is a separate follow-up if wanted. Reopen when a
  server release can assume clients pass `handoff_path` and the fleet is
  on it.
- **Treating `last_release.handoff_path` alone as the check**: see
  Decisions; it cannot see a doc written after the release.

## Verification

- `cargo test --locked -p autobahn-client --lib leads`: 82 tests pass,
  among them the new
  `a_release_with_no_suspend_handoff_is_nudged_not_exited_and_exits_once_the_doc_exists`,
  `a_nudged_lead_that_never_writes_the_doc_is_killed_after_the_grace`
  (the kill line names `handoffs/lead-*`) and
  `a_release_that_names_no_doc_but_wrote_one_is_exited_and_clean`.
- `cargo test --locked -p autobahn-client`: full suite, passing (see the
  pre-handoff run on this branch).

## Left to do

- A server-side advisory or refusal at `release_lead` when no
  `handoff_path` is passed (see Ruled out).
