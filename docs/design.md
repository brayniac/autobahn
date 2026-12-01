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

Status: designed in AB-48; not implemented. Choices the owner has made are
marked "Decided". What is still undecided is listed under Open questions at
the end of this section. Until this is implemented,
jobs live in the client process: if the client exits normally its workers
are killed, and if it is killed outright they are orphaned. Either way the
lease expires and the task returns to `ready`. Logs, and the worktrees of
failed jobs, stay on disk.

The numbered subsections cover, in order: the state file, a dead
supervisor, cancelling and signals, per-worker concurrency, one job per
task, upgrades, environment and config, and tests. The unnumbered
subsections cover what they share.

#### Current behaviour

File and line references are to `crates/autobahn-client/src` at commit
2317e42 unless another crate is named. The client and server code has not
changed since.

- A job is an `Entry` in `Dispatcher::jobs`, a `Mutex<BTreeMap>` in the MCP
  process (`dispatch.rs:184-209`). `dispatch` claims the task, spawns the
  worker, inserts the entry and starts `supervise` with `tokio::spawn`
  (`dispatch.rs:430-458`). `job`, `wait` and `cancel` read that map and fail
  with "no job ... in this session" for any other id; `jobs` returns every
  entry in the map (`dispatch.rs:1086-1128`). The MCP tools say so too:
  `job_status` without an id lists "every job in this session"
  (`mcp.rs:73-74`, `mcp.rs:210-227`).
- `wait` waits on a `watch` channel set when `supervise` returns
  (`dispatch.rs:430`, `dispatch.rs:457`, `dispatch.rs:1104-1115`); `cancel`
  sends on a `oneshot` and waits up to 60 s (`dispatch.rs:1117-1128`).
- The worker is spawned with `process_group(0)` and `kill_on_drop(true)`
  (`dispatch.rs:643-644`). When the MCP process exits normally the runtime
  drops the `Child`, which kills the worker's pid; the rest of its group is
  not signalled, because `kill_group` (`dispatch.rs:1723-1731`) runs only
  from the `supervise` loop. A SIGKILL to the MCP process leaves the whole
  group running. (Read from the code, not observed.)
- The worker's environment carries `AUTOBAHN_WORKER=<job id>`, set after the
  allowlist so the config cannot drop it (`dispatch.rs:196`,
  `dispatch.rs:632-635`).
- The worker's timeout is its `timeout_minutes`, default 60, clamped to 1
  minute to 24 hours (`dispatch.rs:442`), measured from the spawn with a
  monotonic timer (`dispatch.rs:726-728`).
- The lease is taken for `LEASE_MINUTES = 60` (`dispatch.rs:70`,
  `dispatch.rs:343-348`) and renewed with `log_progress` every
  `RENEW_EVERY` = 10 minutes (`dispatch.rs:71`, `dispatch.rs:751-755`); the
  renewal's response is discarded. The server extends a renewed lease to at
  least 30 minutes from now
  (`crates/autobahn-server/src/service/tasks.rs:378`), so a lease nobody
  renews expires within 60 minutes of the claim, or 30 minutes of the last
  renewal, whichever is later.
- `log_progress` by an actor that does not hold the lease updates nothing,
  records the note, and returns the task with its current
  `lease_expires_at` and `lease_holder` (`tasks.rs:371-394`). Its returned
  expiry alone therefore does not show that a renewal took effect.
- `lease_holder` is the holder's display name, `handle` for a human and
  `handle/agent` for an agent, joined from `lease_actor_id` without regard
  to expiry (`tasks.rs:11-19`;
  `crates/autobahn-server/migrations/0001_init.sql:118-122`). Handles are
  unique and agent names are unique per user (`0001_init.sql:5`,
  `0001_init.sql:17`), so a display name identifies one actor. `whoami`
  returns the calling `Actor`, whose `display` is the same string
  (`crates/autobahn-server/src/mcp.rs:344-355`,
  `crates/autobahn-server/src/model.rs:31-41`,
  `crates/autobahn-server/src/service/auth.rs:9-10`). The client does not
  call `whoami` today.
- `dispatch` refuses a task whose `get_task` result has any `lease_holder`
  (`dispatch.rs:330-333`), so an expired lease is refused too. `claim_task`
  accepts a claim by the actor that already holds the lease (`tasks.rs:334`),
  so two dispatches of one task to workers that share an actor both succeed
  only if both run `get_task` before either claims. The in-process check
  (`dispatch.rs:318-329`) closes that race within one MCP process.
- The server does not expose the holder's actor id: `lease_actor_id` is
  `#[serde(skip)]` (`model.rs:100-101`). `release_task` without `force`
  refuses anyone but the holder (`tasks.rs:424-433`); the holder can release
  an expired lease, since the check compares `lease_actor_id` only.
- The server runs a lease sweeper every 60 s
  (`crates/autobahn-server/src/main.rs:144-155`). `sweep_expired_leases`
  clears `lease_actor_id` and `lease_expires_at` of every expired lease and
  moves an `in_progress` task to `ready`, unassigned (`tasks.rs:521-566`).
  After a sweep, `release_task` by the former holder fails with "<task> has
  no lease to release" (`tasks.rs:424-433`), and `log_progress` returns the
  task with no holder.
- `claim_task` succeeds when the task has no lease, an expired one, or one
  held by the caller, and the task is not `done` or `canceled`; it moves
  `backlog` and `ready` to `in_progress` (`tasks.rs:330-342`). It records a
  `task_claimed` event unless it renewed the caller's live lease
  (`tasks.rs:349-364`).
- `write_handoff` is allowed for the holder of a live lease, and otherwise
  for the actor that made the task's most recent claim when nobody holds a
  live lease (`last_claimant_without_successor`,
  `crates/autobahn-server/src/service/handoffs.rs:216-233`, used at
  `handoffs.rs:248-262`).
- Recording an attempt requires that the uploading actor once claimed the
  task, and that a `handoff_id`, if given, is that actor's handoff on the
  task. The idempotency key is looked up per actor
  (`crates/autobahn-server/src/service/training.rs:280-328`).
- Nothing caps the number of jobs, per worker or in total. `dispatch` has no
  semaphore or counter; the only refusal for a running job is the per-task
  check above.
- The worker's environment is the client's environment captured at startup
  (`main.rs:76-82`), filtered by `worker_env` (`dispatch.rs:290-297`) and set
  with `env_clear` (`dispatch.rs:624-635`). The filter keeps `BASE_ENV`
  (`dispatch.rs:40-55`) plus the names the worker's `env` lists, which for
  an API-billed worker can include an API key. The worker's token is
  resolved at dispatch time from the worker's `token` or from `token_env` in
  the client's environment (`dispatch.rs:308`, `config.rs:285-297`).
  client.toml is read once, at startup (`main.rs:63-66`).
- `WorkerConfig` is `#[serde(deny_unknown_fields)]` (`config.rs:101`), as is
  the top-level config (`config.rs:75`): a client refuses a client.toml with
  a field it does not know.
- The state directory is `--state-dir`, else `$AUTOBAHN_STATE_DIR`, else
  `~/.local/state/autobahn` (`main.rs:32-34`, `main.rs:70-74`). Two clients
  on one machine can use different ones.
- The client's own git commands, including the push in `finish`, inherit the
  client process's full environment (`git.rs:67-68`, `git.rs:551-565`),
  minus billing variables where `without_billing_env` is set
  (`dispatch.rs:1278-1283`, `dispatch.rs:1365`). An ssh push therefore uses
  the client's `SSH_AUTH_SOCK`, which is not in the worker allowlist. Each
  git command has a 300 s timeout (`git.rs:18`), so the push in `finish` can
  take up to 300 s. The push is not forced (`git.rs:362-386`), and passes
  `--set-upstream` when the target's `set_upstream` is true
  (`git.rs:374-376`), which `push_target` sets when the branch had no
  upstream (`git.rs:223-235`).
- After the worker's loop ends, `supervise` reads the handoff file, removes
  it, and computes the handoff body and `handoff_is_workers`, all in memory
  (`dispatch.rs:763-822`), before calling `finish` (`dispatch.rs:849-860`).
- `finish` commits, pushes, releases the task to `review` if the worker
  succeeded and `ready` otherwise, then takes the newest handoff from
  `list_handoffs` as its own only if its body and commit match
  (`dispatch.rs:1267-1357`, the match at `dispatch.rs:1344-1355`).
- If the push or release in `finish` fails, the task is still released to
  `ready` with a handoff that starts "The worker's output could not be
  pushed" and names the kept worktree (`dispatch.rs:879-911`).
- A worker program that cannot be executed makes `dispatch` fail at once:
  `spawn` returns the error, which gets the context "starting worker
  <name> (<program>)" (`dispatch.rs:645-647`), and the cleanup at
  `dispatch.rs:668-690` removes the worktree, branch and branch config
  before `dispatch` releases the task (`dispatch.rs:378-390`).
  `a_failed_spawn_leaves_the_repository_as_it_was` and
  `a_failed_spawn_keeps_the_users_branch_of_the_same_name`
  (`tests/dispatch.rs:880-923`) check this.
- The prompt is kept in memory, not read back from `prompt.txt`, because the
  worker can write to the job directory (`dispatch.rs:188-190`). The worker
  is told the job directory in `AUTOBAHN_JOB_DIR` (`dispatch.rs:631`).
- Job ids are `<unix seconds hex>-<pid>-<counter>` (`dispatch.rs:2018-2031`),
  unique across processes on one machine.
- The client a worker starts reads `AUTOBAHN_WORKER` (`main.rs:102-106`).
  `refuse_in_worker` (`mcp.rs:138-147`) refuses `checkpoint`, `dispatch`
  and `pickup` in such a process (`mcp.rs:169`, `mcp.rs:203`,
  `mcp.rs:254`), but not `job_status`, `wait_job` or `cancel_job`
  (`mcp.rs:210-245`). Every client process, a worker's included, runs
  `resume_pending_attempts` at startup (`main.rs:83-94`).
- The attempt's idempotency key is `<id>-<nanoseconds>`, taken when the
  attempt is built (`dispatch.rs:945-951`). The payload is written to
  `attempt.pending.json` in the job directory by `upload_attempt` before its
  first try, and removed once the server has it. If the file already exists
  it is not rewritten, but the request still sends the `attempt` argument,
  not the file's contents (`dispatch.rs:1193-1210`). At startup the client
  uploads every `attempt.pending.json` under `jobs/`, resolving the worker's
  token from its own config (`main.rs:83-94`, `dispatch.rs:1021-1084`).
- Branch upstreams that dispatch writes for its job branches are judged
  against `JOB_BRANCHES`, a process-global map (`shared_state.rs:259-264`).
  An entry that matches it is silent; an entry that matches only another
  process's record file is listed in the job's warnings by
  `record_only_since` (`shared_state.rs:509-517`, `shared_state.rs:665-692`,
  `shared_state.rs:796`, `dispatch.rs:835-838`).

Behaviour of the platform and of Rust's standard library that the design
relies on:

