---
status: shipped
opened: 2026-12-29
updated: 2026-12-29
task: AB-3756
branch: task/ab-3756
prs: []
---
# The lead status page says when `lead.enabled = false` suppresses demand

## Goal

Since AB-3708 (`2026-12-28-lead-enabled-enforced.md`), `lead_demand` returns
`needed: false` for a project with `lead.enabled = false` while still listing
the reasons. The web lead status page derived its status from `needed`
(`lead_row` in `crates/autobahn-server/src/web/mod.rs`), so a disabled
project with waiting reasons showed "quiet" beside nonzero demand counts and
nothing on the page named the setting. `autobahn-client leads check` already
explains it ("off, lead.enabled = false on the server"). Follow-up from the
AB-3708 review (finding 2, PR #294).

## What shipped

- `crates/autobahn-server/src/web/mod.rs`: `lead_row` gives a new status
  `off` when the project's lead settings have `enabled = false`, there are
  reasons, and no live lease; `lead_rank` sorts it after `expired` and
  before `quiet`. A disabled project with no reasons stays `quiet`: the
  setting is named only while it suppresses something.
- `crates/autobahn-server/src/web/app.rs`: the `LeadRow.status` and
  `InboxData.leads` docs name the new status; `web/src/lib/types/api.ts`
  regenerated (`UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib
  ts_bindings`).
- `web/src/lib/LeadStatus.svelte` renders `off` as "Off: lead.enabled =
  false" with the demand counts after it; `.lead-row.lead-off` in
  `web/src/app.css` takes the waiting border, like `expired`. `web-dist/`
  rebuilt.
- Docs: `docs/design.md`'s AB-3708 list and the `/inbox.json` row name the
  status; CHANGELOG.

Tests: `crates/autobahn-server/tests/web.rs`
`lead_enabled_false_with_demand_reads_as_off_not_quiet` (inbox row `off`
with the demand text kept, sort order, the project page's row, and a
disabled project with no demand staying `quiet`); `web/test/inbox.test.ts`
"names lead.enabled = false when it suppresses demand" on the rendered
component. Verification: `cargo test --locked --workspace` and
`bash scripts/ci-web.sh`.

## Decisions

- **A fifth status rather than a flag on `quiet`.** The page's row already
  switches its heading and CSS class on `status`, and the sort ranks by it;
  a `quiet`-with-flag row would need both anyway. In the JSON, `off` is a
  new value of an existing field. Since AB-3708 these rows read `quiet`, or
  `expired` with an unswept lease; through 0.1.36 they read `needed`.
- **Precedence: `held`, then `needed`, then `off`, then `expired`.** A
  hand-run lead on a disabled project still reads `held` (claims without
  `reserve` are allowed, AB-3708). `off` outranks `expired` the way
  `needed` does (`2026-12-26-lead-status-web.md`: an expired lease with
  demand reads as needed); the expired lease's details still render in the
  row body, which shows `expired_lease` whatever the status.
- **Sort after `expired`, before `quiet`.** The off state is deliberate, so
  the row asks for nothing; it outranks only the rows with nothing to show.

## Ruled out

- Reading `ProjectData.lead_enabled` in the frontend instead of a server
  status: the inbox's rows (`InboxData.leads`) have no settings beside
  them, and the status is sorted server-side in `lead_rows`, so the server
  must know it anyway. Reopen if the row ever needs more of the settings.

## Left to do

Nothing for this task.
