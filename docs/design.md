# autobahn design

autobahn is a project tracker and knowledge base for a small team working
across many customer projects. People use a web UI. Agents use an MCP server.
Both call the same service layer, so an action has the same effect and the
same audit record whichever interface it came through.

## Decisions

| Decision | Choice | Reason |
|---|---|---|
| Backend | Rust, axum, sqlx | Single binary; the MCP SDK (`rmcp`) is Rust-native. |
| Storage | SQLite with FTS5 | One file to back up; full-text search without another service. Postgres if we ever need more than one server process. |
| Frontend | React + TypeScript + Vite, embedded in the binary | Milestone 2. |
| Deployment | Self-hosted, small team | Bearer tokens per actor; web login (OIDC or magic link) in milestone 2. |
| Knowledge | Markdown in the database, exported to a git repo | DB is the source of truth so access control and versioning live in one place. `autobahn-server export` writes a tree of `.md` files for backup and offline reading. |
| MCP transport | Streamable HTTP at `/mcp` | Agents on other machines connect to the same server. |

## Components

- `autobahn-server` is the shared, multi-tenant server described in this
  document. It is passive: people and agents move state forward by calling it.
- `autobahn-client` runs on each person's machine as a local stdio MCP
  server, one registration per agent, each with that agent's token. It does
  git checkpoint and pickup, and dispatches headless workers under the
  person's billing policy (see "Local client" and "Dispatch" below).
- `autobahn-types` holds the types both serialize.

## Data model

- **user**: a person. `is_admin` users see every customer.
- **actor**: who performed an action. Each user has one human actor and any
  number of agent actors (for example "claude-code on brian's laptop"). An
  agent actor has its user's access.
- **token**: a bearer token for one actor. Only the SHA-256 hash is stored.
- **customer**: the top-level access boundary. A non-admin user sees a customer
  only if they are in `customer_members`.
- **project**: belongs to one customer. Has a globally unique short `key`
  (`WEB`, `INFRA`) used in task references. May name a `repo` URL. The key
  can be changed with `project-rename`; its former keys stay usable as
  aliases. See "Renaming a project" below.
- **task**: `<KEY>-<n>`, numbered per project. States: `backlog`, `ready`,
  `in_progress`, `review`, `blocked`, `done`, `canceled`.
- **handoff**: the outgoing worker's markdown summary of a task, with an
  optional reference to a pushed commit (repo, branch, SHA) and the agent,
  model, session id and machine that wrote it. Append-only; the newest one is
  current. See "Handoffs" below.
- **doc**: markdown scoped to a customer or a project, addressed by a path such
  as `architecture/overview`. Every write creates a `doc_version`.
- **event**: append-only log of every mutation, with actor, scope and a JSON
  payload. Activity feeds, project briefs and task history are read from it.

All timestamps are stored as integer Unix milliseconds so comparisons in SQL
are numeric.

## Renaming a project

`autobahn-server project-rename OLD NEW [--force]` changes a project's key, for
example from `AB` to `AUTOBAHN`. Tasks, events and docs reference the project
by id, attempts reference the task, and a task's ref is computed from the
project's key and the task's number, so every ref changes with the key
(`AB-12` becomes `AUTOBAHN-12`) and no task row is rewritten.

- NEW follows the key rules of project creation (2-10 characters, A-Z then A-Z
  or 0-9, upper-cased). The rename is refused if NEW is another project's key
  or former key, or if it is already the project's key.
- OLD may be the current key or any former key.
- The rename is refused while any task in the project holds a live lease, and
  the error lists those tasks. `--force` renames anyway. The lease holders keep
  working: their refs under the old key still resolve.
- It runs in one transaction and records a `project_renamed` event with
  `{from, to, forced, leased}`: `forced` is whether `--force` was given and
  `leased` lists the refs (under the old key) that held a live lease.

The key the project leaves is stored in `project_key_aliases` (migration
0008). Every MCP tool and JSON API route that looks up an existing project by
key or a task by ref (`project_brief`, `search_tasks`, `get_task`,
`claim_task`, `log_progress`, `write_doc`, `catch_up` and the rest) goes
through `resolve_project` or `resolve_task`, which accept a former key.
`project` and `task` fields in responses use the current key, and new tasks
get it. An event's `data` keeps the keys and refs it was recorded with.
`create_project` refuses a former key.
Renaming back to a former key removes that alias, so a project never has its
own key as an alias. The metrics exclusion list also matches former keys, so a
project excluded as `AB` stays excluded after it becomes `AUTOBAHN`.

The rename is an admin CLI command only. There is no MCP tool or HTTP route
for it: it is rare, it changes names that people and scripts outside the
database use, and the operator commands `member-add`, `training-opt-in` and
`project-training` are CLI-only for the same reason. Running it needs access
to the database file.

Not rewritten:

- Text that mentions an old ref: task bodies, handoff bodies, docs, commit
  messages. Those refs still resolve when looked up.
- Git branches. A task that has a handoff keeps its branch: pickup checks out
  the handoff's `code.branch` (`task/ab-12`) and checkpoint pushes to that
  branch's upstream, and dispatch uses the handoff's `code.branch` as the push
  target. Dispatch names a branch from the current ref (`task/autobahn-12`)
  only for a task with no handoff branch. Remote branches are not renamed.
- The client's job records and job-branch registry, which hold the ref the
  job started under.
- External configuration and scripts: `--metrics-exclude-project` values
  (matched through the alias, but not changed), shell scripts, notes.
- `/metrics` series, which are labelled with the current key. Series under the
  old key stop, and series under the new key start with the project's full
  totals.

## Task leases

An actor claims a task before working on it. A claim sets
`lease_actor_id` and `lease_expires_at` (default 30 minutes) and moves a
`backlog`, `ready` or `review` task to `in_progress`, recording the state it
came from in `in_progress_from`. A claim on a `blocked` or `in_progress` task
leaves the state alone. The claim is a single conditional
`UPDATE`; it succeeds only if there is no lease, the lease has expired, or the
caller already holds it. `log_progress` by the holder renews a live lease;
once the lease has expired, the holder must `claim_task` again, whether or
not the sweeper has run. Before the sweep the call is refused with a
conflict; after it, the call records the note and leaves the task without a
lease.

A sweeper runs every 60 seconds. For each task whose lease has expired, it
clears the lease and records a `lease_expired` event. An `in_progress` task
claimed from `review` goes back to `review` and keeps its assignee; any other
`in_progress` task goes back to `ready` and is unassigned; a task in another
state keeps its state and assignee. A crashed agent therefore leaves its
task in the queue instead of in progress indefinitely, and a reviewer who
goes quiet leaves the worker's attempt still awaiting review.

The `lease_expired` event records `state`, the state before the sweep, and
`to`, the state after it. Its `handoff_since_claim` says whether the holder
wrote a handoff after their most recent claim (claiming your own lease again
after it expired counts as a new claim); when it is false, the next worker
starts without one and any unpushed work is only on the previous holder's
machine.

Claiming a task in `review` (a reviewer picking it up to check a worker's
commit) moves it to `in_progress`, so list views show someone working on it
rather than a task waiting for a reviewer. The reviewer then either calls
`complete_task` (to `done`, or back to `review`), or releases it with a
handoff; `release_task` defaults to `ready` and takes any state other than
`in_progress`, `review` included.

State transitions, by call:

| From | Call | To |
|------|------|----|
| `backlog`, `ready`, `review` | `claim_task` | `in_progress` |
| `blocked`, `in_progress` | `claim_task` | unchanged |
| any open state | `release_task` | the given state, default `ready`; never `in_progress` |
| any open state | `complete_task` | `done` (default) or `review` |
| `in_progress`, claimed from `review` | lease expiry (sweeper) | `review` |
| `in_progress`, otherwise | lease expiry (sweeper) | `ready` |
| any other state | lease expiry (sweeper) | unchanged |
| any | `update_task` with a state | that state; never `in_progress` |

