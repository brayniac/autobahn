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
  logged-in session is needed for any finding;
- writes a `/bin/sh` helper that logs its pid, the ppid chain (`/proc` on
  Linux, `ps` and `lsof` on macOS) and the names, not the values, of its
  environment, then acts from a per-run sequence (`ok`, `fail` = exit 1,
  `empty` = exit 0 with no output, `sleep` = 20 s) and prints
  `{"Authorization": "Bearer dummy-probe-helper-<n>"}`;
- runs `claude -p` for each scenario with a minimal environment (the
  caller's `PATH`, `SHELL`, `LANG`, `USER`, `TMPDIR`, plus dummy
  `AUTOBAHN_TOKEN_FILE`, `AUTOBAHN_TOKEN` and `PROBE_PLAIN_VAR`), and
  `claude` interactively on a pty for the trust check;
- prints each finding as FOUND or OPEN with its evidence, and exits 0.

Two things about `-p` shaped the probe. It sends its first model request
before the MCP server has connected (the `init` event shows the server
`pending`), and the tool list is fixed per request; so while the tool is
missing the fake model runs `sleep 3` with Bash, at most 3 times (5 for the
start-failure cases, to outlast the 10 s limit). And `ENABLE_TOOL_SEARCH`
is `false`, so the MCP tool is in the request's tool list rather than
behind tool search.

## Findings (Linux, Claude Code 2.1.358)

1. **No trust prompt at user scope.** With `-p` the helper ran once and the
   tool call succeeded, with no prompt. Interactively, in a trusted folder,
   the helper ran at start and the screen showed no prompt of any kind.
   In a folder not yet trusted, Claude Code shows its ordinary folder
   trust dialog ("Trust this folder?"), and the helper did not run while
   it was on screen (8 s); it ran once "Yes, I trust this folder" was
   chosen, with no further prompt. So the folder trust dialog gates a
   user-scope helper too, but no MCP- or helper-specific prompt exists.
2. **Chain.** helper (`name=helper.sh`, `argv0=/bin/sh`, exe
   `/usr/bin/dash`) <- `sh` (`argv0=/bin/sh`, exe `/usr/bin/dash`) <-
   `claude` (`name=claude`, `argv0=~/.local/bin/claude`, exe
   `~/.local/share/claude/versions/2.1.358`). The same interactively. The
   shell is `/bin/sh` even with `SHELL=/bin/bash`. The nearest ancestor
   that is not a shell is `claude`; its process name is `claude` and its
   `argv[0]`'s file name is `claude`, while its executable's file name is
   the version number, as the design expected. The name `claude` comes from
   the symlink the process was started through; a `claude` started by the
   versions path itself was not tried.
3. **Failures.**
   - 401 then a good helper (smoke): the helper ran again, the session
     reconnected with the new value (`dummy-probe-helper-2`) and the retry
     succeeded, as the page says.
   - At start, helper exits 1, prints nothing, or sleeps past the limit:
     Claude Code connects anyway, with no `Authorization` header at all.
     On the 401 it runs OAuth discovery against the server (GET
     `/.well-known/oauth-protected-resource/mcp`,
     `/.well-known/oauth-protected-resource`,
     `/.well-known/oauth-authorization-server`,
     `/.well-known/openid-configuration`, POST `/register`), tries
     `initialize` once more, and the server is `failed`; its tools are not
     offered for the rest of the `-p` run. A sleeping helper is given up on
     9.8 s after it started; the header-less connection follows.
   - After a 401, helper exits 1, prints nothing or times out: the same
     header-less reconnect and OAuth discovery, and the tool call returns
     an error to the model: `MCP server "probe" rejected the credential
     from its headersHelper (check the helper and run /mcp to reconnect, or
     to authenticate if the server also uses OAuth)`.
   - After that, a second call with the helper good again fails at once
     with `MCP server "probe" is not connected`: the helper is not run
     again and no request reaches the server. The session does not recover
     by itself; only `/mcp` (reconnect, which the page says runs the
     helper) can bring it back. `/mcp` was not driven by the probe.
   - A helper past the 10 s limit is not killed: both helpers that slept
     20 s ran to their end (`slept.log`).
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

## What this changes in the design

Section 3 of the design (and one sentence of section 1) is updated in
this change:

- A helper failure is not retried by Claude Code. If `mcp-header` fails
  at session start or after a 401 (service down, socket refused, a peer
  rule), the `autobahn` server stays failed for the rest of the session
  until the user reconnects it in `/mcp`. So `mcp-header` should print a
  header whenever it has any token: the stored one when the service or the
  server does not answer, as the design already has the socket do. Section
  1's "an attended session's next request to the socket renews the
  token" after an outage holds only if the session's helper did not fail
  during it.
- A failing helper makes Claude Code connect with no header and run OAuth
  discovery and a dynamic client registration against the server. The
  server's answers to those paths decide what `/mcp` then offers; the
  autobahn server's were not checked.
- Claude Code does not kill a helper at 10 s, so `mcp-header` must bound
  its own time and exit before then.
- The helper inherits `AUTOBAHN_TOKEN` as well as `AUTOBAHN_TOKEN_FILE`.
  With the token order (`AUTOBAHN_TOKEN` first), a session started from a
  shell that exports `AUTOBAHN_TOKEN` gets the long-lived token from
  `mcp-header`.
- The folder trust dialog comes before the helper's first run in a folder
  not yet trusted.

Findings 2, 4 and 5 agree with the design as written.

## Linux output

`scripts/probe-headers-helper` on 2027-01-01 (commit db73567f), exit 0. A
run takes 2 to 3 minutes. Home directory paths shortened to `~`.

