---
status: open
opened: 2026-12-25
updated: 2026-12-25
task: AB-2509
branch: task/ab-2509
prs: []
---
# Worker isolation on Linux: design

## Goal

Give Linux dispatch machines the isolation AB-87 gives macOS workers
(`docs/journal/2026-12-22-worker-isolation.md`). Today `[isolation]` on Linux
refuses every dispatch it applies to, because `sandbox::prepare_job` requires
`/usr/bin/sandbox-exec`, and with it off a Linux worker has the user's full
access. The design is the AB project doc `design/worker-isolation-linux`
(version 1); this entry records the reasoning and what was measured. No code
changed.

## Current result

Outcome open: a proposal for the owner. Recommended v1: a new
`autobahn-client sandbox-run` wrapper that makes a user, PID and mount
namespace, mounts its own `/proc`, drops capabilities, sets `no_new_privs`
and applies a Landlock ruleset; the supervisor's git runs under it, and the
push goes through a verified bundle into a supervisor-owned repository.
Implementation tasks AB-2516 (wrapper and ruleset), AB-2517 (bundle push),
AB-2518 (dispatch integration and self-test) and AB-2519 (acceptance from a
real dispatch) are in backlog.

## Measured

On a Linux dispatch machine (Debian 13 with a trixie-backports 7.2 kernel),
read-only, plus forked children that Landlock-restricted themselves:

- Landlock ABI 10; the kernel accepts fs rights 0 to 16 (16 is
  `LANDLOCK_ACCESS_FS_RESOLVE_UNIX`), TCP and UDP rights, and both scopes.
- In the child: a canary outside the allowed trees gave `EACCES` on read
  and was `stat`-able; hard link `EXDEV`; pathname unix socket connect was
  allowed until bit 16 was handled, then `EACCES`; abstract socket, signal
  and ptrace `EPERM`; `/proc/<parent>/environ` `EACCES` but `cmdline`
  readable; own `cgroup.procs` write `EACCES`; a mount in a new user and
  mount namespace `EPERM`.
- Unprivileged user namespaces on; bubblewrap not installed; systemd 257's
  user manager running, but the job's environment has no bus variables.

The doc's section 1 has every command and result.

## Decisions

- Landlock in-process over bubblewrap: no install, no privilege,
  irrevocable, and it composes with the existing `exec-worker` start gate.
- A PID namespace per sandboxed command instead of a port of the macOS
  stopped-process sweep: everything the command starts dies with the
  namespace's init, and its own `/proc` hides other processes' command
  lines, which Landlock alone does not.
- The bundle push, because Landlock cannot re-deny the clone's `.git/config`
  and hooks inside the writable worktree.
- Refuse dispatch on kernels without `RESOLVE_UNIX` (stock Debian 13's 6.12,
  inferred): there, the session bus, ssh and gpg agents and tmux would be
  reachable, and the session bus can start processes outside any sandbox.

## Ruled out

- systemd-run user units as the sandbox: the worker would leave the
  supervisor's process tree, the supervisor would need the session bus, and
  `IPAddressDeny=` needs cgroup BPF the user manager cannot attach. Reopen
  for a memory cap only.
- seccomp as the main mechanism: it cannot filter by path. Kept as a later
  layer (keyrings).
- bubblewrap for v1: not installed, and weaker than Landlock on TCP. Reopen
  when a machine without `RESOLVE_UNIX` must sandbox, or for read-only binds
  inside the job directory.

## Left to do

The owner's answers to the doc's six open questions, then AB-2516 to
AB-2519.