Leases apply to humans too. Once the web UI accepts writes, it will renew a
lease while the task is open and assigned to the viewer.

## Handoffs

A handoff lets a task move between people, agents from different vendors,
and machines. The outgoing worker pushes their code, then writes a handoff:
markdown with the sections Goal, Done, Decisions, Ruled out, Left to do, Open
questions and How to verify, plus `code` (repo, branch, commit) and `agent`
(agent, model, session id, machine).

- `release_task` takes an optional handoff and stores it in the same
  transaction as the release. An invalid handoff fails the whole release.
- `write_handoff` stores a checkpoint without releasing. The holder of a
  live lease can call it, and it extends their lease like `log_progress`. The
  actor who made the most recent claim can also call it after their lease
  expired, as long as nobody holds a live lease; this lets a worker that went
  quiet past its lease still save its state. It does not give the lease back.
  A `done` or `canceled` task takes no handoff from anyone.
- `release_task` refuses `done` and `canceled` tasks; reopen them with
  `update_task`.
- Bodies are limited to 64 KiB, since every claim returns the latest one.
  Agent, model, session id, machine, repo and branch strings are limited to
  256 bytes.
- `claim_task` returns the task's newest handoff alongside the task, and
  `get_task` includes it as `latest_handoff`.

Handoffs live in the server, not in the repository, so they are covered by
the customer's access control even when the code is in a public repository.
The server stores the commit reference only; it never reads the repository.

`claim_task` and `complete_task` also accept `agent`, which is recorded in the
event data. That is the raw material for comparing outcomes across agents and
models.

## Local client

`autobahn-client` couples git with the server so an agent makes one call.

`checkpoint`:

- Refuses before committing if the branch is `main` or `master`, HEAD is
  detached, a merge, cherry-pick, revert or rebase is in progress, or the
  index has unmerged paths.
- Commits the working tree. Untracked files are an error unless
  `include_untracked` is set. If the commit fails (a hook rejects it), the
  untracked files it staged are unstaged again. Changes git cannot stage
  from the top level (uncommitted work inside a submodule) are an error.
- Pushes HEAD following git's remote precedence (`branch.<b>.pushRemote`,
  `remote.pushDefault`, `branch.<b>.remote`, `origin`). When pushing to
  the upstream remote it uses the upstream's branch name, unless that is
  `main` or `master` (a branch that inherited main's upstream), in which
  case it pushes to a branch of its own name and makes that the upstream.
  It confirms with `git ls-remote` that the remote has HEAD.
- Records the handoff with `write_handoff`, or `release_task` when
  `release` is set. The repo URL is recorded with credentials removed, and
  the server rejects a URL that still contains them. If the server call
  fails after the push, the error says the commit is pushed and that the
  handoff may or may not be recorded.

`pickup`:

- Calls `claim_task`. If the latest handoff has a commit, it finds the local
  remote whose URL matches the handoff's repo (SSH and HTTPS forms of a
  hosted repository compare equal; local paths compare case-sensitively),
  fetches, checks the commit is reachable from a branch on that remote, and
  checks it out: creating the branch, fast-forwarding it, or leaving it if
  it already contains the commit.
- A dirty tree, no matching remote, a diverged local branch, or a commit not
  on the remote skips the checkout and leaves HEAD where it was; the claim
  stands and `checkout_skipped` says why.
- Branch names and commit ids from a handoff are validated before any git
  command uses them (the server validates them on write as well), so a
  handoff cannot inject git options.

Git runs with the terminal credential prompt disabled and, unless the user
configured their own ssh command, with ssh in batch mode. Every git command
has a five-minute timeout, which bounds anything else that blocks, such as a
gpg pinentry. The server connection is opened on first use and reopened once
if a call fails at the transport level. The client never handles vendor
credentials.

## Dispatch

An interactive session can hand a task to a headless worker configured in
the person's `client.toml`. Each worker entry names the agent, model,
billing (`subscription`, `local` or `api`), whether it may run headless, the
command line, and a token for the worker's own agent actor.

Policy, checked before anything is claimed:

- `headless = false` refuses. An agent+model pair whose headless use would
  not bill against a subscription is configured this way and stays
  interactive-only.
