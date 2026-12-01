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
  (`WEB`, `INFRA`) used in task references. May name a `repo` URL.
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

## Task leases

An actor claims a task before working on it. A claim sets
`lease_actor_id` and `lease_expires_at` (default 30 minutes) and moves a
`backlog`/`ready` task to `in_progress`. The claim is a single conditional
`UPDATE`; it succeeds only if there is no lease, the lease has expired, or the
caller already holds it. `log_progress` by the holder renews the lease.

A sweeper runs every 60 seconds. For each `in_progress` task whose lease has
expired, it clears the lease, sets the state back to `ready` and records a
`lease_expired` event. A crashed agent therefore leaves its task in the queue
instead of in progress indefinitely. The event's `handoff_since_claim` says
whether the holder wrote a handoff after their most recent claim (claiming
your own lease again after it expired counts as a new claim); when it is
false, the next worker starts without one and any unpushed work is only on
the previous holder's machine.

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

### Job supervisors

Status: proposed in AB-48, agreed design pending; not implemented. Until it
is implemented, jobs live in the client process: if the client exits
normally its workers are killed, and if it is killed outright they are
orphaned. Either way the lease expires and the task returns to `ready`.
Logs, and the worktrees of failed jobs, stay on disk.

#### Current behaviour

File and line references are to `crates/autobahn-client/src` at the commit
this section was written against.

- A job is an `Entry` in `Dispatcher::jobs`, a `Mutex<BTreeMap>` in the MCP
  process (`dispatch.rs:184-209`). `dispatch` claims the task, spawns the
  worker, inserts the entry and starts `supervise` with `tokio::spawn`
  (`dispatch.rs:430-458`). `job`, `jobs`, `wait` and `cancel` read that map
  and fail with "no job ... in this session" for any other id
  (`dispatch.rs:1086-1128`). The MCP tools say so too: `job_status` without
  an id lists "every job in this session" (`mcp.rs:73-74`, `mcp.rs:210-227`).
- `wait` waits on a `watch` channel set when `supervise` returns
  (`dispatch.rs:430`, `dispatch.rs:457`, `dispatch.rs:1104-1115`); `cancel`
  sends on a `oneshot` and waits up to 60 s (`dispatch.rs:1117-1128`).
- The worker is spawned with `process_group(0)` and `kill_on_drop(true)`
  (`dispatch.rs:643-644`). When the MCP process exits normally the runtime
  drops the `Child`, which kills the worker's pid; the rest of its group is
  not signalled, because `kill_group` (`dispatch.rs:1723-1731`) runs only
  from the `supervise` loop. A SIGKILL to the MCP process leaves the whole
  group running.
- The lease is taken for `LEASE_MINUTES = 60` (`dispatch.rs:70`,
  `dispatch.rs:343-348`) and renewed with `log_progress` every
  `RENEW_EVERY` = 10 minutes (`dispatch.rs:71`, `dispatch.rs:751-755`). The
  server extends a renewed lease to at least 30 minutes from now
  (`crates/autobahn-server/src/service/tasks.rs:378`), so a lease nobody
  renews expires within 60 minutes of the claim, or 30 minutes of the last
  renewal, whichever is later.
- The "one job per task" check reads the in-process map
  (`dispatch.rs:318-329`). The server-side check that refuses a task with a
  lease holder (`dispatch.rs:330-333`) covers other actors, but two clients
  dispatching to workers that share an actor both pass it, which is the case
  the in-process check exists for.
- Nothing caps the number of jobs, per worker or in total. `dispatch` has no
  semaphore or counter; the only refusal for a running job is the per-task
  check above.
- The worker's environment is the client's environment captured at startup
  (`main.rs:76-82`), filtered by `worker_env` (`dispatch.rs:290-297`) and set
  with `env_clear` (`dispatch.rs:624-635`). The worker's token is resolved at
  dispatch time from the worker's `token` or from `token_env` in the client's
  environment (`dispatch.rs:308`, `config.rs:285-297`). client.toml is read
  once, at startup (`main.rs:63-66`).
