#!/bin/bash
# What a release means for this repository, run by rack-ci in an ephemeral
# guest when a `v*` tag appears: build autobahn-server's Debian package and
# leave it in `dist/`. The contract is exactly one .deb in dist/ and exit 0;
# upload and publish-apt-internal on delta are rack-ci's.
set -uo pipefail

log() { echo "===> $*"; }

# Every current target image has cargo; the bootstrap covers one that does not.
if ! command -v cargo >/dev/null 2>&1 && [ -f "$HOME/.cargo/env" ]; then
    . "$HOME/.cargo/env"
fi
if ! command -v cargo >/dev/null 2>&1; then
    log "no cargo on this image -- installing rustup"
    curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs \
        | sh -s -- -y --no-modify-path --profile minimal || {
        log "rustup install failed"
        exit 1
    }
    . "$HOME/.cargo/env"
fi
command -v cargo >/dev/null 2>&1 || { log "still no cargo after install"; exit 1; }
log "cargo: $(cargo --version)"

command -v cargo-deb >/dev/null 2>&1 || {
    log "installing cargo-deb"
    cargo install cargo-deb --locked || exit 1
}

rm -rf dist && mkdir -p dist

log "cargo build --release -p autobahn-server"
cargo build --release -p autobahn-server || { log "build FAILED"; exit 1; }

# Fail if this build needs newer glibc symbols than the libc6 floor in the
# package's depends, since Depends would then be wrong.
floor=$(sed -n 's/^depends = "libc6 (>= \([0-9.]*\)).*/\1/p' crates/autobahn-server/Cargo.toml)
[ -n "$floor" ] || { log "no libc6 floor in crates/autobahn-server/Cargo.toml depends"; exit 1; }
need=$(objdump -T target/release/autobahn-server | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
[ -n "$need" ] || { log "could not read glibc symbol versions (objdump missing?)"; exit 1; }
log "highest glibc symbol version: $need"
if [ "$(printf '%s\n%s\n' "$floor" "$need" | sort -V | tail -1)" != "$floor" ]; then
    log "binary needs glibc $need, above the declared floor $floor; raise depends in crates/autobahn-server/Cargo.toml"
    exit 1
fi

log "cargo deb -p autobahn-server"
cargo deb -p autobahn-server --no-build --output dist/ || { log "package FAILED"; exit 1; }

shopt -s nullglob
debs=(dist/*.deb)
if [ ${#debs[@]} -ne 1 ]; then
    log "expected 1 package in dist/, found ${#debs[@]}"
    exit 1
fi
log "built $(basename "${debs[0]}")"
