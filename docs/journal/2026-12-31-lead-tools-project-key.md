---
status: shipped
opened: 2026-12-31
updated: 2026-12-31
task: AB-5290
branch: task/ab-5290
prs: []
---
# The lead-tools check reads the project entry the CLI uses

## Goal

Review findings on AB-4148 (#341, `adbca640`), which followed AB-4113
(`2026-12-29-default-profile-lead-tools.md`). The `lead tools` check of the
launch preflight (`crates/autobahn-client/src/leads/preflight.rs`, `tools`)
was right for a plain checkout with the servers and the plugin at user
scope, but read the wrong `projects` entry and settings files for a git
worktree or a subdirectory, missed two settings that turn a server off,
named the wrong remedy for a disabled server or plugin, and failed the
whole global config on an unrelated entry of an unusual shape. A false
fail drops a login from the routing (with every login dropped, no lead
launches); a false pass starts a lead without its tools, which dies at
the claim timeout.

## Capture

The CLI behaviour below was compared with Claude Code 2.1.358 in `-p` mode
under a scratch HOME with no credentials, its `init` event listing the
servers and plugins it loaded: first for the task (AB-5290), then again by
the review of PR #358, over 28 repository layouts. The interactive mode,
which a lead uses, was not compared.

- The `projects` key is one folder: the main checkout for a linked
  worktree, the bare directory itself for a worktree of a bare repository,
  else the git root. A worktree's own entry is ignored. A worktree moved
  without `git worktree repair` was keyed by its moved folder.
- For a worktree the CLI reads the main checkout's
  `.claude/settings.local.json` after the worktree's own, and not the main
  checkout's `settings.json`. For a subdirectory it honours the root's
  `settings.local.json`.
  It does not read the root's `settings.json`.
- It reads the key's `settings.local.json` only when the key folder holds a
  `.git`, and not when that folder is the home folder. So it does not read
  one in a bare repository. For a bare clone in a folder named `.git` the
  key is the parent, and the parent's file is read.
- `disabledMcpjsonServers` and `deniedMcpServers` remove a server from
  every settings file that the CLI reads; the former also from the
  project's entry. A `deniedMcpServers` entry with both a `serverName` and
  a `serverUrl` is ignored.
- An `allowedMcpServers` list in the repo's `settings.json` without the
  lead's servers removes them. The check does not read it.
- A project entry of `"mcpServers": []` or `"disabledMcpServers": [null]`
  is accepted.

## What shipped

`crates/autobahn-client/src/leads/preflight.rs`:

- `project_key(repo)`: the nearest folder at or above `repo` with a
  `.git`; when that `.git` is a gitfile whose gitdir's `gitdir` file points
  back at it, the folder holding the `commondir` when that is named `.git`,
  else the common directory (bare). A worktree whose back-link does not
  match (moved) is keyed by its own folder. Replaces `main_checkout`, which
  took `common.parent()` and was merged with the repo's own entry.
- `tools`: one entry, the key's, is read. Settings files in order: user
  `settings.json`, the repo's `.claude/settings.json` and
  `.claude/settings.local.json`, then the key's
  `.claude/settings.local.json` when the key is another folder with a
  `.git` that is not the home folder (`reads_key_settings`). Each lead
  plugin key keeps its value and the file that set it last.
- A server is off when denied by `serverName` in `deniedMcpServers` of a
  settings file, when the key's `disabledMcpServers` lists it, or, for a
  server only in `.mcp.json`, when `disabledMcpjsonServers` of the key's
  entry or a settings file lists it. The failure says "is denied" or "is
  disabled", with the list, the key and the file, and no `claude mcp add`
  advice. A plugin set to false says "is set to false in <file>" and does
  not advise `claude plugin install`.
- Project entries, and `disabledMcpjsonServers` and `deniedMcpServers` in
  settings files, are read through a `Lenient` visitor: a value of another
  shape reads as empty, and nothing is buffered (server definitions are
  skipped as `IgnoredAny`). The top-level `mcpServers`, `projects` and
  `enabledPlugins` stay strict.
- Tests: `key_tests`, on real repositories made with `git init`,
  `git worktree add` and `git clone --bare`. The test that used a
  hand-made `.git` is replaced by `linked_worktree_reads_a_parent_mcp_json`.

`crates/autobahn-client/src/leads/mod.rs`: a project with `pd.disabled()`
gets no `lead-tools` notice, and one left from before is cleared.

`crates/autobahn-client/src/leads/server.rs`: the `record_usage` doc says
that `None` uses the service's own profile.

Docs: `docs/design.md` ("Lead tools"), `CHANGELOG.md`; the AB-4113 entry's
`updated` and its AB-4148 section.

## Decisions

- **Read files, do not run git.** The key is computed from `.git`,
  `gitdir` and `commondir`, as the old `main_checkout` was; the check runs
  every round for every login, and a git process each time is not needed.
- **Bare is told by the common directory's name.** A common directory
  named `.git` gives its parent; any other is the bare directory itself.
  A bare repository cloned into a folder named `.git` (the
  `proj/.git` + worktrees layout) is therefore keyed by `proj`, as in the
  CLI.
- **`disabledMcpjsonServers` and `deniedMcpServers` are read from every
  settings file the check reads**, as the CLI does.
- **Denied by URL or command is not matched.** That needs the server's
  definition, which the check never parses.
- **Unrelated and own entries are lenient; the top level stays strict.**
  Only project entries of other shapes were seen accepted by the CLI.

## Ruled out

- Merging the worktree's own entry with the main checkout's (what #341
  did): the CLI ignores the worktree's entry, so a server there is a false
  pass and a `disabledMcpServers` there a false fail. Reopen if a later
  CLI version reads per-worktree entries.
- Reading the main checkout's `settings.json` for a worktree: the CLI does
  not (capture). Reopen with a CLI version that does.
- Reading the key's `settings.local.json` for every key, as the first
  version of PR #358 did: for a bare repository the CLI does not read it,
  so a server denied there was a false fail that main did not have. Reopen
  with a CLI version that reads it.

## Verification

- `cargo test --locked -p autobahn-client --lib -- leads`: 192 passed
  (2026-12-31).
- The first version had 24 `key_tests`. Against the old `tools` (with a
  stub `project_key` returning the repo and the key assertions commented
  out), 20 of them failed, among them for each layout one false pass
  (`*_servers_under_its_own_entry_fail`,
  `bare_worktree_servers_under_the_bare_parent_fail`,
  `*_local_settings_override`) and one false fail
  (`*_servers_under_the_key_pass`, `*_local_settings_pass`). The four
  that passed check behaviour that did not change:
  `local_settings_override_project_settings`,
  `linked_worktree_reads_a_parent_mcp_json`,
  `linked_worktree_main_checkout_settings_json_is_not_read` and
  `the_key_is_the_one_the_cli_uses` (key assertions commented out).
- The review then replaced the two `*_local_settings_*` tests of a bare
  repository, which stated the wrong rule, with
  `bare_worktree_bare_directory_local_settings_are_not_read`, and two more
  tests were added: `home_folder_local_settings_are_not_read` and
  `worktree_of_a_bare_clone_named_dot_git_reads_the_parent`. The `.git` and
  the home condition in `reads_key_settings`, and each of the two in
  `DeniedName`, were removed in turn, and a test failed each time.
- `local_settings_override_project_settings` fails if the repo's
  `settings.json` and `settings.local.json` swap places in the order.
- `leads::tests::fixing_a_login_clears_the_lead_tools_notice_while_a_lead_runs`
  and `a_disabled_project_has_no_lead_tools_notice` both failed with the
  notice refresh moved below the running-lead `continue` and the
  `disabled()` filter removed.

## Left to do

- A `preflight` notice set by a launch attempt before the owner disabled
  the project is not cleared by this change; only `lead-tools` is.
- `.mcp.json` approval (`enabledMcpjsonServers`,
  `enableAllProjectMcpServers`) is still not checked; see the AB-4113
  entry's "Ruled out".
