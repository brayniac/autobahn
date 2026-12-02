#!/bin/bash
# What a release means for this repository, run by rack-ci in an ephemeral
# guest when a `v*` tag appears: build autobahn-server's Debian package and
# leave it in `dist/`. The contract is exactly one .deb in dist/ and exit 0;
# upload and publish-apt-internal on delta are rack-ci's.
set -uo pipefail

log() { echo "===> $*"; }

# Which tag named this commit. rack-ci hands the ref over as RACK_CI_REF
# (refs/tags/v0.1.6 for a release); outside rack-ci, ask the checkout.
release_tag() {
    local ref="${RACK_CI_REF:-}"
    case "${ref#refs/tags/}" in
        v*) echo "${ref#refs/tags/}"; return ;;
    esac
    git describe --exact-match --tags HEAD
}

# Refuse to release a tag that does not name the workspace version, so a
# mistagged commit cannot publish a .deb whose name lies about its version.
check_tag_matches_workspace() {
    local tag="$1" version
    version=$(sed -n 's/^version = "\([0-9][0-9.]*\)".*/\1/p' Cargo.toml | head -1)
    [ -n "$version" ] || { log "cannot read the workspace version from Cargo.toml"; exit 1; }
    if [ "v$version" != "$tag" ]; then
        log "tag $tag does not match workspace version $version (expected v$version); refusing to release"
        exit 1
    fi
    log "tag $tag matches workspace version $version"
}

tag=$(release_tag) || tag=""
[ -n "$tag" ] || { log "no v* tag names this commit; refusing to release"; exit 1; }
check_tag_matches_workspace "$tag"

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

# --locked: a release must build the exact dependency set the tag committed.
log "cargo build --release --locked -p autobahn-server"
cargo build --release --locked -p autobahn-server || { log "build FAILED"; exit 1; }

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

# --no-build: package the binary the --locked build produced; cargo-deb must
# not resolve dependencies or rebuild on its own.
log "cargo deb -p autobahn-server --no-build --output dist/"
cargo deb -p autobahn-server --no-build --output dist/ || { log "package FAILED"; exit 1; }

shopt -s nullglob
debs=(dist/*.deb)
if [ ${#debs[@]} -ne 1 ]; then
    log "expected 1 package in dist/, found ${#debs[@]}"
    exit 1
fi
log "built $(basename "${debs[0]}")"
