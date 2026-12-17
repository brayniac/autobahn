#!/bin/bash
# Daily run: ingest new arXiv metadata, judge new papers against the
# profiles, then write a digest of the new flags. By default, non-stream runs
# fetch today's announcement from arXiv RSS with Atom API enrichment
# (`FETCH_SOURCE=rss`), avoiding OAI-PMH outages; set `FETCH_SOURCE=auto`
# (OAI-PMH with automatic Atom fallback), `FETCH_SOURCE=oai`, or
# `FETCH_SOURCE=atom` to run a date-range harvest instead, and `SETS`
# (space-separated, default unset -> `cs`) to select arXiv sets. The judge (and
# date-range fetch when FETCH_SOURCE=auto|oai|atom or an instance sets
# `source = "atom"`) looks back WINDOW_DAYS (default 60) days, the judge no
# earlier than START, so a run catches up after a Mac that was off for up to
# that long, and judges papers whose announcement arrives days after
# submission:
#   fetch --source rss [--set ...]: ingests today's RSS announcement and
#     enriches via arXiv's Atom API (falling back to RSS metadata if Atom is
#     unreachable). With FETCH_SOURCE=auto|oai|atom (or instance
#     `source = "atom"`): runs `fetch --source <mode> --from <WINDOW_DAYS
#     days ago>`, harvesting each day through today that is not yet final.
#   missing, then fetch --source oai --from <day> --until <day>: after an
#     RSS fetch only. The RSS feed holds only today's announcement, so a day
#     whose run failed or did not happen is filled here: `missing` lists the
#     days from BACKFILL_DAYS (a whole number, default 7) days ago through
#     yesterday with no completed harvest of a set (no row, or a failed
#     attempt), reading only the database, and each is fetched over OAI-PMH
#     only. Not with the Atom fallback: Atom selects papers by submission
#     day, and the papers announced on a day were submitted earlier, so it
#     would fill the day with the wrong papers and record it complete. The
#     loop stops at the first fetch that fails and logs the days it did not
#     try; they stay missing and each run tries them again until they are
#     older than BACKFILL_DAYS. A fetch ends early at the first request
#     that still fails after its retries, at most 80 minutes (6 tries that
#     each time out after 300 s, and 5 waits of at most 600 s). Requests that
#     succeed only after retries are not limited, so a slow endpoint can
#     delay the judge longer. With the backfill
#     on, each SETS entry must be an OAI-PMH set spec (cs, math, cs:cs:DC,
#     physics:quant-ph, ...), not an RSS name such as cs.DC or quant-ph;
#     otherwise the script exits 1 before any command. BACKFILL_DAYS=0
#     turns the backfill off. A failed backfill does not fail the run.
#   match judge --since <the later of WINDOW_DAYS days ago and START>:
#     judges papers first posted from then through today, skipping pairs
#     already judged. Papers first posted before START (YYYY-MM-DD, not in
#     the future; default unset) are not judged. install-daily.sh sets it.
#     Unset, the judge covers all WINDOW_DAYS days.
#   match digest: writes the papers flagged strong or weak that no earlier
#     digest reported to $DIGEST_DIR/<UTC date>.md, and each flagged
#     profile's part to $DIGEST_DIR/<profile>/ under the same file name.
#     If that date already has a digest or a profile digest, the name is
#     <UTC date>T<HHMMSS>Z.md instead.
#   match feedback, then match post: only with an instance whose
#     config.toml sets [autobahn] post_from. The feedback reads the answers
#     of tasks posted earlier; the post creates a task for each flag the
#     judge gave (MODEL, passed as --model when set) under each mapped
#     profile's current prompt, from post_from on, that has none.
#     researcher-post.timer posts the same flags every 2 minutes, so this
#     post is a catch-up for pairs the timer skipped as old (--skip-old)
#     or that failed. Both run with --if-free
#     and exit 3 when another run (researcher-feedback.service,
#     researcher-post.service or a hand run) holds their lock. A skipped
#     feedback is left to that run. A skipped post is tried again every
#     POST_RETRY_WAIT seconds (a whole number, default 30), 21 tries in all,
#     so the last is about 10 minutes after the first; a post still skipped
#     then is logged. A skip is not a failure.
# Without an instance, URL defaults to the inference gateway,
# http://127.0.0.1:8090/v1. The judge sends the bearer token in the file
# TOKEN_FILE, which the script exports as RESEARCHER_LLM_TOKEN. Without an
# instance, when URL is the gateway and TOKEN_FILE is unset, TOKEN_FILE
# defaults to ~/.config/researcher/judge-token if that file exists
# and RESEARCHER_LLM_TOKEN is not exported; another URL gets no token from
# the default file. A TOKEN_FILE that is set replaces RESEARCHER_LLM_TOKEN.
# If URL is the gateway and there is no token file and no
# RESEARCHER_LLM_TOKEN, the script exits 1 before the fetch. MODEL must be
# a class the gateway serves, as the default is, and one the token's
# classes in the gateway's tokens.toml include.
# The judge runs even if the fetch fails, the digest even if the judge
# fails, and the feedback and the post whatever failed before them, so
# papers fetched and verdicts stored before a failure are still used. Exits
# 1 if any command failed, other than `missing` and the backfill fetches.
#
# Output is appended to $LOG_DIR/<UTC date the run started>.log. Run from
# anywhere; paths are relative to the directory above scripts/.
# RESEARCHER defaults to the release build in a checkout and to
# /usr/bin/researcher in the Debian package's copy
# (/usr/share/researcher/scripts), which also requires INSTANCE.
#
# INSTANCE (default unset) names an instance directory (see the README).
# With it, every command gets --instance, the database, profiles, judge URL,
# model and token file come from its config.toml, the digests go to its
# digest directory and the log to <its log directory>/daily. If its
# config.toml sets `from`, the fetch pulls from that URL instead of
# harvesting, and WINDOW_DAYS only sets the judge's window. DB, URL, MODEL,
# TOKEN_FILE, LOG_DIR and DIGEST_DIR, when set, still override.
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
WINDOW_DAYS=${WINDOW_DAYS:-60}
START=${START:-}
FETCH_SOURCE=${FETCH_SOURCE:-}
SETS=${SETS:-}
BACKFILL_DAYS=${BACKFILL_DAYS:-7}
POST_RETRY_WAIT=${POST_RETRY_WAIT:-30}
POST_TRIES=21
TOKEN_FILE=${TOKEN_FILE:-}
GATEWAY=http://127.0.0.1:8090/v1
GATEWAY_TOKEN_FILE=${HOME:-}/.config/researcher/judge-token
if [ -n "$INSTANCE" ]; then
    r=("$RESEARCHER" --instance "$INSTANCE")
    if [ -n "${DB:-}" ]; then r+=(--db "$DB"); fi
    URL=${URL:-}
    MODEL=${MODEL:-}
    LOG_DIR=${LOG_DIR:-$("${r[@]}" instance get logs)/daily} || exit 1
    DIGEST_DIR=${DIGEST_DIR:-$("${r[@]}" instance get digest)} || exit 1
    source=$("${r[@]}" instance get source) || exit 1
    # Empty unless the instance's [autobahn] post_from is set.
    post_from=$("${r[@]}" instance get post-from) || exit 1
