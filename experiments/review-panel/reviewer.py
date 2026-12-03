"""Launch one isolated reviewer (Claude Code, headless) and collect its usage.

Isolation, per docs/review-panel.md "Success criterion" (AB-53):

- The working directory is a copy of the change's single-commit repository:
  no history before the change, no remote.
- Environment cleared: HOME is an empty per-job directory; PATH holds a
  per-job bin directory (git, cargo, rustc, rg, python3, ...) and the system
  directories, not /opt/homebrew/bin, so gh is not on it. No tracker token,
  GH_TOKEN or API key is passed.
- Claude Code runs with --safe-mode (no CLAUDE.md, skills, plugins, hooks or
  MCP servers from the profile), --strict-mcp-config with an empty server
  list, --restricted (user/project settings ignored, file tools confined to
  the working directories) and the tools Bash, Read, Grep, Glob, Edit and
  Write only (no WebFetch or WebSearch).
- Bash runs in Claude Code's sandbox with no allowed network domains and
  reads of /Users denied except the toolchains, so a command cannot reach the
  tracker, GitHub or the user's other checkouts.
- The only network use is Claude Code's own model API traffic. It bills the
  subscription of CLAUDE_CONFIG_DIR's sign-in (the owner's decision for
  AB-53); that directory's settings, MCP servers and memory are not loaded.
"""

import getpass
import json
import os
import shutil
import subprocess
import time
from pathlib import Path

CLAUDE = shutil.which("claude") or str(Path.home() / ".local/bin/claude")
# The Claude Code config directory the reviewer signs in with.
PROFILE = os.environ.get("AB53_PROFILE", str(Path.home() / ".claude"))
HOME_REAL = str(Path.home())
TOOLS = ["git", "cargo", "rustc", "rustup", "rg", "python3", "jq", "make", "cc",
         "clang", "ld", "ar", "sh", "bash", "awk", "sed", "grep", "find", "xargs",
         "diff", "patch", "sort", "uniq", "head", "tail", "wc", "cat", "ls", "mkdir",
         "rm", "cp", "mv", "touch", "env", "timeout", "perl", "go", "node", "uv"]

# List prices per million tokens on the run date (owner, 2026-12-02).
# Cache write is the 5-minute rate, 1.25 x input.
PRICES = {
    "claude-opus-5-5": {"input": 4.0, "output": 20.0, "cache_read": 0.20, "cache_write": 5.0},
    "claude-sonnet-5-5": {"input": 2.0, "output": 10.0, "cache_read": 0.10, "cache_write": 2.5},
}
PRICES_DATE = "2026-12-02"


def usd(model, u):
    p = PRICES.get(model)
    if p is None:
        return None
    return (u["input"] * p["input"] + u["output"] * p["output"]
            + u["cache_read"] * p["cache_read"] + u["cache_write"] * p["cache_write"]) / 1e6


def make_bin(dirpath):
    b = Path(dirpath)
    b.mkdir(parents=True, exist_ok=True)
    search = [f"{HOME_REAL}/.cargo/bin", "/usr/local/bin", "/opt/homebrew/bin", "/usr/bin", "/bin"]
    for t in TOOLS:
        for d in search:
            p = Path(d) / t
            if p.exists() and t != "gh":
                if not (b / t).exists():
                    (b / t).symlink_to(p)
                break
    return b


def sandbox_settings(job):
    return {
        "sandbox": {
            "enabled": True,
            "failIfUnavailable": True,
            "autoAllowBashIfSandboxed": True,
            "allowUnsandboxedCommands": False,
            "network": {"allowedDomains": [], "allowLocalBinding": False},
            "filesystem": {
                "denyRead": ["/Users", "/Volumes"],
                "allowRead": [f"{HOME_REAL}/.cargo", f"{HOME_REAL}/.rustup", str(job)],
                "allowWrite": [str(job), f"{HOME_REAL}/.cargo/registry", f"{HOME_REAL}/.cargo/git"],
            },
        },
        "permissions": {
            # Every command is allowed because every command runs in the
            # sandbox above; without this, -p mode denies most commands.
            "allow": ["Bash", "Read", "Grep", "Glob", "Edit", "Write"],
            "deny": ["WebFetch", "WebSearch"],
            "defaultMode": "acceptEdits",
        },
    }


def parse_stream(path):
    """Usage, session id, and error state from a stream-json transcript."""
    usage = {}
    result = None
    session = None
    for line in Path(path).read_text(errors="replace").splitlines():
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        if ev.get("type") == "system" and ev.get("subtype") == "init":
            session = ev.get("session_id")
        if ev.get("type") == "result":
            result = ev
    if result:
        for model, mu in (result.get("modelUsage") or {}).items():
            usage[model] = {
                "input": mu.get("inputTokens", 0),
                "output": mu.get("outputTokens", 0),
                "cache_read": mu.get("cacheReadInputTokens", 0),
                "cache_write": mu.get("cacheCreationInputTokens", 0),
            }
    return {"session": session or (result or {}).get("session_id"), "result": result, "usage": usage}


