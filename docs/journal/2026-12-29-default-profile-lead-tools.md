---
status: shipped
opened: 2026-12-29
updated: 2026-12-31
task: AB-4113
branch: task/ab-4113
prs: []
---
# A `~/.claude` lead profile runs unset, and a login without the lead's tools is not launched into

## Goal

A regression of AB-3041 (`2026-12-29-route-across-subscriptions.md`,
#308). With more than one `[leads] subscriptions` entry every entry must
set `profile`, so the default login's says `profile = "<home>/.claude"`,
and the launch exported it as `CLAUDE_CONFIG_DIR`. Claude Code then reads
`~/.claude/.claude.json`, not `~/.claude.json`, where the user-scope MCP
servers `autobahn` and `autobahn-client` are registered: the lead started
without them, could not claim its lease, and was killed at the 3-minute
claim timeout. After three deaths in a row a project stops. The
preflight read the same wrong file (`LeadEnv::global_config`), so it
seeded and passed. The task: a default-profile lead launches with
`CLAUDE_CONFIG_DIR` removed; the preflight checks the lead's MCP servers
and plugin and routes around a login without them; the claim-timeout
message names the likely cause.

## Capture

Claude Code 2.1.358, `env -i PATH=/usr/bin:/bin HOME=<scratch>`, nothing
of the real `~/.claude*` read (2026-12-29):

- `claude mcp add --scope user X` with `CLAUDE_CONFIG_DIR` unset wrote
  `<home>/.claude.json`; with `CLAUDE_CONFIG_DIR=<home>/.claude` it wrote
  `<home>/.claude/.claude.json`; with `CLAUDE_CONFIG_DIR=` (empty) it
  wrote `<home>/.claude.json`, so an empty value reads as unset.
- `--scope local` wrote `projects[<repo>].mcpServers` in the global
  config; `--scope project` wrote `<repo>/.mcp.json`.
- `claude plugin install autobahn-skills@autobahn` (from this repo's
  marketplace) wrote `<config dir>/settings.json` with `enabledPlugins:
  {"autobahn-skills@autobahn": true}`: the marketplace entry's name, not
  the plugin's own `au` (`plugins/autobahn-skills/.claude-plugin/plugin.json`).

The shapes are used in the tests; the scratch directory was removed.

## What shipped

`crates/autobahn-client`:

- `leads/preflight.rs`: `is_default_profile(dir, home)` — `dir` is
  `$HOME/.claude`, compared after canonicalization (a path that does not
  exist compares without `.` components and trailing separators).
  `LeadEnv::user_settings`. `tools(p, env)`, the new `lead tools` check of
  `Outcome` (a failure blocks the launch): each of `LEAD_MCP_SERVERS` at
  user scope, under the repo's `projects` entry or in its `.mcp.json`, and
  a `LEAD_PLUGINS` name (`autobahn-skills`, `au`) enabled in the profile's
  `settings.json` or the repo's `.claude/settings{,.local}.json`. Names
  only: definitions and every other key are `IgnoredAny`, and a parse
  error's text is never shown. The failure names the login, the file and
  the server or plugin, with the command to add it. A command with
  `--mcp-config` or `--plugin-dir` is not checked for that part.
- `leads/mod.rs`: `lead_logins` gives a subscription whose profile is the
  default directory `config_dir = None`, so its credentials, global config,
  trust seeding and re-login text are the default login's.
  `launch_profile` decides the launch's profile variable: the chosen
  profile, else the preflight's `CLAUDE_CONFIG_DIR`; a claude lead in the
  default profile gets `CLAUDE_CONFIG_DIR` removed and `Current.profile =
  None`. `unfit_logins` runs the tools check in each listed claude login
  for the project before routing; `route_for` takes them and marks those
  pools unusable with the reason, so the choice falls through to the next
  pool with budget (`pools::choose`'s error now says "spent, unknown or
  unfit"). The per-project notice `lead-tools` names each such login. A
  dead lead with no recorded profile has its usage read from
  `$HOME/.claude`, not from the service's own `CLAUDE_CONFIG_DIR`, and
  the owner question names the default login. The claim-timeout death and
  the "keeps dying" task now say a lead without its MCP tools is the
  likely cause and name `leads check`; the three-deaths rule is unchanged.
- `leads/tmux.rs`: `Launch.unset`, run as `env -u VAR -- argv` inside the
  pane, since `new-session -e` can only set a variable and a variable left
  out is inherited from the tmux server's environment.
- `leads/cli.rs`: `leads check` routes with the same exclusions.
- `budget.rs`: the keychain item of a `profile` that is the default
  directory, however written, is the unhashed one.
- `config.rs`: the `profile` doc says what `~/.claude` means and what
  another profile needs.

Docs: docs/design.md ("The launch preflight", "Lead tools" and "Updates";
"Routing automatic work across subscriptions"), README.md (the preflight
paragraph, the claim timeout, the subscriptions paragraph), CHANGELOG.md.

## Decisions

- **Remove the variable with `env -u`, not `-e CLAUDE_CONFIG_DIR=`.**
  Claude Code reads an empty value as unset (capture above), but the
  empty variable would still reach every process the lead starts, each
  of which would have to read empty as unset. `env -u` is in coreutils
  and BSD `env`. The removal applies only when the preflight is on (the
  service always sets it), so tests without a preflight launch as before.
- **The plugin is checked, not only documented.** `settings.json` can be
  read safely by deserializing `enabledPlugins` alone; other keys (`env`,
  `apiKeyHelper`) are never parsed into values. Both `autobahn-skills@*`
  and `au@*` count, since the key is the marketplace entry's name and a
  differently published marketplace may name it `au`.
- **A login without the tools drops out of the routing** like a spent
  pool, so the reason rides in `subscription_reason` and `choose`'s
  fall-through text; with none left the route is `Over`, a wait, never a
  death. The service's own login (no claude subscription listed) is not
  routed, so its preflight failure blocks instead, with the `preflight`
  notice.
- **A dead lead with no recorded profile is read from `$HOME/.claude`.**
  Before, `None` fell back to the service's own profile, which is wrong
  once a default-profile launch removes `CLAUDE_CONFIG_DIR` while the
  service has one.
- **The service's own `CLAUDE_CONFIG_DIR` is taken as given**, even when
  it is `~/.claude`: that service's CLI reads `~/.claude/.claude.json` too,
  so the preflight and the launch agree; only a subscription's `profile`
  is normalized.

## Ruled out

- Checking `.mcp.json` approval (`enabledMcpjsonServers`,
  `enableAllProjectMcpServers`): it lives in several settings layers. An
  unapproved project server asks at launch, which the AB-3709 screen check
  reports at once. Reopen if a lead dies at that dialog.
- Treating a missing plugin as a warning only: the skill's absence makes
  the lead not follow the lead procedure, which is the same failure in
  slower form. Reopen if a deployment loads the plugin some way this
  check does not see (managed settings), with `--plugin-dir` as the
  current escape.

## Verification

- `cargo test --locked -p autobahn-client --lib leads`: 112 passed
  (2026-12-29), including
  `a_default_profile_subscription_launches_without_claude_config_dir`,
  `a_default_profile_is_the_default_login`,
  `a_login_without_the_lead_tools_drops_out_of_the_routing`,
  `no_login_with_the_lead_tools_launches_nothing_and_kills_nothing`,
  `the_services_own_login_without_the_lead_tools_is_not_launched` and
  `preflight::tools_tests`. With `is_default_profile` forced to false the
  first two fail (the launch went to the other subscription, or the login
  kept `CLAUDE_CONFIG_DIR=<home>/.claude`).
- `cargo test --locked -p autobahn-client --test leads`: 3 passed, among
  them `a_default_profile_lead_has_no_claude_config_dir_in_a_real_tmux`
  (the leads' tmux server started with `CLAUDE_CONFIG_DIR` in its
  environment; the stub prints `config_dir=unset` under `~/.claude`, the
  other directory under the other). With the `env -u` wrapper disabled it
  fails: the stub printed the tmux server's value.
- `cargo test --locked -p autobahn-client --lib keychain`: 4 passed.

## Left to do

- Nothing for AB-4113. A worker's `env = ["CLAUDE_CONFIG_DIR"]` passes the
  variable through as set, so a worker profile of `~/.claude` has the same
  mismatch; not changed here.

## Follow-up (AB-4148)

Review remarks from AB-4113, addressed by AB-4148 on `task/ab-4148`
(#341, `adbca640`). Its worktree handling was itself corrected by AB-5290
(`2026-12-31-lead-tools-project-key.md`): the CLI reads one `projects`
entry, not the worktree's merged with the main checkout's, and the key of
a bare repository's worktree is the bare directory, not its parent.

- **Empty or truncated `.mcp.json` or `.claude/settings.local.json`:**
  read errors are collected per side (MCP servers, plugins) and reported
  only when a server or the plugin is still missing after reading every
  file. A valid user-scope server or plugin still passes when another file
  is unreadable or truncated.
- **`null` entry under `projects`:** `GlobalNames.projects` now holds
  `Option<ProjectEntry>`, so a `null` project entry is skipped instead of
  failing the whole global config.
- **Git worktrees and parent `.mcp.json`:** when `<repo>/.git` is a
  gitfile with a `commondir`, the main checkout path is also checked under
  `projects`. `.mcp.json` is now read from `repo` and every ancestor
  folder.
- **False passes:** `disabledMcpServers` on matching `projects` entries
  excludes disabled servers even if defined at user scope or in
  `.mcp.json`. Plugin settings files are merged in precedence order
  (user `settings.json`, repo `.claude/settings.json`, repo
  `.claude/settings.local.json`) by key, so a `false` in repo settings
  turns off a plugin enabled in user settings.
- **Not seen by the check:** servers or plugins from managed settings,
  servers bundled by a plugin, and plugins enabled through `--settings`
  are not inspected. Pass `--mcp-config` (skips the server check) or
  `--plugin-dir` (skips the plugin check) when a lead gets them that way.
- **`lead-tools` notice refresh:** moved above the running-lead and
  no-demand early continues in `leads/mod.rs` so fixing a profile clears
  the notice while a lead is running.
- **Text:** wrapped line 95 above, updated the `record_usage` comment in
  `leads/server.rs`, and noted `leads reset` in `CHANGELOG.md`.
