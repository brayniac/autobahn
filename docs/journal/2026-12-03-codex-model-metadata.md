---
status: shipped
opened: 2026-12-03
updated: 2026-12-03
task: AB-93
branch: task/ab-93
prs: [28]
---
# Codex's model from tool-call metadata

Status: shipped. `autobahn-client` records
`_meta["x-codex-turn-metadata"].model` as the claim's and the handoff's model
on `pickup` and `checkpoint`, in place of any `model` argument, the same way
AB-71 handled the session id
([2026-12-02-codex-connect-defaults.md](2026-12-02-codex-connect-defaults.md)).

## Goal

Codex sends its model with every MCP tool call (codex-cli 0.173.0; the
metadata AB-71 captured has `gpt-6.1-sol`, in the `codex_meta` fixture in
`crates/autobahn-client/tests/handoff.rs`, added in a44f3fa, #16). The
`model` argument Codex agents passed was `gpt-6` in AB-10 and AB-90 runs
and `gpt-6.2` in AB-89's handoff (AB-10: handoff 01a23828 on AB-68, in
[2026-12-02-codex-round-trip.md](2026-12-02-codex-round-trip.md); AB-89:
handoff 01a2394e; AB-90: handoff 01a23969). Record the metadata's model, or
record why not.

## What changed

- `crates/autobahn-client/src/mcp.rs`: `codex_model` reads the key; `model`
  returns it, else the non-empty `model` argument. `pickup` and `checkpoint`
  pass `model(p.model, &ctx)`. The parameter doc comments and the server
  instructions say the metadata takes precedence.
- `crates/autobahn-client/tests/handoff.rs`:
  `a_codex_model_in_the_request_metadata_is_recorded` runs the client over
  stdio for six rounds (metadata only, metadata and an argument, argument
  only, empty argument, argument with an empty metadata model, neither) and
  checks each handoff's and each claim's `agent.model`.
- docs/agents.md ("Codex headless") and docs/design.md (Handoffs).

The code, test and docs/agents.md paragraph were written by the pi-local
worker (Inkling 2 Mini) in 7cad45d; the design.md line and this entry were
added in review.

## Verification

`cargo test -p autobahn-client --test handoff --locked a_codex_model` passes.
Mutations of `crates/autobahn-client/src/mcp.rs`, each of which failed it
(vectors are the recorded models, in round order):

| Mutation | Failing assertion | Recorded |
| --- | --- | --- |
| `model` ignores the metadata | handoffs | `[Null, "guessed", "given", Null, "given", Null]` |
| argument first, metadata only when the argument is absent | handoffs | `["gpt-6.1-sol", "guessed", "given", Null, "given", Null]` |
| `pickup` passes `p.model` unchanged | claims | `[Null, "guessed", "given", "", "given", Null]` |

No Codex run exercised this; only the test covers it.

## Decisions

- The metadata takes precedence over the argument, as for the session id: the argument
  is what the model guessed, and the metadata is set by Codex. Reopen if the
  metadata's model turns out wrong for some thread kind.
- Not limited to `--agent codex`: the `x-codex-` prefix marks the key as
  Codex's, and no other client is known to send it. The key's shape comes
  from AB-71's capture; no OpenAI documentation of it was found (searched
  2026-12-03), so a Codex release could change it without notice.

## Ruled out

- Filling the model only when no argument is given: in AB-89 and AB-90 the
  argument was present (`gpt-6.2`, `gpt-6`) and differed from the
  `gpt-6.1-sol` in the metadata AB-71 captured (the `codex_meta` test
  fixture, a44f3fa); the metadata of the AB-89 and AB-90 runs was not
  captured. Reopen if the
  metadata proves less reliable than the argument.
- Reading the model from the client's environment: on 0.173.0 a stdio MCP
  server gets no `CODEX_*` variable (AB-71's probe, for the session id; not
  re-probed for the model).

## Left to do

Nothing.

## Open questions

- Whether sub-agent or forked Codex threads send the same model in the
  metadata. Unchecked, as for the session id.
