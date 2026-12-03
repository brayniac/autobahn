#!/bin/bash
# What a release means for this repository, run by rack-ci in an ephemeral
# guest when a `v<digit>` tag appears: build autobahn-server's Debian package
# and leave it in `dist/`. The contract is exactly one .deb in dist/ and exit
# 0; upload and publish-apt-internal on delta are rack-ci's.
set -uo pipefail

log() { echo "===> $*"; }

# The release tag: v and a digit, as rack-ci's release trigger requires.
# rack-ci sets RACK_CI_REF (refs/tags/v0.1.6 on a release). Without such a
# ref, use the first such tag on HEAD in refname order; that needs a git
# checkout, and rack-ci's source tarball has none.
release_tag() {
    local ref="${RACK_CI_REF:-}"
    case "${ref#refs/tags/}" in
        v[0-9]*) echo "${ref#refs/tags/}"; return ;;
    esac
    git tag --points-at HEAD --list 'v[0-9]*' | head -1
}

# Refuse a tag other than v<[workspace.package] version>. cargo-deb takes the
# package version from Cargo.toml, so tag v0.1.7 on a 0.1.6 tree would build
# autobahn-server 0.1.6 under the v0.1.7 release; publish-apt-internal then
# skips or refuses it if 0.1.6 is already published.
check_tag_matches_workspace() {
    local tag="$1" version
    version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([0-9][^"]*\)".*/\1/p' Cargo.toml | head -1)
    [ -n "$version" ] || { log "cannot read [workspace.package] version from Cargo.toml"; exit 1; }
    if [ "v$version" != "$tag" ]; then
        log "tag $tag does not match workspace version $version (expected v$version); refusing to release"
        exit 1
    fi
    log "tag $tag matches workspace version $version"
}

tag=$(release_tag) || tag=""
[ -n "$tag" ] || {
    log "no v<digit> tag names this commit (RACK_CI_REF=${RACK_CI_REF-unset}); refusing to release"
    exit 1
}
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

# --locked: fail if Cargo.lock is out of date instead of updating it.
log "cargo build --release --locked -p autobahn-server"
cargo build --release --locked -p autobahn-server || { log "build FAILED"; exit 1; }

# Fail if this build needs newer glibc symbols than the libc6 floor in the
# package's depends, since Depends would then be wrong.
floor=$(sed -n 's/^depends = "libc6 (>= \([0-9.]*\)).*/\1/p' crates/autobahn-server/Cargo.toml)
[ -n "$floor" ] || { log "no libc6 floor in crates/autobahn-server/Cargo.toml depends"; exit 1; }
bin="${CARGO_TARGET_DIR:-target}/release/autobahn-server"
need=$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
[ -n "$need" ] || { log "could not read glibc symbol versions (objdump missing?)"; exit 1; }
log "highest glibc symbol version: $need"
if [ "$(printf '%s\n%s\n' "$floor" "$need" | sort -V | tail -1)" != "$floor" ]; then
    log "binary needs glibc $need, above the declared floor $floor; raise depends in crates/autobahn-server/Cargo.toml"
    exit 1
fi

# --no-build: package the binary built above instead of building again.
log "cargo deb -p autobahn-server --no-build --output dist/"
cargo deb -p autobahn-server --no-build --output dist/ || { log "package FAILED"; exit 1; }

shopt -s nullglob
debs=(dist/*.deb)
if [ ${#debs[@]} -ne 1 ]; then
    log "expected 1 package in dist/, found ${#debs[@]}"
    exit 1
fi
log "built $(basename "${debs[0]}")"
