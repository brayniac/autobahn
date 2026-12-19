---
status: shipped
opened: 2026-12-19
updated: 2026-12-19
task: AB-1393
branch: task/ab-1393
prs: [251]
---
# Record the agy model id, not the name agy shows

## Goal

An interactive Antigravity (`agy`) session that claims a task and records a
handoff through the `autobahn-client` MCP server recorded the *display* name
agy shows its model: the AB-533 round trip of 2026-12-14 wrote "Gemini 4
Hydrogen (High)" as the model of both its claim and its handoff, where every
other agent records an id (`docs/agents.md`, "Antigravity as a worker: what
was tried", from the AB-79 notes). Record the id, so the scorecard, the usage
rows and a model comparison name one model once. Prior work:
`docs/journal/2026-12-15-agy-token-usage.md` and
`docs/journal/2026-12-18-agy-session-id.md`, which read the same stream for
the usage counts and the conversation id.

## Where the id is

Three places were checked for what agy reports, on the machine's own
`agy` (2026-12-19):

- MCP request metadata: agy sends no model in a call's `_meta`. Only Codex
  sends one, in `_meta["x-codex-turn-metadata"].model`
  (`crates/autobahn-client/src/mcp.rs`, `codex_model`).
- The environment of the MCP server agy starts: no model variable. The
  strings of the binary name `ANTIGRAVITY_CONVERSATION_ID` and
  `ANTIGRAVITY_ROOT_CONVERSATION_ID`, and nothing with a model in it
  (`strings -a ~/.local/bin/agy | grep -o 'ANTIGRAVITY_[A-Z_]*'`).
- `agy models`: prints the mapping, one `<id>\t<display name>` row per model
  on stdout ("Fetching available models..." goes to stderr), in about 0.9 s
  on a signed-in machine. That is the only place the id is reachable, and the
  list is the server's own: it carries both the Gemini rows and the
  `claude-*` rows agy routes to.

## What landed

- `crates/autobahn-client/src/agy_models.rs`: `parse_models` reads the rows
  of `agy models` (a line with no tab, or an empty id or name, is not a row);
  `resolve` maps a name to an id (id, then the list's display column
  ignoring case, then the id's text with non-alphanumerics and case ignored,
  digits kept and then dropped), and gives up rather than guess when nothing
  or more than one row matches; `looks_like_display_name` says when a value
  is worth mapping at all; `model_id` is the entry point and keeps the
  session's own text whenever the id is not known; the list is fetched at
  most once per 30 min per process, with a 10 min wait before retrying a
  fetch that returned nothing and a 20 s bound on the call.
- `crates/autobahn-client/src/mcp.rs`: `model` takes this client's agent and
  resolves the result, so `pickup`, `checkpoint` and `complete` record the id
  for an Antigravity session; `select_attempt` does the same through
  `agy_models::model_id`. A Codex `_meta` model still wins over the argument,
  as before, and is not mapped. The `model` argument docs of `pickup`,
  `checkpoint` and `complete` now ask for the id from `agy models`.
- `crates/autobahn-client/tests/handoff.rs`: `stdio_calls` gained
  `stdio_calls_as`, which runs the client with a given `--agent` and token and
  can prepend a directory to its `PATH`.
  `an_agy_session_records_the_model_id_not_the_name_agy_shows` runs the client
  over stdio as `--agent antigravity` against a real server, with a stand-in
  `agy` on `PATH`.

Nothing changed for a headless worker: dispatch and the supervisor record the
`model` of its `client.toml` entry, which is already an id
(`crates/autobahn-client/src/dispatch.rs`, step 6; `supervisor.rs::load`), and
the AB-544 attempts named in `docs/agents.md` show it.

## Decisions

- **Map it in the client, not the server.** The server has no agy and no
  reason to learn one; the client runs on the machine of the `agy` that
  started it, which is the only place `agy models` answers.
- **Ask agy for the list, do not keep a table in the tree.** agy renames its
  models: the name AB-533 recorded ("Gemini 4 Hydrogen (High)") is no longer
  what `agy models` prints for `gemini-4-hydrogen-high` ("Gemini Hydrogen
  (High)", 2026-12-19). A built-in table would go stale at exactly the moment
  this matters, when a model is new or renamed. The older name still maps,
  because the id kept the digit that name quoted.
- **Only an Antigravity session pays for the lookup.** `is_antigravity`
  matches what `scripts/connect-agent agy` registers
  (`autobahn-client --agent antigravity`) and the CLI's own name, and
  `looks_like_display_name` keeps an id from starting a fetch, so a session
  that passes its id costs nothing. Other agents' model text is never
  rewritten: `gpt-6.1-sol` and `claude-opus-5-5` are recorded as given.
- **Keep what the session gave when no single id is known.** A fetch that
  fails, a model agy added an hour ago or a name two rows share must not
  cost the handoff its model field; the recorded value is what every agent
  recorded before this change, and `tracing::warn!` says why.
- **The digit is dropped last.** Matching `gemini-4-neon-high` on
  "Gemini Neon (High)" needs case, punctuation and digits ignored; doing the
  digits last means a name that quotes one id is never read as a neighbour's
  (`a_name_is_matched_on_the_id_when_the_list_no_longer_shows_it`).
- **A stand-in `agy` in the test, on `PATH`.** One row of its list is
  invented, so the test cannot pass on the machine's own list. That matters
  here: with the stand-in left off `PATH` the test not only goes red, the real
  CLI runs and writes under `$HOME`, which the test-hygiene check reports
  (`test-support/hygiene.rs`).

## Ruled out

- **Tell the model to pass its id and trust it.** The `model` argument is
  what the model writes; the AB-533 session wrote the name it was told, and
  an instruction cannot be checked. Kept as a nudge in the argument docs, not
  as the mechanism. Reopen only if agy starts sending the id itself.
- **Read the id from the stream-json `init` event** (`init.model`, see
  `docs/journal/2026-12-18-agy-session-id.md`): that stream exists only for a
  headless `agy -p --output-format stream-json` run, whose stdout the
  supervisor already has and which already records the id. An interactive
  session writes no stream the client can read. Reopen if agy ever names its
  interactive stream somewhere documented.
- **Read the id out of agy's own conversation state** under
  `~/.gemini/antigravity-cli/conversations/*.db`: undocumented, a per-run
  SQLite file, and the client cannot tell which conversation its session
  belongs to. Reopen if `agy models` stops answering.
- **Refuse a claim or handoff whose model is not an id.** The handoff is the
  work's record; losing it to save a tidy model field is the wrong trade.
- **Correct the server instead** (`autobahn-admin attempt-set-model`,
  `docs/journal/2026-12-04-attempt-set-model.md`): that repairs one attempt's
  row after the fact and does not touch claims or handoffs.

## Verification

- `cargo test -p autobahn-client --lib agy_models`: 8 tests — the rows of
  `agy models` and the lines that are not, a display name of today and of
  AB-533, a name mapped on the id when the list no longer shows it, an id
  mapping to itself, no row and two rows not guessed, which values look like
  a name, and the agent names matched.
- `cargo test -p autobahn-client --test handoff`: 29 tests, including the new
  round trip (5 rounds, each a `pickup` and a `checkpoint` with release; both
  the recorded handoff and the `task_claimed` history entry are read back, and
  the stand-in counts how often it was asked, which the whole session answers
  with once).
- Mutations, each seen red and reverted: (1) `model_id` returns what it was
  given (the round trip records the names); (2) the stand-in not put on
  `PATH` (red, and the run writes into `HOME`, which hygiene reports);
  (3) the digits-dropped match pass removed
  (`a_name_is_matched_on_the_id_when_the_list_no_longer_shows_it`);
  (4) mapping applied to `checkpoint` but not `pickup` (the claim assertion);
  (5) the cached list never treated as fresh (the stand-in is asked 8 times,
  once per call that named a model, against the 1 recorded).
- `cargo fmt --all -- --check` clean; `cargo clippy --locked --workspace
  --all-targets -- -D warnings` clean; `.autobahn/pre-handoff` clean.

## Left to do

- The lead may want the earlier agy rows corrected: AB-533's handoff and any
  later interactive run that recorded a display name. Claims and handoffs
  carry the text as given; `attempt-set-model` covers only an attempt.
- `agy --effort` is not recorded anywhere. A tier is part of the id here
  (`-high`, `-low`), but an effort setting that is not the model's default
  would not show in the id; docs/agents.md does not say what agy reports then.
- Nothing checks that a `client.toml` worker's `model` is an id rather than a
  name. A name there is recorded as it stands. Reopen if a headless attempt
  is ever seen with a display name.