def rate_limited(parsed, stderr_text=""):
    """True only for a run that ended in an error naming a limit. A
    successful result's text is the review, which can mention limits."""
    r = parsed.get("result") or {}
    if r and not r.get("is_error") and not r.get("api_error_status"):
        return False
    text = (json.dumps(r) + stderr_text).lower()
    return r.get("api_error_status") in (429, 529) or any(
        s in text for s in ("rate limit", "rate_limit", "usage limit", "overloaded",
                            "limit reached", "quota"))


def run(job, cwd, prompt, model, timeout_s=2400, resume=None, add_dirs=()):
    """Run claude -p in job (a directory) with cwd as the repository.

    Returns a dict with usage (per model), usd, wall seconds, exit code and the
    paths of the transcript and stderr.
    """
    job = Path(job)
    job.mkdir(parents=True, exist_ok=True)
    home = job / "home"
    home.mkdir(exist_ok=True)
    # Claude Code finds the subscription sign-in in the login keychain, which
    # macOS locates through $HOME/Library/Keychains (and needs USER). Nothing
    # else from the real home is linked; sandboxed commands cannot read it.
    (home / "Library").mkdir(exist_ok=True)
    kc = home / "Library" / "Keychains"
    if not kc.exists():
        kc.symlink_to(f"{HOME_REAL}/Library/Keychains")
    binp = make_bin(job / "bin")
    tag = "resume" if resume else "run"
    settings = job / "settings.json"
    settings.write_text(json.dumps(sandbox_settings(job), indent=2))
    env = {
        "HOME": str(home),
        "USER": getpass.getuser(),
        "LOGNAME": getpass.getuser(),
        "PATH": f"{binp}:/usr/bin:/bin:/usr/sbin:/sbin",
        "LANG": "en_US.UTF-8",
        "TMPDIR": str(job / "tmp"),
        "CLAUDE_CONFIG_DIR": PROFILE,
        "CARGO_HOME": f"{HOME_REAL}/.cargo",
        "RUSTUP_HOME": f"{HOME_REAL}/.rustup",
        "CARGO_TARGET_DIR": str(job / "target"),
        "CARGO_NET_OFFLINE": "true",
        # ~/.cargo/config.toml names sccache as the wrapper; it is not on
        # PATH and its cache is outside the sandbox.
        "RUSTC_WRAPPER": "",
        "CARGO_BUILD_RUSTC_WRAPPER": "",
        "DISABLE_AUTOUPDATER": "1",
        "DISABLE_TELEMETRY": "1",
        "DISABLE_ERROR_REPORTING": "1",
        "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
    }
    (job / "tmp").mkdir(exist_ok=True)
    args = [CLAUDE, "-p", "--output-format", "stream-json", "--verbose",
            "--model", model,
            "--safe-mode", "--restricted", "--strict-mcp-config",
            "--mcp-config", '{"mcpServers":{}}',
            "--tools", "Bash,Read,Grep,Glob,Edit,Write",
            "--disable-slash-commands",
            "--settings", str(settings),
            "--permission-mode", "acceptEdits",
            "--permission-prompts", "none",
            "--max-budget-usd", "25"]
    for d in add_dirs:
        args += ["--add-dir", str(d)]
    if resume:
        args += ["--resume", resume]
    args += ["--", prompt]
    out = job / f"{tag}.stdout.jsonl"
    err = job / f"{tag}.stderr.txt"
    t0 = time.time()
    with open(out, "w") as fo, open(err, "w") as fe:
        try:
            p = subprocess.run(args, cwd=cwd, env=env, stdout=fo, stderr=fe,
                               stdin=subprocess.DEVNULL, timeout=timeout_s,
                               start_new_session=True)
            code = p.returncode
        except subprocess.TimeoutExpired:
            code = "timeout"
    wall = time.time() - t0
    parsed = parse_stream(out)
    total = 0.0
    unpriced = []
    for m, u in parsed["usage"].items():
        c = usd(m, u)
        if c is None:
            unpriced.append(m)
        else:
            total += c
    return {
        "exit": code, "wall_s": round(wall, 1), "session": parsed["session"],
        "usage": parsed["usage"], "usd": round(total, 4), "unpriced_models": unpriced,
        "is_error": bool((parsed["result"] or {}).get("is_error")) or parsed["result"] is None,
        "rate_limited": rate_limited(parsed, err.read_text(errors="replace")),
        "result_text": ((parsed["result"] or {}).get("result") or "")[:2000],
        "transcript": str(out),
    }