else
    # An instance named in the environment would change the profiles.
    unset RESEARCHER_INSTANCE
    DB=${DB:-data/researcher.db}
    r=("$RESEARCHER" --db "$DB")
    URL=${URL:-$GATEWAY}
    MODEL=${MODEL:-Qwen/Qwen4-35B-A3B/gguf/q4_k_m}
    LOG_DIR=${LOG_DIR:-data/daily}
    DIGEST_DIR=${DIGEST_DIR:-data/digest}
    source=oai
    post_from=
fi
# Empty URL or MODEL: the instance's config.toml decides.
judge=()
if [ -n "$URL" ]; then judge+=(--url "$URL"); fi
if [ -n "$MODEL" ]; then judge+=(--model "$MODEL"); fi

if ! [[ "$WINDOW_DAYS" =~ ^[0-9]+$ ]]; then
    echo "WINDOW_DAYS must be a whole number of days: $WINDOW_DAYS" >&2
    exit 1
fi
if ! [[ "$BACKFILL_DAYS" =~ ^[0-9]+$ ]]; then
    echo "BACKFILL_DAYS must be a whole number of days: $BACKFILL_DAYS" >&2
    exit 1
fi
if ! [[ "$POST_RETRY_WAIT" =~ ^[0-9]+$ ]]; then
    echo "POST_RETRY_WAIT must be a whole number of seconds: $POST_RETRY_WAIT" >&2
    exit 1