- `billing = "api"` refuses unless the config sets `allow_api_billing`.
- A non-API worker may not pass a billing variable through or use an
  argument known to force API billing (`--bare`). Billing variables are the
  known names (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY` and so on) plus
  anything matching `*_API_KEY`, `*_BASE_URL`, `*_AUTH_TOKEN`, `ANTHROPIC_*`,
  `AWS_*`, `AZURE_*` and Google credential variables. The list errs toward
  dropping.
- The task must have no lease, and no job for it may be running in this
  client.

The config may also set a top-level `dispatch_policy` string: free text on
how to choose a worker, for example `dispatch_policy = "small tasks whose
acceptance criteria name a test go to pi-local; after one rejection,
dispatch to claude"`. The client reads client.toml once at startup, so a
change to `dispatch_policy` or the workers takes effect when the client
restarts. Each MCP initialize returns the static instructions. A process
started without `AUTOBAHN_WORKER` set (or with it empty) that has at least
one dispatchable worker also gets guidance on when to dispatch, the
entries `list_workers` returns with `dispatchable` true (a refused worker is
left out) with name, agent, model and `notes` each on one line, then the
policy text. The `notes` and `dispatch_policy` text goes into every such
session's instructions. A process with `AUTOBAHN_WORKER` set to a non-empty
value gets the static instructions only; a dispatched worker's client has it set only when the
agent passes its environment to stdio MCP servers (see "Headless-worker
guard" below). Tokens, `env` and `command` are never included.

A worker runs with its environment cleared and rebuilt from an allowlist
(PATH, HOME, locale, XDG dirs, and names the worker config lists). Billing
variables are dropped for non-API workers even if listed. Claude Code uses
`ANTHROPIC_API_KEY` ahead of a subscription login in `-p` mode, which is why
this matters. The client holds its own environment in memory but never
passes vendor credentials to a non-API worker; each CLI uses its own login.
Git commands the client runs in a worker's worktree (where the worker
controls the hooks) also run without billing variables. Out of scope: an
agent's own config files, such as a repository's `.claude/settings.json`,
can select API billing regardless of the environment.

### Shared repository state

A worker's worktree is a linked worktree. Git resolves some paths there to
the main repository's git directory, which every worktree shares, so a write
the worker makes through git can persist after the job and apply to the
user's own commands in that repository.

Hooks are isolated. Dispatch writes `<job dir>/hooks`: for each executable
hook in the repository's hooks directory (the `core.hooksPath` directory if
set, else `.git/hooks`), a `/bin/sh` wrapper that runs the original by
absolute path with the same arguments and stdin, and exits 0 if the original
is gone or not executable. Other regular files are copied. It also writes
`<job dir>/hooks.gitconfig`, a config file that sets `core.hooksPath` to that
directory. The worker's environment includes that
file through config entries:
`GIT_CONFIG_COUNT=2`, with `GIT_CONFIG_KEY_0=includeIf.gitdir:<common>.path`
and `GIT_CONFIG_KEY_1=includeIf.gitdir:<common>/.path` (the matching
`GIT_CONFIG_VALUE_n` hold the file's path), where `<common>` is the
repository's common git directory. The client's own git calls in the worktree
use `-c core.hooksPath=`. Environment config outranks every config file, so
the worker's `git config core.hooksPath` does not undo it. `git rev-parse
--git-path hooks` in the worker therefore names the job's directory, and a
hook written there never reaches the main repository. The repository's
hooks run from their original paths, so hooks that locate files from `$0`,
such as husky's, run. A relative `core.hooksPath` resolves against the
working tree of the repository passed to dispatch, so that checkout's hook
files run (for husky, `<repo>/.husky/<hook>`), not the job worktree's. If
the worker left uncommitted changes, the client's `wip` commit runs the
repository's commit hooks; its push skips `pre-push` (`--no-verify`, below).
If a commit hook fails, the job fails, nothing is pushed, and the task
returns to `ready` with a handoff that has no commit and names the kept
worktree.

The `gitdir:` condition limits the setting to git whose git directory is
`<common>` or below it: the main worktree, linked worktrees, and submodules
whose git directory is under `<common>/modules`, which run the job's wrappers
for the superproject's hooks rather than their own. A repository outside
`<common>`, including one the worker creates (a test that runs `git init` in
a temporary directory), matches neither entry and runs its own hooks.
Dispatch does not use `extensions.worktreeConfig`: enabling it writes to the
user's shared config, and `git config` without `--worktree` would still
write the shared file. Dispatch refuses a repository whose git directory
path, or a job directory whose path, contains a newline.

Attribution. Each worker has an optional `attribution` key, the full trailer
line added to the job's commits, for example
`attribution = "Co-Authored-By: Qwen3.8-27B (pi, local) <noreply@qwen.ai>"`.
Unset, it defaults to `Autobahn-Worker: <model> (<agent>)`
(`Autobahn-Worker: <agent>` when `model` is unset). `attribution = ""` turns
it off. A value that `git interpret-trailers --parse`
does not read back as one trailer is rejected when the worker is checked, and
`list_workers` shows the reason in `refused`.

`Isolation::create` writes a `prepare-commit-msg` hook into the job's hooks
directory that runs
`git interpret-trailers --in-place --if-exists addIfDifferent --trailer <line>`
on the message; the line is single-quoted into the script. Git runs
`prepare-commit-msg` for commits made with `git commit` (including
`--no-verify` and `--amend`), merges, cherry-picks, reverts and `git rebase`
(not `--apply`); `commit-msg` is skipped by several of these. Tests cover
`git commit` (with `--no-verify`, `--amend`, an editor and an empty message),
`git merge --no-ff`, cherry-pick, revert and `git rebase` (not `--apply`).

The wrapper does the following, in order:

1. If `AUTOBAHN_ATTRIBUTION_HOOK` is set, exit 0. The wrapper sets and
   exports it before running anything else, so a repository hook that calls
   back into the wrapper stops after one level. A `git commit` that the
   repository's hook runs in another repository or a submodule inherits the
   variable; the wrapper exits at once, so that commit gets no trailer and no
   `prepare-commit-msg` runs for it.
2. If the repository has a `prepare-commit-msg` hook, run it from its original
   path with the same arguments. Hook managers such as husky find their files
   from `$0`, so the hook must not run from a copy. If it exits non-zero, the
   wrapper exits with that status and adds nothing.
3. If the message is empty after `git stripspace` (whitespace removed,
   comment lines kept), exit 0, so `git commit -m ''` still aborts. Comment
   lines are kept because git runs the hook before the editor opens, when the
   message is only its comment template. The trailer is in the message the
   editor opens. An editor session that adds nothing, or a message that is
   only comment lines under strip cleanup (for example `-e -m '#123 fix'`),
   commits a message that is only the trailer instead of aborting. Git reads
   that line as the subject, so `%(trailers)` and
   `git interpret-trailers --parse` do not report it. An editor
   that replaces the whole file removes the trailer.
4. Add the trailer.

The repository's `commit-msg` hook is not touched; it runs through its
wrapper. Both the worker's git and the client's commit run with this hooks
directory. The client's `wip(<task>): worker output` commit also carries the
line in its message, so it always has it, even if the worker deleted the hook;
`addIfDifferent` keeps it to one copy. With attribution off no hook is written
and the repository's hooks run unchanged.

Commits made without running `prepare-commit-msg` have no trailer: `git am`,
`git rebase --apply`, `git commit-tree` and library commits. Nor do commits
whose message is empty or only whitespace and that git still makes
(`--allow-empty-message -m ''`, `--cleanup=verbatim -m '   '`). `git rebase -i`
with a squash keeps the trailer of each squashed commit. With `-m` or `-F`
and no editor, git keeps lines starting with `#`, so a message ending in such
lines (or a merge committed with `--no-edit` after a conflict, which keeps the
`# Conflicts:` block) has the trailer above them. The interactive
`checkpoint` commit is not covered.

This is not a sandbox. The worker runs as the user. It can write
`.git/hooks` by path, unset the environment variables in a subprocess, or
use `git config --file`.

The client records `.git/config` (its `git config --list` entries, except
the job-branch entries described below), every file under the hooks
directory, `info/attributes`, `info/exclude` and the `refs/replace` listing
before the worker starts, and compares them after the worker's process group is
killed. Symlinks under the hooks directory are recorded by target, not
followed. Past 10,000 entries or 64 MiB the walk stops and `hooks` is
recorded as `too large to compare`: crossing a limit during the job is
reported, but a change past the cutoff, when both snapshots are over a
limit, is not. A difference is added
to the job's warnings. It is not added to the handoff body, which is recorded
as the worker's own text. Nothing is restored: the user may have edited the
same files during the job, so the report can name a change the worker did not
make. If the client exits during a job, the snapshot is lost and nothing is
reported.

Job-branch entries: dispatch writes `branch.<b>.remote` and `branch.<b>.merge`
for each job branch. Several client processes can dispatch into one repository
at once, so one process's job would otherwise report another's entries.

Before writing the config, dispatch writes a record file (remote and merge) for
the branch in `autobahn-job-branches` in the repository's common git
directory, and it removes the file after removing the config. A job whose
worktree is kept (the worker failed, or the push or cleanup failed) keeps its
record. So does a failed spawn whose cleanup left entries behind. Nothing
removes the record when that branch is deleted later.

A worker can write record files, so a record never makes a change silent.
Entries are handled by who created the branch:

- A branch this process created is compared against the values held in this
  process's memory, which a worker cannot change. When they match, the entries
  are not reported, whatever the branch's name or merge is. Only branches this
  process created are silent; entries matching only a record are listed on the
  informational line.
- Another process's branch is matched against its record. An entry that
  appeared during the job and matches is not reported as "config: changed".
  It is listed on its own warning line: "Branch upstreams set during the job
  that match another autobahn job's record (check if you did not expect
  another dispatch): `<branch> -> <remote> <merge>`". A branch with only one
  of the two keys is labelled ("remote <r>, merge not set"). If the local
  branch already existed before the job, the entry is reported as "config:
  changed" instead, because dispatch writes upstreams only for branches it
  has just created.
- A `branch.<b>.remote` or `.merge` key present both before and after with a
  different value is reported as "config: changed", whatever the records say.
  So is the removal of a key that is not in this process's memory, with one
  exception: if every entry the branch had before was matched only by a record,
  and after the job both keys, the record file and the local branch are all
  gone, that matches what another job's cleanup does. It is listed on its own line:
  "Job-branch upstreams removed during the job that matched another autobahn
  job's record: `<branch> (<remote> <merge>)`". A worker can forge such a
  removal, and it then appears on that line. Any part left (one key, the
  record or the branch) is "config: changed".
  Dispatch never changes an existing value.

A record matches only when the recorded merge is `refs/heads/<branch>` or the
branch is `<merge branch>-<job id>`, where the job id is dispatch's, in the
form `<unix seconds in hex>-<pid>-<counter>`. The merge branch is not `main` or
`master`, and the recorded remote is a configured remote name
(`remote.<name>.url` is in the same config). Any other entry, other key and
other value is compared.

