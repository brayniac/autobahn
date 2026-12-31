---
status: shipped
opened: 2026-12-21
updated: 2026-12-30
task: AB-1284
branch: task/ab-1284
prs: []
commits: []
---
# Dispatch with a role: the client's half of role and job tokens

## Goal

The client's half of stage 1 of the Factory roles rollout (`docs/design.md`,
"Rollout"). The server's half is
[2026-12-21-role-and-job-tokens.md](2026-12-21-role-and-job-tokens.md)
(AB-2239, #257). The rules are the design's ("Tokens and authorization by
role"); this entry records what was built, where it differs from the design's
text, and what was measured.

## What changed

"Roles and job tokens" in `docs/design.md` describes the result.

- `crates/autobahn-client/src/roles.rs` (new): the stored tokens, minting and
  revocation, which token acts for a job (`JobAuth`), and every check on a
  role worker's command, MCP file and environment.
- `src/tracker.rs`: `is_unauthorized` and `Tracker::with_remint`.
- `src/config.rs`: `[roles.<role>]`, `set_env`, `set_env_from_file`, and the
  name rules for the three environment keys.
- `src/dispatch.rs`, `src/supervisor.rs`: dispatch with a role, recovery, kept
  releases and pending attempts with the job's own token, revocation.
- `src/lease.rs`, `src/checkpoints.rs`: the comparison with
  `lease_session_id`.

## Plugins under `--strict-mcp-config`

The design left open whether plugins in the worker's profile load MCP servers
under that flag. They do not. Measured on 2026-12-21 with Claude Code 2.1.353, a
temporary `CLAUDE_CONFIG_DIR` and `HOME`, and a stdio stub server that logs each
start. The API address refused connections, so there was no model request or
login. "Started" is the stub's log and agrees with `mcp_servers` in the
`system/init` event. One run each.

| Source of the second server | `--mcp-config` alone | with `--strict-mcp-config` |
| --- | --- | --- |
| plugin with `.mcp.json` | file's and plugin's started | file's only |
| plugin with `mcpServers` in `plugin.json` | file's and plugin's started | file's only |
| plugin given by `--plugin-dir` | not run | file's only |
| project `.mcp.json`, `enableAllProjectMcpServers` | file's and project's started | file's only |

So dispatch does not look at the profile's plugins, and the design's test that a
`set_env` `CLAUDE_CONFIG_DIR` moves the plugin check has nothing to test. A test
checks that the value reaches the worker instead. `--plugin-dir` and
`--plugin-url` are still refused, as the design says. Reopen if a later Claude
Code starts a plugin's servers under the flag.

### Other ways in, after review round 1

The review of e0445104 found three more with Claude Code 2.1.353. Repeated on
2026-12-21 with 2.1.354, the same setup (temporary `CLAUDE_CONFIG_DIR` and
`HOME`, a stdio stub that logs its start and its `AUTOBAHN_TOKEN`, an API
address that refuses connections, a dummy API key), one run each. Every
command below has `--mcp-config <file>` naming one stub, `file`.

| Command | Started | Now |
| --- | --- | --- |
| `--strict-mcp-config --mcp-config F` (control) | `file` | accepted |
| `... --agents '{"x":{..."mcpServers":[{"agentsrv":...}]}}' --agent x` | `agentsrv` (`source: "agent"`) and `file` | refused: `--agents` |
| `... --settings '{"env":{"AUTOBAHN_TOKEN":"<value>"}}'` | `file`, which got `AUTOBAHN_TOKEN=<value>` | refused: `--settings`, and a held value in any argument |
| `--append-system-prompt --strict-mcp-config --mcp-config F`, project `.mcp.json` enabled | `project` and `file` | refused: the command must start `claude --strict-mcp-config --mcp-config` |
| `--strict-mcp-config --mcp-config F --append-system-prompt x` (control) | `file` | accepted |
| project `.claude/agents/y.md` with `mcpServers`, `--agent y`, with the flag | `file` | accepted |
| the same without the flag | `project` and `file`; not the agent's | (control) |

The last two rows show nothing about the flag: with no model request the
project agent's server did not start either way. The review's one run with
2.1.353 reported the same. Whether it starts once the agent runs is not known,
and dispatch does not read `.claude/agents`. Reopen with a run that makes a
model request, when one is allowed.

## Decisions

- The job id is made and the tokens minted before `get_task` and `whoami`, not
  only before the claim. The role's token may call neither `get_task` nor
  `claim_task`, and the design gives a role job no other token.
- The checks of the worker's configuration run before the mint, so such a
  refusal leaves nothing on the server.
- The tokens are revoked after the job's final state is written and its locks
  are free. The design's text puts revocation before the final state. A server
  that does not answer would then keep a finished job from being reported and
  the task's next dispatch waiting. The cost is that a process killed between
  the two leaves the files, which the next client pass or service pass finds
  (`Dispatcher::revoke_finished_jobs`), and the tokens expire with the lease.
- A role job's `state.json` has schema 4 (`jobfiles::SCHEMA`); single jobs stay
  at 2 and group jobs at 3. A 0.1.34 client would otherwise recover a role job
  with the worker's own token, which the server refuses, and end the job with
  nothing released.
- The schema does not protect a role job in phase `done`: 0.1.34's
  `resume_release` and `upload_pending_attempt_dirs` check the phase only, so
  it would send a kept release with the worker's own token, have it refused,
  and rename it `release.rejected.json` (review round 1, read from the 0.1.34
  code). A role job's kept release and pending attempt are therefore
  `role-release.pending.json` and `role-attempt.pending.json`
  (`supervisor::pending_release_name`, `dispatch::pending_attempt_name`);
  readers take either name. Jobs with no role keep the old names, so a client
  of 0.1.34 still completes theirs.
- A role worker's command must start `claude --strict-mcp-config
  --mcp-config <file>`. Parsing claude's options to find which take a value was
  the alternative; it would need the list of every such option, and an option
  added later would be read wrongly until the list had it. A fixed start needs
  no list. `--agents` and `--settings` are refused in any form, and the
  held-token check runs over every argument first, so a refusal names an
  argument by position and an MCP server by number and never quotes a token.
- A dead role job that no client can recover gets the reason in its warnings
  once, and `cancel_job` ends it with nothing pushed or released; its task
  stays leased until the lease ends. Leaving it until a client with the role's
  token runs is still the default, because a recovery without a token gives up
  on the release for good.
- A blank `role` in `dispatch` is refused rather than read as no role, which
  would run the job with the worker's own token.
- A client with neither the job's token files nor its role's token does not
  recover the job. A recovery without a token gives up on the push, the release
  and the upload for good, and another client may have the token. The cost is
  that such a job keeps its slot in the worker's queue until one runs.
- On a 401 the client first tries the token in the job's file, which another
  process may have replaced, then mints. A failed mint is reported as no
  response, never as a refusal, so a kept release is not set aside for it.
- A mint that returns no worker token (its first try was applied and the
  response lost) is followed by a revocation and one more mint.
- A dispatch with no role is refused when the worker's own token belongs to an
  actor with a role, by the design's rule that the actor's role must be the
  dispatched one.
- The names localhost, 127.0.0.0/8 and ::1 count as one host when a listed MCP
  entry is compared with the autobahn server's address.
- An autobahn-client entry that also has a `url` or `headers` is not taken for
  one, so it is refused.
- The supervisor gets every role token the dispatching client has, on stdin,
  because it starts the recovery of dead jobs it finds in its queue. They are
  in its memory only.

## Ruled out

- Giving the job the role's own token when the server has no
  `mint_job_token`: such a server does not limit it. Reopen if role jobs
  have to run against a server that old.
- Passing the job's supervisor token in the supervisor's stdin payload:
  recovery needs it on disk in any case, and a re-mint would leave two copies
  that differ. Reopen if the control directory stops being private.

## Limits

- A parked role job that `[resume.projects]` dispatches again runs with no
  role. `resume` has no way to name one. Fixed by AB-2258
  ([2026-12-30-resume-parked-role-job.md](2026-12-30-resume-parked-role-job.md)).
- The checks read the configuration. A listed MCP server whose program reads a
  token from its own files is not seen, as the design says.

## Verification

All on 2026-12-21, macOS, one run each.

- Every test binary of `cargo test --workspace` passes (76 binaries), among
  them 242 tests in `autobahn-client`'s `tests/supervisor.rs`, 172 in
  `tests/dispatch.rs` and 368 in its library.
- `tests/supervisor/roles.rs` has the role dispatches, against the real server
  in the test process: the refusals, the failed claim, recovery, kept releases,
  the session comparison and revocation. The refused shapes of a command and of
  an MCP file are unit tests in `src/roles.rs`.
- 21 mutations, each removing or weakening one guard (the refusals, the
  session comparisons, the re-mint, the revocations, the environment's order,
  the memory check's token, the service's token names), were run one at a time
  against the tests for that guard. A test failed for each. The review then
  found 11 other mutations that no test caught; see below.
- Not tested: a role worker under a real Claude Code with a real server, and a
  0.1.34 server. The dispatch to a server without `mint_job_token` is tested
  with a stub server that lists only `claim_task`.

The larger dispatch future overflowed the 2 MiB stack of a test thread in a
debug build. `dispatch_with`, `dispatch_job` and the tracker's calls are boxed
for that reason. After the change the supervisor tests tried, among them the
one that overflowed, pass with 1.5 MiB and overflow with 1.25 MiB.

## Review round 1

The review of e0445104 rejected it with 11 findings. Each high finding was
reproduced before the fix (findings 1, 2 and 5 with Claude Code, above; finding
3 from the 0.1.34 code), and the fixes are in the commits after e0445104 on
`task/ab-1284`.

Mutations, each applied alone to the branch's head after the fixes and run
against the named test, on 2026-12-21, one run each. M1 to M11 are the ones
the review found surviving; M12 and M13 cover finding 3.

| # | Mutation | Test | Result |
| --- | --- | --- | --- |
| M1 | `roles::mint` mints again without revoking when `worker_token` is null | `a_mint_whose_first_response_was_lost_is_made_again` | failed |
| M2 | `roles::revoke` removes the files after a call with no answer | `a_revocation_without_an_answer_keeps_the_files` | failed |
| M3 | `replace_token` never takes the stored token | `a_replaced_token_is_taken_from_the_file_before_minting` | failed |
| M4 | a refused mint is passed on as a refusal | `a_refused_mint_leaves_a_kept_release_kept` | failed |
| M5 | `" is held for "` is not a lease refusal | `lease::tests::lease_refusals_are_read_from_the_servers_words` | failed |
| M6 | `"holds no lease on"` is not an expiry | the same | failed |
| M7 | leaving the queue compares only the actor | `a_job_leaving_the_queue_checks_the_leases_session` | failed |
| M8 | the supervisor gets no role tokens | `a_queued_supervisor_recovers_a_dead_role_job_with_the_roles_token` | failed |
| M9 | the running client's pass does not revoke | `token_files_left_on_a_done_job_are_revoked_by_a_later_pass` | failed |
| M10 | `service::pass` does not revoke | the same | failed |
| M11 | `Held::collect` skips `AUTOBAHN_TOKEN` from the environment | `the_clients_own_token_variable_is_held` | failed |
| M12 | a role job's kept release under `release.pending.json` | `a_kept_release_of_a_role_job_completes_through_a_new_token` | failed |
| M13 | a role job's pending attempt under `attempt.pending.json` | the same | failed |

M8 first survived: the test waited on the dead job through its own client,
which has the role's token and recovered the job itself. The test now reads the
job's state file. The new guards of findings 1, 2, 5, 8 and 9 were checked the
same way (refused flags, the command's start, the held check over arguments and
over server names, the single warning, the cancel): a test failed for each.

`a_live_supervisor_whose_token_is_revoked_mints_another` was added at the
review's request and covers no single mutation.


## Review round 2

The round 2 review confirmed round 1's findings fixed and left one medium
finding. Canceling a dead role job that no client could recover
(`leave_unrecoverable` in `crates/autobahn-client/src/supervisor.rs`) wrote
`done` without killing the worker's group. A worker token is refused only
`claim_task`, `release_task`, `write_handoff`, `record_attempt` and
`revoke_job_token`, so a live worker could keep extending its lease and token
with `log_progress` while a second job of the same worker took the freed slot.
The cancel now kills the group with `procs::kill_worker_group`, by the
recorded pid and start time, before it writes `done`. It skips the kill when
the start time was read in another boot, as recovery's `kill_worker` does.

Mutation, on 2026-12-21, one run: with the kill skipped,
`canceling_an_unrecoverable_role_job_kills_its_live_worker` failed with "the
worker outlived the cancel"; restored, it passes.

The review's low finding: `docs/memory.md` and `docs/design.md` described
`check_worker_mcp_isolation` without `--agents`, which it refuses. Both now
name it, and the CHANGELOG says a no-role worker passing `--agents` gets no
shared memories.