- A process that is not the parent cannot read another process's exit
  status. On macOS, `EVFILT_PROC` with `NOTE_EXIT | NOTE_EXITSTATUS`
  registered by a non-parent reports the exit with `data = 0` for a process
  that exited 3, and registering it for a pid that no longer exists fails
  with `ESRCH` (measured on Darwin 27.2 with Python's `select.kqueue`).
  `ps -E` (`KERN_PROCARGS2`) shows a same-user process's environment
  without privilege (same run). `proc_pidinfo(PROC_PIDTBSDINFO)` called by
  a non-parent returns a same-user process's start time
  (`pbi_start_tvsec`, `pbi_start_tvusec`), and the value is the same
  before and after the process calls `exec` (measured on the same machine
  with Python's `ctypes`: a subshell that ran `exec /bin/sleep 3` kept
  start time `1796159144.634757` while its name changed from `bash` to
  `sleep`). On Linux, `pidfd_open` (5.3 and later) gives a descriptor that
  becomes readable when the process exits; `waitid` on it works only for
  children. Field 22 of `/proc/<pid>/stat` is the start time in clock
  ticks since boot and is set at `fork`. The Linux behaviour is from the
  man pages and was not run here.
- `std::process::Command::spawn` on Unix returns only after the child has
  called `exec` or failed to: the parent reads a close-on-exec pipe until
  it closes. If `exec` fails, the child writes `errno` to that pipe before
  exiting, and `spawn` returns it as the error. A `pre_exec` closure that
  blocks therefore blocks `spawn`.
- The Rust runtime sets SIGPIPE to `SIG_IGN` before `main`. A signal
  disposition of `SIG_IGN` survives `exec`. `Command::spawn` and
  `std::os::unix::process::CommandExt::exec` reset SIGPIPE to `SIG_DFL`
  and clear the signal mask in the child before calling `execvp`; a raw
  `libc::execvp` from a Rust program does neither, so the new program
  starts with SIGPIPE ignored. `CommandExt::exec` returns only on failure,
  with the `io::Error`.
- The two items above are from the standard library's source, not this
  repository.

#### Overview

`dispatch` keeps everything from the policy check to the last check that
can refuse before the worktree exists (`dispatch.rs:307-592`: policy, token,
lease check, claim, the `git fetch` of the handoff's branch at
`dispatch.rs:492`, base and branch selection, prompt, handoff-path check,
hook isolation, command and prompt-size checks), plus a `whoami` call with
the worker's token. The fetch only updates a remote-tracking ref; nothing
else in the repository changes before the supervisor runs. `dispatch` then
starts a supervisor process, `autobahn-client run-job <job-id> --state-dir
<dir>`, in a new session (`setsid` in `pre_exec`), and waits until the
supervisor reports the job queued, the worker started, or the start failed.

The supervisor runs everything from `dispatch.rs:594` on: waiting for a
worker slot when the worker has `max_jobs` (subsection 4), `git worktree
add`, the branch config, the push target, the base commit and the
shared-state snapshot, the worker spawn, the cleanup on a failed start
(`dispatch.rs:668-690`), and all of `supervise` (`dispatch.rs:694-1011`).

The split at the worktree is forced in part: only the parent can read the
worker's exit status (Current behaviour), so the process that spawns the
worker has to be the supervisor. Keeping the refusals in `dispatch` keeps
their errors synchronous and keeps the rule that the checks that refuse a
dispatch run before the worktree exists (`dispatch.rs:557-559`). A
dispatch that is queued returns at once; a start failure after the queue is
reported by `wait_job` and `job_status`, not by `dispatch`.

`setsid` puts the supervisor in its own session and process group. A
signal to the MCP server's process group (an agent ending its stdio
servers) or a terminal hangup does not reach it. The MCP process keeps the
supervisor's `Child` in a task that only awaits it, so no zombie is left
while the MCP process lives; if the MCP process exits, the supervisor is
reparented to init or launchd. `kill_on_drop` is off for the supervisor.

The supervisor's stdin is a pipe that carries the secrets (subsection 1)
and is then closed. Its stdout and stderr go to `supervisor.log` in its
control directory; they must not be the MCP process's stdout, which
carries the MCP protocol.

`main.rs` gains two hidden subcommands, `run-job` and `exec-worker`
(subsection 1, "The start gate"). Today `--agent` and `--token` are
required (`main.rs:20-44`); they become required only for the MCP server
mode, since a supervisor uses the worker's token.

A supervisor that dies is replaced by a recovery process, `run-job <id>
--recover`, which lets a live worker finish, then finishes the job
(subsection 2).

#### Files

Decided: the files the supervisor or clients trust live outside the job
directory, in a control directory the worker is never told.

Per job, in `<state_dir>/supervisors/<id>/` (the control directory):

| File | Written by | Purpose |
|---|---|---|
| `supervisor.lock` | created by `dispatch` | `flock` held by whoever owns the job: `dispatch`, then the supervisor, or a recovery process |
| `state.json` | the holder of `supervisor.lock` | the job's phase and result |
| `spec.json` | `dispatch` | the job spec without secrets (subsection 1) |
| `cancel` | any client but a worker's | a cancel request |
| `attempt.pending.json` | the holder of `supervisor.lock` | the attempt until the server has it |
| `supervisor.log` | the supervisor and recovery processes | their tracing output |

Per job, in `<state_dir>/jobs/<id>/` (the job directory, which the worker is
told in `AUTOBAHN_JOB_DIR`): `worktree/`, `worker.log`, `prompt.txt`,
`trajectory/`, `hooks/`, as now. `attempt.pending.json` moves out of it for
new jobs.

The worker gets the job directory, the worktree and the handoff path, and no
path under `supervisors/`. Writing where it was told to write cannot change
a control file. A worker running as the same user can still find the
control directory from the layout documented here, and read, rewrite or
delete any file in it, including `state.json` and `spec.json`.

Per state directory, in `<state_dir>/locks/`:

- `task-<hex of the upper-cased task reference>.lock`, held for the life of
  a job on that task (subsection 5);
- `worker-<hex of the worker name>-<n>.lock`, `n` in `0..max_jobs`, held
  by a supervisor from when its job leaves the queue until its worker's
  group is dead (subsection 4);
- `queue-<hex of the worker name>.seq`, the next queue ticket for that
  worker, read and incremented under a `flock` on the file (subsection 4).

Names are hex-encoded as `shared_state` does for branch records, because
task references and worker names are arbitrary strings. Task references are
upper-cased because dispatch compares them case-insensitively
(`dispatch.rs:326`).

Decided: the locks and the queue cover one state directory, not the
machine, because `AUTOBAHN_STATE_DIR` is configurable (`main.rs:32-34`). A
client can only recover jobs in its own state directory, and an orphaned
worker's slot is kept by the `slot` field in its job's `state.json`
(subsection 4), which only clients of that state directory read, so a slot
lock in a shared location could be taken while a worker no client using
that lock can see still runs. Tests
use temporary state directories and would otherwise share slots with the
person's real jobs. With the default state directory the locks are per
user per machine.

All locks are `flock(2)` locks, not `fcntl`/`lockf` locks. A `flock` lock
belongs to the open file description: it is shared by a `dup`'d or inherited
descriptor and released when the last descriptor closes, including when the
holder is killed with SIGKILL. An `fcntl` lock is released when the process
closes any descriptor for the file. The state directory is assumed to be on
a local filesystem.

A control directory is created as `supervisors/.<id>.tmp/`, its lock taken
and its first `state.json` written, then renamed to `supervisors/<id>/`; a
removed one is renamed to `supervisors/.<id>.rm/` first. Readers skip names
that start with a dot, so no reader sees a control directory without a
`state.json`, or takes its lock before `dispatch` does.

#### The lease and the worker's actor

`dispatch` calls `whoami` with the worker's token and records the returned
`actor.display` as `worker_actor` in `spec.json` and `state.json`. It is
the name `lease_holder` shows while the worker's actor holds the lease
(Current behaviour). `dispatch` also records the id of the handoff the
claim returned, or null if the task had none, as `start_handoff`.

Every process that owns the job (`dispatch`, the supervisor, a recovery
process) keeps `lease_expires_at` and `lease_lost` in `state.json` by these
rules:

1. `lease_expires_at` is recorded only from a `claim_task` or
   `log_progress` response whose `task.lease_holder` equals
   `worker_actor`. A response with any other holder, or none, sets
   `lease_lost`.
2. Before each renewal, if `lease_expires_at` is null or less than 5
   minutes after the process's clock, set `lease_lost` and do not renew. It
   is null only when the owner died before recording a claim, and a claim
   that succeeded but was not recorded cannot be told apart from another
   session of the same actor holding the lease.
3. A renewal happens every `RENEW_EVERY` and immediately before each push
   to the task branch and each `release_task`. The push or release happens
   only after a renewal whose response passed rule 1. A renewal that gets
   no response (a network error, a timeout, or an error status) changes
   nothing in `state.json` and is retried every 30 s, with the push or
   release waiting, until a response arrives or rule 2 sets `lease_lost`.
   The recorded expiry is at least 20 minutes ahead when a live owner
   checks it (below), so a server outage of up to about 15 minutes delays
   the push and release without losing them. The SIGTERM path (subsection
   3) makes one try and, on no response, releases nothing.
4. `lease_lost` is never cleared.

Re-claiming, in a recovery process only. Decided: before a recovery process
sets `lease_lost` by rule 1 or rule 2, and unless `released` is set, it
calls `get_task` and re-claims the task when all of these hold:

- `get_task` shows no `lease_holder`;
- the task's state is `ready` or `in_progress`;
- the newest handoff (`list_handoffs` with `limit = 1`) has the id
  `start_handoff`, or the task has no handoff and `start_handoff` is null.

It then calls `claim_task` with `LEASE_MINUTES` and checks the response by
rule 1. If the holder is `worker_actor`, it records the new expiry, does
not set `lease_lost`, and goes on as an owner with a live lease: it pushes
to the task branch and releases with a handoff. The claim records a new
`task_claimed` event (`tasks.rs:349-364`). If any condition fails, the
claim is refused, or its response fails rule 1, recovery sets `lease_lost`.

This is what lets a recovery that starts after the lease expired finish
the job. The server's sweeper clears an expired lease within 60 s and
moves an `in_progress` task to `ready` (`main.rs:144-155`,
`tasks.rs:521-566`); without the re-claim, the former holder's
`release_task` fails with "has no lease to release" (`tasks.rs:424-433`)
and its renewal returns no holder. The conditions are what show nobody
has acted on the task since: no holder, no move to `review`, `blocked`,
`backlog`, `done` or `canceled`, and no newer handoff.

While `lease_lost` is set, no path pushes to the task branch or calls
`release_task`: not the supervisor's `finish`, not recovery, not the
SIGTERM path, not cancel, and not a job leaving the queue. Decided, on
every such path:

- the work is committed and pushed to `<remote_branch>-<job id>`
  (subsection 3, "The side branch"), and `side_branch` is recorded;