The push target is fixed at spawn, right after dispatch writes the branch's
config and before the worker starts: git's normal precedence
(`branch.<b>.pushRemote`, `remote.pushDefault`, `branch.<b>.remote`, then
`origin`), and a merge of `main` or `master` is pushed to a branch named after
the job's local branch. At the end of the job the client pushes there, not to
what the branch's config says by then. Before pushing, the remote's URL
(`git remote get-url`, credentials removed) is compared with the one read at
spawn; if it differs or the remote is gone, the job fails with "remote <r> is
gone or its URL changed during the job; not pushing", keeps its worktree and
pushes nothing. An `insteadOf` change alters what `git remote get-url` prints
and is refused the same way. `pushurl` and `pushInsteadOf` are read when the
push runs; a change to them in the repository config is reported as "config:
changed" and not checked.

At most the first 1 KiB of a record file is read; anything that is not a
regular file is skipped.

What a worker can still change in shared state, and dispatch does not
prevent:

- `.git/config` through `git config` (the default target outside
  `--worktree`): aliases, `core.fsmonitor`, `core.sshCommand`,
  `url.<base>.insteadOf`, `diff.*.command`, credential helpers, remotes.
  Reported. These run on the user's later git commands in that repository.
  The client's own git calls in the worktree read this config too.
  This includes `core.hooksPath` and `include.path`: a plain `git config
  core.hooksPath <dir>` makes the user's later commands in the repository run
  `<dir>`'s hooks. Reported (config changed), not prevented, and neither
  `--file` nor unsetting the environment is needed to do it.
- `.git/hooks` (or the user's `core.hooksPath` directory) written by path.
  Reported.
- Files under the hooks directory, including subdirectories such as
  `hooks/pre-commit.d/`. Reported.
- `info/attributes` and `info/exclude`. Reported.
- `info/grafts` (git still honours it), `rr-cache` (creating it enables
  rerere for the user's merges), `shallow` and `objects/info/alternates`. Not
  compared.
- Records in `autobahn-job-branches`: a worker can write a record and the
  config for a branch this process did not create, tied to its merge as
  described above (not `main` or `master`) with a configured remote name. That
  makes the branch's upstream appear in the informational warning line, never
  silently. Branches this process created are compared against memory, and
  nothing else is exempted.
- `refs/replace`. Reported. The client reads the pushed tip with
  `--no-replace-objects`.
- Other branches' refs, tags, stashes, `packed-refs`, `refs/remotes`, and
  the object store. Not compared, because the user's own activity changes
  them during a job. A worker that pushes or force-updates a branch other
  than its own is visible only on the remote or in `git reflog`.
- Files outside the repository, such as `~/.gitconfig`: out of scope here,
  as for any process running as the user. `git config --global
  core.hooksPath <dir>` by the worker would reach every repository the user
  owns. Pointing `GIT_CONFIG_GLOBAL` at a copy of the
  user's global config would stop the worker's `--global` writes reaching
  other repositories. Dispatch does not do this. Not evaluated: relative
  `include.path` entries, and edits the user makes during the job.

A worker gets the MCP servers and skills its agent's own configuration
gives it, and dispatch adds none. A server that needs an environment
variable outside the allowlist fails to start unless the worker config
lists that variable in `env`; a billing variable cannot be listed for a
non-API worker. A Claude Code worker reads MCP servers from
`$CLAUDE_CONFIG_DIR/.claude.json` when the worker config lists
`CLAUDE_CONFIG_DIR` in `env` and the dispatching session has it set, and
from `~/.claude.json` otherwise (`CLAUDE_CONFIG_DIR=~/.claude` is a
different profile from the default; see docs/agents.md).

Job `6b0a797e-45415-0` (Claude Code 2.1.332, `CLAUDE_CONFIG_DIR=~/.claude`)
had `autobahn` and `autobahn-client` connected and the `au:autobahn` and
`au:delegate` skills loaded, according to the `init` line of its
`trajectory/stdout.jsonl`; `systemslab` failed to start because
`SYSTEMSLAB_URL` was dropped. Such a worker can call `claim_task`,
`release_task` and `complete_task` as the profile's actor, which is a
different actor from the worker's when their tokens were created for
different agents (here `claude-code` and `claude-worker`). Then, while the
worker's actor holds the lease, the server refuses all three on the
dispatched task, except `release_task` with `force=true`; only the prompt
stops that call. A pi worker started with the README's
command (`--no-mcp`, `--no-skills`) has no MCP servers or skills: job
`6b0b1bee-72276-0` (pi 1.5.0) had a system prompt listing only `read`,
`bash`, `edit` and `write`, and called only those four.

Headless-worker guard. After the allowlist is applied, dispatch sets
`AUTOBAHN_WORKER=<job id>` in the worker's environment. An autobahn-client
started with that variable set refuses `pickup`, `checkpoint` and
`dispatch` with an error saying the process was started by dispatch; the
other tools (`list_workers`, `job_status`, `wait_job`, `cancel_job`) still
work. The dispatcher holds the lease under the worker's actor. A worker's
client that acts as that same actor could shorten it with `pickup` (which
also checks out the handoff's commit in the worktree) or release it with
`checkpoint(release=true)`. One that acts as the profile's actor is
refused by the server on the dispatched task, but `checkpoint` commits and
pushes before that refusal, and `pickup` or `dispatch` of another task
succeeds at the server. The guard refuses all three before any git or
server call.

The guard does not stop a worker calling the HTTP server's `claim_task`,
`write_handoff`, `release_task` or `complete_task` directly; only the
worker prompt and the server's lease checks do that. It also depends on
the variable reaching the client, which happens only if the agent passes
its environment to stdio MCP servers. Claude Code 2.1.332 (`claude -p` and
`claude mcp list`) and pi 1.5.0 (`pi mcp list`) pass it. Codex 0.162.1
(`codex exec`) passes a stdio server only the variables its config lists
in `env_vars`. A Codex worker needs
`-c 'mcp_servers.autobahn-client.env_vars=["AUTOBAHN_WORKER"]'` in its
`command`, or that key in the server's table in config.toml. Where the
variable does not arrive, the guard does nothing.

Each worker runs as its own process group. Exit, timeout and cancel kill
the whole group, so children of a wrapper script do not outlive the job.
On a normal exit the group is killed after the worker is reaped, using the
group id saved at spawn, and before the worker's files are read or
committed. A process that leaves the group (with `setsid` or `setpgid`)
is not killed.

`dispatch` claims the task as the worker's actor (recording agent and
model), adds a git worktree under the state directory, and starts the worker
with a
prompt built from the task, its latest handoff, and instructions to commit
locally and write a handoff to `$AUTOBAHN_HANDOFF_PATH`. It returns a job id
at once. The worktree starts from the latest handoff's commit and pushes to
the handoff's branch, so successive workers extend one branch (the local
branch gets a suffix if the name is taken by an earlier job's worktree).
Without a handoff it starts from the remote's default branch (not the
repository's HEAD, which a pickup may have left on another task's branch)
and pushes to `task/<ref>` on the current branch's upstream remote (else the
only remote, else `origin`). If the default branch cannot be found it falls
back to HEAD and says so in the job's warnings. A prompt goes
to the command line through `{prompt}`, or to stdin when the command has no
`{prompt}`; a prompt over 96 KiB is refused as an argument.

A background task renews the lease every 10 minutes while the worker
runs and kills it at its timeout or on `cancel_job`. When the worker exits,
the client commits what it left, pushes, and releases the task with the
worker's handoff: to `review` if it exited 0, else `ready`. If the worker
wrote no handoff, the client writes one from the tail of its log. The
client reads `$AUTOBAHN_HANDOFF_PATH` only if it is a regular file, then
tries to remove whatever is at that path, a directory with its contents; if a
directory cannot be removed, the job fails. A process that left the worker's
process group can keep the worker's files open and write to them, so the
fallback's reads are bounded: the client reads at most the last 8 KiB of the
log, at most the last MiB of `trajectory/stdout.jsonl` searching for its
final `result` line, and at most 256 KiB of the handoff file. The
`result` search assumes a result line is the end of the file, which a
process that left the group and keeps writing breaks; if no result line is in
the last MiB, the search returns nothing and the fallback uses the tail of
`stdout.jsonl`. A handoff file up to 256 KiB is used and cut to the body cap;
a longer one is not used and the fallback body is written instead, starting
"The worker's handoff file was over 262144 bytes and was not used." The
commit leaves
`.autobahn-handoff.md` out and deletes it if the worker committed it, and
the client does not push a commit that still has it, because dispatch
refuses a base that has a file at that path. For a
worker with `trajectory_stdout` the log holds only stderr, and its tail
follows the `result` text of the last `result` line in `stdout.jsonl`,
or that line's `subtype` if it has no `result`, or the tail of
`stdout.jsonl` if there is no `result` line.