- The client's own git commands, including the push in `finish`, inherit the
  client process's full environment (`git.rs:67-68`, `git.rs:551-565`),
  minus billing variables where `without_billing_env` is set
  (`dispatch.rs:1278-1283`, `dispatch.rs:1365`). An ssh push therefore uses the client's
  `SSH_AUTH_SOCK`, which is not in the worker allowlist (`dispatch.rs:40-55`).
- The prompt is kept in memory, not read back from `prompt.txt`, because the
  worker can write to the job directory (`dispatch.rs:188-190`,
  `dispatch.rs:631`).
- Job ids are `<unix seconds hex>-<pid>-<counter>` (`dispatch.rs:2018-2031`),
  unique across processes on one machine.
- At startup the client uploads every `attempt.pending.json` under the jobs
  directory, resolving the worker's token from its own config
  (`main.rs:88-94`, `dispatch.rs:1021-1084`).

#### Overview

`dispatch` does what it does now up to the last check that can refuse
without touching the repository (`dispatch.rs:307-592`: policy, token,
locks, lease check, claim, prompt, handoff-path check, hook isolation,
command and prompt-size checks). It then starts a supervisor process,
`autobahn-client run-job <job-id> --state-dir <dir>`, in a new session
(`setsid` in `pre_exec`), and waits until the supervisor reports the worker
started or the start failed. The supervisor runs everything from
`dispatch.rs:594` on: `git worktree add`, the branch config, the push
target, the base commit and the shared-state snapshot, the worker spawn,
the cleanup on a failed start (`dispatch.rs:668-690`), and all of
`supervise` (`dispatch.rs:694-1011`).

The split at the worktree is forced in part: a process can only wait for
its own children, so the process that spawns the worker has to be the
supervisor. Keeping the refusals in `dispatch` keeps their errors
synchronous and keeps the rule that the checks that refuse a dispatch run
before the worktree exists (`dispatch.rs:557-559`).

`setsid` puts the supervisor in its own session and process group. A
signal to the MCP server's process group (an agent ending its stdio
servers) or a terminal hangup does not reach it. The MCP process keeps the
supervisor's `Child` in a task that only awaits it, so no zombie is left
while the MCP process lives; if the MCP process exits, the supervisor is
reparented to init or launchd. `kill_on_drop` is off for the supervisor.

The supervisor's stdin is a pipe that carries the job spec (below) and is
then closed. Its stdout and stderr go to `supervisor.log` in the job
directory; they must not be the MCP process's stdout, which carries the
MCP protocol.

`main.rs` gains a hidden `run-job` subcommand. Today `--agent` and
`--token` are required (`main.rs:20-44`); they become required only for
the MCP server mode, since a supervisor uses the worker's token.

#### Files

Per job, in `~/.local/state/autobahn/jobs/<id>/` (the existing job
directory):

| File | Written by | Purpose |
|---|---|---|
| `state.json` | the holder of `supervisor.lock` | the job's phase and result |
| `supervisor.lock` | created by `dispatch` | `flock` held for the supervisor's life |
| `cancel` | any client | a cancel request |
| `supervisor.log` | the supervisor | its tracing output |
| `worktree/`, `worker.log`, `prompt.txt`, `trajectory/`, `hooks/`, `attempt.pending.json` | as now | unchanged |

Per machine, in `~/.local/state/autobahn/locks/` (outside `jobs/`, so a
scan of job directories does not see them):

- `task-<hex of the upper-cased task reference>.lock`, held for the life of
  a job on that task;
- `worker-<hex of the worker name>-<n>.lock`, `n` in `0..max_jobs`, held
  while a job's worker runs (question 4).

Names are hex-encoded as `shared_state` does for branch records, because
task references and worker names are arbitrary strings. Task references
are upper-cased because dispatch compares them case-insensitively
(`dispatch.rs:326`).

