---
status: open
opened: 2027-01-01
updated: 2027-01-01
task: AB-5981
branch: task/ab-5981
prs: []
---

# Session tokens 1: what Claude Code's MCP page leaves open about headersHelper

## Goal

Check five things the session-token design (`docs/design.md`, "Session
tokens (AB-4964)", section 3; [the design
entry](2027-01-01-session-tokens-design.md)) takes from Claude Code's MCP
page (<https://code.claude.com/docs/en/mcp>, "Use dynamic headers for
custom authentication") or needs and the page does not say, for a
user-scope (`.claude.json`) `http` entry:

1. the helper runs with no trust prompt, interactively and with `-p`;
2. the process chain from the helper up to `claude`, with each process's
   name, `argv[0]` and executable;
3. what a session does when the helper exits non-zero, prints nothing or
   times out, at start and after a 401;
4. whether `${VAR}` with a name of our own expands in a user-scope entry's
   `headers` (the fallback wrapper's way);
5. whether the helper inherits the session's environment, in particular
   `AUTOBAHN_TOKEN_FILE`.

The owner chose to run this before deciding on the rest of the design
(AB-4964#q2, 2027-01-01). Outcome: found on Linux with Claude Code
2.1.358; the macOS half is open (below).

## How it was probed

`scripts/probe-headers-helper` (Python 3, stdlib only). It:

- makes a throwaway profile: `CLAUDE_CONFIG_DIR` and `HOME` in a temp dir,
  `.claude.json` with `hasCompletedOnboarding`, the dummy API key approved,
  the work folder trusted (or not) and one user-scope `http` server
  `probe`. No login or credentials file is copied;
- runs one local HTTP server that is both the MCP server (it logs every
  request's method and `Authorization` header, 401s a request without a
  `Bearer dummy-probe...` value, and can 401 the next `tools/call`) and a
  fake Anthropic Messages API (`ANTHROPIC_BASE_URL`, key
  `sk-ant-api03-dummy-probe-...`) whose "model" calls the probe tool. So no
  logged-in session is needed for any finding. For the interactive
  rejection runs it also answers 401 on every other path without a good
  bearer, as the autobahn server does
  (`crates/autobahn-server/src/api.rs:130-143`);
- writes a `/bin/sh` helper that logs its pid, process group, the ppid
  chain up to the script's own process (`/proc` on Linux, `ps` on macOS)
  and the names, not the values, of its environment, then acts from a
  per-run sequence (`ok`, `fail` = exit 1, `empty` = exit 0 with no output,
  `sleep` = 20 s, `reject` = a bearer the server refuses) and prints
  `{"Authorization": "Bearer dummy-probe-helper-<n>"}`;
- runs `claude -p` for each `-p` scenario with a minimal environment (the
  caller's `PATH`, `SHELL`, `LANG`, `USER`, `TMPDIR`, plus dummy
  `AUTOBAHN_TOKEN_FILE`, `AUTOBAHN_TOKEN` and `PROBE_PLAIN_VAR`), and
  `claude` interactively on a pty for the trust runs and the rejection
  runs, typing a prompt and `/mcp reconnect probe` where a run needs them;
- after each scenario reports, and removes, a credentials file the run
  left in the profile;
- with the failure scenarios off (the default on macOS), answers a request
  with no `Authorization` header 404 instead of 401, so that no OAuth
  discovery follows ("macOS" below);
- prints each finding as FOUND or OPEN. A finding's title is the claim;
  FOUND needs every run it rests on to have run and shown it, and OPEN
  names what is missing. With a stub `claude` that only exits 0 all five
  are OPEN. It exits 0.

The output prints the home directory as `~` and the temp dir as `<tmp>`.
Ctrl-C or SIGTERM kills every process group the script started, waits for
them, and removes the temp dir; both were tried on Linux mid-run and left
no process and no directory.

Two things about `-p` shaped the probe. It sends its first model request
before the MCP server has connected (the `init` event shows the server
`pending`), and the tool list is fixed per request; so while the tool is
missing the fake model runs `sleep 3` with Bash, at most 3 times (5 for the
start-failure cases, to outlast the 10 s limit). And `ENABLE_TOOL_SEARCH`
is `false`, so the MCP tool is in the request's tool list rather than
behind tool search.

## Findings (Linux, Claude Code 2.1.358)

Round 1 (aaf78614) concluded that a helper failure is never retried and
that `mcp-header` should therefore print whatever token it has. The review
of PR #372 showed that a failing helper and a rejected header differ at
session start, and round 2 (this) probed both; the conclusion is corrected
below and in the design.

1. **No trust prompt of its own at user scope.** With `-p` the helper ran
   once and the tool call succeeded, with no prompt, in a trusted folder
   and in one not trusted: `-p` shows no dialog and runs the helper at
   once. Interactively, in a trusted folder, the helper ran at start and
   the screen showed no prompt of any kind. In a folder not yet trusted,
   Claude Code shows its ordinary folder trust dialog ("Trust this
   folder?"), and the helper did not run while it was on screen (8 s); it
   ran once "Yes, I trust this folder" was chosen, with no further prompt.
   So the folder trust dialog gates a user-scope helper interactively only.
2. **Chain.** helper (`name=helper.sh`, `argv0=/bin/sh`, exe
   `/usr/bin/dash`) <- `sh` (`argv0=/bin/sh`, exe `/usr/bin/dash`) <-
   `claude` (`name=claude`, `argv0=~/.local/bin/claude`, exe
   `~/.local/share/claude/versions/2.1.358`). The same interactively. The
   shell is `/bin/sh` even with `SHELL=/bin/bash`. The nearest ancestor
   that is not a shell is `claude`; its process name is `claude` and its
   `argv[0]`'s file name is `claude`, while its executable's file name is
   the version number, as the design expected. A `claude` started by its
   versions path has the version number as its process name and `argv[0]`
   as well (`name=2.1.358`), so the socket's rule would refuse it.
3. **Failures and rejections.**
   - 401 then a good helper (smoke): the helper ran again, the session
     reconnected with the new value (`dummy-probe-helper-2`) and the retry
     succeeded, as the page says.
   - At start, helper exits 1, prints nothing, or sleeps past the limit
     (`-p` and interactive): Claude Code connects with no `Authorization`
     header; on the 401 it runs OAuth discovery (GET
     `/.well-known/oauth-protected-resource/mcp`,
     `/.well-known/oauth-protected-resource`,
     `/.well-known/oauth-authorization-server`,
     `/.well-known/openid-configuration`, POST `/register`), and the server
     is failed. The helper was not run again: not for the rest of the `-p`
     run, and not in 40 s interactively (the reviewer watched 75 s). Each
     such run left `.credentials.json` in the profile, the `mcpOAuth`
     entry the review saw. A sleeping helper is given up on about 10 s
     after it started; the header-less connection follows.
   - At start, a header the server rejects (interactive): no discovery,
     no credentials file. The helper ran three more times at growing
     intervals; over four Linux runs the re-runs started 1.5 to 3.6, 4.3 to
     7 and 8.4 to 13 s after the first, and later (5, 10 and 16 to 18 s)
     when the helper took 2 to 3 s on the `ps` path, so the intervals count
     from the end of the previous run. The session connected by itself on
     the first good run. When every run was rejected the helper ran four
     times in all and not again in the 60 s the probe watched; the server
     stays failed.
   - After a 401, helper exits 1, prints nothing or times out (`-p`): the
     same header-less reconnect and OAuth discovery, and the tool call
     returns an error to the model: `MCP server "probe" rejected the
     credential from its headersHelper (check the helper and run /mcp to
     reconnect, or to authenticate if the server also uses OAuth)`. A
     second call with the helper good again fails at once with `MCP server
     "probe" is not connected`: the helper is not run again and no request
     reaches the server.
   - After a 401, interactive, the helper fails or returns a header the
     server rejects: the same error, then no helper run in the 25 s the
     probe watched. `/mcp reconnect probe` ran the helper once more and,
     with a good token, connected, against a server that answers 401 on
     the discovery paths and `/register` as autobahn's does. The rejected
     header left no credentials file; the failing helper did.
   - The pane shows the reconnect's result under the command: "Reconnected
     to probe" in three runs made for this, "Couldn't reconnect to probe"
     in a fourth. That one took the `ps` path on the loaded host and had
     logged no helper run 15 s after the command; a helper past the 10 s
     limit is the likely cause, not shown.
   - Run by the reviewer of PR #372, not by this script: `/mcp reconnect`
     typed into an idle session with the server connected is harmless (the
     helper ran, the server reconnected, the next call worked). Typed with
     a tool call in flight, it ran at once, not after the turn, and the
     call failed with "connection closed before the tool call was answered.
     The tool may have run".
   - A helper past the 10 s limit is not killed on Linux: both helpers
     that slept 20 s ran to their end. Only the `/bin/sh` parent ends.
4. **`${VAR}` expands.** In a user-scope entry with no helper,
   `"Authorization": "Bearer ${AUTOBAHN_SESSION_TOKEN}"` was sent as
   `Bearer dummy-probe-session`, although the name contains `TOKEN`.
   `${AUTOBAHN_PROBE_VALUE}` expanded too, `${ANTHROPIC_AUTH_TOKEN}` was sent
   empty (as the page says for known credentials), and
   `${AUTOBAHN_PROBE_UNSET:-fallback}` gave `fallback`. The name is the
   probe's choice; the design names none for the wrapper.
5. **Environment.** The helper had every variable the probe set for
   `claude`, `AUTOBAHN_TOKEN_FILE` and `AUTOBAHN_TOKEN` included, plus
   `CLAUDE_CODE_MCP_SERVER_NAME`, `CLAUDE_CODE_MCP_SERVER_URL`,
   `CLAUDE_CODE_ENTRYPOINT`, `CLAUDE_CODE_MESSAGING_SOCKET`,
   `CLAUDE_CODE_MESSAGING_TOKEN`, `AI_AGENT`, `COREPACK_ENABLE_AUTO_PIN` and
   `NoDefaultCurrentDirectoryInExePath` from Claude Code. Its working
   directory was the config directory.

Also seen: an interactive run uses the network even with
`CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1`; it cloned the official plugin
marketplace into the throwaway profile (`plugins/marketplaces/`).

## What this changes in the design

Sections 1 and 3 of the design, and "Revoking a compromised token", are
updated in this change:

- `mcp-header` always prints an `Authorization` header and exits 0: the
  socket's token, the stored one when the server does not answer, or a
  placeholder the server rejects when the service does not answer or
  refuses the peer. At session start a rejected header keeps the server
  in Claude Code's retries (about 10 s); a failure would not. After a 401
  neither helps: the server is disconnected until `/mcp`.
- Section 1: an attended session renews after an outage only "if no
  helper run failed or returned a rejected token meanwhile".
- An automatic lead, whose helper reads a token file and which nobody
  watches, is disconnected for good by one call that gets a 401 while the
  file is stale: the service down or the machine asleep past the token's
  life, or a revoke before the pass that writes the new token. Section 3
  ("An automatic lead after a 401") gives the options: a, the watch types
  `/mcp reconnect autobahn`, only at an idle prompt, because during a turn
  it aborts a call in flight; b, it restarts the lead; c, the lead's
  helper asks the socket first. Recommended: a, then b when the pane does
  not show that the reconnect worked, and c in addition, because it
  prevents the revocation case instead of repairing it. They are in
  question 1 for the owner. Nothing is built.
- The helper is not killed at 10 s on Linux; on macOS `/bin/sh` may
  replace itself with the command, so it may be. `mcp-header` bounds its
  own time either way.
- The autobahn server's 401 on the discovery paths and `/register` lets
  `/mcp reconnect <name>` work.
- The folder trust dialog gates the helper interactively; `-p` runs it at
  once.
- A `claude` started by its versions path is refused by the socket's
  rule.
- The helper inherits `AUTOBAHN_TOKEN` as well as `AUTOBAHN_TOKEN_FILE`.
  With the token order (`AUTOBAHN_TOKEN` first), a session started from a
  shell that exports `AUTOBAHN_TOKEN` gets the long-lived token from
  `mcp-header`.

Findings 4 and 5 agree with the design as written.

## Linux output

`scripts/probe-headers-helper` on 2027-01-01 (commit 6ccc6e61), exit 0, on
a host with a load average near 90 from other jobs. A run takes 6 to 9
minutes. The later version, with the 404 for macOS, prints the same text on
Linux; its full run there (exit 0, 6.5 minutes) gave five FOUND, the same
helper runs and the same nine credentials files. One thing differed: the
helper also had `CLAUDE_CODE_PERSONS_COREDUMP_FILTER` from Claude Code.

```
probe-headers-helper (AB-5981) on Linux 7.2.12+deb13-amd64
claude: ~/.local/bin/claude -> ~/.local/share/claude/versions/2.1.358
version: 2.1.358 (Claude Code)
shell: SHELL=/bin/bash, /bin/sh -> /usr/bin/dash
failure scenarios: on

FOUND: 1. a user-scope http entry runs headersHelper without a trust prompt of its own (the folder trust dialog gates it interactively only)
    claude -p, folder trusted: helper ran 1 time(s) (ok); next MCP request 0.5 s after the last helper started; init status connected; requests 5, auths ['Bearer dummy-probe-helper-1'], 401s 0; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 3.2s
    claude -p, folder not trusted: helper ran 1 time(s) (ok); next MCP request 0.2 s after the last helper started; init status connected; requests 5, auths ['Bearer dummy-probe-helper-1'], 401s 0; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 6.4s
    interactive, folder trusted: helper ran 1 time(s); screen words none
    interactive, folder not trusted: while the folder trust dialog was on screen (8 s): helper ran 0 time(s); after 'Yes, I trust this folder': helper ran 1 time(s) in all; screen words ['trust']
FOUND: 2. the process chain from the helper reaches claude, named claude
    claude -p, started as ~/.local/bin/claude:
      pid 1845345 ppid 1845342 name=helper.sh argv0=/bin/sh exe=/usr/bin/dash
      pid 1845342 ppid 1845150 name=sh argv0=/bin/sh exe=/usr/bin/dash
      pid 1845150 ppid 1845001 name=claude argv0=~/.local/bin/claude exe=~/.local/share/claude/versions/2.1.358
      pid 1845001 ppid 1844992 name=python3 argv0=python3 exe=/usr/bin/python3.13 (this script; the chain stops here)
      nearest ancestor not a shell: pid 1845150 name=claude argv0=~/.local/bin/claude exe file name=2.1.358; name or argv0 is claude: True
    claude -p, started by its versions path:
      pid 1846470 ppid 1846469 name=helper.sh argv0=/bin/sh exe=/usr/bin/dash
      pid 1846469 ppid 1845742 name=sh argv0=/bin/sh exe=/usr/bin/dash
      pid 1845742 ppid 1845001 name=2.1.358 argv0=~/.local/share/claude/versions/2.1.358 exe=~/.local/share/claude/versions/2.1.358
      pid 1845001 ppid 1844992 name=python3 argv0=python3 exe=/usr/bin/python3.13 (this script; the chain stops here)
      nearest ancestor not a shell: pid 1845742 name=2.1.358 argv0=~/.local/share/claude/versions/2.1.358 exe file name=2.1.358; name or argv0 is claude: False
    interactive: helper.sh(1851695) <- sh(1851694) <- claude(1851346); nearest ancestor not a shell: claude argv0=~/.local/bin/claude
FOUND: 3. what a session does when the helper exits non-zero, prints nothing, times out or is rejected
    401 then good helper (smoke): helper ran 2 time(s) (ok,ok); next MCP request 0.2 s after the last helper started; init status connected; requests 9, auths ['Bearer dummy-probe-helper-1', 'Bearer dummy-probe-helper-2'], 401s 1; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 3.9s
    -p, at start, helper fail: helper ran 1 time(s) (fail); next MCP request 0.3 s after the last helper started; init status failed; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 21.2s
    -p, at start, helper empty: helper ran 1 time(s) (empty); next MCP request 0.7 s after the last helper started; init status failed; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 18.8s
    -p, at start, helper sleep: helper ran 1 time(s) (sleep); next MCP request 9.9 s after the last helper started; init status pending; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 20.1s
    -p, after a 401, helper fail: helper ran 2 time(s) (ok,fail); next MCP request 0.3 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 7.2s
    -p, after a 401, helper empty: helper ran 2 time(s) (ok,empty); next MCP request 0.7 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 5.2s
    -p, after a 401, helper sleep: helper ran 2 time(s) (ok,sleep); next MCP request 9.9 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 13.7s
    -p, after a 401, helper fail, then a second call with the helper good again: helper ran 2 time(s) (ok,fail); next MCP request 0.4 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 2 call(s), last error: MCP server "probe" is not connected; exit 0 in 5.0s
    helpers that slept 20 s and ran to their end although the limit is 10 s: 2 of 2 started
    interactive, start-reject: helper runs +0.0 s reject, +2.6 s reject, +4.7 s reject, +9.6 s ok; tools/list with a good header: 1; tool calls answered 401: 0
    interactive, start-reject-always: helper runs +0.0 s reject, +2.4 s reject, +5.3 s reject, +10.3 s reject; tools/list with a good header: 0; tool calls answered 401: 0
    interactive, after-401-reject: helper runs +0.0 s ok, +5.6 s reject, +32.6 s ok; tools/list with a good header: 2; tool calls answered 401: 1; prompt typed, tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); after `/mcp reconnect probe`: helper ran 1 time(s), connected yes
    interactive, start-fail: helper runs +0.0 s fail; tools/list with a good header: 0; tool calls answered 401: 0
    interactive, after-401-fail: helper runs +0.0 s ok, +6.1 s fail, +32.6 s ok; tools/list with a good header: 2; tool calls answered 401: 1; prompt typed, tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); after `/mcp reconnect probe`: helper ran 1 time(s), connected yes
FOUND: 4. ${VAR} with a name of our own expands in a user-scope entry's headers
    Authorization with ${AUTOBAHN_SESSION_TOKEN}: Bearer dummy-probe-session
    x-probe-known: ''
    x-probe-neutral: 'dummy-probe-neutral'
    x-probe-unset: 'fallback'
    helper ran 0 time(s) (); next MCP request - after the last helper started; init status connected; requests 5, auths ['Bearer dummy-probe-session'], 401s 0; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 4.8s
FOUND: 5. the helper inherits the session's environment, AUTOBAHN_TOKEN_FILE included
    AUTOBAHN_TOKEN_FILE: present
    AUTOBAHN_TOKEN: present
    PROBE_PLAIN_VAR: present
    ANTHROPIC_API_KEY: present
    HOME: present
    PATH: present
    CLAUDE_CONFIG_DIR: present
    CLAUDE_CODE_MCP_SERVER_NAME: present
    CLAUDE_CODE_MCP_SERVER_URL: present
    set by claude, not by the probe: AI_AGENT CLAUDE_CODE_ENTRYPOINT CLAUDE_CODE_MCP_SERVER_NAME CLAUDE_CODE_MCP_SERVER_URL CLAUDE_CODE_MESSAGING_SOCKET CLAUDE_CODE_MESSAGING_TOKEN COREPACK_ENABLE_AUTO_PIN NoDefaultCurrentDirectoryInExePath
    set by the probe, missing in the helper: none
    helper cwd: <tmp>/config (config dir is)

credentials files left in the throwaway profile (removed):
    start-fail: <tmp>/config/.credentials.json
    start-empty: <tmp>/config/.credentials.json
    start-sleep: <tmp>/config/.credentials.json
    after-401-fail: <tmp>/config/.credentials.json
    after-401-empty: <tmp>/config/.credentials.json
    after-401-sleep: <tmp>/config/.credentials.json
    after-401-fail-then-ok: <tmp>/config/.credentials.json
    interactive-start-fail: <tmp>/config/.credentials.json
    interactive-after-401-fail: <tmp>/config/.credentials.json
```

## macOS

Open. A worker here runs on Linux only. The owner will run the script, so
by default it must write nothing to the keychain.

The write: on a request with no `Authorization` header a 401 starts OAuth
discovery, and Claude Code then writes an `mcpOAuth` entry to its
credential store, which on macOS is the keychain. It sends such a request
when the helper fails, prints nothing or passes 10 s. By default on macOS:

- the fail, empty and sleep scenarios do not run, and finding 3 prints
  `OPEN` (`--failures` runs them, and writes). What runs is what wrote no
  credentials file on Linux: `baseline`, `-p` in a folder not trusted,
  `claude` by its versions path, `retry-after-401`, `var-expansion`, the two
  interactive trust runs and the interactive rejected-header runs;
- a helper can still be too slow, so the server answers a request with no
  header 404 instead of 401. This is what prevents the write;
- as a second safeguard, after a scenario that sent such a request the
  script skips every later one and says so. Alone it is not enough: it
  acts after the scenario, when the entry is already written. The review
  of PR #372 found that and proposed the 404.

Tried on Linux with `PROBE_PLATFORM=Darwin PROBE_FORCE_PS=1` and a `ps` that
takes 11 s, while watching the profile for `.credentials.json`: at start
with `-p` and interactively, after a 401 with `-p`, and after a 401
interactively with `/mcp reconnect` on top. With the 404 no file ever
appeared, no discovery request came and the next scenario was skipped, in
all four. With the 401 put back, all four wrote the file. This shows
Claude Code's behaviour on Linux; that it is the same on macOS is inferred.

`HOME` is in the temp dir on macOS too, to keep the owner's shell startup
files and git settings out of the run. It is not needed to keep the
owner's login out: with `CLAUDE_CONFIG_DIR` set, Claude Code keys its
keychain entry to that directory
(<https://code.claude.com/docs/en/authentication>), so the throwaway
profile reads a different entry. macOS may show a "Keychain Not Found"
dialog because of the temp `HOME` (not seen, inferred): choose Cancel,
never "Reset To Defaults".

The macOS half of the chain uses `ps -o ucomm=`, `ps -o args=` and `ps -o
comm=` (the executable's path on macOS). A first version used `lsof` for the
executable; simulated on Linux (`PROBE_PLATFORM=Darwin PROBE_FORCE_PS=1`) it
made the helper take more than 10 s, Claude Code connected with no header
and wrote `.credentials.json`, so `lsof` was dropped and the stop above
added (the 404 came later). With four `ps` calls per process the helper
still took 6 to 10 s on this host (load average 85 to 117 from other jobs),
and one simulated run stopped after `interactive-trusted` with the message
above, as it should. With three `ps` calls in all (6ccc6e61) the simulated
run gave findings 1, 2, 4 and 5 FOUND, 3 OPEN ("not run on macOS by
default"), the rejected-header runs as on Linux, and no credentials file; so
did a default simulated run of the version with the 404, in 3 minutes. It
proves the scenario choice, the `ps` path's speed and output shape on
Linux's `ps`, and the stop; it does not prove macOS's `ps` output, Claude
Code's behaviour on macOS, or whether `/bin/sh` replaces itself there.

The owner runs, from a checkout of this branch, with `which claude`
pointing at the real program:

```sh
scripts/probe-headers-helper > probe-headers-helper-macos.txt 2>&1
```

It prints nothing more for about 3 minutes, longer on a busy machine. Do not
add `--failures`. In a keychain dialog choose Cancel. To stop early, press
Ctrl-C once and wait. Expected: findings 1, 2, 4 and 5 FOUND and 3 OPEN; a
`SKIPPED` line means the helper was too slow. The output goes in this
section.

## Ruled out

- Copying a login into the throwaway profile: the task forbids it, and a
  fake Messages API behind `ANTHROPIC_BASE_URL` with a dummy key drives the
  tool calls. Reopen if a finding is suspected to differ under a claude.ai
  login (the MCP code path was not expected to depend on the auth method).
- Waiting in the fake API for the server to connect: the tool list is
  fixed when `-p` sends the request, so a delayed answer still lacks the
  tool. The Bash `sleep 3` turns replace it.
- `lsof` for the executable on macOS: too slow for the helper's limit
  (above). Reopen if `ps -o comm=` turns out not to give the path there.
- The real `HOME` on macOS (above): it would bring in the owner's shell
  startup files and git settings. Reopen if the keychain dialog stops the
  run; the owner's login is not at risk, since the entry is keyed to the
  config directory.
- Stopping after the first header-less request as the only protection of
  the keychain: the write comes first (above).
- The server's view of the new token as the sign that a lead's reconnect
  worked: the client does not see it, and the pane shows the result. Reopen
  if Claude Code stops printing it.

## Left to do

- The macOS run (above).
- 403, as opposed to 401: the page names both; only 401 was probed.
- The owner's decision on the design (AB-4964, question 1), with this
  result, then questions 2 to 5.