The client pushes the worker's commit with `git push --no-verify`, so the
repository's `pre-push` hook does not run; `checkpoint`'s push still runs
it. The client's commit of what the worker left still runs the
repository's `pre-commit` and `commit-msg` hooks. Every client git command,
the push and that commit included, has a 300 s timeout (`GIT_TIMEOUT`),
which is not configurable. If `finish` fails (the commit, the push, or the
release), whatever the worker's exit status, the client releases the task
to `ready` with a handoff that starts "**The worker's output could not be
pushed:**", gives the error, and names the kept worktree and the machine.
The rest is the body it would otherwise have recorded (the worker's
handoff, or the fallback from its log), cut so the whole stays under the
server's size limit. It has no commit.
If dispatch fails after claiming, the task is released in the state it was
in. Dispatch removes the worktree, the local branch and the branch config it
created; the job directory stays.

When a job succeeds, its work is pushed, so the client removes the worktree
and the local branch it created; otherwise that branch could not be checked
out in the main repository (git refuses a branch checked out in another
worktree). A failed job keeps its worktree for inspection.

Jobs live in the client process. If the client exits normally its workers
are killed; if it is killed outright they are orphaned. Either way the
lease expires and the sweeper returns the task to `review` if it was
dispatched from `review`, leaves a `blocked` task `blocked`, and otherwise
returns it to `ready`. Logs, and the worktrees of failed jobs, stay
on disk.

## Training data

Each dispatched job is recorded as an attempt when it ends, and the
reviewing session records a review of it. Reviewed attempts are exported
as fine-tuning data. The aim is data for SFT and DPO on the failures
review catches: code that does not meet the acceptance criteria, and
handoffs that claim work the diff does not contain.

### Recording an attempt

The client sends the attempt to `POST /api/attempts` as the worker's actor
after the job's handoff is recorded. It carries:

- agent, model, worker name, outcome, error and run time;
- the commit the worktree started from and the pushed commit;
- the worker's handoff, only when the worker wrote it and the job
  succeeded. Otherwise the task's handoff is text the client wrote (the
  end of the worker's log, or a note that the job failed), and the attempt
  has none;
- who wrote text in the prompt. The client reports the latest handoff's
  author and model; the server adds the task's creator and every actor
  that changed its title, body or acceptance criteria, from its own
  records. Those actors' models are not recorded;
- three pieces of content, described below.

The server accepts an attempt only from an actor that has claimed the
task, and only with a handoff that actor wrote. Everything else in it,
including the model and the content, is as the client reports it: an actor
that can claim a task in an opted-in project can add training data under
any model name.

The content:

- The prompt the worker was started with, as held in the client's memory
  (a copy is saved as `prompt.txt` in the job directory). It depends only
  on the task and its latest handoff, with no paths, job ids or branch
  names, so attempts at the same task state share it.
- The prompt template, as `prompt_template` (a name, `autobahn-dispatch`
  for the client's dispatch prompt) and `prompt_template_version`. The
  version is the sha256 (64 lowercase hex) of the client's
  `render_prompt` output for sentinel values in place of the task's text,
  each render length-prefixed. The sentinels take every combination of:
  title present or absent; body and acceptance criteria each absent,
  whitespace only, or a value padded with whitespace and newlines; and
  handoff present or absent. Every sentinel contains every placeholder
  name. The hash covers the template text, those combinations, the
  trimming of task fields, single-pass substitution and the handoff file
  name, and nothing from the task. Every attempt from one template has
  the same version. A new branch that depends on a field's value (an
  empty author, say) changes the version only if a sentinel reaches it,
  so whoever adds such a branch must add a sentinel. The version is not
  `prompt_sha256`, which hashes the rendered prompt and differs between
  tasks. The two fields are kept for every project, opted in or not,
  and are NULL on attempts recorded before they existed. They are what
  lets workers be compared by (model, prompt template version).
- The agent's own session record, read from regular files in
  `{trajectory_dir}`, with its format from the worker's
  `trajectory_format`. pi writes one there with `--session-dir
  {trajectory_dir}`. Claude Code prints one on stdout with
  `--output-format stream-json --verbose`; a worker with
  `trajectory_stdout = true` has its stdout written to `stdout.jsonl` in
  `{trajectory_dir}`, only its stderr goes to the job's log, and only
  that file is uploaded. That stream starts with a `system` `init` line
  listing the installed plugins and the auto-memory directory, with their
  paths, and does not repeat the prompt. In a job's worktree the
  auto-memory directory is the main checkout's, the one interactive
  sessions in that repository use. The worker writes
  these files, so they are the agent's own account.
- `git diff` from the start commit to the worktree's files, untracked
  ones included, taken before the worktree is removed and cut to 2 MiB.
  Prefixes, colour, rename detection, algorithm, context, file order, path
  quoting, file modes, blob ids, submodules and external drivers are set
  on the command line rather than taken from git config. File modes are
  compared even where the repository sets `core.fileMode=false`, so a
  state directory on a filesystem without exec bits shows mode changes.
  Untracked files are added to a copy of the index, so a worktree kept for
  inspection keeps its own.

The trajectory is left out, with a job warning, when it is over 16 MiB
(counting its files as listed, as read, and once joined with newlines and
with paths replaced), when one of its files is not UTF-8 or cannot be read
as a regular file, or when the request would be over 44 MiB once
JSON-escaped. In it, the worktree's path is replaced with
`/workspace` and the job directory's with `/job`, each as given and
canonical, and also in the form Claude Code names a project directory
with (each UTF-16 code unit other than an ASCII letter or digit as `-`,
giving `-workspace` and `-job`), since they differ for every job and name local
directories. A name Claude Code cuts at 200 characters and suffixes with
a hash is not replaced.
Other local paths the agent reads or prints stay in. Run pi with
`--no-skills --no-extensions --no-mcp --no-prompt-templates
--no-context-files`, or its system prompt lists the skills, extensions and
prompt templates installed on the machine and includes one context file
(the first of AGENTS.override.md, AGENTS.md and CLAUDE.md) from pi's agent
directory, the worktree, and each directory above the worktree.
`--no-context-files` also leaves out the repository's own context file.

Each request has a two-minute timeout. Recording does not fail the job, and
the task has already been released (to review, or to ready if the job
failed) when it runs. Each attempt carries an `idempotency_key` the client
chooses once and sends unchanged on every try. The server keeps it with the
attempt (unique per actor) and, for a repeated key, returns the stored
attempt instead of recording another, so a retry after a timeout that did
reach the server adds nothing. A repeated key on a different task is a 409.

Before the first request the client writes the payload to
`attempt.pending.json` in the job directory, so a client that exits during
the upload leaves the file for its next start. If the request fails, the
client sends it again after 2, 10 and 30 seconds. On success the file is
removed. If every try fails, the file stays, the job's warnings say why, and
the job has no attempt id. If the file cannot be written, the warning says so
and the attempt is not kept past the client's run.

The job stays running until the upload succeeds or its tries end, and then
gets its final state and attempt id together, so a job that is no longer
running has its attempt id or a warning saying why not. That wait is at most
the three delays (42 seconds) plus four requests of up to two minutes each.