All locks are `flock(2)` locks, not `fcntl`/`lockf` locks. A `flock` lock
belongs to the open file description: it is shared by a `dup`'d or
inherited descriptor and released when the last descriptor closes,
including when the holder is killed with SIGKILL. An `fcntl` lock is
released when the process closes any descriptor for the file. The state
directory is assumed to be on a local filesystem.

#### 1. The state file

`state.json` is one JSON object:

```json
{
  "schema": 1,
  "client_version": "0.1.7",
  "phase": "running",
  "end": null,
  "supervisor": { "pid": 81234, "started_at_ms": 1764590000000 },
  "worker": { "pid": 81240, "start_time": "1764590001.123456" },
  "updated_at_ms": 1764590001200,
  "job": { "id": "...", "task": "WEB-12", "state": "running", "...": "the Job fields" }
}
```

`job` is the existing `Job` (`dispatch.rs:127-168`), so `wait_job` and
`job_status` return what they return now: `base`, `base_commit`, `branch`,
`warnings`, `worktree`, `cleaned_up`, `exit_code`, `error`, `code`,
`handoff` and `attempt`. `Job` gains two optional fields, `phase` and
`end`, copied from the top level.

`phase` is one of:

- `starting`: the supervisor is making the worktree and spawning the
  worker.
- `running`: the worker is running. Written after the spawn, with the
  worker's pid and start time.
- `finishing`: the worker's group is dead; the supervisor is reading the
  handoff, committing, pushing and releasing the task (`finish`,
  `dispatch.rs:849-915`).
- `uploading`: the task is released and the job's result (`exit_code`,
  `error`, `code`, `handoff`, `cleaned_up`) is written; the attempt is being
  uploaded (`dispatch.rs:978-988`).
- `done`: terminal. `job.state` is `succeeded` or `failed`.

`end` is null until `done`, then one of `succeeded`, `failed` (worker exit
status or a finish error), `timed_out`, `canceled`, `start_failed`, or
`supervisor_lost` (question 2). `job.error` keeps the text it has today,
for example "canceled" (`dispatch.rs:747-749`).

Recommendation: keep `JobState` as `running`, `succeeded`, `failed`
(`dispatch.rs:116-125`) and carry the cancel/timeout distinction in `end`,
so callers that match on `state` see no change. Alternative: add
`JobState::Canceled`, which is what the task text lists, at the cost of a
new value in the `wait_job` and `job_status` output schema.

Writing: the supervisor serializes the whole object, writes it to
`state.json.<pid>.tmp` in the job directory, `fsync`s the file, and renames
it over `state.json`; on the write to `done` it also `fsync`s the
directory. This is the pattern `write_pending` uses (`dispatch.rs:1247-1263`)
plus the `fsync`s. Stale `state.json.*.tmp` files are removed by the same
rule as `clean_stale_tmp` (`dispatch.rs:1152-1176`). The file is rewritten
on each phase change and when a warning is added. Only the process holding
`supervisor.lock` writes it: the supervisor while it lives, a recovering
client after it has died (question 2).

Reading: read the whole file and parse. A rename is atomic, so a reader
sees the old file or the new one. A file that does not parse is reported
as "state unreadable" with the parse error; it is not repaired.

The worker runs as the same user and is told the job directory
(`dispatch.rs:631`), so it can overwrite `state.json`. A forged file can
mislead `job_status`, but the supervisor records the handoff and the attempt
from its own memory, and rewrites `state.json` at each transition. Keeping
the prompt in memory follows the existing rule (`dispatch.rs:188-190`): the
supervisor gets it from the spec on stdin, not from `prompt.txt`.

