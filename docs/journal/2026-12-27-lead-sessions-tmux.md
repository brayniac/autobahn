---
status: shipped
opened: 2026-12-27
updated: 2026-12-27
task: AB-2513
branch: task/ab-2513
prs: []
---
# Automatic lead sessions: the client's `[leads]` loop in tmux

## Goal

The client service launches a lead session for a project when the server
says it needs one, and manages it in tmux: start, watch, wind down,
classify the end, respawn. Design: AB project doc
`design/lead-sessions-in-tmux`, version 8, sections 1 (hysteresis), 2, 3,
4, 7 (registration, client side), 8 and 9. It builds on the lead lease
(AB-2510, `docs/journal/2026-12-25-lead-lease.md`), `lead_demand` (AB-2511,
`2026-12-25-lead-demand.md`), the client registry (AB-2531,
`2026-12-26-client-registry-lead-placement.md`), owner questions (AB-2529,
`2026-12-26-owner-questions.md`) and the unattended skill rules (AB-2512,
`2026-12-27-lead-skills-lease-unattended.md`).

## What changed

- `crates/autobahn-client/src/config.rs`: `LeadsConfig` and `LeadProject`
  (`[leads]`, `[leads.projects.<KEY>]`), shaped like `ResumeConfig`, with
  the defaults of the design.
- `crates/autobahn-client/src/leads/`: `mod.rs` (the loop, `Loop::round`,
  `run_every`, notices, log sweep), `decide.rs` (the pure launch decision),
  `state.rs` (the files under `<state_dir>/leads/<KEY>/`), `server.rs` (the
  `LeadServer` trait and its tracker implementation), `tmux.rs` (the `Mux`
  trait and real tmux on `<state_dir>/leads/tmux.sock`), `registry.rs`
  (client id, tags, facts, the unsandboxed-worker check) and `cli.rs`
  (`autobahn-client leads`).
- `crates/autobahn-client/src/service.rs`: `spawn_loops` spawns
  `leads::run_every`; the sweep removes old scrollback logs.
- `crates/autobahn-client/src/notices.rs`: lead notices are reported.
- Skills (`plugins/autobahn-skills`, 0.4.21): after `lead-suspend` an
  unattended lead ends its turn; the client exits the CLI.
- Docs: `docs/design.md` "Lead sessions in tmux (AB-2513)" under "The client
  service"; README "Automatic lead sessions".

Commits 451d6de (the loop), 9739bf9 (tests), and the docs commit of this
branch.

## Decisions

- **The loop's I/O is behind three traits** (`LeadServer`, `Mux`, `Clock`)
  so the decision logic, the live reload and the respawn rules are tested
  with fakes (`leads/tests.rs`), and one integration test runs real tmux.
- **Wind-down state is on disk too** (`current.wind_down`,
  `current.exit_sent_ms`), beyond the design's `current`: a service
  restarted mid-wind-down carries on instead of starting it again.
- **The client types `/exit`.** AB-2512 asked whether an agent can run
  `/exit` in Claude Code. It cannot: built-in slash commands are typed by
  the person; an agent's tools do not include them, and an interactive
  session does not end when a turn ends. So when `lead_demand` shows the
  session released its lease and the pane is idle at its prompt, the
  client types `/exit`, and kills the session `suspend_grace_minutes`
  later. The skills now say "end your turn". This answer comes from how
  Claude Code's tools work, not from a test against a live Claude Code
  session; reopen if a Claude Code release lets an agent exit.
- **Clean classification** reads `lead_demand`: exit status 0 (or killed),
  `last_release` names the session at or after its start with a handoff
  path, `last_end` is that release, and `lead_usage_mark` has a mark for
  the session. Check (a) of the design ("a handoff doc written by this
  profile's actor after the start") is the release's `handoff_path`, not a
  read of the doc.
- **Server timestamps are whole seconds**, so comparisons with the
  session's start, and the "only reasons newer than the suspend" filter,
  are made at second precision. The first real-tmux run classified a clean
  suspend as died before this (the release in the launch's second).
- **A wind-down never types into a busy pane**: idle is the screen
  unchanged across two reads 30 s apart, a `>` or `❯` prompt in the last
  lines and no "esc to interrupt". A pane never idle is killed after twice
  `suspend_grace_minutes`, so a stop always ends.
- **`max_concurrent` lowered** winds the newest leads down; the "cap"
  wind-down of design section 3 is read as that (the daily cap can only be
  reached at a launch).
- **The owner's "disable"** writes `<KEY>/disabled`; the client does not
  edit client.toml. `leads reset` removes it.
- **`record_lead_usage`'s `lease_renewed`** (AB-2511 review): the loop
  never reads it, so `false` is never taken as "lost". The loop renews
  nothing itself; the lead does.
- **`lead_demand` is called over MCP**, so the HTTP form's `finished=`
  timestamps, which need percent-encoding (AB-2511 review), are not sent.

## Ruled out

- **Watching client.toml in the service's `Watch`** (design section 2):
  each round already reads `Dispatcher::current_config()`.
- **Setting `remain-on-exit` after `new-session`**: a command that exits at
  once would take its pane and scrollback with it. The options are set on
  the dedicated server in the same tmux call, before the session.
- **Launching the stub lead with `--session-id` in tests**: the flag is
  added only when the program's name is `claude`, so a stub or another CLI
  gets the prompt alone.

## Verification

- `cargo test -p autobahn-client --lib leads`: 38 tests, all passing, among
  them the acceptance's decision and live-reload cases.
- `cargo test -p autobahn-client --test leads`: 2 tests with a real tmux
  3.5a and a real server, passing on Linux: a launch, a clean and a died
  exit with saved scrollback; the service binary SIGKILLed with its process
  group while a lead runs, the lead alive, a second service adopting it and
  winding it down on `leads stop`.
- `the_leads_tmux_socket_is_unreachable_from_a_sandboxed_job` in
  `crates/autobahn-client/tests/sandbox/macos.rs` is macOS only and was not
  run: the work was done on Linux.

## Left to do

- Run the macOS socket test on a Mac. It runs the generated profile under
  `sandbox-exec` with a live leads tmux server, not a full dispatch.
- `service uninstall` does not exist, so nothing winds leads down before
  a unit is removed; `leads stop` or turning `[leads]` off does.
- `leads check KEY` does not launch a lead and report what it saw (design
  section 9); it reports configuration and the server's view.
- `experiment_returned` demand: the loop sends no finished experiments.
- A quota message in the pane stopping launches for the UTC day (design
  section 9) is not implemented.
- `leads reset` leaves an open keeps-dying question on the server; it says
  so and names `withdraw_question`.