When the client starts, it uploads each `attempt.pending.json` under the
state directory's `jobs/`, in the background, as the worker the attempt
names. This includes files another client on the same directory is uploading
at that moment; the idempotency key makes the second send return the stored
attempt. The file records the server URL it was written for, and a file for
another server is left untouched and logged with both URLs; a trailing `/`
is ignored in the comparison. To send it, start a client with that URL or
edit the file's `server` field. Stale `attempt.pending.json.*.tmp` files
(over ten minutes old) in a job directory are deleted, whether or not a
pending file is there. A file that
still fails stays for the next start, as does one whose worker is no longer
in the config or whose token cannot be resolved. A file that does not parse
is renamed `attempt.rejected.json`. A 4xx answer other than 401, 408 and 429
will not change on a retry, so during the job the file is renamed
`attempt.rejected.json` and not sent again. At client start, a 403 or 404
leaves the file instead (the server or token may be wrong), as does a 401
(a rotated or stale worker token), so it is sent once that is fixed; until
then a 403 or 404 is sent once per client start, and a 401 is sent with the
full retry schedule.

The server drops (does not reject) a prompt, trajectory or diff over its
limits and lists what it dropped in the attempt's `content_notes`; a
dropped prompt takes the trajectory and diff with it, since an export
cannot use them without it.

The content is stored only while the project is opted in. A project's
setting is its own (`project-training PROJECT in|out|inherit`) or, when it
has none, its customer's (`training-opt-in`, the default for the customer's
projects). Both are CLI only, so no agent can change them. A project's
setting overrides the customer's in either direction. It is stored in
`projects.training` (NULL inherits, 1 in, 0 out), keyed by project id, so a
key rename does not affect it. PROJECT may be a former key. Each change
records `training_changed` with `{from, to}` (null for inherit).
`get_project` and `list_projects` report the effective `training` and its
`training_source` (`project` or `customer`). For projects that are not
opted in the attempt is stored without the content, which still allows
comparing outcomes across models. Opting out, at either level, stops new
content being stored and excludes the project from exports, including
content stored while it was opted in. Content already stored stays in the
database; there is no delete command.

### Usage and metrics

When an attempt is recorded, the server reads usage from its trajectory
and stores it in columns of `attempts`. The trajectory is read as sent, so
usage is kept even when the project is not opted in and the trajectory
itself is dropped. Each column is NULL when the attempt has no trajectory,
its format is not listed here, or the usage is missing or does not parse;
none of these fails the ingest. autobahn-client leaves out a trajectory over
16 MiB before uploading it, so those attempts have no usage.

| Column | `claude-stream-json` (last `result` line) | `pi-session-jsonl` (summed over assistant messages) |
| --- | --- | --- |
| `input_tokens` | `usage.input_tokens` | `usage.input` |
| `output_tokens` | `usage.output_tokens` | `usage.output` |
| `cache_read_tokens` | `usage.cache_read_input_tokens` | `usage.cacheRead` |
| `cache_write_tokens` | `usage.cache_creation_input_tokens` | `usage.cacheWrite` |
| `turns` | `num_turns` | number of assistant messages with `usage` |
| `api_ms` | `duration_api_ms` | NULL (not reported) |
| `cost_usd` | `total_cost_usd` | sum of `usage.cost` (a number, or an object with `total`) |

`cost_usd` is the agent's notional figure; for a subscription it is not a
charge. Wall time is the existing `duration_ms`. pi's `reasoning` and
`totalTokens` are not stored.

`autobahn-admin training-backfill-usage` fills these columns for attempts
that have a stored trajectory and no usage yet. It reaches only attempts
whose trajectory was stored: those recorded while the project was opted in,
with content inside the size limits. It is safe to re-run.

`GET /metrics` returns Prometheus text, computed from the database on each
scrape. It needs no token and sits outside the authentication layer. Apart
from `/healthz`, every other route needs a bearer token. Anyone who can reach
the listen address can read the project keys, model names, agent names and
counts in it.

The `Host` header must be loopback, an IP literal, or one of the
`--allowed-host` names (the list `/mcp` uses); any other request gets 403. An
IP literal cannot be DNS-rebound, so a scraper that uses the server's address
works without configuration.

Projects whose keys are listed in `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` (or
`--metrics-exclude-project` on `serve`) are left out: their attempts, reviews
and claims contribute to no series. Use it for projects whose key must not be
visible on the network. The list is the union of the environment variable and
the flag. Each value is comma-separated and the flag may be repeated. Each
entry is trimmed, upper-cased, and dropped if empty; quotes are not stripped.
An entry that is not a valid project key (2-10 characters, A-Z then A-Z or
0-9) stops the server from starting, with an error naming it, and so does an
environment variable that is not valid UTF-8. At startup the server logs the
effective list and a warning for each entry that matches no existing project.
The list is read once at startup. A project created while the server runs is
left out only if its key was already in the list. An entry also matches a
project's former key (see "Renaming a project"), so a rename does not expose
an excluded project.

Every series is labelled `model` (the attempt's model, empty if unknown),
`agent` and `project` (key); rows are not deleted, so sums only grow and are typed
counters.

| Series | Extra label | Meaning |
| --- | --- | --- |
| `autobahn_attempts_total` | `outcome` | attempts by `succeeded` or `failed` |
| `autobahn_reviews_total` | `verdict` | reviews by `accept` or `reject`; an attempt can have several |
| `autobahn_claims_checked_total` | | claims in reviews |
| `autobahn_claims_unsupported_total` | | claims with `supported: false` |
| `autobahn_attempts_with_usage_total` | | attempts with any usage column set |
| `autobahn_tokens_total` | `kind`: `input`, `output`, `cache_read`, `cache_write` | token sums |
| `autobahn_turns_total` | | sum of `turns` |
| `autobahn_attempt_wall_seconds_total` | | sum of `duration_ms` |
| `autobahn_attempt_api_seconds_total` | | sum of `api_ms` (Claude Code only) |
| `autobahn_attempt_cost_usd_total` | | sum of `cost_usd` |

Sums skip NULLs. For a per-attempt token figure, divide by
`autobahn_attempts_with_usage_total`. `autobahn_attempt_wall_seconds_total`
covers every attempt with a `duration_ms`; `autobahn_attempt_api_seconds_total`
covers only attempts that reported `api_ms`.

A field is used only if it is a non-negative integer no larger than 10^12
(turns, tokens, milliseconds) or a cost between 0 and 1,000,000 USD. For
`claude-stream-json`, any other value leaves that column NULL. For
`pi-session-jsonl`, a message's out-of-range field is left out of the sum,
and a sum above the bound is stored as the bound. The sums use SQLite
`TOTAL()`, so a sum cannot fail on integer overflow.

### Reviewing

`review_attempt` takes the attempt's id, a verdict (`accept` or `reject`,
with findings for a reject), a check of each claim in the worker's handoff
(`supported`, with evidence), optionally a corrected handoff with the
model that wrote it, and the reviewer's agent and model. The id is
required: the task is in review before the attempt is recorded, so the
task's newest attempt can be an earlier run than the one reviewed. An
actor cannot review its own attempt. The `delegate` skill's review
procedure asks for all of it.