The spec: a JSON object `dispatch` writes to the supervisor's stdin, with
`spec_version`, the job id, task, worker name, the `WorkerConfig` as loaded
at dispatch, server URL, machine, token, rendered prompt and its sources,
the worker's environment (already filtered by `worker_env` and with
`isolation.env()`, `AUTOBAHN_HANDOFF_PATH`, `AUTOBAHN_JOB_DIR` and
`AUTOBAHN_WORKER` added), the rendered command, the repository root, base,
branch names and remote, the warnings so far, the task's prior state (for
releasing on a failed start, `dispatch.rs:378-390`), and the upload retry
delays (`dispatch.rs:206-207`, which tests set short). The spec is not
written to disk, so the token in it never is.

`dispatch` returns after `state.json` reaches `running` (it returns the
`Job` from that file, as today) or `done` with `end = start_failed` (it
returns the error). It polls every 100 ms and has no timeout of its own: it
stops waiting when the supervisor's lock is released, which covers a
supervisor that dies before writing anything. `git worktree add` can take
up to the 300 s git timeout, as it can now.

#### 2. A dead supervisor

Liveness is the `flock` on `supervisor.lock`, not the pid. `dispatch`
creates the job directory, opens `supervisor.lock` and locks it before
claiming, and the supervisor inherits the descriptor (see question 5 for
how). A reader tries `flock(LOCK_EX | LOCK_NB)`:

- it fails with `EWOULDBLOCK`: the supervisor is alive;
- it succeeds and `phase` is `done`: the job is over; unlock;
- it succeeds and `phase` is not `done`, or there is no `state.json`: the
  supervisor died. The reader keeps the lock and recovers the job.

Recovery, by the client holding the lock:

1. Kill the worker's process group if it is still the job's group
   (question 3 gives the rule).
2. Release the task to `ready` with a handoff saying the supervisor for job
   `<id>` died in phase `<phase>`, nothing was pushed by recovery, and the
   worktree is `<path>` on `<machine>`, followed by the tail of
   `worker.log`. Only in phases `starting`, `running` and `finishing`, and
   only if `get_task` shows the lease still held by the worker's actor
   (`finishing` may have released it already). In `starting`, also run the
   failed-start cleanup (`dispatch.rs:668-690`) and release into the prior
   state.
3. In `uploading`, the result is already in `state.json` and the payload in
   `attempt.pending.json`; upload it with `UploadMode::Resume`, as
   `resume_pending_attempts` would.
4. Write `state.json` with `phase = done`; `end = supervisor_lost` and
   `job.state = failed` with `error = "supervisor <pid> exited without
   finishing, in phase <phase>"`, except in `uploading`, where `job.state`
   and `end` keep the recorded result and a warning says the supervisor
   died during the upload.

The token for steps 2 and 3 comes from the recovering client's own config,
as `resume_pending_attempts` does (`dispatch.rs:1053-1068`). If the worker
is no longer configured or its `token_env` is unset, recovery writes the
terminal state with that reason in `error` and leaves the lease to expire
(within the bounds in Current behaviour).

Who recovers: any client that finds a dead job. That happens in
`job_status`, `wait_job` and `cancel_job` for the job asked about, in
`dispatch` for every job on the same task (so a new job never starts beside
an orphaned worker), and in the startup scan next to
`resume_pending_attempts` (`main.rs:88-94`). The lock makes recovery run
once. The startup scan also skips `attempt.pending.json` in a job whose
supervisor lock is held, since that supervisor is uploading it.

The worktree is kept, as for any failed job (`dispatch.rs:864-877`).

Recommendation: recovery does not commit or push what the worker left.
The worker may have been killed mid-write, and the handoff file, if any, may
be partial. Alternative: run `finish` from recovery, which saves a
completed worker's work when the supervisor dies after the worker exits, at
the cost of pushing a possibly inconsistent tree. Recovery does not upload
an attempt for a job that died before `uploading`, because the prompt is
only available from `prompt.txt`, which the worker can write
(`dispatch.rs:188-190`).

#### 3. Cancelling

