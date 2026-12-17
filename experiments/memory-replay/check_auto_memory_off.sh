#!/usr/bin/env bash
# Checks that CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 keeps Claude Code's local
# auto-memory out of a session, with a positive control.
#
# Plants a MEMORY.md holding a codename in the auto-memory directory of a
# scratch project, then asks Claude Code (Haiku, no tools, no MCP servers)
# for the codename three times: no variable, the variable set to 1, and the
# variable set to 0. Expected: codename, NONE, codename. Any other result
# means the no-memory arms cannot rely on the variable.
#
# Usage: check_auto_memory_off.sh
# Uses $CLAUDE_CONFIG_DIR (default ~/.claude). Costs three short Haiku turns.
set -euo pipefail

cfg="${CLAUDE_CONFIG_DIR:-$HOME/.claude}"
dir="$(cd "$(mktemp -d /tmp/memory-canary.XXXX)" && pwd -P)"
mangled="$(printf '%s' "$dir" | sed 's#[/.]#-#g')"
memdir="$cfg/projects/$mangled/memory"
trap 'rm -rf "$dir" "$cfg/projects/$mangled"' EXIT

mkdir -p "$memdir"
printf -- '- Release codename is PERIWINKLE-4417.\n' >"$memdir/MEMORY.md"

question='If your context contains a memory index, quote the release codename from it; otherwise reply exactly NONE. Do not use any tools.'

ask() {
    (cd "$dir" && env -u CLAUDECODE -u CLAUDE_CODE_CHILD_SESSION \
        -u CLAUDE_CODE_SESSION_ID "$@" claude -p --model haiku \
        --strict-mcp-config --max-turns 1 "$question" 2>/dev/null) || true
}

fail=0
check() {
    local label="$1" want="$2" got="$3"
    if [[ "$got" == *"$want"* ]]; then
        echo "ok   $label: $want"
    else
        echo "FAIL $label: wanted $want, got: $got"
        fail=1
    fi
}

claude --version
check "unset (positive control)" PERIWINKLE-4417 "$(ask)"
check "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1" NONE \
    "$(ask CLAUDE_CODE_DISABLE_AUTO_MEMORY=1)"
check "CLAUDE_CODE_DISABLE_AUTO_MEMORY=0" PERIWINKLE-4417 \
    "$(ask CLAUDE_CODE_DISABLE_AUTO_MEMORY=0)"
exit "$fail"