A review can also carry `prompt_template` and `prompt_template_version`
for the reviewer's own prompt (its brief). When the brief comes from a
fixed file committed in a git repository, the name is a short name for
the brief (the skill's name as listed, for example `cs:review`) and the
version is the sha256 of the file as committed, printed by
`(cd "$(git rev-parse --show-toplevel)" && git cat-file -e HEAD:<path> && git diff --quiet HEAD -- <path> && git show HEAD:<path> | shasum -a 256 | cut -d' ' -f1)`
(or `sha256sum` in place of `shasum -a 256`), run anywhere in the
repository with `<path>` relative to its root. The command prints no hash when the file is
missing, uncommitted or modified, and the reviewer then omits both
fields. Both are optional and stored on the review, and NULL on reviews
recorded without them. The server checks the format only and cannot
verify the hash: it refuses an empty name, a name with leading or
trailing whitespace, a version that is not 64 lowercase hex characters,
the sha256 of empty input (what a hash command prints when it read
nothing), and either field over 256 bytes. Attempts follow the same
rules.

### Exporting

`training-export DIR` writes JSON Lines from opted-in projects (the
effective setting above), labelled by each attempt's newest review:

| File | Record |
| --- | --- |
| `sft.jsonl` | The trajectory of an attempt that succeeded, was accepted, had its handoff's claims checked and has no unsupported claim, as OpenAI-style chat messages (`reasoning_content` for thinking, `tool_calls`, `tool` results) with the offered `tools`. |
| `dpo_attempts.jsonl` | An accepted and a rejected attempt at the same task from the same commit with the same prompt (by sha256), whose conversations start with the same system prompt, user message and tools: `prompt` is the messages up to the task, `chosen` and `rejected` the rest. At most four pairs per prompt. |
| `dpo_handoff.jsonl` | The worker's handoff (rejected) against the corrected one (chosen). The prompt is the task prompt plus the diff, not the worker's trajectory, so it approximates the situation the handoff was written in. |
| `claims.jsonl` | One checked claim per line, with the handoff and diff; an evaluation set for handoff accuracy. |
| `manifest.json` | Counts, options, and why records were skipped. |

`sft.jsonl`, `dpo_handoff.jsonl` and `claims.jsonl` records carry
`prompt_template` (the worker's, as `{name, version}`) and
`labeler_prompt_template` (the labelling review's, same shape).
`dpo_attempts.jsonl` carries `chosen_prompt_template`,
`rejected_prompt_template` and `labeler_prompt_templates`. Missing values
are null.

The manifest's `skipped` field counts records left out, by reason. For
`sft.jsonl`, each attempt is either written or counted under exactly one
of these keys:

- `not reviewed`: it has no review, so no one has labelled it (this also
  ends its processing for every other file);
- `sft: rejected`: its newest review rejects it;
- `sft: the attempt did not succeed`: the run failed, timed out, was
  canceled or its push failed, even though its review accepts;
- `sft: handoff claims not checked`: accepted and succeeded, but the
  attempt has a handoff and the review checked none of its claims, so it
  is unverified;
- `sft: a handoff claim is unsupported`: accepted and succeeded, and the
  review marks a claim of its handoff unsupported;
- `sft: worker model excluded` and `sft: prompt has excluded text`: it
  would be a positive, but `--exclude-model` or the prompt check left it
  out;
- `sft: <why>`: it would be a positive, but its trajectory could not be
  converted. `<why>` is `no trajectory`, `trajectory format not
  supported`, `trajectory has no assistant turns` or `trajectory not
  convertible (unparseable, unsupported entries or errored turns)`; the
  trajectory sections below list what makes a conversion fail.

The keys for the other files count a reviewed attempt that did not
contribute to that file, so one attempt can appear under several of them
and under its `sft:` key. Their units differ:

- `dpo_handoff:` counts attempts that have a corrected handoff, one per
  attempt: `attempt has no handoff`, `corrected handoff is unchanged`
  (equal to the worker's after trimming), `worker model excluded`,
  `prompt has excluded text` and `corrector model excluded`.
- `claims:` counts attempts whose review checked claims, one per attempt
  and not per claim (`counts.claims` counts claims written):
  `worker model excluded`, `reviewer model excluded` and
  `attempt has no handoff`.
- `dpo_attempts: same prompt, different system prompt or tools` counts
  candidate pairs, one per pair. Candidates with no partner, and pairs
  beyond four per prompt, are not counted.

A later review replaces an earlier one for the label, the claims and the
corrected handoff, including a reviewer's correction of its own earlier
review; `list_attempts` still returns every review.

`--exclude-model GLOB` drops a record when a matching model wrote any of:
the worker's trajectory (the configured model, or a model named on an
assistant turn), its handoff, the corrected handoff, the claim evidence
(the reviewer's model), or text in the prompt (the task's authors and the
handoff it carries). Once any exclusion is set, an agent whose model was
not recorded counts as excluded; a person never does. Reviews must name
the reviewer's model for this reason. Tool output in a trajectory, such as
a file the agent read, is not checked.

`--prompts-may-contain-excluded` stops checking the prompt, for when a
model's output is acceptable as input but not as a training target. Each
record names the model whose review selected it (`labeled_by`); that is
not filtered. Use exclusions for models whose terms do not allow training
on their output. With Claude as the dispatching session, task bodies and
review handoffs are usually Claude's, so excluding `claude-*` without
`--prompts-may-contain-excluded` leaves out most records.

pi sessions (`pi-session-jsonl`) and Claude Code streams
(`claude-stream-json`) are converted. A pi trajectory is skipped when it
has more than one root entry (two sessions, or a session pi reset), has a
`parentId` that names no entry, has an entry type or message role the
conversion does not model (compaction, context edits, extension
messages), has a system message after the first or one that removes
tools, has no user message, or has an assistant turn that errored, was
aborted or hit the length limit.

A Claude Code stream does not carry the prompt or Claude Code's system
prompt, so its messages start with the attempt's prompt as the user
message, without the context Claude Code adds to that turn (CLAUDE.md
files, the environment, MCP server instructions, the skills list), and
have no system message. Claude Code writes each block of an API message
on its own line and a tool's result as soon as the tool finishes; the
lines of one message become one assistant turn followed by its `tool`
messages. Lines from a subagent (with a `parent_tool_use_id`) are left
out, since the model saw only the subagent's result, but their models
count for `--exclude-model`. Thinking blocks in these streams carry only
a signature, so there is no `reasoning_content`, and a turn with nothing
else is left out. `tools` holds the names from the `init` line, without
descriptions or parameters; it lists every tool the worker was offered,
including MCP tools from the worker's profile that Claude Code offers
only through `ToolSearch`. A `tool_reference` block, which ToolSearch
returns for each tool it loads, becomes the text `Loaded tool <name>`.
That text is a stand-in written by the export: the API gave the model the
tool's definition, which the stream does not carry. The skill text Claude
Code adds after a `Skill` tool's result becomes a `user` message after the
turn's `tool` messages; the API received it in the same user message as
the results.

A Claude Code trajectory is skipped when it has:

- a compaction boundary, or more than one `init` line;
- a task run in the background, since Claude Code tells the model it
  finished in text the stream does not carry;
- a tool result with a block other than text or `tool_reference`, such as
  an image;
- a `tool` message that does not answer a call of the assistant turn
  before it, or answers one twice;
- a tool call with no answer;
- user text after the prompt other than a skill's text, which in `-p` mode
  is text Claude Code injected, as after an output token limit;
- no `result` line, or an error result.

Same-prompt pairs need several attempts at one task state. The client
cannot produce them: every job ends with a handoff, which goes into the
next job's prompt, so no two jobs share a prompt and `dpo_attempts.jsonl`
is empty for attempts the client records.

## Attention and catch-up

Two queries for someone returning to the tracker. Both are scoped
per token: they read only customers the calling actor's user is a member of
(every customer for an admin). Naming a project the caller cannot see fails
with the same not-found error as a project that does not exist. Results are
returned to the caller and written nowhere else; the one thing stored is a
per-actor catch-up mark (below).

### attention

`attention` (MCP tool, `GET /api/attention?project=`) returns one list of
items, each with `kind`, `project`, `task`, `title`, `why`, `since` and an
optional `detail`. Order is fixed: kind in the order below, then `since`
ascending (oldest first), then task reference. A task can appear once per
kind, so under several kinds at once (for example `review` and
`open_questions`).

| Kind | An item exists while | `since` |
|---|---|---|
| `review` | the task is in state `review` | the task's last update |
| `failed_attempt` | the task is open, no `task_claimed` event followed the `attempt_recorded` event of its newest attempt with outcome `failed`, and no lease on the task is live | the attempt's creation time |
| `open_questions` | the task is open and its newest handoff has a non-empty "Open questions" section | the handoff's creation time |
| `lease_expired` | the task is `in_progress` with a lease past its expiry (not yet swept), or the newest `lease_expired` event for the task recorded `in_progress` and sent the task to `ready` (events from before `to` was recorded count as sent to `ready`), the task is `ready` and no claim followed | the lease expiry, or the event time |
| `blocked` | the task is in state `blocked` | the task's last update |

Limits of what the server knows:

- Attempts are stored as `succeeded` or `failed` only. The server has no job
  table: jobs live in autobahn-client. A timed-out or canceled worker run
  appears as `failed_attempt` only if the client recorded an attempt for it
  with outcome `failed`; the error text is in `detail`.
- A claim here is a `task_claimed` event after the failed attempt's
  `attempt_recorded` event. Renewing a live lease records `lease_renewed`,
  which does not count. A task with a live lease is not listed, since
  someone holds it.
- The events do not record which run an attempt belongs to, and the attempt's
  time is when the server received it. The client releases the task before
  it uploads the attempt and retries a failed upload, so an upload can land
  after the next claim. Such a failure is hidden while the later lease is
  live and listed after it ends, until the task is claimed again. The newest
  failed attempt is the one the server recorded last, so a late failure from
  an earlier run is treated as the newest.
- Only a claim clears a failure. A succeeded attempt does not: a failure
  followed by a success with no claim between them stays listed (for
  example the run's actor renewed its live lease with `claim_task`, which
  records `lease_renewed`; autobahn-client's dispatch refuses a leased task
  and does not produce this). Nor does a state change: a task completed
  without a claim and later reopened, or moved to `backlog`, is listed
  again with its old failure.
- There is no "blocked on a decision" state or tag. Every `blocked` task is
  listed; the reader decides whether it needs a decision.
- A section is "Open questions" if a `#` heading (one or more `#`, then a
  space or tab) has that text (case-insensitive, optional trailing colon and
  closing `#`s). Setext headings and headings nested in list items are not
  recognised. If no heading has it, a
  bold label counts: a line that is only `**Open questions**` or
  `**Open questions:**`, or that starts with `**Open questions:**` or
  `**Open questions**:` followed by text, which is then the section's first
  line. A bold-label section ends at the next heading or the next line that
  starts with a bold label, so questions written as bold lines under a bold
  label are cut off. Lines inside fenced code blocks are never headings; a
  fence closes only on a line of the same character, at least as long, with
  nothing after it. A line indented more than three spaces or by a tab is
  never a heading. The section is empty if every line is empty, is "no", or
  starts with "none", "nothing", "n/a", "no questions" or "no open
  questions" followed by the end of the line or a non-alphanumeric
  character, ignoring list markers (`-`, `*`, `+`, `•`, `1.`, `1)`), `_`,
  parentheses and a trailing '.'. False
  negative: "None of the options work; which?" starts with "none" and is
  treated as empty, so that task is not listed.

### catch_up

`catch_up` (MCP tool,
`GET /api/catchup?since=&after_event=&projects=&limit=`) returns the events
in a window, oldest first, for the named projects or, with none named, every
visible project. It returns data only; the calling agent summarises it
and finds themes. Event kinds included: `task_created`, `task_claimed`,
`task_released`, `task_completed`, `task_updated`, `handoff_written` (with
`handoff.title`, the first line that is not a heading, and
`handoff.left_to_do`), `attempt_recorded` (outcome in `data`),
`attempt_reviewed` (verdict in `data`), `lease_expired`, `doc_written`,
`project_created`, `project_updated` and `project_renamed`. The other
recorded kinds, `progress`, `lease_renewed`, `customer_created`,
`training_opt_in_changed` and `training_changed`, are left out. `holding`
lists tasks with a live lease at `until`, with the holder.

The window depends on `since` and `after_event`:

- With `since` (a timestamp), `after_event` (an event id) or both, events
  with `at > since` and `id > after_event`, up to the newest event at the time
  of the call. The mark is not read or changed.
- With neither, events with an id above the actor's `catchup_marks.event_id`,
  or, if there is no mark, events from the last 24 hours.

The mark is an event id. Event ids are assigned in commit order: SQLite
allows one write transaction at a time, and an id is taken from the
`AUTOINCREMENT` key inside that transaction. Paging by id therefore repeats
nothing and skips nothing, including events that share a millisecond or
commit while the query runs. The query reads the newest event id in the
same transaction as the events and returns nothing above it. `through_event`
is that id, or the last returned event's id if `truncated`.

A call with neither `since` nor `after_event` that names no projects moves
the mark to `through_event`: the last returned event's id if the result hit
`limit` (default 200, at most 1000; `truncated` is true), otherwise the newest
event id read, which can belong to an event the caller cannot see. The
update keeps the larger of the stored and new id, so two concurrent calls by
one actor cannot move the mark backwards. A call that names projects leaves
the mark, so a later all-projects call still returns events the narrower call
did not cover. The mark is per actor; tokens and sessions of the same actor
share it, so one session's catch-up moves it for the others. Events of a
customer the actor joins later whose ids are below the mark are not returned
by a mark call; use `since`.

A truncated call that moves the mark continues by calling again. Any other
truncated call continues by repeating it with `after_event` set to the id of
its last event; resuming by time instead would skip or repeat events that
share a millisecond.

The `since` and default-window paths read every event of the caller's
visible customers up to the newest id. The mark and `after_event` paths read
an id range.

There is no `recent_activity` MCP tool. The newest events of a customer or
project, newest first and including progress notes, are in
`GET /api/activity?customer=&project=&limit=` and in `project_brief`.

There is no CLI subcommand for either query. `autobahn-server`'s CLI
administers the database and has no caller identity; use the MCP tools or the
JSON API with a token.

## Docs and concurrency

`write_doc` takes an optional `base_version`. If it is given and does not
match the current version, the write fails with a conflict and the caller
must re-read. Agents are told to always pass it.

## MCP tools

| Tool | Purpose |
|---|---|
| `whoami` | The calling actor and the customers it can see. |
| `list_projects` | Projects visible to the caller, with open task counts. |
| `project_brief` | One call for orientation: summary, open tasks, recent events, doc index. |
| `create_customer`, `create_project`, `update_project` | Setup. `create_customer` is admin-only. |
| `search_tasks` | Filter by text, project, state, `mine`. |
| `get_task` | Task detail and its event history. |
| `create_task`, `update_task` | Task edits. |
| `claim_task`, `log_progress`, `release_task`, `complete_task` | Work on a task under a lease. `claim_task` returns the latest handoff; `release_task` accepts one. |
| `write_handoff`, `list_handoffs` | Checkpoint a task you hold, and read a task's handoffs. |
| `list_attempts`, `review_attempt` | A task's worker runs, and a structured review of one. |
| `search_knowledge`, `list_docs`, `read_doc`, `write_doc` | Knowledge base. |
| `attention` | Everything waiting on a person across visible projects. See "Attention and catch-up". |
| `catch_up` | Structured events since a time, an event id or your last catch-up, plus who holds what. See "Attention and catch-up". |

Renaming a project's key is not an MCP tool; see "Renaming a project".

## Milestones

1. Schema, service layer, lease sweeper, MCP server, read-only JSON API, CLI
   for bootstrap (users, tokens, customers), `export`.
2. Web UI, read-only to start: board, project page, task detail, doc
   browser, activity feed, login. All writes go through MCP until a user who
   does not run agents needs to act from the UI.
3. Notifications (webhooks or Slack), task dependencies, embeddings for
   knowledge search if FTS turns out to be insufficient.