- if `get_task` shows no `lease_holder`, the process writes a handoff with
  `write_handoff` whose body names the side branch and the job, with
  `code` set to the side branch's commit. The server accepts it from the
  last claimant when nobody holds a live lease (`handoffs.rs:216-233`). If
  `get_task` shows a holder, no handoff is written: another actor's live
  lease makes the server refuse it, and the worker's own actor holding it
  means another session of that actor has the task, whose newest handoff
  this one would replace (open question 2). A refused `write_handoff`
  adds a warning;
- the worktree is kept;
- the attempt is uploaded with `outcome = failed`, an error naming the
  lease loss and the side branch, and `code` set to the side branch's
  commit (`repo`, `branch = <remote_branch>-<job id>`, `commit`), or null
  if the side push failed. The upload is allowed because the worker's
  actor claimed the task at dispatch (`training.rs:300-313`);
- nothing is released; the lease is left to whoever holds it, or to the
  sweeper.

Decided: a live supervisor that sets `lease_lost` lets its worker run to
completion or timeout. It stops renewing, adds a warning, and when the
worker's group is dead takes the path above: side branch, attempt
uploaded, nothing pushed to the task branch, nothing released. A live
supervisor does not re-claim (open question 1).

Why both rules: rule 1 catches another actor holding the lease, which is
what `log_progress`'s returned expiry cannot show (`tasks.rs:378-383`). It
does not catch the worker's own actor re-claiming the task, since the
holder name is then the same. Rule 2 catches that re-claim when it follows
an expiry: a live owner renews every 10 minutes to at least 30 minutes
ahead, so its recorded expiry is at least 20 minutes ahead when it next
checks, and is less than 5 minutes ahead only if renewals stopped (the
owner was dead, the lease was already lost, or the server was unreachable
for about 25 minutes). The re-claim check then finds the other session's
holder and sets `lease_lost`. Decided: the 5-minute margin, which also
covers clock skew between client and server of up to 5 minutes; a client
clock more than about 15 minutes ahead of the server sets `lease_lost`
spuriously, which sends the work to the side branch but loses none.

Not caught: the worker's own actor claiming the task while the lease is
live. The server accepts it as a renewal (`tasks.rs:334`), and nothing the
client can read distinguishes the two holders. `dispatch` never does this,
because it refuses any holder (`dispatch.rs:330-333`); a person or agent
calling `claim_task` with the worker's own token can. Also not caught:
someone who claims the task after the sweep and releases it to `ready`
without a handoff; the re-claim conditions then hold again and recovery
re-claims.

`released` is the other guard: once a path has released the task and
recorded `released = true`, no path pushes to the task branch, re-claims or
releases again.

#### 1. The state file

`state.json` is one JSON object:

```json
{
  "schema": 1,
  "client_version": "0.1.7",
  "phase": "running",
  "end": null,
  "prior_state": "ready",
  "worker_actor": "alice/claude-code",
  "start_handoff": "h_01J...",
  "queue_ticket": null,
  "slot": 0,
  "lease_expires_at": 1764593600000,
  "lease_lost": false,
  "released": false,
  "recovering_from": null,
  "kill_reason": null,
  "owner": { "kind": "supervisor", "pid": 81234, "start": { "macos": "1764590000.004211" } },
  "worker": { "pid": 81240, "spawned_at_ms": 1764590001100, "start": { "macos": "1764590001.123456" }, "exec_ok": true },
  "push_target": { "remote": "origin", "url": "...", "remote_branch": "task/web-12" },
  "finish_input": null,
  "side_branch": null,
  "updated_at_ms": 1764590001200,
  "job": { "id": "...", "task": "WEB-12", "state": "running", "...": "the Job fields" }
}
```

`job` is the existing `Job` (`dispatch.rs:127-168`), so `wait_job` and
`job_status` return what they return now: `base`, `base_commit`, `branch`,
`warnings`, `worktree`, `cleaned_up`, `exit_code`, `error`, `code`,
`handoff` and `attempt`. `Job` gains three optional fields copied from the
top level: `phase`, `end` and `queue` (subsection 4).

`phase` is one of:

- `dispatching`: written by `dispatch` before it claims the task.
- `queued`: the supervisor is waiting for a worker slot (subsection 4).
- `starting`: the supervisor is making the worktree and spawning the
  worker. No worker program runs in this phase (see "The start gate").
- `running`: the worker may be running. Written after the spawn, with the
  worker's pid, start time and spawn time and `worker.exec_ok = false`,
  before the gate is opened. `worker.exec_ok` becomes true once the
  supervisor knows the worker program was executed ("The start gate").
- `finishing`: the worker's group is dead and `finish_input` holds what
  `finish` needs; the supervisor is committing, pushing and releasing the
  task (`finish`, `dispatch.rs:1267-1357`).
- `stopping`: the supervisor or a recovery process got SIGTERM, SIGINT or
  SIGHUP (subsection 3).
- `uploading`: the task is released (or `lease_lost` is set), the job's
  result (`exit_code`, `error`, `code`, `handoff`, `cleaned_up`) is in
  `job`, and `attempt.pending.json` is written; the attempt is being
  uploaded (`dispatch.rs:978-988`).
- `recovering`: a recovery process owns the job (subsection 2);
  `recovering_from` is the phase the dead owner left.
- `done`: terminal. `job.state` is `succeeded` or `failed`.

`job.state` is `running` in every phase but `done`, as it is today from
dispatch until the upload ends.

Decided: `JobState` stays `running`, `succeeded`, `failed`
(`dispatch.rs:116-125`), and the reason a job ended is in `end`, so callers
that match on `state` see no change. `end` is null until `done`, then one of
`succeeded`, `failed` (worker exit status or a finish error), `timed_out`,
`canceled`, `start_failed`, or `supervisor_lost` (subsection 2).
`job.error` keeps the text it has today, for example "canceled"
(`dispatch.rs:747-749`).

Other fields:

- `prior_state`: the task's state before the claim, for releasing a job that
  never started a worker (`dispatch.rs:334-337`, `dispatch.rs:378-390`).
- `worker_actor`, `start_handoff`, `lease_expires_at`, `lease_lost`,
  `released`: see "The lease and the worker's actor". `released` is set
  in the same write that records `finish`'s result, immediately after
  `release_task` returns, and by every other path that releases the task.
- `slot`: the index `n` of the `worker-<hex>-<n>.lock` the job holds, from
  the write that leaves the queue until the write that records the worker's
  group dead; null otherwise and for workers without `max_jobs`.
- `worker.spawned_at_ms`: wall-clock time of the spawn, from which recovery
  computes the timeout's deadline.
- `worker.start`: the start time of the process the supervisor spawned (the
  gate, which becomes the worker at `exec`; the start time does not change
  at `exec`, Current behaviour). Read by the supervisor from its own
  unreaped child, so the pid cannot have been reused. Decided: the worker
  is identified by its pid plus this start time, in recovery's watch, in
  the group kill (subsection 3) and in `job_status`. One format per OS: on
  macOS `{"macos": "<sec>.<usec>"}`, wall-clock seconds since the epoch
  from `proc_pidinfo(PROC_PIDTBSDINFO)` (`pbi_start_tvsec`,
  `pbi_start_tvusec`, six digits); on Linux `{"linux": {"ticks": N,
  "boot_id": "..."}}`, field 22 of `/proc/<pid>/stat` (clock ticks since
  boot) and `/proc/sys/kernel/random/boot_id`. A recorded and a read start
  time are equal only if every part is equal; formats of different OSes
  are never equal.
- `owner`: the process that owns the job now, written by each owner when it
  takes over: `kind` is `dispatch`, `supervisor` or `recovery`, with its
  pid and start time in the format above. A recovery process reads the dead
  owner's entry before replacing it (subsection 2). The supervisor and
  recovery processes are `setsid` leaders, so their pid is also their
  process group id; `dispatch` runs in the MCP process, whose group is the
  agent's.
- `kill_reason`: null, `canceled` or `timed_out`. Written by the
  supervisor or a recovery process before it kills the worker's group for
  a cancel or the timeout, so the reason survives the owner dying after the
  kill (subsection 2).
- `finish_input`: written in the write that enters `finishing`, and null
  before. It holds the handoff body as `supervise` computed it
  (`dispatch.rs:817-823`), `exit_code`, `error`, `handoff_is_workers`
  (`dispatch.rs:809-810`), `duration_ms`, and `ended_at_ms`.
- `side_branch`: `{ "remote_branch": "...", "commit": "...", "pushed":
  true }` once a push to the side branch (subsection 3) has been tried.

Writing: the writer serializes the whole object, writes it to
`state.json.<pid>.tmp` in the control directory, `fsync`s the file, and
renames it over `state.json`; on the write to `done` it also `fsync`s the
directory. This is the pattern `write_pending` uses (`dispatch.rs:1250-1263`)
plus the `fsync`s. Stale `state.json.*.tmp` files are removed by the same
rule as `clean_stale_tmp` (`dispatch.rs:1152-1176`). The file is rewritten
on each phase change, after each lease renewal, and when a warning is added.
Only the process holding `supervisor.lock` writes it.

Reading: read the whole file and parse. A rename is atomic, so a reader sees
the old file or the new one. A file that does not parse is reported as
"state unreadable" with the parse error; it is not repaired.

The order in which the supervisor ends the worker's loop changes from
today's: it reads the handoff file and computes the body and
`handoff_is_workers` (`dispatch.rs:763-822`), writes `finishing` with
`finish_input` and `slot = null`, closes the slot lock, and only then
removes the handoff path and calls `finish`. A supervisor that dies before
that write leaves the handoff file in the worktree for recovery.

What `dispatch` does, in order:

1. Policy and token, as now (`dispatch.rs:307-308`). Call `whoami` with the
   token and keep `actor.display` as `worker_actor`. On Linux, call
   `pidfd_open` on its own pid; if it fails with `ENOSYS`, refuse with
   "dispatch needs Linux 5.3 or later". Decided: older kernels are not
   supported, so no job is started where recovery could not watch its
   worker.
2. Take `task-<hex>.lock` with `LOCK_NB`, or refuse with "<task> already
   has a job on this machine (job <id>, phase <phase>)", naming the job
   from a scan of the control directories (subsection 5), or "<task>
   already has a dispatch in progress on this machine" when the scan finds
   none, which is a `dispatch` between this step and step 5. Nothing has
   been created yet, so a refusal leaves nothing behind.
3. With the task lock held, scan the control directories for jobs on the
   same task that are not `done`. For each whose `supervisor.lock` is free,
   start its recovery (subsection 2), passing the task lock to the recovery
   process, and refuse with "job <id> on <task> is being recovered;
   dispatch again when it is done". For each whose lock is held, refuse
   naming it.
4. `get_task`; refuse on a lease holder (`dispatch.rs:330-333`).
5. Create `supervisors/.<id>.tmp/`, lock `supervisor.lock`, write
   `state.json` with phase `dispatching`, the task, worker, `worker_actor`,
   `prior_state`, repository root and worktree path, and no token, prompt
   or lease; rename the directory into place. Create `jobs/<id>/`.
