#!/bin/bash
# Backfill: judge the papers first posted from SINCE up to (not including)
# UNTIL, one posted-day at a time, newest day first, and write a digest of
# the flags no earlier digest reported after each day.
#
#   scripts/backfill.sh SINCE UNTIL      (dates YYYY-MM-DD, SINCE < UNTIL)
#
# For each day from UNTIL minus one back to SINCE the script runs
# `match judge --since DAY --until DAY+1`, then `match digest --skip-empty`.
# A stop, or a reboot, leaves every finished day judged and reported. A
# rerun over the same dates judges only the pairs that have no verdict from
# this model and prompt, and writes no digest for a day with nothing to
# report. The digest goes to
# $DIGEST_DIR/<UTC date>T<HHMMSS>Z-backfill-<DAY>.md, and each flagged
# profile's part to $DIGEST_DIR/<profile>/ under the same file name. A daily
# run names its digest <UTC date>.md unless a file of that name exists; a
# backfill digest never has that name. Like the daily digest, each reports
# every flag not yet reported, including flags from other runs and other
# dates, so a day's digest can hold flags of days judged earlier, and a
# daily run's flags can land in it.
#
# STOP_AFTER (seconds, default unset) is a budget for the whole walk, for a
# model server that shuts down at a known time. When it runs out during a
# day, that day's judge stops (verdicts stored before the stop are kept),
# that day's digest is still written, and no further day starts.
#
# A day whose judge or digest fails does not end the walk: the failure is
# logged, the walk goes on, and the script exits 1 at the end.
#
# Each day's judge holds <db>.judge-lock: shared when the researcher serve
# on the database takes claims, exclusive when it has none (no serve
# listening, a serve that cannot take claims, or RESEARCHER_WRITES=direct).
# Judges that hold it shared run at once, such as this walk beside the daily
# run, and claim their pairs from serve. A judge that needs the lock
# exclusive fails at its start while another judge holds it, and a judge
# fails while another holds it exclusive. A day's judge that fails that way
# ends the walk, since the later days would fail the same way while that
# run lasts; its digest is still written. The lock is released while each
# day's digest runs, so a judge without claims that starts in that gap ends
# the walk.
#
# Output of the whole walk is appended to one log, $LOG_DIR/<SINCE>.log.
# Run from anywhere; paths are relative to the directory above scripts/. URL, MODEL,
# JOBS and TOKEN_FILE work as in daily.sh: by default the judge calls the
# inference gateway with the token in
# ~/.config/researcher/judge-token, and without a token the script
# exits 1 before judging. INSTANCE works as in daily.sh, with the log in
# <the instance's log directory>/backfill. RESEARCHER defaults as in
# daily.sh, and the package's copy requires INSTANCE.
#
# On an instance that posts flags as tasks ([autobahn] post_from set), run
# it with the MODEL in /etc/researcher/daily.env (empty there means the
# instance's [judge] model): match post creates tasks only for flags from
# that model, so a backfill judged with another model posts nothing.
set -u
INSTANCE=${INSTANCE:-}
if [ -n "$INSTANCE" ]; then
    INSTANCE=$(cd "$INSTANCE" && pwd -P) || exit 1
fi
cd "$(dirname "$0")/.." || exit 1
source scripts/lib.sh || exit 1
require_instance_if_packaged

RESEARCHER=${RESEARCHER:-$RESEARCHER_DEFAULT}
JOBS=${JOBS:-2}
STOP_AFTER=${STOP_AFTER:-}
TOKEN_FILE=${TOKEN_FILE:-}
GATEWAY=http://127.0.0.1:8090/v1
GATEWAY_TOKEN_FILE=${HOME:-}/.config/researcher/judge-token
if [ -n "$INSTANCE" ]; then
    r=("$RESEARCHER" --instance "$INSTANCE")
    if [ -n "${DB:-}" ]; then r+=(--db "$DB"); fi
    URL=${URL:-}
    MODEL=${MODEL:-}
    LOG_DIR=${LOG_DIR:-$("${r[@]}" instance get logs)/backfill} || exit 1
    DIGEST_DIR=${DIGEST_DIR:-$("${r[@]}" instance get digest)} || exit 1
else
    # An instance named in the environment would change the profiles.
    unset RESEARCHER_INSTANCE
    DB=${DB:-data/researcher.db}
    r=("$RESEARCHER" --db "$DB")
    URL=${URL:-$GATEWAY}
    MODEL=${MODEL:-Qwen/Qwen4-35B-A3B/gguf/q4_k_m}
    LOG_DIR=${LOG_DIR:-data/backfill}
    DIGEST_DIR=${DIGEST_DIR:-data/digest}
fi
# Empty URL or MODEL: the instance's config.toml decides.
judge=()
if [ -n "$URL" ]; then judge+=(--url "$URL"); fi
if [ -n "$MODEL" ]; then judge+=(--model "$MODEL"); fi