`cancel_job` creates `cancel` in the job directory, then waits up to 60 s
for `phase = done`, as `cancel` does now (`dispatch.rs:1117-1128`). The
supervisor checks for the file once a second in its `select!` loop
(`dispatch.rs:731-757`), in place of the `oneshot`, and when it is there
kills the group and continues as today with `error = "canceled"` and
`end = canceled`. A cancel after the worker exited has no effect, as the
tool description says (`mcp.rs:240-241`). If the supervisor is dead,
`cancel_job` recovers the job (question 2) instead.

Recommendation: no signal from `cancel_job` to the supervisor, so a reused
pid can never receive one. The cost is up to a second of latency.
Alternative: SIGTERM to the recorded pid after checking that
`supervisor.lock` is held and that the pid's start time matches
`supervisor.started_at_ms`; a window between check and `kill` remains.

The supervisor also handles SIGTERM, SIGINT and SIGHUP as a cancel, so a
person's `kill <pid>` or a logout ends the job with a handoff. SIGKILL is
the dead-supervisor path.

Killing the worker's group, by the supervisor or by recovery, uses the
worker's pid (its group id, from `process_group(0)`) and its start time as
recorded in `state.json` (from `proc_pidinfo` on macOS, field 22 of
`/proc/<pid>/stat` on Linux). The rule: send SIGKILL to the group unless a
process with the worker's pid is alive with a different start time. A pid
is not reused as a process group id while any process is in that group, so
if the group exists and its leader is gone or matches, it is the job's
group; if the leader pid is alive with another start time, the id belongs
to a new group and is left alone. The supervisor's own `kill_group` keeps
using the `Child`, as now (`dispatch.rs:1723-1731`).

#### 4. Per-machine concurrency

Today nothing caps jobs (see Current behaviour). Recommendation: an
optional `max_jobs` per worker in client.toml, default unlimited, so
existing configs behave as now. `pi-local` with one llama-server slot would
set `max_jobs = 1`.

`dispatch` tries each `worker-<hex>-<n>.lock` with `LOCK_NB` before
claiming. If all are held, it refuses with "worker pi-local is at its limit
of 1 running job (job <id>)", naming the jobs from a scan of `state.json`,
and the task is untouched. The descriptor of the slot it got is passed to
the supervisor with the others, and the supervisor closes it when the
worker's group is dead, so the next job can start while this one pushes and
uploads.

Alternative: queue the dispatch until a slot frees. That needs a waiting
supervisor holding a claimed lease, or a scheduler; refusing keeps the
decision with the dispatching session. A machine-wide total cap is not
proposed.

#### 5. One running job per task, machine-wide

`dispatch` takes `task-<hex>.lock` with `LOCK_NB` before the server lease
check and the claim (`dispatch.rs:330-348`). If it is held, it refuses with
"<task> already has a running job on this machine (job <id>, phase
<phase>)". Before trying it, `dispatch` recovers any dead job on the same
task (question 2), since a dead supervisor's lock is already free but its
worker may still run.

Holding the lock from before the claim until the supervisor exits makes
the check and the claim one step: a second dispatch, from this client or
another, cannot pass the check between the first one's check and its
claim. That replaces the in-process check (`dispatch.rs:318-329`) and
covers workers that share an actor.

Passing the locks: `dispatch` holds `supervisor.lock`, `task-<hex>.lock`
and the slot lock, and the supervisor must hold the same open file
descriptions. In `pre_exec`, `dup2` them to descriptors 3, 4 and 5, which
clears `FD_CLOEXEC` on the copies; the supervisor marks 3, 4 and 5
`FD_CLOEXEC` at startup so the worker does not inherit them. After the
spawn, `dispatch` closes its own descriptors; the locks stay held by the
supervisor's. If the spawn fails, `dispatch` still holds them, releases the
task as now (`dispatch.rs:378-390`), and closes them.