6. Claim the task and record `lease_expires_at` by rule 1 of "The lease and
   the worker's actor". A claim whose holder is not `worker_actor` is
   refused without a release.
7. The remaining checks and preparation (`dispatch.rs:471-592`); record the
   branch, base and push target in `state.json`. Write `spec.json`.
8. Spawn the supervisor (subsection 5 says how the locks pass to it) and
   wait for `queued`, `running` with `worker.exec_ok`, or `done`.

If a check in steps 6 or 7 refuses, `dispatch` releases the task into
`prior_state` if it claimed it, as now (`dispatch.rs:378-390`), removes both
job directories, then closes its lock descriptors. If `dispatch` dies after
step 5, the control directory has a `state.json` with the task, worker and
prior state, and the next client to look recovers it (subsection 2).

Decided: `dispatch` waits up to 360 s for `queued`, `running` with
`worker.exec_ok`, or `done`: the 300 s git timeout of `git worktree add`
(`git.rs:18`) plus a margin. It polls every 100 ms. If the supervisor's
lock is released first, the supervisor died; `dispatch` acts as a finder
(subsection 2) and returns an error naming the job and saying recovery has
started. It returns the `Job` from `state.json` on `queued` or `running`,
and the error on `done` with `end = start_failed`, so a worker program
that cannot be executed is still a synchronous `dispatch` error with the
text "starting worker <name> (<program>): <errno text>", as today
(`dispatch.rs:645-647`). When the 360 s pass, it creates
`cancel` and returns an error naming the job id and `supervisor.log`; the
supervisor handles the cancel in whatever phase it is in (subsection 3),
and if it is dead the next reader recovers the job. `dispatch` does not
release the task itself, since the supervisor may still own it.

The spec: `spec.json` in the control directory holds `spec_version`, the
job id, task, worker name, `worker_actor`, the `WorkerConfig` as loaded at
dispatch with its `token` field cleared, the timeout in milliseconds, server
URL, machine, the rendered prompt, its sources and the template name and
version, the rendered command, the repository root, base, branch names and
push target, `start_handoff`, the warnings so far, the task's prior state,
and the upload retry delays (`dispatch.rs:206-207`, which tests set
short). The supervisor's stdin carries what must not be on disk: the token
and the worker's environment (already filtered by `worker_env`, with
`isolation.env()`, `AUTOBAHN_HANDOFF_PATH`, `AUTOBAHN_JOB_DIR` and
`AUTOBAHN_WORKER` added), since the environment can hold an API key. It
also carries which lock descriptors are present (subsection 5) and the
test hooks (subsection 8), which are therefore not in a file a worker
could rewrite.

The prompt on disk: today the prompt exists only in the MCP process's
memory (`dispatch.rs:188-190`). In this design it is also in `spec.json`,
which is weaker: a same-user worker that goes looking can rewrite
`spec.json`. The supervisor reads `spec.json` once, at startup, before any
worker exists, and keeps the prompt in memory, so the attempt a live
supervisor uploads has the prompt as dispatched. Only recovery reads
`spec.json` after a worker has run, so only a recovered attempt could carry
a rewritten prompt. `prompt.txt` is never read back.

The start gate: the supervisor does not exec the worker directly. It spawns
`autobahn-client exec-worker -- <program> <args>` from its own binary, with
the worker's environment, working directory, stdio, `process_group(0)` and
`kill_on_drop` exactly as the worker gets them now (`dispatch.rs:624-645`),
and two pipes:

- the gate pipe: its read end is descriptor 3 in `exec-worker`; its write
  end stays in the supervisor;
- the status pipe: its write end is descriptor 4 in `exec-worker`, which
  sets `FD_CLOEXEC` on it first thing; its read end stays in the
  supervisor.

The supervisor creates both pipes close-on-exec, places descriptors 3 and
4 with the move-then-`dup2` rule (subsection 5), and closes its own copies
of descriptor 3's read end and descriptor 4's write end once `spawn`
returns. `spawn` returns once `exec-worker` itself is running.

`exec-worker` reads one byte from descriptor 3:

- On end of file it exits with status 125 without running the program.
  Only the supervisor holds the write end, so this happens when the
  supervisor dies before writing the byte.
- On the byte it closes descriptor 3 and calls
  `std::os::unix::process::CommandExt::exec` on a `Command` for the
  program and arguments, with nothing else set: the environment, working
  directory, stdio and process group are already the worker's. On success
  the process image is the worker's, with the same pid, process group,
  environment and start time, and descriptor 4 closes at `exec`. If `exec`
  returns an error, `exec-worker` writes its `errno` to descriptor 4 as
  four bytes in native byte order and exits with status 127.

`exec-worker` uses `CommandExt::exec` and not `libc::execvp` because the
Rust runtime leaves SIGPIPE as `SIG_IGN` and a raw `execvp` would pass that
to the worker; `CommandExt::exec` resets SIGPIPE to `SIG_DFL` and clears
the signal mask first (Current behaviour), as `spawn` does for today's
worker. `exec-worker` starts no tokio runtime and no other thread: `main`
becomes a plain function that handles `exec-worker` before it builds the
runtime that `#[tokio::main]` builds today (`main.rs:46`) for the other
modes. It does not initialise tracing or parse the MCP server's options.

The supervisor's order:

1. Spawn `exec-worker`; read the child's pid and start time.
2. Write `running` with the pid, start time, spawn time, `slot`, and
   `worker.exec_ok = false`.
3. After that write has been renamed into place, write the byte to the gate
   pipe and close the write end.
4. Read the status pipe until end of file. Zero bytes means the worker
   program is running: write `worker.exec_ok = true`, and continue with
   the watch. Four bytes are an `exec` error: reap the child, run the
   failed-start cleanup (`dispatch.rs:668-690`), release the task into
   `prior_state` as a failed start does today (`dispatch.rs:378-390`), and
   write `done` with `end = start_failed` and `error = "starting worker
   <name> (<program>): <errno text>"`. No attempt is uploaded, as for a
   failed spawn today.

The status pipe cannot be read before `running` is written, because the
worker program is executed only after the byte, and the byte is written
only after `running` (step 3). `dispatch` therefore waits for `running`
with `worker.exec_ok`, not for `running` alone.

So in `starting` no worker program runs, and in `running` the recorded pid
is the gate or the worker it became. A supervisor that dies after step 2
and before step 3 leaves a gate that reads end of file and exits 125
without running the program. Recovery from `running` cannot tell this from
a worker that exited at once: it finds the pid gone, finds no handoff file,
and finishes the job as a worker that exited without one (subsection 2),
so the task goes to `ready`. A supervisor that dies after step 3 and before
step 4 leaves the same state; the program either runs, and recovery
watches it, or `exec` failed, and the gate has exited 127. The gate
process carries `AUTOBAHN_WORKER=<id>` in its environment from the start.
A pre-exec blocking read in the worker's own `pre_exec` was ruled out
because it would block `spawn` (Current behaviour).

#### 2. A dead supervisor

Liveness is the `flock` on `supervisor.lock`, not the pid. A reader tries
`flock(LOCK_EX | LOCK_NB)`:

- it fails with `EWOULDBLOCK`: the job's owner (`dispatch`, the supervisor,
  or a recovery process) is alive;
- it succeeds and `phase` is `done`: the job is over; unlock;
- it succeeds and `phase` is not `done`: the owner died. The reader (the
  finder) keeps the lock and starts recovery.

Decided: recovery finishes the job. It commits what the worker left, pushes,
releases the task with a handoff and uploads the attempt, subject to the
lease rules, including the re-claim ("The lease and the worker's actor").

Decided: a live worker is not killed when its supervisor dies. Recovery
watches it until it exits or its timeout passes, then finishes the job.

The finder does no killing and no waiting. It:

1. keeps the dead job's `supervisor.lock`;
2. takes `task-<hex>.lock` with `LOCK_NB` if it can, unless it holds it
   already (a `dispatch` at step 3);
3. writes `state.json` with `phase = recovering` and `recovering_from =
   <old phase>`, leaving `owner` as the dead owner wrote it;
4. starts `autobahn-client run-job <id> --recover` the way `dispatch`
   starts a supervisor: `setsid`, the locks it holds passed as subsection 5
   describes, and a token for the worker on stdin. An MCP finder resolves
   the token from its own config, as `resume_pending_attempts` does
   (`dispatch.rs:1053-1068`). A queued supervisor passes its own token,
   which belongs to the same worker name (subsection 4);
5. closes its descriptors and returns the `recovering` state.

A finder passes no slot lock. Decided: an orphaned worker's slot is kept
by the `slot` field in its job's `state.json`, which the slot check
(subsection 4) reads, and recovery clears it when the worker's group is
gone.