if [ $# -ne 2 ]; then
    echo "usage: $0 SINCE UNTIL (YYYY-MM-DD; UNTIL is not judged)" >&2
    exit 1
fi
since=$1
until=$2
for d in "$since" "$until"; do
    if ! date_valid "$d"; then
        echo "not a date, YYYY-MM-DD: $d" >&2
        exit 1
    fi
done
# ISO dates compare correctly as strings.
if [[ ! "$since" < "$until" ]]; then
    echo "SINCE must be before UNTIL: $since $until" >&2
    exit 1
fi
if [ -n "$STOP_AFTER" ] && ! [[ "$STOP_AFTER" =~ ^[1-9][0-9]*$ ]]; then
    echo "STOP_AFTER must be a whole number of seconds: $STOP_AFTER" >&2
    exit 1
fi
last=$(date_days_before "$until" 1) || exit 1
# timeout: GNU coreutils on Linux, /usr/bin/timeout on recent macOS;
# Homebrew's coreutils installs GNU's as gtimeout. Both take --foreground
# and exit 124 on timeout.
timeout=
if [ -n "$STOP_AFTER" ]; then
    timeout=$(command -v timeout || command -v gtimeout) || {
        echo "STOP_AFTER needs timeout or gtimeout" >&2
        exit 1
    }
fi

# Without an instance, use the gateway's token file when URL is the
# gateway, TOKEN_FILE is unset and RESEARCHER_LLM_TOKEN is blank. The binary
# also prefers RESEARCHER_LLM_TOKEN. The default applies only when URL is
# the gateway.
if [ -z "$INSTANCE" ] && [ -z "$TOKEN_FILE" ] && [ "${URL%/}" = "$GATEWAY" ] \
    && [ -f "$GATEWAY_TOKEN_FILE" ] \
    && ! [[ "${RESEARCHER_LLM_TOKEN:-}" =~ [^[:space:]] ]]; then
    TOKEN_FILE=$GATEWAY_TOKEN_FILE
fi
if [ -n "$TOKEN_FILE" ]; then
    RESEARCHER_LLM_TOKEN=$(cat "$TOKEN_FILE") || exit 1
    [ -n "$RESEARCHER_LLM_TOKEN" ] || { echo "$TOKEN_FILE is empty" >&2; exit 1; }
    export RESEARCHER_LLM_TOKEN
elif [ -z "$INSTANCE" ] && [ "${URL%/}" = "$GATEWAY" ] \
    && ! [[ "${RESEARCHER_LLM_TOKEN:-}" =~ [^[:space:]] ]]; then
    echo "$GATEWAY is the inference gateway, which requires a token, and" \
        "$GATEWAY_TOKEN_FILE does not exist: set TOKEN_FILE or" \
        "RESEARCHER_LLM_TOKEN, or URL to another server" >&2
    exit 1
fi
export NO_COLOR=1
mkdir -p "$LOG_DIR" || exit 1
exec >>"$LOG_DIR/$since.log" 2>&1

echo "== $(date -u +%FT%TZ) start: judge $last back to $since, newest day first, at ${URL:-the judge URL in config.toml}"
status=0
stopped=
tmp=$(mktemp) || exit 1
trap 'rm -f "$tmp"' EXIT
# SECONDS counts from the shell's start; the budget starts here.
SECONDS=0
next=$until
day=$last
while true; do
    left=
    if [ -n "$STOP_AFTER" ]; then
        left=$((STOP_AFTER - SECONDS))
        if [ "$left" -le 0 ]; then
            echo "== STOP_AFTER $STOP_AFTER s used up; stopping before $day"
            break
        fi
    fi
    echo "== $(date -u +%FT%TZ) judge $day"
    stop=()
    if [ -n "$left" ]; then stop=("$timeout" --foreground "$left"); fi
    # keep_awake keeps a Mac from idle sleep while the judge runs. --until
    # is the day after the last day judged.
    keep_awake ${stop[@]+"${stop[@]}"} "${r[@]}" match judge \
        --since "$day" --until "$next" \
        ${judge[@]+"${judge[@]}"} --jobs "$JOBS" 2>&1 | tee "$tmp"
    rc=${PIPESTATUS[0]}
    if [ "$rc" -eq 124 ] && [ -n "$STOP_AFTER" ]; then
        echo "== match judge stopped after $STOP_AFTER s in total, during $day"
        stopped=1
    elif [ "$rc" -ne 0 ]; then
        echo "== match judge failed for $day"
        status=1
        # Another judge run holds the lock in a mode that excludes this one
        # (exclusive, or at all when this one has no claims): the later days
        # would fail the same way while it runs.
        if grep -q "another judge run is using this database" "$tmp"; then
            echo "== judge lock is held; stopping"
            stopped=1
        fi
    fi
    digest=$DIGEST_DIR/$(date -u +%FT%H%M%SZ)-backfill-$day.md
    if ! "${r[@]}" match digest ${MODEL:+--model "$MODEL"} \
        --out "$digest" --by-profile --skip-empty; then
        echo "== match digest failed for $day"
        status=1
    fi
    if [ -n "$stopped" ] || [ "$day" = "$since" ]; then break; fi
    next=$day
    day=$(date_days_before "$day" 1) || { status=1; break; }
done
echo "== $(date -u +%FT%TZ) end, exit $status"
exit $status
