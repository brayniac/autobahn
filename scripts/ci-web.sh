#!/bin/bash
# The web UI's checks, run by rack-ci's `web` check (.rack-ci.toml) and by
# `npm run ci` in web/: eslint, prettier, svelte-check, vitest, the build,
# and a check that the committed crates/autobahn-server/web-dist/ is what the
# build makes from the source. Every step runs even after one fails.
#
# Node: the version in web/.nvmrc. The pi target's image has Node installed
# (brayniac/infra, docs/guides/ci.md, "Bumping Node"). If `node` on PATH is
# another version or missing, this downloads that version's official tarball
# from nodejs.org into a cache directory and checks it against the sha256
# recorded below, which was copied from that release's SHASUMS256.txt.
# Changing web/.nvmrc means updating these sums.
# See docs/journal/2026-12-10-web-ui-svelte.md.
set -uo pipefail

log() { echo "===> $*"; }

root=$(cd "$(dirname "$0")/.." && pwd)
web="$root/web"
dist="$root/crates/autobahn-server/web-dist"
want=$(tr -d '[:space:]' <"$web/.nvmrc")

node_sha256() {
    case "$1" in
        node-v26.15.0-linux-arm64.tar.gz) echo 7fee839b2ac4e5f1ed4cf56c2e484b317e9ca8e06b7829fa10ba465a98251e67 ;;
        node-v26.15.0-linux-x64.tar.gz) echo a531f5c08156828506cb0db029ef0ed4c4411482a2961763bcb1408ff2dbc0c0 ;;
        node-v26.15.0-darwin-arm64.tar.gz) echo 6de622de10ad1bd66a25d6d5d9cef09aafc9b9985a79e83dfa0d52f0c93be406 ;;
        node-v26.15.0-darwin-x64.tar.gz) echo 4cb7bb2d4757f21159359588d340a77df31c6055af4948e0891de910474f7f06 ;;
        *) return 1 ;;
    esac
}

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | cut -d' ' -f1
    else
        shasum -a 256 "$1" | cut -d' ' -f1
    fi
}

ensure_node() {
    if [ "$(node --version 2>/dev/null)" = "v$want" ]; then
        return 0
    fi
    local os arch name sum cache tmp
    case "$(uname -s)" in
        Linux) os=linux ;;
        Darwin) os=darwin ;;
        *) log "no Node download for $(uname -s)"; return 1 ;;
    esac
    case "$(uname -m)" in
        aarch64 | arm64) arch=arm64 ;;
        x86_64) arch=x64 ;;
        *) log "no Node download for $(uname -m)"; return 1 ;;
    esac
    name="node-v$want-$os-$arch.tar.gz"
    sum=$(node_sha256 "$name") || {
        log "no recorded sha256 for $name; add it to node_sha256 in $0"
        return 1
    }
    cache="${XDG_CACHE_HOME:-$HOME/.cache}/autobahn-ci"
    if [ ! -x "$cache/node-v$want-$os-$arch/bin/node" ]; then
        mkdir -p "$cache" || return 1
        tmp=$(mktemp "$cache/$name.XXXXXX") || return 1
        log "downloading $name"
        curl --proto '=https' --tlsv1.2 -fsSL -o "$tmp" "https://nodejs.org/dist/v$want/$name" || {
            rm -f "$tmp"
            return 1
        }
        if [ "$(sha256_of "$tmp")" != "$sum" ]; then
            log "sha256 of $name does not match the recorded $sum"
            rm -f "$tmp"
            return 1
        fi
        # Extract beside the final directory and move it into place only
        # after tar succeeds, so a failed extraction leaves no bin/node.
        local stage
        stage=$(mktemp -d "$cache/x.XXXXXX") || { rm -f "$tmp"; return 1; }
        if ! tar -xzf "$tmp" -C "$stage"; then
            rm -rf "$stage" "$tmp"
            return 1
        fi
        rm -f "$tmp"
        rm -rf "${cache:?}/node-v$want-$os-$arch"
        mv "$stage/node-v$want-$os-$arch" "$cache/node-v$want-$os-$arch" || { rm -rf "$stage"; return 1; }
        rm -rf "$stage"
    fi
    export PATH="$cache/node-v$want-$os-$arch/bin:$PATH"
    [ "$(node --version)" = "v$want" ]
}

ensure_node || { log "cannot get Node v$want"; exit 1; }
log "node $(node --version), npm $(npm --version)"
cd "$web" || exit 1

log "npm ci"
npm ci --no-audit --no-fund || { log "npm ci FAILED"; exit 1; }

bad=0
log "eslint"
npx eslint . || bad=1
log "prettier"
npx prettier --check . || bad=1
log "svelte-check"
npm run check || bad=1
log "vitest"
npm test || bad=1

# Build into a scratch directory and compare it with the committed build.
# rack-ci's source tarball is not a git checkout, so this uses diff, not git.
out=$(mktemp -d) || exit 1
trap 'rm -rf "$out"' EXIT
log "vite build"
if npx vite build --outDir "$out/web-dist" --emptyOutDir --logLevel warn; then
    if diff -r "$dist" "$out/web-dist"; then
        log "web-dist matches the source"
    else
        log "crates/autobahn-server/web-dist does not match the source: run \`npm run build\` in web/ and commit web-dist"
        bad=1
    fi
else
    log "vite build FAILED"
    bad=1
fi

exit $bad