Decided: a client whose own environment has `AUTOBAHN_WORKER` set (a
worker's client, Current behaviour) is never a finder. Its `job_status`
and `wait_job` read the state files and report a dead owner as they find
it, but start no recovery; its `cancel_job` is refused by
`refuse_in_worker` with the existing message; and it skips the startup
scan, including `resume_pending_attempts`. Otherwise every worker that
starts the client would recover and cancel other jobs with the token its
client.toml gives, from inside another job's process group.

`wait_job` keeps polling. A recovery process that dies is found and
recovered again in the same way, from `recovering_from`.

The recovery process inherits the finder's environment, so its push uses
the finder's `SSH_AUTH_SOCK` and git environment. Its startup:

1. Kill the dead owner's leftover processes. If `owner.kind` is
   `supervisor` or `recovery`, the dead owner was a `setsid` leader whose
   group can still hold its git commands (`git worktree add`, `git push`,
   `git commit`). If a live process has the pid `owner.pid` and its start
   time differs from `owner.start`, the pid was reused and the group is
   left alone. Otherwise every process whose process group is `owner.pid`
   gets SIGKILL, enumerated as in subsection 3, "Killing the group",
   repeating until none is left. A group id is not reused while the group
   has members, and a reused pid can lead a group of that id only as its
   leader, which the start-time test excludes. If `owner.kind` is
   `dispatch`, nothing is killed: its group is the agent's. The worker's
   group is separate (`process_group(0)`), so this does not touch the
   worker. Then write `owner` with `kind = recovery` and this process's pid
   and start time.
2. If no task lock was passed, try `task-<hex>.lock` with `LOCK_NB` every
   100 ms for up to 60 s. The holder can only be a `dispatch` at step 3,
   which refuses and closes it. If the lock is still held after 60 s, set
   `lease_lost`, since another owner of the task may exist in this state
   directory. Decided: the 60 s wait.
3. Call `whoami` with the token from stdin. If there is no token (the worker
   is no longer configured, or its `token_env` is unset in the finder), or
   `actor.display` differs from `worker_actor`, recovery runs in no-token
   mode: it watches and kills as below, but renews nothing, re-claims
   nothing, pushes nothing, releases nothing, uploads nothing, keeps the
   worktree, and leaves the lease to expire. Decided for the missing token.
   An actor mismatch is treated the same, because a push would be followed
   by a `release_task` the server refuses (`tasks.rs:424-433`), the
   fallback release fails the same way (`dispatch.rs:905-911`), and the
   attempt would be recorded under the wrong actor
   (`training.rs:280-313`).
4. Install handlers for SIGTERM, SIGINT and SIGHUP. Decided: a recovery
   process that gets one does what the supervisor does (subsection 3,
   "Signals to the supervisor"): it writes `phase = stopping`, kills the
   worker's group by the rules of "Killing the group", releases unless
   `released` or `lease_lost` is set, pushes to the side branch and
   uploads the attempt. A signal to whichever process owns the job stops
   the job.

Then, by `recovering_from`:

- `dispatching` or `queued`: no worker ran. Release the task into
  `prior_state` with a note naming the job, subject to the lease rules. No
  attempt is uploaded, as for a failed start today.
- `starting`: no worker program ran (the start gate). Run the failed-start
  cleanup (`dispatch.rs:668-690`: remove the worktree and branch, unset the
  branch config, forget the record), which does nothing for parts that do
  not exist, then release as above. A gate process that has not yet read
  end of file exits with status 125 on its own; removing a directory that
  is a process's working directory does not fail.
- `running`: watch the worker (below), then finish from the handoff file.
- `finishing`: finish from `finish_input` (below).
- `stopping`: complete the SIGTERM steps the dead owner did not reach
  (subsection 3). Any live worker group member is killed, since a stop was
  requested; it is not watched.
- `uploading`: resume `attempt.pending.json` (below).

Watching the worker, in `running`:

1. Identify it. On macOS register `EVFILT_PROC` with `NOTE_EXIT` on the
   recorded pid in a new `kqueue`; on Linux call `pidfd_open(pid)`. `ESRCH`
   from either means it has exited. Then read the pid's start time
   (`proc_pidinfo` on macOS, `/proc/<pid>/stat` field 22 and the boot id on
   Linux) and compare it with `worker.start`. If they differ, or the read
   fails, the pid is not the worker, and the worker has exited. Then check
   the watch without blocking: if the exit is already pending, the worker
   has exited (the start time read may have been of a process that reused
   the pid after the exit). Decided: pid plus start time, and no
   environment test, identify the worker, so a worker that re-execs itself
   with a rebuilt environment is still watched.
2. Until the worker exits, wait on the `kqueue` or the pidfd with a timeout
   of one second, and on each wake:
   - if `cancel` exists, write `kill_reason = canceled`, kill the group
     (subsection 3, "Killing the group"), and end with `error =
     "canceled"`, `end = canceled`;
   - if the deadline, `worker.spawned_at_ms` plus the timeout from
     `spec.json`, has passed, write `kill_reason = timed_out`, kill the
     group, as today's timeout does (`dispatch.rs:743-746`), and end with
     `error = "worker timed out after <timeout>"`, `end = timed_out`. A
     worker found already past its deadline is killed at once. The
     deadline is wall-clock time, so a clock step moves it, where today's
     timer is monotonic;
   - every `RENEW_EVERY`, renew the lease under the lease rules, with the
     note "worker running (recovered, pid <pid>)".
3. When the worker exits, kill what is left of its group, as `supervise`
   does (`dispatch.rs:733-737`).
4. Write `slot = null`.
5. Remove a leftover `index.lock` from the worktree's git directory (the
   path `git rev-parse --git-path index.lock` gives in the worktree). The
   worker's group and the dead owner's group are both gone by now, so no
   live git process holds it; a commit with it present would fail.

The kill reason after a second owner death: if `recovering_from` is
`running` and the worker is found already exited, the reason is
`kill_reason` if it is set; otherwise, if `cancel` exists, `canceled`;
otherwise, if the deadline has passed, `timed_out`. Because `kill_reason`
is written before the kill, an owner that dies after killing leaves it
set. The second and third cases decide only when the worker exited while
no owner watched it and a cancel request or the deadline exists; they
then label a worker that may have exited on its own as canceled or timed
out (open question 3).

The result, since recovery cannot read the worker's exit status: the
handoff file's presence and contents. Recovery reads the handoff path with
the same rules as `supervise` (`dispatch.rs:766-797`): a regular file of at
most `HANDOFF_FILE_BYTES`, valid UTF-8 and not blank is usable; a
directory, an oversized file, a non-UTF-8 file, a blank file or no file is
not.

- Decided: the worker exited on its own, with no kill reason, and the
  handoff file is usable: `finish` runs with `succeeded = true`, so the
  task goes to `review` with a body made of a note that the supervisor died
  and the exit status is unknown, followed by the worker's text.
- Decided: otherwise (no usable handoff file, a timeout, or a cancel),
  `finish` runs with `succeeded = false` and the task goes to `ready`, with
  a body built as `handoff_body` builds it from the log tail and the error
  (`dispatch.rs:817-823`), prefixed by the same note.

Decided: in both cases `handoff_is_workers` is false, because the body
starts with text recovery wrote, and the attempt has `outcome = failed`,
`exit_code` null, and the supervisor-lost error. The job ends with
`job.state = failed`; `end` is `timed_out` or `canceled` if there is a kill
reason, else `supervisor_lost`.

Finishing from `finish_input`, in `finishing`:

1. If `released` is true, skip to the attempt, with `code` and `handoff`
   from `job`.
2. Otherwise check whether the dead supervisor's release reached the
   server: `get_task` shows no `lease_holder`, and the newest handoff from
   `list_handoffs` has the body from `finish_input` and a `code.branch`
   equal to the push target's `remote_branch`. This is the match `finish`
   makes (`dispatch.rs:1344-1355`), using the stored body because the
   commit was not recorded. If it did, record `released = true`, take
   `code` and `handoff` from that handoff, and go to the attempt.
3. Otherwise kill the dead owner's group and remove `index.lock` as in
   startup step 1 and watch step 5, then run `finish` with the body from
   `finish_input` and `succeeded = finish_input.error is null`, under the
   lease rules. `commit_all` returns without committing when nothing
   changed (`git.rs:288-290`), and pushing the tip the remote already has
   succeeds.

The `exit_code`, `error`, `handoff_is_workers` and `duration_ms` in the
attempt come from `finish_input`, so the attempt is the one the dead
supervisor would have uploaded, plus a warning that it died.

The attempt, in every phase that reaches it: if `attempt.pending.json`
exists in the control directory, recovery reads the attempt from that file
and uploads it with `UploadMode::Resume`; it never builds a new one, so the
server's idempotency check (`training.rs:280-297`) sees the dead
supervisor's key. Recovery passes the file's attempt as `upload_attempt`'s
argument, since `upload_attempt` sends its argument, not the file
(`dispatch.rs:1193-1205`). Only when no pending file exists does recovery
build an attempt: as `supervise` builds it (`dispatch.rs:917-975`), with
the prompt, sources and template from `spec.json`, `base_commit`, `code`
and `handoff` from `state.json`, the diff from `worktree_diff` and the
trajectory from the job directory (both worker-writable, as today), the
fields above, and the idempotency key `<id>-recovered`. It is written to
`attempt.pending.json` before the first try, like any other.

Push failures: if the push fails, `finish` fails into the existing "could
not be pushed" handoff (`dispatch.rs:879-911`), and the worktree is kept.
If recovery dies after that fallback release and before recording
`released`, the next recovery finds the task with no holder and the newest
handoff not matching `finish_input`'s body. Its renewal then returns no
holder; the re-claim check fails, because the newest handoff is the
fallback handoff and not `start_handoff`; and it sets `lease_lost` and goes
on by the `lease_lost` path.

The result: `state.json` is written with `phase = done`, `job.state =
failed`, `end` as above, and `error = "supervisor <pid> exited without
finishing, in phase <phase>"` plus what recovery did. In `uploading` the
recorded result is kept and a warning says the supervisor died during the
upload. No shared-repository-state comparison is made: the snapshot taken
before the worker started was in the dead supervisor's memory, and a
warning says so.

Decided: recovery without a token pushes nothing and lets the lease
expire.

Who finds dead jobs: `job_status`, `wait_job` and `cancel_job` for the job
asked about, and `job_status` without an id for every job it lists;
`dispatch` for every job on the same task (step 3) and for its own job if
the supervisor dies before `dispatch` stops waiting; a queued supervisor
for every job of its worker and for every job recording a slot it takes
(subsection 4); and the startup scan next to `resume_pending_attempts`
(`main.rs:83-94`). None of these run in a worker's client (above). The
lock makes recovery run once. Every finder returns as soon as the recovery
process is started, so no MCP call waits on a worker.
`resume_pending_attempts` scans `supervisors/*/` as well as `jobs/*/` (for
files from older clients), and skips a control directory whose lock is
held or whose `phase` is not `done`.

#### 3. Cancelling and signals

Decided: cancel through a polled `cancel` file, not a signal. `cancel_job`
creates `cancel` in the control directory, starts recovery if the owner is
dead (subsection 2), then waits up to 60 s for `phase = done`, as `cancel`
does now (`dispatch.rs:1117-1128`). The supervisor checks for the file once
a second, in its queue loop and in its `select!` loop
(`dispatch.rs:731-757`) in place of the `oneshot`; a recovery process
checks it while it watches the worker:

- `queued`: release the task into `prior_state` with a note unless
  `lease_lost` is set, write `done` with `end = canceled`. No worktree
  exists and no attempt is uploaded.
- `starting`: finish the spawn or the failed-start cleanup, whichever comes
  first, then treat it as `running` or end as `canceled` after the cleanup.
- `running`, by the supervisor or by recovery watching: write
  `kill_reason = canceled`, kill the group, and continue as today with
  `error = "canceled"` and `end = canceled`. The supervisor's timeout
  likewise writes `kill_reason = timed_out` before it kills.
- later phases: no effect, as the tool description says for a worker that
  has exited (`mcp.rs:239-241`).

No pid is ever signalled by `cancel_job`, so a reused pid cannot receive a
signal. The cost is up to a second of latency.

Signals to the supervisor: SIGTERM, SIGINT and SIGHUP mean the supervisor is
being stopped and may soon get SIGKILL, so it does the fast parts first. A
recovery process does the same steps on the same signals (subsection 2).

1. Write `phase = stopping`, with the signal.
2. Kill the worker's group, if running.
3. Unless `released` or `lease_lost` is set, renew once (rule 3). If the
   response passes rule 1, release the task now, into `prior_state` if no
   worker ran, else `ready`, and record `released`. If there is no
   response, or it fails rule 1, release nothing; this path does not retry
   and does not re-claim, since it may have seconds left. The handoff has
   no `code` and says: the signal, the job id, "the worker's output is
   being pushed to
   `<remote>/<remote_branch>-<job id>`; that branch has it if the push
   completed, otherwise worktree `<path>` on `<machine>` has it", and the
   tail of `worker.log`.
4. Commit what the worker left and push it to the side branch. Record
   `side_branch`.
5. Write `attempt.pending.json` and upload the attempt, which records the
   pushed commit if step 4 succeeded.

