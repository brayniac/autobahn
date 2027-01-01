---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-5490
branch: task/ab-5490
prs: []
---

# An unattended lead may release: by the owner's answer, or by `allow_release`

## Goal

Let an unattended lead carry out a release the owner has allowed. Before this
change the may-not list of
`plugins/autobahn-skills/skills/lead-resume/references/unattended.md` forbade
tagging, publishing, releasing and version bumps with no exception, while its
merge rule had one ("except as the owner's answer says"). So an owner's "yes"
to a release question authorized nothing: a lead that found the answer filed
an action question asking the owner to start an attended session, and the
release waited for one (the owner's request on AB-5490).

## What shipped

Both modes, with the standing grant off by default (the owner's answer to
AB-5490#q1, as the task's rules record it):

- **Rule text.** `references/unattended.md` gains a "Releasing" section: with
  `settings.allow_release` false, a release question on the release task
  (version, the commit of the default branch it was asked at, the content
  since the last tag, each step the owner must grant) answered yes by the
  owner is authority; with it true, a ready release task needs no question.
  Either way the repository's own release procedure is followed (release PR,
  recorded release-commit review, pinned merge, tag, post-merge tag check),
  the merge still needs `allow_merge` or the answer, and every action is
  recorded on the release task. `cargo publish` to crates.io stays the
  owner's. A step the lead's machine cannot do is asked for by name with the
  machine it needs, not a reason to refuse the whole release. An answer is
  stale when the default branch moved since the asked commit (other than the
  release PR), when the version differs, or when an agent answered. The
  may-not list now points at the section, and keeps the lead settings,
  `allow_release` named, off limits. The pattern is shown with a made-up
  task `WEB-12`. `lead-resume/SKILL.md` carries a one-line summary.
- **Server.** Migration `0037_lead_allow_release.sql` adds
  `projects.lead_allow_release`, default 0. `LeadSettings.allow_release`
  (`crates/autobahn-server/src/model.rs`) is returned by `get_project`,
  `list_projects`, `update_project` and `lead_demand`'s `settings`;
  `LeadSettingsUpdate.allow_release` (`service/clients.rs`) is set by
  `update_project` (`service/projects.rs`) and recorded in the
  `project_updated` event as `lead.allow_release`.
- **Client.** `leads::server::Settings` parses `allow_merge` and
  `allow_release` from `lead_demand`, each false when absent. The loop does
  not act on them; the lead reads them from its own `lead_demand` call.
- **Docs.** `docs/design.md`'s "Project lead settings" table has
  `lead.allow_release` (default false), who may set it and how an older
  side reads it.
- autobahn-skills 0.4.34 in both `plugin.json` files (0.4.33 is taken by
  another open change).

Verification: `cargo test --locked --workspace`; the tests added are
`allow_release_defaults_false_and_round_trips_beside_allow_merge` and
`lead_settings_without_allow_release_read_as_false`
(`crates/autobahn-server/tests/clients.rs`),
`a_held_actor_cannot_set_allow_release_or_allow_merge`
(`crates/autobahn-server/tests/intake.rs`),
`a_demand_without_allow_release_reads_it_as_false`
(`crates/autobahn-client/src/leads/decide.rs`), the `allow_release`
assertion in `demand_parses_the_servers_shape`
(`crates/autobahn-client/src/leads/server.rs`), and the "Releasing" phrases
in `crates/autobahn-client/tests/skill.rs`. The documented rollback in
`crates/autobahn-server/tests/memory_schema.rs` runs 0037's steps.

## Decisions

- **Guarded as `allow_merge` is, no more.** `allow_merge` has two guards:
  `update_project` refuses a held actor (`refuse_held_project_write`,
  `service/projects.rs`), and the unattended may-not list forbids a lead to
  change lead settings. `allow_release` rides the same call and the same
  list. A separate server check for "an unattended lead" was not added: the
  server cannot tell a lead session's token from its owner's today, which
  the session-token design (`docs/journal/2027-01-01-session-tokens-design.md`)
  addresses. Reopen when session tokens ship, for both fields together.
- **Absent reads as false, on every side.** The column defaults to 0, so
  existing projects start without the grant; `COALESCE` keeps the value
  when an older client's update leaves the field out; the server's and the
  client's structs default it to false when deserializing settings from a
  server before it; the skill says absent is false.
- **Client `allow_merge` also defaults to false when absent.** The client
  never read it before; the server has sent it since migration 0031. False
  is the safe reading, and nothing in the client acts on it.
- **Migration 0037, not 0036.** 0036 is taken by an open change. sqlx-core
  0.9.1's `Migrator` (`src/migrate/migrator.rs`, the version in
  `Cargo.lock`) applies every migration with no applied row, whatever its
  number, so a 0036 merged later still applies; the order of merging only
  affects the rollback list in `memory_schema.rs`, which both changes edit.
- **No web UI field.** `/p/KEY` shows `lead_allow_merge`; showing
  `allow_release` there was left out to keep this change to the rule and the
  plumbing. See "Left to do".

## Ruled out

- **Passing the settings in the lead's environment** (e.g. an
  `AUTOBAHN_LEAD_ALLOW_RELEASE` beside `AUTOBAHN_LEAD_UNATTENDED`). The lead
  already reads `allow_merge` from `lead_demand` at resume; a second copy
  fixed at launch would go stale if the owner changed the setting during a
  session. Reopen if a lead is found acting on a setting it did not read.
- **Letting an owner's answer cover later releases.** The answer is bound to
  the version and the commit asked about; a standing permission is what
  `allow_release` is for.

## Left to do

- Show `lead.allow_release` on the project page beside `lead_allow_merge`
  (`crates/autobahn-server/src/web/app.rs`, `web/src/lib/types/api.ts`).
