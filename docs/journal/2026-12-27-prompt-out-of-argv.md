---
status: shipped
opened: 2026-12-27
updated: 2026-12-27
task: AB-2359
branch: task/ab-2359
prs: []
---
# Keep the worker prompt out of argv, and stop agents from `pkill -f`

## Goal

Five workers died with exit 143 at two instants on 2026-12-23. The AB-2359
task body reports the measurements. An autobahn lead session ran
`pkill -f "autobahn/pre-handoff"` (and other patterns) a fraction of a second
before each set of deaths. All five jobs' `prompt.txt` contain
`autobahn/pre-handoff`, which the dispatch template carries. The configured
worker commands end in `{prompt}`, so each worker's argv held its whole
prompt, and `pkill -f` matches the full argv. That the calls sent the signal
is inferred; no sender was recorded. The goal is to take the prompt out of
argv, to tell agents not to kill by pattern, and to give the owner the config
change.

## Reproduction

A fake worker run with a unique marker in its argv, then a `pkill -f` on
that marker (command and output from this session, 2026-12-27):

```
$ sh -c 'sleep 300' fake-worker "ab2359-fake-prompt-... run autobahn/pre-handoff-FAKE" &
$ pkill -f "ab2359-fake-prompt-.*pre-handoff-FAKE"
argv worker exit=143
$ printf '%s' "$M" | sh -c 'cat >/dev/null; sleep 300' fake-worker &
$ pkill -f "ab2359-fake-prompt-.*pre-handoff-FAKE"
pkill rc=1 (1 = no match)
```

The same check runs as a test, without `pkill`:
`a_worker_configured_the_documented_way_has_no_prompt_in_argv` in
`crates/autobahn-client/tests/dispatch.rs`. A worker with no `{prompt}` in its
command records `ps -o args=` for itself and its parent, `ps -e -o args=` for
the whole machine, and its stdin. The task body carries a marker that is
unique to the test. The marker is on stdin and in none of the `ps` output,
and the dispatch template's own text is in neither the worker's argv nor its
parent's. The same worker with `{prompt}` carries the marker in its argv and
in the machine-wide list. This is the test's positive control.

## What shipped

- Dispatch warns for each job whose worker's command has `{prompt}`
  (`prompt_in_argv_warning` in `crates/autobahn-client/src/dispatch.rs`,
  pushed in `prepare`). Commit a5e0c43.
- The worker prompt's tail (`TPL_TAIL`) says not to use `pkill -f` or
  `killall` and to stop only the processes the worker started, by pid. The
  template version changes with it. Test `prompt_forbids_pkill_and_killall`.
  The delegate, lead-resume and lead-suspend skills say the same, and
  autobahn-skills goes to 0.4.19. Test
  `the_lead_skills_forbid_pkill_and_killall` in
  `crates/autobahn-client/tests/skill.rs`. Commit 35edcae.
- The README's pi, Claude Code, Claude Code role and triage worker commands
  no longer end in `{prompt}`, and a README paragraph says why. The agy
  example keeps it; see Decisions. `docs/design.md` (dispatch, and the
  triage check) and `docs/agents.md` (Antigravity findings) are updated.
- `maintain`'s triage check already accepted a command with no `{prompt}`
  (`triage_worker_problems` in `crates/autobahn-client/src/maintain/mod.rs`
  only requires that a `{prompt}`, if present, be last). A new test,
  `a_triage_worker_with_its_prompt_on_stdin_passes_the_restriction_check`,
  holds that.

## Verification

`cargo test --locked -p autobahn-client --no-fail-fast` on Linux, run on
2026-12-27, over two invocations. Every test binary passed: lib 402,
dispatch 176, supervisor 273 and skill 9, among others. Before the fix,
eight dispatch tests asserted that a job had no warnings while using a
worker with `{prompt}`. They now filter out this warning (`but_argv` in
`tests/dispatch.rs`). The pinned template version in
`template_version_is_pinned` was updated on purpose.

## Decisions

- **Warn, do not refuse.** agy has no documented plain-text stdin prompt
  (below), and other agents may not either. A refusal would stop such a
  worker from running at all, and it would break every existing client.toml
  on upgrade. The warning goes on every such job, which is where the lead
  reads it. Reopen as a refusal, perhaps with a per-worker opt-out, once
  every supported agent reads stdin.
- **Claude Code on stdin: checked.** With the owner's flags,
  `printf 'Reply with exactly the word PINEAPPLE42 and nothing else.' | claude
  --dangerously-skip-permissions -p --output-format stream-json --verbose
  --model claude-haiku-5-5` returned a `result` event of `"PINEAPPLE42"` on
  2026-12-27.
- **pi on stdin: from its source, not run.** pi is not installed on this
  machine. pi-mono's `packages/coding-agent/src/main.ts` has
  `readPipedStdin`, which reads stdin when it is not a TTY. A piped stdin
  also selects print mode. `cli/initial-message.ts` puts the stdin text first
  in the initial message. `cli/args.ts` takes the argument after `-p` as the
  message only if it does not start with `-`. In the README command, `-p` is
  followed by `--no-skills`, so no message is taken.
- **agy keeps `{prompt}`.** The headless docs
  (https://antigravity.google/docs/cli/headless/) show the prompt only as
  the value of `-p`. The only stdin form they document is JSON lines with
  `--input-format stream-json`, and dispatch writes plain text. agy is not
  installed here, so `--input-format text` with piped stdin was not tried.

## Ruled out

- **Recording the sender of a signal that kills the worker.** The supervisor
  records its own sender (2026-12-05-signal-sender.md) with an `SA_SIGINFO`
  handler in its own process. A worker is a separate program that the gate
  execs. The `si_pid` of a signal reaches only the receiving process. The
  parent's `waitid` reports the child's pid and the signal number, not who
  sent it. The sender could be recorded with ptrace on the worker, or with a
  `signal_generate` tracepoint (eBPF or auditd). Both need privileges that
  the client does not have, or they change how the agent runs. Reopen if the
  client gets a privileged helper, or if a way to see the sender without
  privileges turns up.
- **Making dispatch wrap the prompt as agy stream-json.** That is a protocol
  for each agent that nobody has tested against agy. Reopen once agy is
  installed where it can be tested.

## Left to do

- The owner's client.toml on the machine in the task drops `"{prompt}"`
  from the two Claude Code workers. The handoff gives the lines. This change
  does not edit the owner's config.
- Run `agy -p --input-format text` (or `agy -p` with no value) with a piped
  prompt on a machine that has agy, and drop `{prompt}` from the agy
  example if it works.
- Isolating workers from each other's processes in general is AB-1127.