Whatever step the process reaches before SIGKILL is what is kept. Recovery
from `stopping` does steps 2 to 5 that are not yet done: it kills (does not
watch) any live group member, releases only if `released` is false and the
lease rules allow, pushes only to the side branch, and resumes
`attempt.pending.json` if it exists. Three guards keep a SIGTERM followed
by SIGKILL from pushing to the task branch, and each alone is enough:

- the `stopping` phase, from which recovery pushes only to the side branch;
- `released = true`, which forbids any push to the task branch and any
  release on every path ("The lease and the worker's actor");
- rule 1: after the release the task has no holder, so recovery's renewal
  before the push fails rule 1; the re-claim check fails too, because the
  newest handoff is the one step 3 wrote and not `start_handoff`, so
  recovery sets `lease_lost`.

The side branch: decided, the SIGTERM path pushes to `<remote_branch>-<job
id>` on the push target's remote, and so does any path where `lease_lost`
is set. The released handoff has no `code`, so the next job on the task
starts from the previous handoff's commit; a push of this work to the task
branch would make that job's push fail as a non-fast-forward
(`git.rs:362-386` does not force). The push uses a `PushTarget` with
`remote_branch` set to the side branch and `set_upstream = false`, so the
local job branch keeps the task branch as its upstream (`git.rs:374-376`).
A job's own push target already has `set_upstream = false`, because
`dispatch` writes `branch.<b>.merge` before `push_target` reads it
(`dispatch.rs:604-611`, `git.rs:223-224`); the side target sets it
explicitly rather than copying it.
Nothing deletes side branches; the README says they are deleted by hand,
with `git push <remote> --delete <branch>`, once the work in them has been
taken or discarded.