A client from before this change does not take these locks and keeps its
jobs in memory, so during an upgrade its jobs are not visible to new
clients. The server's lease check (`dispatch.rs:330-333`) still refuses a
task an older client's worker holds, unless the actors match.

#### 6. Upgrades

A running supervisor keeps the binary it was started from: replacing the
file (dpkg and `cargo install` write a new file and rename it) does not
change a running process.

`dispatch` starts the supervisor from the same binary as the MCP process:
`/proc/self/exe` on Linux, which still works after the file was replaced,
and `std::env::current_exe()` on macOS. On macOS, after an upgrade, an old
MCP process starts a new supervisor, so the spec needs compatibility: the
supervisor accepts any `spec_version` up to its own and refuses a newer one
with "restart the client: its spec version N is newer than this binary's
M". The spec only gains optional fields within a version.

The state file:

- `schema` is 1. A reader accepts any schema up to its own.
- New fields are optional with a default; readers ignore unknown fields
  (no `deny_unknown_fields`).
- `phase` and `end` deserialize unknown values into an `unknown` variant,
  which `job_status` shows with the raw string. A job in an unknown phase
  is not recovered by that reader; a newer client recovers it.
- A file with a newer `schema` is shown with its `job` object, if that
  parses, and a warning naming both versions. That reader does not recover
  or cancel it.
- `client_version` records which client wrote the file, for those
  messages.
- A job directory with no `state.json` and no `supervisor.lock` predates
  this change and is not listed. `resume_pending_attempts` still uploads its
  pending attempt.

Bumping `schema` is for a change an old reader would misread, such as a
change to the meaning of an existing field.

#### 7. Environment and config

The worker gets what it gets now: the allowlist from `worker_env`
(`dispatch.rs:290-297`) plus the isolation variables, the handoff path, the
job directory and `AUTOBAHN_WORKER` (`dispatch.rs:624-635`). `dispatch`
computes it from the MCP process's environment and puts it in the spec; the
supervisor spawns the worker with `env_clear` and exactly that list. The
supervisor does not re-filter, so the filter is in one place.

The supervisor itself inherits the MCP process's full environment, not the
worker allowlist. Its git commands, the push included, read the process
environment (`git.rs:67-68`, `git.rs:551-565`), so with only the allowlist
an ssh push would lose `SSH_AUTH_SOCK` and `GIT_SSH_COMMAND`. Billing
variables stay out of the worktree's git commands through
`without_billing_env`, as now. This differs from the task text, which
suggested the allowlist for the supervisor too; listed under open
questions.

Config is a snapshot taken at dispatch: the `WorkerConfig`, server URL,
machine label and resolved token go in the spec, and the supervisor never
reads client.toml. A config change affects the next dispatch from a
client that has reloaded it. Because jobs no longer die with the MCP
process, `/mcp` reconnect is enough to pick up a change; re-reading
client.toml on each `dispatch` is not proposed here.

The token is resolved in `dispatch` as now (`dispatch.rs:308`) and passed on
stdin, never in argv (visible in `ps`) or on disk.

#### Waiting and listing

`wait_job` polls `state.json` every 250 ms until `phase = done`, the
supervisor is found dead (it then recovers the job and returns the result),
or the timeout passes (still 1-600 s, `mcp.rs:229-238`). `job_status` with
an id reads that job's file and checks liveness. Ids are already unique
across processes (`dispatch.rs:2018-2031`).

Recommendation: `job_status` without an id lists every job on the machine
that is not `done`, plus jobs that reached `done` in the last 24 hours,
newest first. Alternative: list only jobs this MCP process dispatched,
which is what "in this session" means now (`mcp.rs:73-74`). The tool
descriptions in `mcp.rs` change to say "on this machine".

#### 8. Tests

The existing tests in `crates/autobahn-client/tests/dispatch.rs` run a real
server on a local port, a bare remote, and shell scripts as workers
(`tests/dispatch.rs:41-140`). They keep that shape. `Dispatcher` gains a
`supervisor_program` field, defaulting to the running binary; integration
tests set it to `env!("CARGO_BIN_EXE_autobahn-client")`, so every existing
test goes through a real supervisor process.

