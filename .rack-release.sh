#!/bin/bash
# What a release means for this repository, run by rack-ci in an ephemeral
# guest when a `v<digit>` tag appears: build the Debian packages and leave them
# in `dist/`. The contract is the .debs in dist/ and exit 0; rack-ci uploads
# them and publishes every one with publish-apt-internal on delta.
#
# autobahn-server is built for every tag, which names its version. researcher
# keeps its own version (crates/researcher/Cargo.toml) and is built only when
# the apt repository does not have that version: publish-apt-internal refuses a
# package whose version is published with other bytes, and a rebuild from
# another commit has other bytes. See docs/journal/2026-12-14-researcher-crate.md.
#
# RESEARCHER_DEB=always builds researcher without asking the apt repository,
# for a run outside rack-ci:
#   RACK_CI_REF=refs/tags/v<workspace version> RESEARCHER_DEB=always bash .rack-release.sh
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

# Whether the apt repository this machine installs from has package $1 at
# version $2. Exits the script if it cannot tell: building a version that is
# published fails the release only after the whole build, and skipping one that
# is not would leave it out of the release without an error. The repository must
# list autobahn-server, which every release has published, so that a machine
# without the repository as a source is not read as "not published".
published() {
    local i updated=""
    for i in 1 2 3; do
        # Without Error-Mode=any apt-get exits 0 when an index does not
        # download.
        if sudo apt-get update -qq -o APT::Update::Error-Mode=any; then
            updated=1
            break
        fi
        log "apt-get update failed (try $i of 3)"
        [ "$i" = 3 ] || sleep 10
    done
    [ -n "$updated" ] || { log "cannot read the apt repository; refusing to release"; exit 1; }
    if [ -z "$(apt-cache madison autobahn-server)" ]; then
        log "no apt source here lists autobahn-server, so whether $1 $2 is published is unknown; refusing to release"
        exit 1
    fi
    apt-cache madison "$1" | awk -F'|' -v v="$2" '{ gsub(/ /, "", $2) } $2 == v { found = 1 } END { exit !found }'
}

# cargo-deb appends the Debian revision -1 to the crate's version.
packages=(autobahn-server)
researcher_version=$(sed -n '/^\[package\]/,/^\[/s/^version *= *"\([0-9][^"]*\)".*/\1/p' crates/researcher/Cargo.toml | head -1)
[ -n "$researcher_version" ] || { log "cannot read [package] version from crates/researcher/Cargo.toml"; exit 1; }
if [ "${RESEARCHER_DEB:-}" = always ]; then
    log "RESEARCHER_DEB=always: building researcher $researcher_version"
    packages+=(researcher)
elif published researcher "$researcher_version-1"; then
    log "researcher $researcher_version is already published; not building it"
else
    log "researcher $researcher_version is not published; building it"
    packages+=(researcher)
fi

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

# build_deb PACKAGE: build the package and its .deb. One cargo build per
# package, so neither binary gets the dependency features only the other asks
# for.
build_deb() {
    local pkg="$1" manifest="crates/$1/Cargo.toml" floor bin need
    # --locked: fail if Cargo.lock is out of date instead of updating it.
    log "cargo build --release --locked -p $pkg"
    cargo build --release --locked -p "$pkg" || { log "build FAILED"; exit 1; }

    # Fail if this build needs newer glibc symbols than the libc6 floor in the
    # package's depends, since Depends would then be wrong.
    floor=$(sed -n 's/^depends = "libc6 (>= \([0-9.]*\)).*/\1/p' "$manifest")
    [ -n "$floor" ] || { log "no libc6 floor in $manifest depends"; exit 1; }
    bin="${CARGO_TARGET_DIR:-target}/release/$pkg"
    need=$(objdump -T "$bin" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
    [ -n "$need" ] || { log "could not read glibc symbol versions (objdump missing?)"; exit 1; }
    log "highest glibc symbol version: $need"
    if [ "$(printf '%s\n%s\n' "$floor" "$need" | sort -V | tail -1)" != "$floor" ]; then
        log "$pkg needs glibc $need, above the declared floor $floor; raise depends in $manifest"
        exit 1
    fi

    # --no-build: package the binary built above instead of building again.
    log "cargo deb -p $pkg --no-build --output dist/"
    cargo deb -p "$pkg" --no-build --output dist/ || { log "package FAILED"; exit 1; }
}

for pkg in "${packages[@]}"; do
    build_deb "$pkg"
done

# Exactly one .deb per package built, and nothing else.
shopt -s nullglob
debs=(dist/*.deb)
if [ ${#debs[@]} -ne ${#packages[@]} ]; then
    log "expected ${#packages[@]} package(s) in dist/ (${packages[*]}), found ${#debs[@]}: ${debs[*]}"
    exit 1
fi
for pkg in "${packages[@]}"; do
    one=(dist/"$pkg"_*.deb)
    if [ ${#one[@]} -ne 1 ]; then
        log "expected 1 $pkg package in dist/, found ${#one[@]}"
        exit 1
    fi
    log "built $(basename "${one[0]}")"
done