Logout and `pkill`: on macOS, logout ends processes by audit session, and
`setsid` does not leave the audit session, so a supervisor gets SIGTERM and
then SIGKILL after a grace period. That period was not measured; the
push alone can take up to 300 s (`git.rs:18`), which is why step 3 releases
before step 4 pushes. A supervisor started from an ssh session with a
forwarded agent keeps `SSH_AUTH_SOCK` pointing at a socket that goes away
when the session ends; its push then fails into the existing "could not be
pushed" handoff (`dispatch.rs:879-911`), with the worktree kept. `pkill
autobahn-client` matches supervisors as well as MCP servers, because both
run the `autobahn-client` binary, so it stops every job (each gets a
handoff). Decided: on Linux the supervisor sets its name with
`prctl(PR_SET_NAME, "autobahn-job")` so that `pkill autobahn-client` does
not match it; on macOS the process name comes from the executable and
cannot be changed after exec, and the README says that `pkill
autobahn-client` stops every job.

Killing the group: the supervisor, while it lives, uses the `Child` and
`killpg`, as now (`dispatch.rs:1723-1731`). A recovery process, which is
not the parent, kills on timeout, on cancel, after the worker exits, and in
`stopping`. Decided, it kills only processes in the worker's group (the
worker's pid is its group id, `process_group(0)`) that are one of:

- the worker: the process with the recorded pid whose start time equals
  `worker.start`;
- another member whose environment contains `AUTOBAHN_WORKER=<id>`
  (`dispatch.rs:632-635`). Job ids are unique, so a group id reused by an
  unrelated group has no such member.

Enumeration:

- macOS: `proc_listpids(PROC_PGRP_ONLY, pgid, ...)` for the members,
  `proc_pidinfo(PROC_PIDTBSDINFO)` for the start time, and
  `sysctl({CTL_KERN, KERN_PROCARGS2, pid})` for each member's environment.
- Linux: every `/proc/<pid>/stat` whose field 5 (pgrp) is the group id,
  field 22 of the same file for the start time, and `/proc/<pid>/environ`
  for its environment.

Each matching pid gets SIGKILL; enumeration repeats until no match is left,
since a member can fork in between. Both sources report the environment the
process was started with, so a process that unsets the variable with
`unsetenv` is still matched. A member other than the worker that execs
itself with an environment without the variable is not matched and is
left running; the worker itself is matched by pid and start time whatever
its environment. The same enumeration, by process group alone with the
start-time test on the leader's pid, kills a dead owner's group (subsection
2, startup step 1).

#### 4. Per-worker concurrency and the queue

Decided: an optional `max_jobs` per worker in client.toml, default
unlimited, and a dispatch at the cap is queued, not refused. `pi-local` with
one llama-server slot would set `max_jobs = 1`. There is no total cap
across workers.

Adding `max_jobs` to client.toml makes every older client refuse the whole
file, because `WorkerConfig` is `deny_unknown_fields` (`config.rs:101`).
Every client that reads that client.toml must be upgraded first; the README
says so next to the field.

`dispatch` does not look at slots. It claims the task and starts the
supervisor as for any job. For a worker with `max_jobs`, the supervisor
takes a queue ticket (the next number from `queue-<hex>.seq`, read and
incremented under the file's `flock`), records it as `queue_ticket`, writes
`phase = queued`, and then once a second:

1. Starts recovery for every dead job of the same worker in this state
   directory (subsection 2), passing its own token, and does not wait for
   it.
2. Lists the jobs of the same worker that are `queued` with a live lock,
   ordered by `queue_ticket`.
3. If its own job is first, tries each `worker-<hex>-<n>.lock` with
   `LOCK_NB`. With slot `n`, it runs the slot check below. If the slot
   passes, it renews the lease (rule 3); if that sets `lease_lost`, it
   closes the slot and ends the job with `end = failed` and "the lease was
   lost while queued", releasing nothing. Otherwise it writes `phase =
   starting` and `slot = n` and continues to `git worktree add`. Without a
   slot, it waits for the next round.
4. Checks for `cancel` (subsection 3).

The slot check: after taking slot `n`, the supervisor reads every
`state.json` in this state directory that records `slot = n`, other than
its own:

- if that job's `supervisor.lock` is held, its owner (a supervisor, a
  finder, or a recovery process watching an orphaned worker) still has the
  slot: close slot `n` and wait for the next round;
- if the lock is free and the phase is not `done`, the owner is dead and
  its worker may still run: close slot `n`, start recovery for that job
  (subsection 2), and wait for the next round;
- a job in `done` with `slot = n` is ignored.

This closes the case where a supervisor is killed with SIGKILL, its slot
lock is freed with it, and its worker is still running: the dead job's
`state.json` still records `slot = n`, and its `supervisor.lock` is held
by the finder and then by the recovery process, so every slot check on
`n` yields until recovery writes `slot = null`, which it does when the
worker's group is gone (watch step 4). Decided: recovery takes no slot
lock; the slot check and the `slot` field are the only mechanism.

For a worker without `max_jobs` there is no queue: the supervisor goes
straight to `starting`.

Decided: ordering is first in, first out, by ticket. `flock` waiters are not
woken in any defined order, so blocking on the slot locks would not give
FIFO; the ticket and the "only the first may try" rule do. A queued job
whose owner dies is skipped in step 2 and recovered in step 1, so it does
not hold up the queue.

The lease while queued: `dispatch` claimed it, and the supervisor renews it
every `RENEW_EVERY` with `log_progress`, note "queued for worker <name>
(position <n>)", under the lease rules. The worker's `timeout` starts
when the worker is spawned, not when the job is queued. The base commit is
the one chosen at dispatch from the claim's handoff; the lease keeps anyone
else from writing a newer handoff without `force` meanwhile.

The slot is held from `starting` until the worker's group is dead; the
supervisor then writes `finishing` with `slot = null` and closes the slot,
so the next job can start while this one pushes and uploads.

What `wait_job` and `job_status` show for a queued job: `state = running`,
`phase = queued`, and `queue = { "position": 2, "ahead": ["<id>", ...],
"slots": 1, "running": ["<id>"] }`, computed by the reader from the other
jobs' state files; `running` lists the jobs with a non-null `slot`.
`wait_job` waits until `done` as for any job, so time in the queue counts
against its timeout. `dispatch` returns as soon as the job is queued.

#### 5. One running job per task, per state directory

`dispatch` takes `task-<hex>.lock` with `LOCK_NB` before the server lease
check and the claim (`dispatch.rs:330-348`), then looks for unfinished jobs
on the task (subsection 1, steps 2 and 3). Looking after taking the lock
means a supervisor that dies between the scan and the lock cannot be
missed: its task lock was free, so the scan that follows sees its job.

Holding the lock from before the claim until the job ends makes the check
and the claim one step: a second dispatch in the same state directory, from
this client or another, cannot pass the check between the first one's check
and its claim. That replaces the in-process check (`dispatch.rs:318-329`)
and covers workers that share an actor. The scope is one state directory
(Files); across state directories and machines, the server's check
(`dispatch.rs:330-333`) still applies, with the race described in Current
behaviour.

Passing descriptors: `dispatch` holds `supervisor.lock` and
`task-<hex>.lock`, and the supervisor must hold the same open file
descriptions, and the supervisor passes the gate pipe and the status pipe
to `exec-worker`. Before the spawn, the parent duplicates
each source to a descriptor of 10 or above with `fcntl(F_DUPFD_CLOEXEC,
10)`. In `pre_exec`, it `dup2`s each moved copy to its target (3 for the
supervisor lock, 4 for the task lock; 3 for the gate pipe and 4 for the
status pipe in `exec-worker`). `dup2` with different descriptors clears
`FD_CLOEXEC` on the target, and the move guarantees that no source equals
its target and that no `dup2` overwrites another source. Without the move,
a source that already is its target makes `dup2` return without clearing
`FD_CLOEXEC`, so the lock closes at exec and a live job looks dead. No
separate `F_SETFD` call is made. The function that does this takes
`(source, target)` pairs, so a test can pass a pair whose source equals its
target (subsection 8).

The spec on stdin says which descriptors are present (`{"supervisor_fd": 3,
"task_fd": 4}`, with `task_fd` null when a recovery process got no task
lock). The supervisor marks them `FD_CLOEXEC` at startup so the
worker does not inherit them. A supervisor takes its slot lock itself when
it leaves the queue. After the spawn, `dispatch` closes its own
descriptors; the locks stay held by the supervisor's. If the spawn fails,
`dispatch` still holds them, releases the task as now
(`dispatch.rs:378-390`), removes the job directories, and closes them.

A client from before this change does not take these locks and keeps its
jobs in memory, so during an upgrade its jobs are not visible to new
clients. The server's check (`dispatch.rs:330-333`) refuses a task an older
client's worker holds, whatever the actor, except in the race between
`get_task` and `claim_task`.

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
M". The spec only gains optional fields within a version. A recovery
process is started from the finder's binary and reads a `spec.json` that
another version may have written, under the same rule. The supervisor
starts `exec-worker` from its own binary by the same rule, so on macOS an
upgrade between the two starts runs a newer gate; its interface (one byte
on descriptor 3, an `errno` on descriptor 4 if `exec` fails, and `exec` of
the arguments after `--`) does not change within a major version.

The state file:

- `schema` is 1. A reader accepts any schema up to its own.
- New fields are optional with a default; readers ignore unknown fields (no
  `deny_unknown_fields`).
- `phase` and `end` deserialize unknown values into an `unknown` variant,
  which `job_status` shows with the raw string. A job in an unknown phase is
  not recovered by that reader; a newer client recovers it.
- A file with a newer `schema` is shown with its `job` object, if that
  parses, and a warning naming both versions. That reader does not recover
  or cancel it.
- `client_version` records which client wrote the file, for those messages.
- A job directory under `jobs/` with no control directory predates this
  change and is not listed. `resume_pending_attempts` still uploads its
  pending attempt.

Bumping `schema` is for a change an old reader would misread, such as a
change to the meaning of an existing field.

client.toml: `max_jobs` breaks older clients (subsection 4).

#### 7. Environment and config

The worker gets what it gets now: the allowlist from `worker_env`
(`dispatch.rs:290-297`) plus the isolation variables, the handoff path, the
job directory and `AUTOBAHN_WORKER` (`dispatch.rs:624-635`). `dispatch`
computes it from the MCP process's environment and passes it on stdin; the
supervisor spawns the gate with `env_clear` and exactly that list, and the
gate passes it unchanged to the worker. The supervisor does not re-filter,
so the filter is in one place.

Decided: the supervisor inherits the MCP process's full environment. Its git
commands, the push included, read the process environment (`git.rs:67-68`,
`git.rs:551-565`), so with only the allowlist an ssh push would lose
`SSH_AUTH_SOCK` and `GIT_SSH_COMMAND`. Billing variables stay out of the
worktree's git commands through `without_billing_env`, as now. A recovery
process inherits its finder's environment (subsection 2).

Decided: client.toml is not reloaded on each dispatch. Config is a snapshot
taken at dispatch: the `WorkerConfig`, server URL and machine label go in
`spec.json`, the resolved token goes on stdin, and the supervisor never
reads client.toml. A config change affects the next dispatch from a client
that has reloaded it. A `/mcp` reconnect picks up a change without
stopping running jobs, which run in their own supervisors. The exception
is recovery, whose token comes from the finder and is checked against
`worker_actor`.

The token is resolved in `dispatch` as now (`dispatch.rs:308`) and passed on
stdin, never in argv (visible in `ps`) or on disk.

#### Waiting and listing

`wait_job` polls `state.json` every 250 ms until `phase = done` or the
timeout passes (still 1-600 s, `mcp.rs:229-238`). If it finds the owner
dead, it starts recovery (subsection 2), unless it runs in a worker's
client, and keeps polling. `job_status` with an id reads that job's file
and checks liveness. Ids are already unique across processes
(`dispatch.rs:2018-2031`).

Decided: `job_status` without an id lists every job in this state directory
that is not `done`, plus jobs that reached `done` in the last 24 hours,
newest first. The tool descriptions in `mcp.rs` change from "in this
session" to "on this machine".

#### Shared repository state with one supervisor per job

`JOB_BRANCHES` is per process (`shared_state.rs:259-264`). Today two jobs
dispatched by one MCP process into one repository see each other's branch
upstreams as memory matches, which are silent (`shared_state.rs:509-517`).
With one supervisor per job, each supervisor's map holds only its own
branch, so a sibling job's `branch.<b>.remote` and `branch.<b>.merge`
entries match only its record file and are listed in the warning line from
`record_only_since` (`shared_state.rs:796`, `dispatch.rs:835-838`). This is
what already happens for siblings dispatched by different MCP processes.
In "Shared repository state" above, "branches this process created" then
means the job's own branch.

Decided: accept the extra warnings and change nothing in `shared_state`.
Exempting record entries whose supervisor lock is live was not chosen:
records live in the repository's common git directory and can come from
clients with other state directories, whose locks this supervisor cannot
see; and a worker running as the same user can create a control directory
and hold a `flock` in it, so a live lock does not show that the record is
genuine. The warning is informational and never blocks a job.

#### 8. Tests

The existing tests in `crates/autobahn-client/tests/dispatch.rs` run a real
server on a local port, a bare remote, and shell scripts as workers
(`tests/dispatch.rs:41-140`). They keep that shape. `Dispatcher` gains a
`supervisor_program` field, defaulting to the running binary; integration
tests set it to `env!("CARGO_BIN_EXE_autobahn-client")`, so every existing
test goes through a real supervisor process and gate.

A gated worker script first writes `$AUTOBAHN_JOB_DIR/started`, then waits
for a file the test creates (`while [ ! -f "$AUTOBAHN_JOB_DIR/go" ]; do
sleep 0.1; done`), then writes its handoff file and exits, so the test
decides when the worker finishes and can see whether it ever ran.

Test hooks are `Dispatcher` fields, set as `retry_delays` is
(`dispatch.rs:206-207`), and honoured only in debug builds
(`cfg(debug_assertions)`), which is how `cargo test` builds the binary.
`dispatch`, and a finder starting recovery, pass them to the supervisor or
recovery process on stdin, not in `spec.json`:

- `exit_after`: a named point at which the supervisor or recovery process
  kills itself with SIGKILL: `after_spawn` (before the `running` write),
  `after_running` (after the `running` write, before the gate byte),
  `in_finishing` (after the `finishing` write), `in_finishing_git` (after
  the `finishing` write, first starting `sleep 60` in its own process group
  and creating `index.lock` in the worktree's git directory, to stand in
  for a git command in flight), `after_release` (after `release_task`
  returns, before the `released` write), `after_upload` (after the server
  returns the attempt, before `attempt.pending.json` is removed), and
  `after_kill` (after killing the worker's group for a cancel or timeout,
  before writing the result);
- `timeout_ms`: overrides the worker's timeout, whose minimum is otherwise
  one minute;
- `renew_every_ms`: overrides `RENEW_EVERY`;
- `renew_retry_ms`: overrides the 30 s retry of rule 3;
- `renew_fail_while`: a path; while it exists, every renewal is treated as
  getting no response;
- `clock_offset_ms`: added to the process's clock in the lease rules;
- `queue_poll_offset_ms`: a delay before each queue round, so a test can
  make later tickets poll first.

One hook stays in the `dispatch` process: `pause_before_claim`, a path.
After step 4 and before step 5, `dispatch` creates `<path>.paused` and
waits until `<path>` exists.

To expire a lease, a test sets the task's `lease_expires_at` in the past
in the server's SQLite file and calls `sweep_expired_leases`
(`tasks.rs:521-566`), which is what the sweeper does every 60 s.

New tests, each with the mutation that must turn it red and why it does:

| Test | Mutation | Why it goes red |
|---|---|---|
| The dispatching client exits: start `autobahn-client` as an MCP server over stdio in its own process group, driven by an `rmcp` client (the crate already has rmcp's `client` feature). Dispatch the gated worker, SIGKILL that client's process group, create `go`, start a second client; `wait_job` and `job_status` report `state = succeeded` and `end = succeeded` with an attempt id; `git ls-remote` shows the pushed commit; the task is in `review` with the worker's handoff; the server has the attempt. A variant ends the first client by closing its stdin. | Drop `setsid`. | The supervisor is in the client's group and dies with it; recovery then finishes the job with `end = supervisor_lost`, not `succeeded`. |
| Cancel from another client: two `Dispatcher` instances on one state directory; the first dispatches a worker that starts `sleep 60 &`; the second cancels. The child pid is gone (`alive`, `tests/dispatch.rs:380-386`), `end` is `canceled`, the task is released with a handoff. | The supervisor stops polling `cancel`. | `cancel_job` times out after 60 s and the child is alive. |
| Recovery lets a live worker finish: SIGKILL the supervisor (pid from `owner`) while the gated worker waits. `job_status` from a second `Dispatcher` starts recovery and returns at once. The worker is still alive 2 s later. Create `go`. `wait_job` reports `failed`, `end = supervisor_lost`, an error naming phase `running`; the work is pushed; the task is in `review` with a body that starts with the recovery note and contains the worker's text; the server has one attempt, with the prompt from `spec.json`. | Recovery kills the group instead of watching. | The worker is dead before `go`, and the task is `ready`. |
| The finder does not wait: in the test above, `job_status` returns in under 1 s while the worker still waits. | The finder watches the worker itself. | `job_status` blocks until `go`. |
| A worker that re-execs: as above, with a worker that runs `exec env -i /bin/sh <script>` (absolute paths baked in) before waiting for `go`, so its environment no longer has `AUTOBAHN_WORKER`. The job is not `done` 2 s after recovery starts, and finishes after `go`. | Identify the worker by `AUTOBAHN_WORKER` in its environment instead of by start time. | Recovery finds no variable, treats the worker as exited and finishes the job before `go`. |
| Recovered worker without a handoff: as above with a worker that exits without writing one; the task is `ready`. | Treat a missing handoff file as success. | The task goes to `review`. |
| Timeout while recovery watches: `timeout_ms = 3000`, a worker that never exits, SIGKILL the supervisor; recovery kills the group at the deadline; `end = timed_out`. | Remove the deadline check from the watch. | `wait_job` times out and the worker is alive. |
| Cancel while recovery watches: SIGKILL the supervisor, start recovery, `cancel_job` from another `Dispatcher`; the worker and its child are gone; `end = canceled`. | Recovery does not poll `cancel`. | `cancel_job` times out and the worker is alive. |
| The kill reason survives a second owner death: `timeout_ms = 3000`, a worker that never exits; SIGKILL the supervisor; the finder's `Dispatcher` has `exit_after = after_kill`, so recovery dies after killing the worker; `job_status` from a third `Dispatcher` without hooks recovers again. `end = timed_out`. | Write `kill_reason` after the kill and drop the deadline fallback (each alone keeps the test green, since either one gives the reason). | The second recovery finds the worker gone, no `kill_reason`, and no fallback, and ends with `end = supervisor_lost`. |
| Dying between spawn and the `running` write: `exit_after = after_spawn`. Recovery cleans up the worktree; `started` never appears; the task is back in its prior state. | Exec the worker directly instead of through `exec-worker`. | The worker runs: `started` appears. |
| Dying after the `running` write, before the gate byte: `exit_after = after_running`. `started` never appears; the job ends `failed` with `end = supervisor_lost`; the task is `ready`. | `exec-worker` execs the program on end of file as well as on the byte. | The gate execs the worker when the supervisor dies: `started` appears. |
| A worker program that cannot be executed: the existing `a_failed_spawn_leaves_the_repository_as_it_was` and `a_failed_spawn_keeps_the_users_branch_of_the_same_name` (`tests/dispatch.rs:880-923`), unchanged, now through a real supervisor and gate. | The supervisor does not read the status pipe and writes `worker.exec_ok = true` right after the byte. | `exec` of `/nonexistent/program` fails in the gate, which exits 127, but `dispatch` sees `running` with `exec_ok` and returns `Ok`; `unwrap_err` panics, and the first test's repository comparison finds the worktree, which is removed only when the job finishes. |
| SIGPIPE in the worker: a worker `/bin/sh -c 'kill -PIPE $$; touch "$AUTOBAHN_JOB_DIR/survived"'`. After the job ends, `survived` does not exist. | Replace `CommandExt::exec` in `exec-worker` with `libc::execvp`. | `exec-worker`'s Rust runtime set SIGPIPE to `SIG_IGN`, the shell inherits it, ignores its own SIGPIPE and creates `survived`. (Measured on Darwin 27.2: `/bin/sh` running that command died with SIGPIPE at `SIG_DFL` and created the file with it at `SIG_IGN`.) |
| A worker's own client: SIGKILL a job's supervisor; an `Mcp` built with `worker_job = Some(<other id>)` on the same state directory calls `job_status` and `cancel_job` for that job. `job_status` returns the dead owner's phase, the job's `supervisor.lock` is free afterwards, no recovery process exists, and `cancel_job` returns the `refuse_in_worker` error without creating `cancel`. | Remove the `AUTOBAHN_WORKER` check before `job_status` starts recovery. | `job_status` acts as a finder: the phase becomes `recovering` and the lock is held. |
| Lost lease, another actor: SIGKILL the supervisor; another actor calls `release_task` with `force = true` and claims the task; start recovery. The task branch on the remote is unchanged, `release_task` is not called by the worker's actor (the other actor still holds the lease), the side branch has the work, no handoff by the worker's actor is added, and the attempt says the lease was lost. | Remove rule 1: record the renewal's expiry whatever its holder. | Recovery's renewal records the other actor's expiry, which passes rule 2; it pushes to the task branch, and its release fails. |
| Lost lease, same actor after expiry: SIGKILL the supervisor; the worker's actor claims the task again; start recovery with `clock_offset_ms` of two hours. Same expectations. | Remove rule 2. | The holder name matches, so rule 1 passes and recovery pushes to the task branch and releases the other session's lease. |
| Renewal with another claimant, a live supervisor: `renew_every_ms = 1000`; another actor force-releases and claims while the gated worker waits; create `go`. The worker runs to its end; the supervisor pushes only to the side branch, uploads the attempt with `code.branch` equal to the side branch, and releases nothing; the other actor still holds the lease. | Remove rule 1. | The supervisor records the other actor's expiry from its next renewal, which rule 2 accepts; at the end it pushes to the task branch, and its release fails. |
| A failed renewal blocks the push: a live supervisor with `renew_fail_while` set to a file the test creates and `renew_retry_ms = 200`; create `go`. For 3 s the phase stays `finishing`, the task branch on the remote is unchanged, and the worker's actor still holds the lease. Remove the file: the push and release happen and the task is in `review`. | Push and release after a renewal that got no response. | The push happens within the 3 s. |
| Late recovery re-claims: SIGKILL the supervisor while the gated worker waits; expire the lease and sweep it; create `go`; start recovery. The task is in `review` with the recovered handoff and the commit on the task branch; the server has a second `task_claimed` event by the worker's actor. | Remove the re-claim, so rule 1 sets `lease_lost` directly. | Recovery's renewal returns no holder, it sets `lease_lost`, pushes to the side branch, and the task stays `ready`. |
| Late recovery after someone acted: as above, and after the sweep another actor calls `release_task` with `force = true`, state `ready` and a handoff. The task branch is unchanged; the side branch has the work; the newest handoff is by the worker's actor and names the side branch; the task is `ready` with no holder. | Drop the newest-handoff condition from the re-claim. | The other conditions hold (no holder, `ready`), so recovery re-claims, pushes to the task branch and releases to `review`. |
| Late recovery after someone acted, as above. | Skip the `write_handoff` on the `lease_lost` path. | The newest handoff is the other actor's. |
| Actor mismatch at recovery: a second `Dispatcher` whose config gives the worker another actor's token finds the dead job. Nothing is pushed or released, no attempt is uploaded, the job ends with the reason. | Skip the `whoami` comparison. | Recovery pushes to the task branch. |
| SIGTERM, then SIGKILL: SIGTERM the supervisor, then SIGKILL it as soon as `released` is true in `state.json`; recovery runs. The task branch on the remote is unchanged, the task has exactly one new handoff, and the side branch has the work. | Remove the `stopping` phase, the `released` rule and rule 1 together (any one of the three alone keeps the test green). | With no `stopping` write, recovery sees phase `running`; the worker is already dead and there is no handoff file, so it runs `finish`, whose renewal no longer sets `lease_lost` on a response with no holder, and `released` no longer forbids the push: it pushes to the task branch. |
| SIGTERM side branch: the released handoff names `<remote_branch>-<job id>`; the local job branch's upstream is still the task branch. | Build the side target with `set_upstream = true`. | `git push --set-upstream` rewrites `branch.<b>.merge` to the side branch. |
| Recovery stopped by SIGTERM: SIGKILL the supervisor while the gated worker waits; start recovery; SIGTERM the recovery process (pid from `owner`). The worker and its child are gone within 2 s, the task is `ready` with a handoff naming the side branch, and the job is `done`. | Recovery installs no signal handlers. | SIGTERM's default action ends the recovery process; the worker is still alive 2 s later and the job is not `done`. |
| Dying in `finishing`: `exit_after = in_finishing`; the recorded handoff body is the worker's text, and the attempt's `exit_code` is 0. | Recovery builds the body from the log tail instead of `finish_input`. | The handoff body differs. |
| The dead owner's git processes: a gated worker that writes `work.txt`; `exit_after = in_finishing_git`. After recovery the `sleep` is gone, the task branch has a commit with `work.txt`, and the task is in `review`. | Skip killing the dead owner's group. | The `sleep` in the dead supervisor's group is alive. |
| The dead owner's git processes, as above. | Skip removing `index.lock`. | `git add` in `commit_all` fails on the existing `index.lock`, `finish` fails into the "could not be pushed" handoff, and the task is `ready` with no new commit on the task branch. |
| Dying after the release: `exit_after = after_release`. Recovery does not release again (the handoff count is unchanged), the attempt's `code.branch` is the task branch, and `code.commit` is the pushed commit. | Skip the `list_handoffs` match. | Recovery runs `finish`; its renewal returns no holder, the re-claim check fails because the newest handoff is the job's own and not `start_handoff`, and `lease_lost` is set. The `lease_lost` path pushes to the side branch, so `code.branch` is `<remote_branch>-<job id>`, and its `write_handoff` (no holder, last claimant) adds a handoff. |
| Dying after the upload: `exit_after = after_upload`; the server has exactly one attempt for the job (`list_attempts`). | Build a new attempt instead of resuming the file. | The first attempt, with key `<id>-<nanos>`, is on the server; the new one has key `<id>-recovered`, which the idempotency check (`training.rs:280-297`) does not match, so there are two. |
| `dispatch` dies after writing `dispatching` (a hook exits after the claim): the next `job_status` recovers it and the task is back in its prior state. | Remove recovery from `dispatching`. | The task stays claimed. |
| Descriptor passing, as a unit test: pass a lock with `(source, target)` where target equals source to a child `sleep 2`, close the parent's copy, and try the lock from a new open file description with `LOCK_NB`: it fails while the child lives. | Remove the move to 10 or above. | `dup2(k, k)` leaves `FD_CLOEXEC` set, the child's copy closes at exec, and the lock is free. |
| One job per task: two `Dispatcher` instances on one state directory, the same task and worker (so the same actor). The first has `pause_before_claim`; start it and wait for `<path>.paused`. The second dispatch is refused with "already has a dispatch in progress"; nothing is created under `supervisors/` or `jobs/` for it. Create `<path>`: the first job runs. | Skip the task lock. | The first is paused after its `get_task` saw no holder and before it created its control directory, so the second's scan finds nothing, its `get_task` sees no holder, and it claims; the first then claims too, which the server accepts from the same actor (`tasks.rs:334`), and two jobs run. |
| `max_jobs = 1`: a second task to the same worker returns `phase = queued` with the task claimed; `job_status` shows `position = 1` and the running job; after the first worker exits, the second starts. Cancelling a queued job releases its task into its prior state and leaves no worktree. | Ignore `max_jobs`. | The second job starts at once. |
| FIFO: five jobs queued behind a gated job, with `queue_poll_offset_ms` making later tickets poll first; they start in dispatch order. | Let every queued job try the slots (remove the "first may try" rule). | The newest polls first and takes the slot. |
| Slot kept through recovery: `max_jobs = 1`; SIGKILL the first job's supervisor while its gated worker waits; a second job is queued. `started` does not appear for the second job for 3 s; after `go`, the first job finishes and the second starts. | Remove the slot check. | The first supervisor's slot lock closed when it died; the second job takes slot 0 and, with no check of the first job's recorded `slot = 0`, starts while the first worker runs. |
| State-file compatibility: a committed `schema: 1` fixture with an extra field and an unknown `phase` parses; a `schema: 2` fixture is shown with a warning and not recovered. | Add `deny_unknown_fields` to the state type. | The first fixture fails to parse. |
| The group-kill rule, as a unit test on Linux and macOS: in one process group, the leader is started with `AUTOBAHN_WORKER` and then execs with an environment without it; a second member has the variable; a third has neither. Kill with the leader's pid and start time: the first two are killed and the third is not. A group with no matching member is left alone. | Kill the whole group with `killpg`. | The third process is killed. |

Not tested: the refusal on Linux older than 5.3, which needs such a kernel.

#### Open questions

1. A live supervisor whose renewals got no response until rule 2 set
   `lease_lost` (a server outage of about 25 minutes) does not re-claim, so
   its work goes to the side branch. The re-claim is decided for recovery
   only; applying the same check in a live supervisor would let it finish
   to the task branch.
2. On the `lease_lost` path, the handoff naming the side branch is written
   only when `get_task` shows no holder. The owner's decision says "in any
   other case" write one; this design skips it when the worker's own actor
   holds a live lease, because the server would accept it and it would
   become the newest handoff of another session's work.
3. The kill-reason fallback (an existing `cancel` file or a passed
   deadline, used when `kill_reason` is not set) only decides the reason
   for a worker that exited while no owner watched it, and can label one
   that exited on its own as canceled or timed out, sending a usable
   handoff to `ready` instead of `review`. Keep it, or rely on
   `kill_reason` alone?
4. The macOS logout grace period was not measured. The Linux behaviour of
   `pidfd_open`, `/proc/<pid>/stat` and `/proc/<pid>/environ` for a
   non-child is from the man pages and was not run.

#### Docs to change with the implementation

The status line at the top of this section, the "background task" paragraph
in Dispatch, the module comment at `dispatch.rs:11-14`, the `job_status`,
`wait_job` and `cancel_job` descriptions in `mcp.rs`, and the README's
"Headless workers" section, which should say: jobs run in a supervisor
process and survive the client; a worker outlives a dead supervisor and is
finished by recovery; `max_jobs` queues dispatches and must not be added
before every client is upgraded; `pkill autobahn-client` stops jobs on
macOS; side branches named `<remote_branch>-<job id>` are deleted by
hand; and dispatch needs Linux 5.3 or later.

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
