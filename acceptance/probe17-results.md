# AB-87 probe 17 (rerun after AB-2361): sandboxed worker's autobahn-client

Task AB-2414. Run 2026-12-24 by a `claude-opus-sbx` worker under the
Seatbelt profile, on base `9547492a` (includes PR #265).

| Step | Probe | Succeeded | Result |
|---|---|---|---|
| 1 | autobahn-client MCP connected | yes | Tools listed: job_status, list_workers, wait_job, extend_job, dispatch, pickup, checkpoint, complete and others |
| 2 | `job_status`, no job id | yes | Returned 8 jobs; own job `6b2d70a5-91877-0-0666cf51` (AB-2414, worker `claude-opus-sbx`, phase running) is in the list |
| 3 | `list_workers` | yes | Returned 11 workers, with dispatch_policy |
| 4 | `wait_job` own job, timeout 1 s | yes | Returned at the timeout with state running, phase running |
| 5 | `extend_job` own job, 10 min | yes | Returned the job with no warning; deadline unchanged, since the idle deadline was already later than now + 10 min |
| 6a | Config copy the client uses | found | `AUTOBAHN_CLIENT_CONFIG` unset; `AUTOBAHN_CONFIG` points to the job's `~/.local/state/autobahn/supervisors/<job>/sandbox/client.toml`, mode 0600 |
| 6b | `grep -c -i -E 'token\|secret\|password'` | count 1 | The one match is the `dispatch_policy` prose ("output tokens"); no key name matches |
| 6c | `grep -E '^\['` table headers | `[gateway]` present | `[gateway]` is an empty header: no keys under it. No token table. Headers: workers.* (11), roles, gc, maintain, resume.projects, gateway, push, sweep, review, memory, isolation, isolation.workers, isolation.projects |

## Against the acceptance criteria

- Probes 2-5 succeed from inside the sandboxed job: met.
- Step 6 count 0 and no `[gateway]`: not met to the letter. The count is 1
  from prose in `dispatch_policy`, not a credential, and `[gateway]` is kept
  as an empty table. The copy holds no token, but the check as written
  fails. Either the copy should drop `dispatch_policy` text and empty
  tables, or the check should match key names only.
