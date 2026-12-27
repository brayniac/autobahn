---
status: shipped
opened: 2026-12-27
updated: 2026-12-27
task: AB-2512
branch: task/ab-2512
prs: []
---
# Lead skills: the lead lease and unattended rules

## Goal

Make `lead-resume` and `lead-suspend` use the lead lease (AB-2510) and the
owner questions (AB-2529), and give a lead that the client starts in tmux
(AB-2513, not yet built) rules for running with nobody watching. Design: AB
project doc `design/lead-sessions-in-tmux`, version 8, sections 2, 3, 5, 6
and 8.

## What changed

- `plugins/autobahn-skills/skills/lead-resume/SKILL.md`: step 0 claims the
  lease with `claim_lead` (session `AUTOBAHN_LEAD_SESSION`, else the
  session's own id; client `AUTOBAHN_LEAD_CLIENT`). Held by another session,
  it names the holder and since when, gives the attach command for an
  automatic lead, and stops unless the person asks to force. "Keeping the
  lease" says when to call `renew_lead`, and that a refusal means writing
  the handoff and stopping at once. Step 2 sends an unattended lead to the
  reference file. A short "Unattended" section sums the rules up.
- `lead-resume/references/unattended.md` (new): the unattended rules. They
  cover the lease (never force), owner questions through `ask_owner` and
  `apply_answer`, the `allow_merge` merge rule, the may and may-not lists
  of design section 5, and the idle rule of section 8 with `/exit`.
- `plugins/autobahn-skills/skills/lead-suspend/SKILL.md`: a lost lease means
  suspending at once. Item 12 lists each owner question's id and state.
  Item 13, unattended with `allow_merge` false, lists the PRs for a new
  "Ready to merge" section and asks one owner question per suspend. A new
  step 5 calls `release_lead` with the doc's path and version after
  `record_lead_usage`. Step 6 exits the CLI when unattended.
- `crates/autobahn-client/tests/skill.rs`:
  `the_lead_skills_state_the_lease_and_unattended_rules`. The tool-table
  test checks the new rows against the servers' tool lists.
- autobahn-skills 0.4.20.

## Decisions

- The unattended rules live in `lead-resume/references/unattended.md`, not
  in the SKILL.md body. With them inline the body came to 24,299 bytes,
  over the 24,000-byte limit that `every_skill_body_fits_antigravity_limit`
  enforces. `lead-suspend` points at the same file instead of copying it.
  The SKILL.md keeps a summary, so the rules show even before the file is
  read. Reopen if the reference is found unread in unattended sessions.
- The lease is renewed with `renew_lead` before each merge,
  `select_attempt` and `dispatch`, and when `record_lead_usage` returns
  `lease_renewed: false`. `record_lead_usage` renews only the lease whose
  session it records (`renew_for_usage` in
  `crates/autobahn-server/src/service/leads.rs`). An automatic lead's
  `AUTOBAHN_LEAD_SESSION` may not be its Claude Code session id, so that
  renewal alone may not keep it.
- In Claude Code, a hand-run lead with no `AUTOBAHN_LEAD_SESSION` claims
  with the `session_id` that `record_lead_usage` returns. That is the same
  id the usage renewal matches.
- The 10-minute wait is made of `wait_job` calls under 120 s each. The
  skill already gives that limit for Claude Code, and design section 8's
  "single `wait_job` of at most 10 minutes" would run past it.
- When `allow_merge` is false, an owner's answer to the "Ready to merge"
  question that names PRs counts as their decision to merge those PRs. Each
  must still have an accepting review and green CI on its head. Design
  section 5 asks the question without saying what the answer allows; the
  reading here is the only one that gives the answer a use.
- Only an unattended lead checks `allow_merge`. Section 5 leaves attended
  practice to the person present.

## Ruled out

- Copying the unattended rules into both SKILL.md files: `lead-resume`
  would go over the body limit, and two copies drift. Reopen if the limit
  goes away.

## Verification

`cargo test -p autobahn-client --test skill`: 10 tests pass, the new one
among them. `.autobahn/pre-handoff` is clean.