fi
if [ -n "$FETCH_SOURCE" ] \
    && [ "$FETCH_SOURCE" != rss ] \
    && [ "$FETCH_SOURCE" != oai ] \
    && [ "$FETCH_SOURCE" != atom ] \
    && [ "$FETCH_SOURCE" != auto ]; then
    echo "FETCH_SOURCE must be rss, auto, oai or atom: $FETCH_SOURCE" >&2
    exit 1
fi
# harvest=1: this run harvests arXiv (not a stream pull), with eff_source.
harvest=
eff_source=
if [ "$source" = oai ] || [ "$source" = rss ] || [ "$source" = atom ]; then
    harvest=1
    if [ -n "$FETCH_SOURCE" ]; then
        eff_source=$FETCH_SOURCE
    elif [ "$source" = atom ]; then
        eff_source=atom
    else
        eff_source=rss
    fi
fi
# The backfill passes SETS to OAI-PMH, which names a category cs:cs:DC
# where RSS takes cs.DC, and an archive physics:quant-ph where RSS takes
# quant-ph. An RSS name is not an OAI-PMH set; if arXiv answered it with
# noRecordsMatch, the day would be recorded complete with no records. The
# RSS fetch translates the OAI-PMH form (rss_fetch.rs, rss_set_spec).
oai_set='^(cs|econ|eess|math|physics|q-bio|q-fin|stat)(:[A-Za-z-]+)*$'
if [ "$eff_source" = rss ] && [ "$BACKFILL_DAYS" -gt 0 ]; then
    for s in $SETS; do
        if ! [[ "$s" =~ $oai_set ]]; then
            echo "SETS: $s is not an OAI-PMH set spec, which the backfill" \
                "needs (cs:cs:DC for cs.DC, physics:quant-ph for quant-ph);" \
                "the RSS fetch takes either form. Or set BACKFILL_DAYS=0" >&2
            exit 1
        fi
    done
fi
from=$(date_days_before "$(date_today)" "$WINDOW_DAYS") || exit 1
since=$from
if [ -n "$START" ]; then
    if ! date_valid "$START"; then
        echo "START must be a date, YYYY-MM-DD: $START" >&2
        exit 1
    fi
    if [[ "$START" > "$(date_today)" ]]; then
        echo "START is in the future: $START" >&2
        exit 1
    fi
    # ISO dates compare correctly as strings.
    if [[ "$START" > "$since" ]]; then since=$START; fi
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
exec >>"$LOG_DIR/$(date -u +%Y-%m-%d).log" 2>&1

backfill=
set_args=()
if [ "$harvest" = 1 ]; then
    for s in $SETS; do
        set_args+=(--set "$s")
    done
    if [ "$eff_source" = oai ] || [ "$eff_source" = atom ] || [ "$eff_source" = auto ]; then
        fetch=(fetch --source "$eff_source" ${set_args[@]+"${set_args[@]}"} --from "$from")
        echo "== $(date -u +%FT%TZ) start: fetch $eff_source from $from, judge from $since"
    else
        fetch=(fetch --source rss ${set_args[@]+"${set_args[@]}"})
        backfill=1
        echo "== $(date -u +%FT%TZ) start: fetch rss, judge from $since"
    fi
else
    fetch=(fetch)
    echo "== $(date -u +%FT%TZ) start: pull from $source, judge from $since"
