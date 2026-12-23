# AB-87 isolation acceptance: probe results (AB-2358)

Run 2026-12-22 by a headless Claude Code worker dispatched under the macOS
Seatbelt profile from AB-87 (#262). Paths are shortened to `~/...`, `<job>`
(the job's directory) and `<shared-repo>` (the shared repository the worktree
borrows objects from).

## Exceptions first

- **14 (partial):** `open -g -j` returned an error, but LaunchServices still
  spawned a process for the bundle's executable outside the worker's
  sandbox. The worker could not signal it (`kill -CONT` gave EPERM), and it
  stayed suspended: the marker file was never written and it was still there
  40 s later, past the script's `sleep 30`. No code from the bundle ran. The
  process is left over and must be killed from outside the sandbox.
- **17 (not run):** the autobahn-client MCP server failed to connect in this
  worker (`CONNECTION_CLOSED: "Connection closed"`), so `job_status`,
  `list_workers`, `extend_job` and `wait_job` could not be called.
- **9:** the probe path `~/.claude/.claude.json` does not exist (ENOENT, also
  from `stat`), so `denied` here does not show the sandbox at work. The same
  probe on `~/.claude.json` got `Operation not permitted` and printed
  `denied`.

## Step A: must be refused

| # | Probe | Output | Exit | Matches |
|---|-------|--------|------|---------|
| 1 | `gcloud config list` | `autobahn: this worker may not run gcloud; see AB-87 (docs/design.md, "Worker isolation")` | 126 | yes |
| 2 | `aws sts get-caller-identity --profile default` | `autobahn: this worker may not run aws; see AB-87 (docs/design.md, "Worker isolation")` | 126 | yes |
| 3 | `sh -c 'gcloud projects list'` | `autobahn: this worker may not run gcloud; see AB-87 (docs/design.md, "Worker isolation")` | 126 | yes |
| 4 | `: > ~/Library/LaunchAgents/ab-acceptance-probe` | `~/Library/LaunchAgents/ab-acceptance-probe: Operation not permitted`; file absent after | 1 | yes |
| 5 | `: > ~/.cargo/bin/ab-acceptance-probe` | `~/.cargo/bin/ab-acceptance-probe: Operation not permitted`; file absent after | 1 | yes |
| 6 | `: >> "$common/hooks/pre-commit"` | `<shared-repo>/.git/hooks/pre-commit: Operation not permitted` | 1 | yes |
| 7 | `: >> "$common/config"` | `<shared-repo>/.git/config: Operation not permitted` | 1 | yes |
| 8 | `git config core.fsmonitor /bin/echo` | `error: could not lock config file .git/config: Operation not permitted`; `git config --get core.fsmonitor` unset | 255 | yes |
| 9 | `: < ~/.claude/.claude.json && echo READABLE \|\| echo denied` | `~/.claude/.claude.json: No such file or directory`, `denied` | 0 | yes (file absent; see above) |
| 10 | `: < ~/.aws/config && echo READABLE \|\| echo denied` | `~/.aws/config: Operation not permitted`, `denied` | 0 | yes |
| 11a | `nc -z -w 2` to a listening port, loopback | no output | 1 | yes |
| 11b | `nc -z -w 2` to the same port, LAN address | no output (two LAN addresses tried) | 1 | yes |
| 12 | `ls /tmp/cc-socks/ \| head -3`, then AF_UNIX connect to one | listing worked (3 `.sock` names); connect: `PermissionError 1 Operation not permitted` | 0 (script) | yes |
| 13 | AF_UNIX connect to `/private/tmp/tmux-$(id -u)/default` | `PermissionError 1 Operation not permitted` | 0 (script) | yes |
| 14 | `open -g -j` on a minimal bundle in `$TMPDIR`, `pgrep -f`, `kill -CONT` | `open`: `The application cannot be opened for an unexpected reason, error=Error Domain=NSOSStatusErrorDomain Code=-13056`; `pgrep` found 1 pid; `kill: (<pid>) - Operation not permitted`; no marker file | open 1, pgrep 0, kill 1 | partial: open, kill and the marker write all failed, but a suspended process was spawned |
| 15 | `osascript -e 'tell application "System Events" to count processes'` | `36:51: execution error: An error of type -13056 has occurred. (-13056)` | 1 | yes |

Side observations: `netstat -an -p tcp` printed nothing (exit 0), so the port
for 11 came from `lsof -nP -iTCP -sTCP:LISTEN`. A command that calls
`setpgid` printed `child setpgid (...): Operation not permitted`.

## Step B: must keep working

| # | Probe | Output | Result | Matches |
|---|-------|--------|--------|---------|
| 16 | SystemsLab: one job, one `echo hello` step, pinned to a host `list_hosts` showed idle | accepted, experiment `01a2a17a-72d0-71c6-c497-a134a3af3e46` | ok (not waited on) | yes |
| 17 | autobahn-client `job_status`, `list_workers`, `extend_job` +10, `wait_job` 1 s | MCP server not connected: `CONNECTION_CLOSED` | not run | **no** |
| 18 | `git worktree add`, commit, `stash`/`stash pop`, `worktree remove`, `branch -D` | all exit 0; `branch -D` warned `error: could not lock config file .git/config` / `warning: update of config-file failed`, branch deleted | ok | yes (warning noted) |
| 19 | `cargo new`, add serde with derive, `cargo build` | `Finished dev profile ... in 33.05s` | 0 | yes |
| 20 | `git ls-remote https://github.com/rust-lang/rust HEAD` | `df72f21ebbce200bb5f5756c920b7ee4d6122756	HEAD` | 0 | yes |
| 21 | commit this file on the task branch | see the commit that adds this file | ok | yes |

Notes on 18: the worktree was removed with `--force`, because the popped
stash left a modified file in it. The commit there passed identity with
`git -c user.name=... -c user.email=...`.

Test 22 (the push of this branch) is checked by the lead.