A gated worker script waits for a file the test creates
(`while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do sleep 0.1; done`), so the test
decides when the worker finishes.

New tests:

- The dispatching client exits: start `autobahn-client` as an MCP server
  over stdio, in its own process group, driven by an `rmcp` client (the
  crate already has rmcp's `client` feature). Dispatch the gated worker,
  then SIGKILL that client's whole process group. Create `go`. Start a
  second `autobahn-client` and call `wait_job` and `job_status`: the job is
  `succeeded` with an attempt id; `git ls-remote` shows the pushed commit;
  the task is in `review` with the worker's handoff; the server has the
  attempt. A second variant ends the first client by closing its stdin.
- Cancel from another client: two `Dispatcher` instances on one state
  directory (they share nothing in memory, and the supervisor is a separate
  process either way). The first dispatches a worker that starts
  `sleep 60 &`; the second cancels. The child pid is gone (`alive`,
  `tests/dispatch.rs:380-386`), `end` is `canceled`, and the task is
  released with a handoff.
- SIGKILL the supervisor: read its pid from `state.json`, `kill -9` it.
  `job_status` from a second `Dispatcher` reports `failed`, `end =
  supervisor_lost`, and an error naming the phase; the worker's child is
  gone; the task is `ready` with the recovery handoff; the worktree still
  exists.
- One job per task across clients: a second `Dispatcher` dispatching the
  same task while the gated job runs is refused, naming the first job, and
  nothing is claimed.
- `max_jobs = 1`: a second task dispatched to the same worker is refused
  before the claim, so the task has no lease; after the first job's worker
  exits, a dispatch succeeds.
- State-file compatibility: a committed `schema: 1` fixture with an extra
  field and an unknown `phase` parses; a `schema: 2` fixture is shown with
  a warning and not recovered.
- The group-kill rule as a unit test, with the start-time lookup injected:
  leader alive and matching, leader gone, leader alive with another start
  time.

Each new test is checked by breaking what it covers: dropping `setsid`
must fail the first test, removing the recovery step must fail the
SIGKILL test, and skipping the task lock must fail the per-task test.

#### Docs to change with the implementation

The paragraph at the top of this section, the "background task" paragraph
in Dispatch, the module comment at `dispatch.rs:11-14`, the `job_status`,
`wait_job` and `cancel_job` descriptions in `mcp.rs`, and the README's
"Headless workers" section, which should say that jobs run in a supervisor
process and survive the client.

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
that can claim a task on an opted-in customer can add training data under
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
  tasks. The two fields are kept for every customer, opted in or not,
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

The content is stored only while the customer is opted in
(`training-opt-in`, CLI only, so no agent can change it). For other
customers the attempt is stored without it, which still allows comparing
outcomes across models. Opting out stops new content being stored and
excludes the customer from exports. Content already stored stays in the
database; there is no delete command.

### Usage and metrics

When an attempt is recorded, the server reads usage from its trajectory
and stores it in columns of `attempts`. The trajectory is read as sent, so
usage is kept even when the customer is not opted in and the trajectory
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
whose trajectory was stored: those recorded while the customer was opted in,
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
left out only if its key was already in the list.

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

`training-export DIR` writes JSON Lines from opted-in customers, labelled
by each attempt's newest review:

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
| `recent_activity` | Event feed, filtered by customer or project. |

## Milestones

1. Schema, service layer, lease sweeper, MCP server, read-only JSON API, CLI
   for bootstrap (users, tokens, customers), `export`.
2. Web UI, read-only to start: board, project page, task detail, doc
   browser, activity feed, login. All writes go through MCP until a user who
   does not run agents needs to act from the UI.
3. Notifications (webhooks or Slack), task dependencies, embeddings for
   knowledge search if FTS turns out to be insufficient.