fi
status=0
run_id=
if raw_run_id=$("${r[@]}" run start daily) && [[ "$raw_run_id" =~ ^[0-9]+$ ]]; then
    run_id=$raw_run_id
else
    echo "== run start daily failed; continuing without run row"
fi
finish_run() {
    if [ -n "$run_id" ]; then
        local run_status=ok
        if [ "$status" != 0 ]; then run_status=failed; fi
        if ! "${r[@]}" run finish "$run_id" --status "$run_status"; then
            echo "== run finish $run_id failed"
        fi
        run_id=
    fi
}
# keep_awake keeps a Mac from idle sleep while a command runs.
if ! keep_awake "${r[@]}" "${fetch[@]}"; then
    echo "== fetch failed"
    status=1
fi
# Fill past days the RSS feed no longer holds. Not a failure of the run:
# the next run tries the day again until it is BACKFILL_DAYS old.
if [ -n "$backfill" ] && [ "$BACKFILL_DAYS" -gt 0 ]; then
    backfill_from=$(date_days_before "$(date_today)" "$BACKFILL_DAYS")
    yesterday=$(date_days_before "$(date_today)" 1)
    if missing=$("${r[@]}" missing ${set_args[@]+"${set_args[@]}"} \
        --from "$backfill_from" --until "$yesterday"); then
        # Stop at the first failure: with OAI-PMH down each fetch would
        # spend a full retry series, and the judge waits for them all.
        days=($missing)
        i=0
        while [ "$i" -lt "${#days[@]}" ]; do
            day=${days[$i]}
            i=$((i + 1))
            echo "== backfill: $day has no completed harvest; fetching it"
            if ! keep_awake "${r[@]}" fetch --source oai \
                ${set_args[@]+"${set_args[@]}"} \
                --from "$day" --until "$day"; then
                echo "== backfill of $day failed; $day is still missing"
                if [ "$i" -lt "${#days[@]}" ]; then
                    echo "== backfill stopped; not tried, still missing:" \
                        "${days[*]:$i}"
                fi
                break
            fi
        done
    else
        echo "== missing failed; no backfill from $backfill_from"
    fi
fi
if ! keep_awake "${r[@]}" match judge --since "$since" \
    ${judge[@]+"${judge[@]}"} --jobs "$JOBS"; then
    echo "== match judge failed"
    status=1
fi
now=$(date -u +%FT%H%M%SZ)
digest=$DIGEST_DIR/${now%%T*}.md
if [ -e "$digest" ] || ls "$DIGEST_DIR"/*/"${now%%T*}.md" > /dev/null 2>&1; then
    digest=$DIGEST_DIR/$now.md
fi
if ! "${r[@]}" match digest ${MODEL:+--model "$MODEL"} \
    --out "$digest" --by-profile; then
    echo "== match digest failed"
    status=1
fi
if [ -n "$post_from" ]; then
    # Exit 3 from --if-free: another run holds the lock. Not a failure.
    rc=0
    "${r[@]}" match feedback --if-free || rc=$?
    if [ "$rc" = 3 ]; then
        echo "== match feedback skipped: another run is reading feedback"
    elif [ "$rc" != 0 ]; then
        echo "== match feedback failed"
        status=1
    fi
    # The run holding the post lock is most often a timer tick posting this
    # run's digest, which may not try the old pairs this run does, so wait.
    tries=1
    while :; do
        rc=0
        "${r[@]}" match post --if-free ${MODEL:+--model "$MODEL"} || rc=$?
        if [ "$rc" != 3 ] || [ "$tries" -ge "$POST_TRIES" ]; then break; fi
        tries=$((tries + 1))
        sleep "$POST_RETRY_WAIT"
    done
    if [ "$rc" = 3 ]; then
        echo "== match post skipped: the lock was held on all $POST_TRIES tries"
    elif [ "$rc" != 0 ]; then
        echo "== match post failed"
        status=1
    fi
fi
finish_run
echo "== $(date -u +%FT%TZ) end, exit $status"
exit $status