```
probe-headers-helper (AB-5981) on Linux 7.2.12+deb13-amd64
claude: ~/.local/bin/claude -> ~/.local/share/claude/versions/2.1.358
version: 2.1.358 (Claude Code)
shell: SHELL=/bin/bash, /bin/sh -> /usr/bin/dash

FOUND: 1. user-scope http entry runs headersHelper without a trust prompt
    claude -p: helper ran 1 time(s) (ok); next MCP request 0.7 s after the last helper started; init status connected; requests 5, auths ['Bearer dummy-probe-helper-1'], 401s 0; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 4.9s
    interactive, folder trusted: helper ran 1 time(s); screen words none
    interactive, folder not trusted: before answering the folder trust dialog: helper ran 0 time(s); after 'Yes, I trust this folder': helper ran 1 time(s); screen words ['trust']
FOUND: 2. process chain from the helper to claude
    pid 593119 ppid 593118 name=helper.sh argv0=/bin/sh exe=/usr/bin/dash
    pid 593118 ppid 592675 name=sh argv0=/bin/sh exe=/usr/bin/dash
    pid 592675 ppid 592237 name=claude argv0=~/.local/bin/claude exe=~/.local/share/claude/versions/2.1.358
    pid 592237 ppid 592135 name=python3 argv0=python3 exe=/usr/bin/python3.13
    pid 592135 ppid 304662 name=bash argv0=/bin/bash exe=/usr/bin/bash
    pid 304662 ppid 304301 name=claude argv0=claude exe=~/.local/share/claude/versions/2.1.358
    pid 304301 ppid 56879 name=autobahn-job argv0=/proc/self/exe exe=~/.cargo/bin/autobahn-client
    pid 56879 ppid 1 name=systemd argv0=/usr/lib/systemd/systemd exe=
    nearest non-shell ancestor: pid 592675 name=claude argv0=~/.local/bin/claude exe file name=2.1.358; name or argv0 is claude: True
    interactive: helper.sh(629746) <- sh(629744) <- claude(628690) <- python3(592237); nearest non-shell ancestor claude argv0=~/.local/bin/claude
FOUND: 3. helper exits non-zero, prints nothing or times out
    401 then good helper (smoke): helper ran 2 time(s) (ok,ok); next MCP request 1.0 s after the last helper started; init status connected; requests 9, auths ['Bearer dummy-probe-helper-1', 'Bearer dummy-probe-helper-2'], 401s 1; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 6.2s
    at start, helper fail: helper ran 1 time(s) (fail); next MCP request 0.8 s after the last helper started; init status failed; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 22.0s
    at start, helper empty: helper ran 1 time(s) (empty); next MCP request 2.3 s after the last helper started; init status pending; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 23.8s
    at start, helper sleep: helper ran 1 time(s) (sleep); next MCP request 9.8 s after the last helper started; init status pending; requests 2, auths ['None'], 401s 2; tool no tool call (tool not offered to the model); exit 0 in 27.6s
    after a 401, helper fail: helper ran 2 time(s) (ok,fail); next MCP request 0.9 s after the last helper started; init status pending; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 16.4s
    after a 401, helper empty: helper ran 2 time(s) (ok,empty); next MCP request 1.0 s after the last helper started; init status pending; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 20.2s
    after a 401, helper sleep: helper ran 2 time(s) (ok,sleep); next MCP request 9.8 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 1 call(s), last error: MCP server "probe" rejected the credential from its headersHelper (check the helper and run /mcp to reconnect, or to authenticate if the server also uses OAuth); exit 0 in 21.5s
    after a 401, helper fail, then a second call with the helper good again: helper ran 2 time(s) (ok,fail); next MCP request 1.1 s after the last helper started; init status connected; requests 7, auths ['Bearer dummy-probe-helper-1', 'None'], 401s 3; tool 2 call(s), last error: MCP server "probe" is not connected; exit 0 in 8.2s
    helpers that slept 20 s and were not killed at the limit: 2 (of 2 started)
FOUND: 4. ${VAR} with a name of our own in a user-scope entry's headers
    Authorization with ${AUTOBAHN_SESSION_TOKEN}: Bearer dummy-probe-session
    x-probe-known: ''
    x-probe-neutral: 'dummy-probe-neutral'
    x-probe-unset: 'fallback'
    helper ran 0 time(s) (); next MCP request - after the last helper started; init status connected; requests 5, auths ['Bearer dummy-probe-session'], 401s 0; tool 1 call(s), last ok: [[{"type": "text", "text": "probe-ok"}]]; exit 0 in 7.8s
FOUND: 5. the helper inherits the session's environment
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
    helper cwd: /tmp/probe-hh-hqrqbva6/config (config dir is)
```

## macOS

Open. A worker here runs on Linux only. The script takes the macOS paths
(`ps -o ucomm=`, `ps -o args=`, `lsof` for the executable) but has not been
run there. The owner runs, from a checkout of this branch:

```sh
scripts/probe-headers-helper > probe-headers-helper-macos.txt 2>&1
```

and its output goes in this section.

## Ruled out

- Copying a login into the throwaway profile: the task forbids it, and a
  fake Messages API behind `ANTHROPIC_BASE_URL` with a dummy key drives the
  tool calls. Reopen if a finding is suspected to differ under a claude.ai
  login (the MCP code path was not expected to depend on the auth method).
- Waiting in the fake API for the server to connect: the tool list is
  fixed when `-p` sends the request, so a delayed answer still lacks the
  tool. The Bash `sleep 3` turns replace it.

## Left to do

- The macOS run (above).
- `/mcp` reconnect after a failed helper, by hand in an interactive
  session: not probed.
- 403, as opposed to 401: the page names both; only 401 was probed.
- The owner's decision on the design (AB-4964, question 1), with this
  result, then questions 2 to 5.
