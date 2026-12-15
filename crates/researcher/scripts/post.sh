#!/bin/bash
# post.sh post|feedback: run match post or match feedback for an instance,
# for researcher-post.service and researcher-feedback.service.
#   post.sh post:     match post --if-free --skip-old [--model "$MODEL"]
#   post.sh feedback: match feedback --if-free
# MODEL, from /etc/researcher/daily.env in the units, is passed to match
# post as --model when it is non-empty, so the post reads the flags of the
# model the daily run judges with; empty, the instance's config.toml
# decides, as in daily.sh.
# INSTANCE names the instance directory and is required. RESEARCHER
# defaults as in daily.sh, and DB, when set, overrides the instance's
# database, as it does there.
#
# Exits 0 without running anything when the instance's [autobahn] post_from
# is unset, so an instance that does not post does not fail. Otherwise the
# script is replaced by researcher, whose exit status is the script's: 3
# when another run holds the lock, 1 for a failure. Output goes to stdout
# and stderr (the unit's journal).
set -u
case ${1:-} in
    post) command=(match post --if-free --skip-old ${MODEL:+--model "$MODEL"}) ;;
    feedback) command=(match feedback --if-free) ;;
    *)
        echo "usage: $0 post|feedback" >&2
        exit 2
        ;;
esac
if [ -z "${INSTANCE:-}" ]; then
    echo "$0: set INSTANCE to an instance directory" >&2
    exit 1
fi
INSTANCE=$(cd "$INSTANCE" && pwd -P) || exit 1
cd "$(dirname "$0")/.." || exit 1
source scripts/lib.sh || exit 1

RESEARCHER=${RESEARCHER:-$RESEARCHER_DEFAULT}
r=("$RESEARCHER" --instance "$INSTANCE")
if [ -n "${DB:-}" ]; then r+=(--db "$DB"); fi
export NO_COLOR=1
post_from=$("${r[@]}" instance get post-from) || exit 1
[ -n "$post_from" ] || exit 0
exec "${r[@]}" "${command[@]}"
