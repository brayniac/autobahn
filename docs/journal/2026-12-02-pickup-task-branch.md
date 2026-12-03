---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-72, AB-73
branch: task/ab-72
prs: [21]
---
# pickup starts the task branch; checkpoint checks the lease first

Status: shipped. `pickup` of a task with no handoff commit puts the tree on
`task/<ref>`; `checkpoint` refuses before committing when the caller may
not write a handoff. A Codex session under `-s workspace-write` with no
`--add-dir` and no network access completed a round trip.

## Goal

Two follow-ups from the Codex round trip
([2026-12-02-codex-round-trip.md](2026-12-02-codex-round-trip.md)):

- AB-73: with no handoff, `pickup` left the repository on whatever branch
  it was on, and the agent had to fetch and create a branch itself. Under
  Codex's workspace-write sandbox the agent's shell cannot write `.git` or
  reach the network, so the documented command needed `--add-dir .git` and
  `network_access=true`.
- AB-72: `checkpoint` committed and pushed before the server refused the
  handoff, so a caller without the lease left a pushed commit that no
  handoff pointed at.

## What changed

- `Repo::start_task_branch` (`crates/autobahn-client/src/git.rs`) puts the
  tree on `task/<ref, lowercase>`: the existing local branch, else the
  remote's branch of that name, else a new branch at the remote default
  branch's tip after a fetch. It sets the upstream to the same name when
  none is set. A tree with uncommitted changes to tracked files is refused.
  `remote_default_branch` and `default_remote` moved from `dispatch.rs`
  into `Repo` so pickup and dispatch share them.
- `pickup` calls it when the latest handoff has no commit, and reports the
  branch in `checked_out` and what it did in the new `task_branch` field;
  a failure goes in `checkout_skipped`, and the claim stands.
- `checkpoint` calls `check_can_hand_off` first: `get_task` and `whoami`,
  then the server's `write_handoff` and `release_task` rules (task exists
  and is open; caller holds the live lease, or no live lease and the caller
  was the last claimant; `release` needs the caller's live lease). A refusal
  says "checkpoint refused, nothing committed".
- docs/design.md "Local client", docs/agents.md "Codex headless", the
  autobahn skill section 1 and the client's MCP instructions.

## Codex runs

codex-cli 0.173.0, the owner's Codex login, `--ephemeral`, profile set up
by `scripts/connect-agent codex`. r7 to r11 used a client built from this
branch before it was rebased onto PR #16.

| Run | Thread | Settings | Result |
| --- | --- | --- | --- |
| r6 | 01a23942-a804 | `-s workspace-write`, no `--add-dir`, no network, client from PR #16 | `pickup` checked out AB-88's handoff; `checkpoint` committed a2bf797 and pushed. The client process writes `.git` and reaches the network outside the sandbox. |
| r7 | 01a2394d-2937 | same, this branch's client, AB-89 | `pickup` created `task/ab-89` at origin/main ee5b0f3; the model stopped on an `rg` error |
| r8 | 01a2394d-9368 | same | `checkpoint` pushed cbe9000. The model's own `git` calls failed (`index.lock`, no network), and it passed `release_state` canceled. The handoff recorded the model's guessed `session_id` (a scratch directory name) and model `gpt-6.2`: this client predated PR #16's metadata-first order. |
| r9, r10 | 01a2394e-c6b8, 01a23967-8032 | same, AB-90 | `pickup` failed to connect to the server. At r10 the server returned 500 to the client's MCP `initialized` notification, and its log shows `database is locked` on `UPDATE tokens SET last_used_at`, the AB-74 failure. I did not check the server's log for r9. |
| r11 | 01a23968-a403-7382-9b6c-ed749c4030c1 | same, AB-90 | `pickup` created `task/ab-90` at ee5b0f3; the model added a file; `checkpoint` with release pushed ceb4eff; handoff `session_id` is the thread id |

All three test tasks were canceled and their branches deleted afterwards.

## Tests and mutation checks

In `crates/autobahn-client/tests/handoff.rs`:

- AB-72: checkpoint of an unknown task; of a task leased to another actor,
  with and without `release`; without a lease (never claimed is refused;
  after an admin release, `release` is refused and a plain checkpoint
  succeeds); alice claimed, then bob, then both were released, so alice
  is refused. Each refused case asserts nothing was committed or pushed.
  Mutations: removing the `check_can_hand_off` call, the last-claimant
  rule, the `release` rule, and taking the first claim in the history
  instead of the last; each failed a test.
- AB-73: pickup with no handoff starts `task/web-1` at the remote's main
  when local main is stale, and checkpoint pushes it; switches to an
  existing local task branch; continues the remote's task branch; leaves a
  dirty tree alone; leaves a previous task's branch; a second pickup on the
  task branch keeps uncommitted work; a local branch differing only in case
  (`task/WEB-1`) is refused; a project whose repository URL no remote
  matches leaves the clone alone; with a URL recorded, the matching remote
  is used even when the current branch tracks another. Mutations: creating
  the branch at local HEAD instead of the remote default tip, skipping the
  dirty check, ignoring the remote's task branch, and resetting an existing
  local branch to HEAD, dropping the already-on-the-branch case, and
  dropping the case check, and ignoring the project's repository URL;
  each failed a test.

## Decisions

- One PR for both tasks: both change `lib.rs` and `handoff.rs`, and the
  AB-73 tests checkpoint through the AB-72 check.
- The client checks the lease rules itself rather than asking the server
  to validate before the push: the server has no dry-run call, and
  `get_task` plus `whoami` carry what the rules need. If the server's rules
  change, the client's copy has to change with them; the AB-72 tests fail
  if they disagree for the cases above.
- The branch name is `task/<ref, lowercase>`, the form of the branch names
  in docs/design.md's examples (`task/ab-12`, `task/web-12`).
- An existing local task branch is used as it is, without fast-forwarding:
  it may hold the caller's unpushed work. A tree already on the task
  branch stays there even with uncommitted changes, so a second pickup
  after a lost lease does not report a failure.
- When the task's project records a repository URL, `pickup` moves only a
  clone with a remote pointing at it, and bases the branch on that remote.
  Without the check, a session started in one repository that picked up
  another project's task would switch the wrong clone and a later
  checkpoint would push the task branch to the wrong remote (found in
  review). A project with no URL recorded falls back to the current
  branch's upstream remote, the only remote, or `origin`.
- A local branch whose name differs from the task branch only in case
  (older handoffs used `task/AB-88`) is refused. On macOS's
  case-insensitive filesystem, switching to `task/ab-88` while a loose
  `task/AB-88` ref exists left HEAD naming a ref `git branch` did not list
  (found in review by a probe).
- `checkpoint` refuses when `get_task` or `whoami` fails. Before, a
  checkpoint during a server outage still committed and pushed and then
  reported the server error.

## Ruled out

- `--add-dir .git` and `network_access=true` in the documented Codex
  command: r11 completed without either. The agent's shell still cannot
  run `git` writes or reach the network; work that needs them goes through
  the client.

## Left to do

- Nothing for these tasks.
