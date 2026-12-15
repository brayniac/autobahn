#!/bin/bash
# pull-profiles.sh: update the git checkout that holds an instance's
# profiles, for researcher-daily.service, before each daily run.
#
# Runs `git -C <profiles> pull --ff-only`, where <profiles> is what
# `researcher --instance "$INSTANCE" instance get profiles` prints (the
# instance's config.toml `profiles` key, by default <instance>/profiles).
# git finds the repository from that directory, so the profiles can be a
# subdirectory of the checkout, such as <checkout>/profiles.
#
# INSTANCE names the instance directory and is required. RESEARCHER
# defaults as in daily.sh. Exits 0 without running git when the profiles
# directory is not inside a git work tree, so an instance whose profiles
# are plain files does not fail. Otherwise the script is replaced by git,
# whose exit status is the script's. Output goes to stdout and stderr (the
# unit's journal).
set -u
if [ -z "${INSTANCE:-}" ]; then
    echo "$0: set INSTANCE to an instance directory" >&2
    exit 1
fi
INSTANCE=$(cd "$INSTANCE" && pwd -P) || exit 1
cd "$(dirname "$0")/.." || exit 1
source scripts/lib.sh || exit 1

RESEARCHER=${RESEARCHER:-$RESEARCHER_DEFAULT}
export NO_COLOR=1
profiles=$("$RESEARCHER" --instance "$INSTANCE" instance get profiles) || exit 1
if [ ! -d "$profiles" ]; then
    echo "$0: the profiles directory $profiles does not exist" >&2
    exit 1
fi
if [ "$(git -C "$profiles" rev-parse --is-inside-work-tree 2>/dev/null)" != true ]; then
    echo "$profiles is not in a git checkout; nothing to pull"
    exit 0
fi
exec git -C "$profiles" pull --ff-only
