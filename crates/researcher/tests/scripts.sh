#!/bin/bash
# Tests for scripts/daily.sh, scripts/backfill.sh, scripts/post.sh,
# scripts/pull-profiles.sh and scripts/check-terms.sh, run with
#   bash tests/scripts.sh
# from anywhere. Exits 0 if every case passes, 1 otherwise.
#
# The scripts are copied into a scratch repository, so their relative
# defaults (data/...) resolve inside it, and they run against a fake
# RESEARCHER that appends one line per call to $CALLS:
#   token=<set|unset> <arguments>
# It records whether RESEARCHER_LLM_TOKEN is set, never its value, and makes
# no network request. HOME, DB, LOG_DIR and DIGEST_DIR are scratch paths too.
set -u
src=$(cd "$(dirname "$0")/.." && pwd -P) || exit 1
scratch=$(mktemp -d) || exit 1
scratch=$(cd "$scratch" && pwd -P)
trap 'rm -rf "$scratch"' EXIT

repo=$scratch/repo
mkdir -p "$repo/scripts"
cp "$src/scripts/daily.sh" "$src/scripts/backfill.sh" "$src/scripts/lib.sh" \
    "$src/scripts/post.sh" "$src/scripts/pull-profiles.sh" "$repo/scripts/" || exit 1
source "$src/scripts/lib.sh" || exit 1

fake=$scratch/fake-researcher
CALLS=$scratch/calls
cat >"$fake" <<'EOF'
#!/bin/bash
# Fake researcher: record the call, answer `instance get`, exit 0.
if [ -n "${RESEARCHER_LLM_TOKEN+x}" ]; then t=set; else t=unset; fi
echo "token=$t $*" >>"$CALLS"
# FAKE_JUDGE_SLEEP makes the judge run that many seconds, for STOP_AFTER.
# FAKE_JUDGE_FAIL=<day> makes the judge of --since <day> exit 1; with
# FAKE_JUDGE_LOCK set it prints the lock-conflict message first.
if [ "$3 $4" = "match judge" ] && [ "${FAKE_JUDGE_FAIL:-}" = "$6" ]; then
    if [ -n "${FAKE_JUDGE_LOCK:-}" ]; then
        echo "Error: another judge run is using this database (x is locked)" >&2
    fi
    exit 1
fi
# FAKE_DIGEST_SLEEP makes each digest take that many seconds.
if [ -n "${FAKE_DIGEST_SLEEP:-}" ] && [ "$3 $4" = "match digest" ]; then
    sleep "$FAKE_DIGEST_SLEEP"
fi
# FAKE_DIGEST_FAIL=<day> makes the digest whose --out names <day> exit 1.
if [ "$3 $4" = "match digest" ] && [ -n "${FAKE_DIGEST_FAIL:-}" ] \
    && [[ "$*" == *"-backfill-$FAKE_DIGEST_FAIL.md"* ]]; then
    exit 1
fi
if [ -n "${FAKE_JUDGE_SLEEP:-}" ] && [ "$3 $4" = "match judge" ]; then
    exec sleep "$FAKE_JUDGE_SLEEP"
fi
# FAKE_FAIL="<word> <word>" makes that subcommand exit 1, e.g. "match feedback".
if [ -n "${FAKE_FAIL:-}" ] && [ "$3 $4" = "$FAKE_FAIL" ]; then
    exit 1
fi
# FAKE_POST_RC and FAKE_FEEDBACK_RC: the exit status of each match post or
# match feedback call in turn, such as "3 0"; the last one repeats.
rcs=
case "$3 $4" in
    "match post") rcs=${FAKE_POST_RC:-} ;;
    "match feedback") rcs=${FAKE_FEEDBACK_RC:-} ;;
esac
if [ -n "$rcs" ]; then
    n=$(grep -c " $3 $4" "$CALLS")
    set -- $rcs
    while [ "$n" -gt 1 ] && [ $# -gt 1 ]; do
        shift
        n=$((n - 1))
    done
    exit "$1"
fi
if [ "$1" = --instance ] && [[ "$*" == *" instance get "* ]]; then
    case ${@: -1} in
        logs) echo "$2/logs" ;;
        digest) echo "$2/digest" ;;
        source) echo "${FAKE_SOURCE:-oai}" ;;
        post-from) echo "${FAKE_POST_FROM:-}" ;;
        profiles) echo "${FAKE_PROFILES:-$2/profiles}" ;;
    esac
fi
# FAKE_MISSING: the days `missing` prints, space-separated.
if [ "$3" = missing ]; then
    for d in ${FAKE_MISSING:-}; do echo "$d"; done
    exit 0
fi
# FAKE_BACKFILL_FAIL=<day>: a fetch of --until <day> exits 1.
if [ "$3" = fetch ] && [ -n "${FAKE_BACKFILL_FAIL:-}" ] \
    && [[ "$*" == *" --until $FAKE_BACKFILL_FAIL"* ]]; then
    exit 1
fi
if [ "$3 $4" = "run start" ]; then
    echo "${FAKE_RUN_ID:-42}"
fi
exit 0
EOF
chmod +x "$fake"

GATEWAY=http://127.0.0.1:8090/v1
OTHER=http://127.0.0.1:9/v1
MODEL_DEFAULT=Qwen/Qwen4-35B-A3B/gguf/q4_k_m
DB=$scratch/db/researcher.db
LOG=$scratch/log
DIG=$scratch/digest
home_token=$scratch/home-token
home_empty=$scratch/home-empty
mkdir -p "$home_token/.config/researcher" "$home_empty"
echo fake-gateway-token >"$home_token/.config/researcher/judge-token"
echo fake-other-token >"$scratch/other-token"

failures=0
fail() {
    echo "FAIL: $case: $*"
    failures=$((failures + 1))
}

# run SCRIPT [VAR=VALUE...] [-- ARGS...]: run SCRIPT from the scratch
# repository ($run_repo if set) with a clean environment plus the given
# variables; a later VAR= replaces an earlier one, so RESEARCHER= leaves the
# script's default. Sets $rc, $stderr, and $calls (the fake's lines).
run() {
    local script=$1
    shift
    local env=(PATH="$PATH" HOME="$home_token" RESEARCHER="$fake" CALLS="$CALLS"
        DB="$DB" LOG_DIR="$LOG" DIGEST_DIR="$DIG")
    while [ $# -gt 0 ] && [ "$1" != -- ]; do
        env+=("$1")
        shift
    done
    [ "${1:-}" = -- ] && shift
    rm -f "$CALLS"
    : >"$CALLS"
    env -i "${env[@]}" bash "${run_repo:-$repo}/scripts/$script" "$@" \
        2>"$scratch/stderr"
    rc=$?
    stderr=$(cat "$scratch/stderr")
    calls=$(cat "$CALLS")
}

expect_rc() {
    [ "$rc" = "$1" ] || fail "exit $rc, expected $1; stderr: $stderr"
}

expect_calls() {
    local want
    want=$(printf '%s\n' "$@")
    if [ "$calls" != "$want" ]; then
        fail "calls differ"
        echo "  expected:"
        printf '    %s\n' "$@"
        echo "  got:"
        printf '%s\n' "$calls" | sed 's/^/    /'
    fi
}

# Avoid a run that straddles midnight UTC, where "today" would change
# between the script and the expectation.
if [ "$(date -u +%H%M)" -ge 2358 ]; then sleep 150; fi
today=$(date_today)
# The daily RSS run's backfill checks BACKFILL_DAYS (default 7) days ago
# through yesterday.
bf=$(date_days_before "$today" 7)
yday=$(date_days_before "$today" 1)

# --- lib.sh date arithmetic, against fixed answers -------------------------
case="date_days_before"
for t in "2026-01-10 60 2025-11-11" "2026-03-01 1 2026-02-28" \
    "2024-03-01 1 2024-02-29" "2026-01-01 1 2025-12-31" \
    "2026-12-11 0 2026-12-11" "2025-03-30 1 2025-03-29" \
    "2025-10-27 1 2025-10-26" "2026-12-11 365 2025-12-11" \
    "2026-12-11 08 2026-12-03" "2026-12-11 010 2026-12-01"; do
    set -- $t
    got=$(date_days_before "$1" "$2")
    [ "$got" = "$3" ] || fail "$1 minus $2 days: got '$got', expected $3"
done
if date_days_before 2026-01-10 x >/dev/null 2>&1; then fail "accepted N=x"; fi

case="date_valid"
for d in 2026-02-28 2024-02-29 2026-12-31 2000-01-01; do
    date_valid "$d" || fail "rejected $d"
done
for d in 2026-02-30 2025-02-29 2026-13-01 2026-00-10 2026-2-3 26-02-03 \
    2026-02-03x now "" 2026/02/03; do
    if date_valid "$d"; then fail "accepted '$d'"; fi
done

# --- daily.sh --------------------------------------------------------------
case="daily: defaults use RSS fetch, the gateway and its token file"
from=$(date_days_before "$today" 60)
run daily.sh
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"
[ -f "$LOG/$today.log" ] || fail "no log at $LOG/$today.log"

case="daily: gateway URL with a trailing slash still gets the token file"
run daily.sh URL="$GATEWAY/"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $from --url $GATEWAY/ --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: another URL gets no token from the gateway's file"
run daily.sh URL="$OTHER"
expect_rc 0
expect_calls \
    "token=unset --db $DB run start daily" \
    "token=unset --db $DB fetch --source rss" \
    "token=unset --db $DB missing --from $bf --until $yday" \
    "token=unset --db $DB match judge --since $from --url $OTHER --model $MODEL_DEFAULT --jobs 2" \
    "token=unset --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=unset --db $DB run finish 42 --status ok"

case="daily: TOKEN_FILE with another URL is sent"
run daily.sh URL="$OTHER" TOKEN_FILE="$scratch/other-token"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $from --url $OTHER --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: missing token exits 1 before any command"
run daily.sh HOME="$home_empty"
expect_rc 1
expect_calls
[[ "$stderr" == *"requires a token"* ]] || fail "stderr: $stderr"

case="daily: exported RESEARCHER_LLM_TOKEN stands in for the token file"
run daily.sh HOME="$home_empty" RESEARCHER_LLM_TOKEN=fake-env-token
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: blank RESEARCHER_LLM_TOKEN counts as missing"
run daily.sh HOME="$home_empty" RESEARCHER_LLM_TOKEN=" "
expect_rc 1
expect_calls

case="daily: second digest of the day gets a time-stamped name"
mkdir -p "$DIG"
: >"$DIG/$today.md"
run daily.sh
expect_rc 0
digest_call=$(printf '%s\n' "$calls" | grep ' match digest ')
[[ "$digest_call" =~ --out\ $DIG/${today}T[0-9]{6}Z\.md\ --by-profile$ ]] \
    || fail "digest call: $digest_call"
rm -f "$DIG/$today.md"

case="daily: START inside the window sets the judge's since"
w7=$(date_days_before "$today" 7)
s3=$(date_days_before "$today" 3)
run daily.sh WINDOW_DAYS=7 START="$s3" JOBS=4
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $s3 --url $GATEWAY --model $MODEL_DEFAULT --jobs 4" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: START before the window is ignored"
run daily.sh WINDOW_DAYS=7 START="$(date_days_before "$today" 30)"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $w7 --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: START today and WINDOW_DAYS=0"
run daily.sh WINDOW_DAYS=0 START="$today"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB match judge --since $today --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: FETCH_SOURCE=oai runs OAI harvest with --from"
run daily.sh FETCH_SOURCE=oai WINDOW_DAYS=7
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source oai --from $w7" \
    "token=set --db $DB match judge --since $w7 --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: SETS passes repeated --set flags to RSS fetch"
run daily.sh SETS="cs stat"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss --set cs --set stat" \
    "token=set --db $DB missing --set cs --set stat --from $bf --until $yday" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

# A weekday 2 to 6 days ago, inside the default 7-day backfill window.
weekday=
for k in 2 3 4 5 6; do
    d=$(date_days_before "$today" "$k")
    dow=$(date -u -d "$d" +%u 2>/dev/null || date -u -j -f %Y-%m-%d "$d" +%u)
    if [ "$dow" -le 5 ]; then weekday=$d; break; fi
done
[ -n "$weekday" ] || { echo "no weekday found before $today"; exit 1; }

case="daily: a past weekday missing from harvests is fetched after RSS"
run daily.sh FAKE_MISSING="$weekday"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB fetch --source oai --from $weekday --until $weekday" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: with no day missing, no backfill fetch"
run daily.sh FAKE_MISSING=
expect_rc 0
if printf '%s\n' "$calls" | grep -q -- '--source oai'; then
    fail "backfill fetch without a missing day: $calls"
fi
[ "$(printf '%s\n' "$calls" | grep -c ' fetch ')" = 1 ] || fail "calls: $calls"

case="daily: each missing day is fetched with SETS, BACKFILL_DAYS sets the window"
b3=$(date_days_before "$today" 3)
d2=$(date_days_before "$today" 2)
run daily.sh SETS="cs physics:quant-ph" BACKFILL_DAYS=3 FAKE_MISSING="$b3 $d2"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss --set cs --set physics:quant-ph" \
    "token=set --db $DB missing --set cs --set physics:quant-ph --from $b3 --until $yday" \
    "token=set --db $DB fetch --source oai --set cs --set physics:quant-ph --from $b3 --until $b3" \
    "token=set --db $DB fetch --source oai --set cs --set physics:quant-ph --from $d2 --until $d2" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: a missing day is logged before its fetch"
rm -f "$LOG/$today.log"
run daily.sh FAKE_MISSING="$weekday"
grep -qx "== backfill: $weekday has no completed harvest; fetching it" \
    "$LOG/$today.log" || fail "log: $(cat "$LOG/$today.log")"

case="daily: a failed backfill still judges and digests, logs the day, exits 0"
rm -f "$LOG/$today.log"
run daily.sh FAKE_MISSING="$d2" FAKE_BACKFILL_FAIL="$d2"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB fetch --source oai --from $d2 --until $d2" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"
grep -qx "== backfill of $d2 failed; $d2 is still missing" "$LOG/$today.log" \
    || fail "log: $(cat "$LOG/$today.log")"
if grep -q "backfill stopped" "$LOG/$today.log"; then
    fail "logged untried days when none were left: $(cat "$LOG/$today.log")"
fi

case="daily: a failed backfill stops the backfill, logs both days, exits 0"
rm -f "$LOG/$today.log"
run daily.sh FAKE_MISSING="$b3 $d2" FAKE_BACKFILL_FAIL="$b3"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB missing --from $bf --until $yday" \
    "token=set --db $DB fetch --source oai --from $b3 --until $b3" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"
grep -qx "== backfill of $b3 failed; $b3 is still missing" "$LOG/$today.log" \
    || fail "log: $(cat "$LOG/$today.log")"
grep -qx "== backfill stopped; not tried, still missing: $d2" "$LOG/$today.log" \
    || fail "log: $(cat "$LOG/$today.log")"

case="daily: a failed RSS fetch with a failed backfill exits 1"
run daily.sh FAKE_MISSING="$b3" FAKE_BACKFILL_FAIL="$b3" FAKE_FAIL="fetch --source"
expect_rc 1
printf '%s\n' "$calls" | grep -q ' match digest ' || fail "no digest: $calls"
printf '%s\n' "$calls" | grep -q -- "--status failed" || fail "calls: $calls"

case="daily: a failed missing check is logged and does not fail the run"
rm -f "$LOG/$today.log"
run daily.sh FAKE_FAIL="missing --from"
expect_rc 0
grep -qx "== missing failed; no backfill from $bf" "$LOG/$today.log" \
    || fail "log: $(cat "$LOG/$today.log")"

case="daily: BACKFILL_DAYS=0 turns the backfill off"
run daily.sh BACKFILL_DAYS=0 FAKE_MISSING="$weekday"
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source rss" \
    "token=set --db $DB match judge --since $from --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

for bad in cs.DC quant-ph cs+stat astro-ph.CO "cs cs.DC"; do
    case="daily: SETS=$bad (an RSS name) is rejected with the backfill on"
    run daily.sh SETS="$bad"
    expect_rc 1
    expect_calls
    [[ "$stderr" == *"is not an OAI-PMH set spec"* ]] || fail "stderr: $stderr"
done

case="daily: SETS takes an RSS name with BACKFILL_DAYS=0"
run daily.sh SETS="cs.DC quant-ph" BACKFILL_DAYS=0
expect_rc 0
printf '%s\n' "$calls" | grep -qx \
    "token=set --db $DB fetch --source rss --set cs.DC --set quant-ph" \
    || fail "calls: $calls"

case="daily: SETS takes OAI-PMH set specs with the backfill on"
run daily.sh SETS="cs math physics q-bio cs:cs:DC physics:astro-ph:CO"
expect_rc 0
printf '%s\n' "$calls" | grep -q " missing --set cs --set math" \
    || fail "calls: $calls"

case="daily: SETS takes the econ, eess, q-fin and stat archives"
run daily.sh SETS="econ eess q-fin stat q-fin:q-fin:CP"
expect_rc 0
printf '%s\n' "$calls" | grep -q " missing --set econ --set eess --set q-fin --set stat" \
    || fail "calls: $calls"

case="daily: FETCH_SOURCE=oai does not check SETS for the backfill"
run daily.sh FETCH_SOURCE=oai SETS=cs.DC
expect_rc 0

for bad in -1 1.5 x; do
    case="daily: BACKFILL_DAYS=$bad is rejected before any command"
    run daily.sh BACKFILL_DAYS="$bad"
    expect_rc 1
    expect_calls
    [[ "$stderr" == *"BACKFILL_DAYS must be"* ]] || fail "stderr: $stderr"
done

case="daily: FETCH_SOURCE=atom runs Atom date-range fetch with --from"
run daily.sh FETCH_SOURCE=atom WINDOW_DAYS=7
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source atom --from $w7" \
    "token=set --db $DB match judge --since $w7 --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: FETCH_SOURCE=auto runs auto OAI/Atom fallback fetch with --from"
run daily.sh FETCH_SOURCE=auto WINDOW_DAYS=7
expect_rc 0
expect_calls \
    "token=set --db $DB run start daily" \
    "token=set --db $DB fetch --source auto --from $w7" \
    "token=set --db $DB match judge --since $w7 --url $GATEWAY --model $MODEL_DEFAULT --jobs 2" \
    "token=set --db $DB match digest --model $MODEL_DEFAULT --out $DIG/$today.md --by-profile" \
    "token=set --db $DB run finish 42 --status ok"

case="daily: invalid FETCH_SOURCE is rejected before any command"
run daily.sh FETCH_SOURCE=bogus
expect_rc 1
expect_calls
[[ "$stderr" == *"FETCH_SOURCE must be rss, auto, oai or atom"* ]] || fail "stderr: $stderr"

for bad in 0.5 -1 30s "1 2" abc; do
    case="daily: POST_RETRY_WAIT=$bad is rejected before any command"
    run daily.sh POST_RETRY_WAIT="$bad"
    expect_rc 1
    expect_calls
    [[ "$stderr" == *"POST_RETRY_WAIT must be"* ]] || fail "stderr: $stderr"
done

for bad in 2026-02-30 2026-2-3 yesterday; do
    case="daily: START=$bad is rejected"
    run daily.sh START="$bad"
    expect_rc 1
    expect_calls
    [[ "$stderr" == *"START must be a date"* ]] || fail "stderr: $stderr"
done

case="daily: START in the future is rejected"
if [ -n "$DATE_GNU" ]; then
    tomorrow=$(date -u -d "$today 1 day" +%F)
else
    tomorrow=$(date -u -j -v+1d -f %F "$today" +%F)
fi
run daily.sh START="$tomorrow"
expect_rc 1
expect_calls
[[ "$stderr" == *"in the future"* ]] || fail "stderr: $stderr"

case="daily: WINDOW_DAYS must be a number"
run daily.sh WINDOW_DAYS=7d
expect_rc 1
expect_calls

case="daily: instance takes URL, model and token from its config"
inst=$scratch/inst
mkdir -p "$inst"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR=
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source rss" \
    "token=unset --instance $inst missing --from $bf --until $yday" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst run finish 42 --status ok"
[ -f "$inst/logs/daily/$today.log" ] || fail "no log in $inst/logs/daily"

case="daily: instance with source = atom uses atom fetch when FETCH_SOURCE is unset"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_SOURCE=atom
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source atom --from $from" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst run finish 42 --status ok"

case="daily: instance with source = atom can still be overridden by FETCH_SOURCE=rss"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_SOURCE=atom FETCH_SOURCE=rss
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source rss" \
    "token=unset --instance $inst missing --from $bf --until $yday" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst run finish 42 --status ok"

case="daily: instance with stream source still pulls from stream"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_SOURCE=http://producer:8095
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst run finish 42 --status ok"

case="daily: with post_from set, feedback then post after the digest"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_POST_FROM=2026-12-15
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source rss" \
    "token=unset --instance $inst missing --from $bf --until $yday" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst match feedback --if-free" \
    "token=unset --instance $inst match post --if-free" \
    "token=unset --instance $inst run finish 42 --status ok"

case="daily: with post_from and MODEL set, the post gets --model"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_POST_FROM=2026-12-15 \
    MODEL=m
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source rss" \
    "token=unset --instance $inst missing --from $bf --until $yday" \
    "token=unset --instance $inst match judge --since $from --model m --jobs 2" \
    "token=unset --instance $inst match digest --model m --out $inst/digest/$today.md --by-profile" \
    "token=unset --instance $inst match feedback --if-free" \
    "token=unset --instance $inst match post --if-free --model m" \
    "token=unset --instance $inst run finish 42 --status ok"

case="daily: a failed feedback still posts, records failed run status, and exits 1"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_POST_FROM=2026-12-15 \
    FAKE_FAIL="match feedback"
expect_rc 1
[ "$(printf '%s\n' "$calls" | tail -2 | head -1)" = "token=unset --instance $inst match post --if-free" ] \
    || fail "penultimate call: $(printf '%s\n' "$calls" | tail -2)"
[ "$(printf '%s\n' "$calls" | tail -1)" = "token=unset --instance $inst run finish 42 --status failed" ] \
    || fail "last call: $(printf '%s\n' "$calls" | tail -1)"
grep -q "== match feedback failed" "$inst/logs/daily/$today.log" \
    || fail "no feedback failure in the log"

case="daily: a failed run start still runs daily steps and skips run finish"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_FAIL="run start"
expect_rc 0
expect_calls \
    "token=unset --instance $inst instance get logs" \
    "token=unset --instance $inst instance get digest" \
    "token=unset --instance $inst instance get source" \
    "token=unset --instance $inst instance get post-from" \
    "token=unset --instance $inst run start daily" \
    "token=unset --instance $inst fetch --source rss" \
    "token=unset --instance $inst missing --from $bf --until $yday" \
    "token=unset --instance $inst match judge --since $from --jobs 2" \
    "token=unset --instance $inst match digest --out $inst/digest/$today.md --by-profile"

case="daily: a failed post exits 1"
rm -rf "$inst/digest"
run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= FAKE_POST_FROM=2026-12-15 \
    FAKE_FAIL="match post" POST_RETRY_WAIT=0
expect_rc 1
grep -q "== match post failed" "$inst/logs/daily/$today.log" \
    || fail "no post failure in the log"

# posting VAR=VALUE...: a daily run of an instance with post_from set.
posting() {
    rm -rf "$inst/digest" "$inst/logs"
    run daily.sh INSTANCE="$inst" DB= LOG_DIR= DIGEST_DIR= \
        FAKE_POST_FROM=2026-12-15 POST_RETRY_WAIT=0 "$@"
    log=$(cat "$inst/logs/daily/"*.log 2>/dev/null)
}
# count WORDS: how many calls in $calls contain WORDS.
count() {
    printf '%s\n' "$calls" | grep -c -- "$1"
}
expect_count() {
    [ "$(count "$1")" = "$2" ] \
        || fail "$(count "$1") calls of '$1', expected $2"
}
expect_log() {
    [[ "$log" == *"$1"* ]] || fail "not in the log: $1; log: $log"
}
expect_no_log() {
    [[ "$log" != *"$1"* ]] || fail "in the log: $1"
}

case="daily: a post that finds the lock held is tried again"
posting FAKE_POST_RC="3 0"
expect_rc 0
expect_count "match post --if-free" 2
expect_count "match feedback" 1
expect_no_log "match post skipped"
expect_no_log "match post failed"

case="daily: a lock held on every try is logged and is not a failure"
posting FAKE_POST_RC=3
expect_rc 0
expect_count "match post --if-free" 21
expect_log "== match post skipped: the lock was held on all 21 tries"
expect_no_log "match post failed"

case="daily: a post that fails after a skip fails the run"
posting FAKE_POST_RC="3 1"
expect_rc 1
expect_count "match post --if-free" 2
expect_log "== match post failed"

case="daily: a post that exits 1 is not tried again"
posting FAKE_POST_RC=1
expect_rc 1
expect_count "match post --if-free" 1

case="daily: a skipped feedback is not retried, and the post runs"
posting FAKE_FEEDBACK_RC=3
expect_rc 0
expect_count "match feedback --if-free" 1
expect_count "match post --if-free" 1
expect_log "== match feedback skipped"
expect_no_log "match feedback failed"

case="daily: the default wait between post tries is 30 s"
# A sleep on PATH that records its argument and returns at once.
mkdir -p "$scratch/sleep-shim"
printf '#!/bin/bash\necho "$1" >>"%s"\n' "$scratch/sleeps" \
    >"$scratch/sleep-shim/sleep"
chmod +x "$scratch/sleep-shim/sleep"
rm -f "$scratch/sleeps"
posting FAKE_POST_RC=3 POST_RETRY_WAIT= PATH="$scratch/sleep-shim:$PATH"
expect_rc 0
[ "$(sort "$scratch/sleeps" | uniq -c | tr -s ' ')" = " 20 30" ] \
    || fail "sleeps: $(sort "$scratch/sleeps" | uniq -c)"

# --- post.sh ---------------------------------------------------------------
# postsh VAR=VALUE... -- post|feedback: an instance that posts.
postsh() {
    run post.sh INSTANCE="$inst" DB= FAKE_POST_FROM=2026-12-15 "$@"
}
get="token=unset --instance $inst instance get post-from"

case="post.sh post: the instance, --if-free and --skip-old"
postsh -- post
expect_rc 0
expect_calls "$get" \
    "token=unset --instance $inst match post --if-free --skip-old"

case="post.sh feedback: the instance and --if-free"
postsh -- feedback
expect_rc 0
expect_calls "$get" "token=unset --instance $inst match feedback --if-free"

case="post.sh post: MODEL set is passed as --model"
postsh MODEL=m -- post
expect_rc 0
expect_calls "$get" \
    "token=unset --instance $inst match post --if-free --skip-old --model m"

case="post.sh post: MODEL empty passes no --model"
postsh MODEL= -- post
expect_rc 0
expect_calls "$get" \
    "token=unset --instance $inst match post --if-free --skip-old"

case="post.sh feedback: MODEL set is not passed to match feedback"
postsh MODEL=m -- feedback
expect_rc 0
expect_calls "$get" "token=unset --instance $inst match feedback --if-free"

case="post.sh: DB overrides the instance's database"
postsh DB="$DB" -- post
expect_rc 0
expect_calls \
    "token=unset --instance $inst --db $DB instance get post-from" \
    "token=unset --instance $inst --db $DB match post --if-free --skip-old"

for status in 3 1; do
    case="post.sh: exit status $status is passed through"
    postsh FAKE_POST_RC=$status -- post
    expect_rc "$status"
    postsh FAKE_FEEDBACK_RC=$status -- feedback
    expect_rc "$status"
done

for command in post feedback; do
    case="post.sh $command: post_from unset runs nothing and exits 0"
    postsh FAKE_POST_FROM= -- "$command"
    expect_rc 0
    expect_calls "$get"
done

case="post.sh: a failed instance get exits 1"
postsh FAKE_FAIL="instance get" -- post
expect_rc 1
[ "$(count match)" = 0 ] || fail "calls: $calls"

case="post.sh: an unknown command exits 2 and runs nothing"
postsh -- judge
expect_rc 2
expect_calls

case="post.sh: no INSTANCE exits 1 and runs nothing"
run post.sh -- post
expect_rc 1
expect_calls
[[ "$stderr" == *"set INSTANCE"* ]] || fail "stderr: $stderr"

case="post.sh: is executable, as the units run it directly"
[ -x "$src/scripts/post.sh" ] || fail "not executable"

# --- backfill.sh -----------------------------------------------------------
# dayjudge DAY NEXT [URL MODEL]: the judge call expected for one day.
dayjudge() {
    echo "token=set --db $DB match judge --since $1 --until $2 --url $GATEWAY --model $MODEL_DEFAULT --jobs 2"
}
# digests: assert the digest calls in $calls name these days, in order.
digests() {
    local got want
    got=$(printf '%s\n' "$calls" | grep ' match digest ' \
        | sed -E 's/.*-backfill-([0-9-]+)\.md.*/\1/' | tr '\n' ' ')
    want="$*"
    [ "$got" = "$want " ] || fail "digest days: got '$got', want '$want'"
}

case="backfill: newest day first, one judge and one digest per day"
run backfill.sh -- 2024-02-27 2024-03-02
expect_rc 0
# The walk crosses a leap day: 03-01, 02-29, 02-28, 02-27.
expect_calls \
    "$(dayjudge 2024-03-01 2024-03-02)" \
    "$(printf '%s\n' "$calls" | sed -n 2p)" \
    "$(dayjudge 2024-02-29 2024-03-01)" \
    "$(printf '%s\n' "$calls" | sed -n 4p)" \
    "$(dayjudge 2024-02-28 2024-02-29)" \
    "$(printf '%s\n' "$calls" | sed -n 6p)" \
    "$(dayjudge 2024-02-27 2024-02-28)" \
    "$(printf '%s\n' "$calls" | sed -n 8p)"
digests 2024-03-01 2024-02-29 2024-02-28 2024-02-27
for n in 2 4 6 8; do
    line=$(printf '%s\n' "$calls" | sed -n "${n}p")
    [[ "$line" =~ ^token=set\ --db\ $DB\ match\ digest\ --model\ $MODEL_DEFAULT\ --out\ $DIG/[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{6}Z-backfill-2024-[0-9-]+\.md\ --by-profile\ --skip-empty$ ]] \
        || fail "digest call $n: $line"
done
[ -f "$LOG/2024-02-27.log" ] || fail "no log at $LOG/2024-02-27.log"

case="backfill: a single day"
run backfill.sh URL="$OTHER" MODEL=m -- 2026-11-26 2026-11-27
expect_rc 0
[ "$(printf '%s\n' "$calls" | wc -l | tr -d ' ')" = 2 ] || fail "calls: $calls"
[ "$(printf '%s\n' "$calls" | head -n 1)" = "token=unset --db $DB match judge --since 2026-11-26 --until 2026-11-27 --url $OTHER --model m --jobs 2" ] \
    || fail "judge call: $calls"
digests 2026-11-26

for t in "2026-02-27 2026-03-01 2026-02-28" "2025-12-30 2026-01-01 2025-12-31"; do
    set -- $t
    case="backfill: walk from $2 starts on $3"
    run backfill.sh URL="$OTHER" MODEL=m -- "$1" "$2"
    expect_rc 0
    first=$(printf '%s\n' "$calls" | head -n 1)
    [[ "$first" == "token=unset --db $DB match judge --since $3 --until $2 "* ]] \
        || fail "judge call: $first"
done

case="backfill: a failed judge does not end the walk and exits 1"
run backfill.sh FAKE_JUDGE_FAIL=2026-11-25 -- 2026-11-24 2026-11-27
expect_rc 1
digests 2026-11-26 2026-11-25 2026-11-24
[ "$(printf '%s\n' "$calls" | grep -c ' match judge ')" = 3 ] || fail "calls: $calls"
grep -q "== match judge failed for 2026-11-25" "$LOG/2026-11-24.log" \
    || fail "log: $(cat "$LOG/2026-11-24.log")"

case="backfill: a lock conflict ends the walk, still writes that day's digest"
run backfill.sh FAKE_JUDGE_FAIL=2026-11-25 FAKE_JUDGE_LOCK=1 -- 2026-11-24 2026-11-27
expect_rc 1
[ "$(printf '%s\n' "$calls" | grep -c ' match judge ')" = 2 ] || fail "calls: $calls"
digests 2026-11-26 2026-11-25

case="backfill: a failed digest does not end the walk and exits 1"
run backfill.sh FAKE_DIGEST_FAIL=2026-11-25 -- 2026-11-24 2026-11-27
expect_rc 1
[ "$(printf '%s\n' "$calls" | grep -c ' match judge ')" = 3 ] || fail "calls: $calls"
digests 2026-11-26 2026-11-25 2026-11-24
grep -q "== match digest failed for 2026-11-25" "$LOG/2026-11-24.log" \
    || fail "log: $(cat "$LOG/2026-11-24.log")"

case="backfill: missing token exits 1 before judging"
run backfill.sh HOME="$home_empty" -- 2026-11-26 2026-11-27
expect_rc 1
expect_calls

for t in "2026-02-30 2026-03-05" "2026-02-01 2026-02-30" "2026-2-1 2026-03-01" \
    "2026-03-01 2026-03-01" "2026-03-02 2026-03-01"; do
    set -- $t
    case="backfill: $1 $2 is rejected"
    run backfill.sh -- "$1" "$2"
    expect_rc 1
    expect_calls
done

case="backfill: STOP_AFTER ends the walk and still writes that day's digest"
if command -v timeout >/dev/null 2>&1 || command -v gtimeout >/dev/null 2>&1; then
    rm -f "$LOG/2026-11-24.log"
    run backfill.sh STOP_AFTER=1 FAKE_JUDGE_SLEEP=10 -- 2026-11-24 2026-11-27
    expect_rc 0
    expect_calls "$(dayjudge 2026-11-26 2026-11-27)" \
        "$(printf '%s\n' "$calls" | sed -n 2p)"
    digests 2026-11-26
    grep -q "== match judge stopped after 1 s in total, during 2026-11-26" "$LOG/2026-11-24.log" \
        || fail "log: $(cat "$LOG/2026-11-24.log")"
else
    echo "skip: $case (no timeout or gtimeout)"
fi

case="backfill: STOP_AFTER spent between days starts no further day"
if command -v timeout >/dev/null 2>&1 || command -v gtimeout >/dev/null 2>&1; then
    rm -f "$LOG/2026-11-24.log"
    # The judge returns at once; the first digest outlasts the budget.
    run backfill.sh STOP_AFTER=1 FAKE_DIGEST_SLEEP=2 -- 2026-11-24 2026-11-27
    expect_rc 0
    [ "$(printf '%s\n' "$calls" | grep -c ' match judge ')" = 1 ] || fail "calls: $calls"
    digests 2026-11-26
    grep -q "STOP_AFTER 1 s used up; stopping before 2026-11-25" "$LOG/2026-11-24.log" \
        || fail "log: $(cat "$LOG/2026-11-24.log")"
else
    echo "skip: $case (no timeout or gtimeout)"
fi

case="backfill: STOP_AFTER limits a later day's judge to what is left"
real_timeout=$(command -v timeout || command -v gtimeout)
if [ -n "$real_timeout" ]; then
    rm -f "$LOG/2026-11-24.log" "$scratch/timeouts"
    # A timeout on PATH that records the seconds each judge is given.
    mkdir -p "$scratch/shim"
    printf '#!/bin/bash\necho "$2" >>"%s"\nexec "%s" "$@"\n' \
        "$scratch/timeouts" "$real_timeout" >"$scratch/shim/timeout"
    chmod +x "$scratch/shim/timeout"
    # Budget 100 s; the first day's digest takes 2 s, so the second day's
    # judge gets at most 98 s. A judge given the whole budget gets 100.
    run backfill.sh PATH="$scratch/shim:$PATH" STOP_AFTER=100 \
        FAKE_DIGEST_SLEEP=2 -- 2026-11-25 2026-11-27
    expect_rc 0
    digests 2026-11-26 2026-11-25
    given=$(tr '\n' ' ' <"$scratch/timeouts")
    set -- $given
    [ $# = 2 ] && [ "$1" -ge 99 ] && [ "$2" -le 98 ] \
        || fail "seconds given to each judge: $given"
else
    echo "skip: $case (no timeout or gtimeout)"
fi

# --- the Debian package's layout ------------------------------------------
# The package installs the scripts in /usr/share/researcher/scripts with a
# file named `packaged` beside scripts/.
case="checkout: RESEARCHER defaults to the release build"
mkdir -p "$scratch/inst-default"
run daily.sh RESEARCHER= INSTANCE="$scratch/inst-default"
expect_rc 1
[[ "$stderr" == *"target/release/researcher"* ]] || fail "stderr: $stderr"

pkg=$scratch/pkg
mkdir -p "$pkg/scripts" "$scratch/inst-pkg"
cp "$repo/scripts/"*.sh "$pkg/scripts/"
: >"$pkg/packaged"
run_repo=$pkg
for script in daily.sh backfill.sh; do
    case="packaged $script: no INSTANCE exits 1 before any command"
    run "$script" -- 2026-11-26 2026-11-27
    expect_rc 1
    expect_calls
    [[ "$stderr" == *"set INSTANCE"* ]] || fail "stderr: $stderr"
done

case="packaged daily.sh: runs against INSTANCE"
run daily.sh INSTANCE="$scratch/inst-pkg" DB= LOG_DIR= DIGEST_DIR=
expect_rc 0
from=$(date_days_before "$today" 60)
expect_calls \
    "token=unset --instance $scratch/inst-pkg instance get logs" \
    "token=unset --instance $scratch/inst-pkg instance get digest" \
    "token=unset --instance $scratch/inst-pkg instance get source" \
    "token=unset --instance $scratch/inst-pkg instance get post-from" \
    "token=unset --instance $scratch/inst-pkg run start daily" \
    "token=unset --instance $scratch/inst-pkg fetch --source rss" \
    "token=unset --instance $scratch/inst-pkg missing --from $bf --until $yday" \
    "token=unset --instance $scratch/inst-pkg match judge --since $from --jobs 2" \
    "token=unset --instance $scratch/inst-pkg match digest --out $scratch/inst-pkg/digest/$today.md --by-profile" \
    "token=unset --instance $scratch/inst-pkg run finish 42 --status ok"
[ -f "$scratch/inst-pkg/logs/daily/$today.log" ] || fail "no log under the instance"

case="packaged: RESEARCHER defaults to /usr/bin/researcher"
if [ -e /usr/bin/researcher ]; then
    echo "skip: $case (/usr/bin/researcher exists)"
else
    run daily.sh RESEARCHER= INSTANCE="$scratch/inst-pkg"
    expect_rc 1
    [[ "$stderr" == *"/usr/bin/researcher"* ]] || fail "stderr: $stderr"
fi
run_repo=
[ -e "$pkg/data" ] && fail "a script wrote to $pkg/data"

# --- pull-profiles.sh ------------------------------------------------------
# A checkout of a profiles repository whose profiles are in profiles/, one
# commit behind its origin.
git_q() { git -c user.name=t -c user.email=t@example.invalid -c init.defaultBranch=main "$@" >/dev/null 2>&1; }
origin=$scratch/profiles-origin
git_q init -q "$origin"
mkdir -p "$origin/profiles"
echo 'name = "a"' >"$origin/profiles/a.toml"
git_q -C "$origin" add -A
git_q -C "$origin" commit -q -m one
git_q clone -q "$origin" "$scratch/profiles-checkout"
echo 'name = "b"' >"$origin/profiles/b.toml"
git_q -C "$origin" add -A
git_q -C "$origin" commit -q -m two
want_head=$(git -C "$origin" rev-parse HEAD)
pull_inst=$scratch/inst-pull
mkdir -p "$pull_inst/profiles"

case="pull-profiles.sh: pulls the checkout that holds the profiles directory"
run pull-profiles.sh INSTANCE="$pull_inst" FAKE_PROFILES="$scratch/profiles-checkout/profiles"
expect_rc 0
expect_calls "token=unset --instance $pull_inst instance get profiles"
[ "$(git -C "$scratch/profiles-checkout" rev-parse HEAD)" = "$want_head" ] \
    || fail "the checkout was not pulled"
[ -f "$scratch/profiles-checkout/profiles/b.toml" ] || fail "no b.toml after the pull"

case="pull-profiles.sh: a profiles directory outside git is not an error"
run pull-profiles.sh INSTANCE="$pull_inst"
expect_rc 0
expect_calls "token=unset --instance $pull_inst instance get profiles"

case="pull-profiles.sh: a missing profiles directory fails"
run pull-profiles.sh INSTANCE="$pull_inst" FAKE_PROFILES="$scratch/nowhere"
expect_rc 1

case="pull-profiles.sh: a failed pull fails"
rm -rf "$origin"
run pull-profiles.sh INSTANCE="$pull_inst" FAKE_PROFILES="$scratch/profiles-checkout/profiles"
[ "$rc" != 0 ] || fail "exit 0 after a pull from a missing origin"

case="pull-profiles.sh: INSTANCE is required"
run pull-profiles.sh
expect_rc 1

# --- check-terms.sh ----------------------------------------------------------
# Made-up terms: zorbleft and quuxmont stand for a profile name, QZK for a
# project key.
ct_tree=$scratch/ct-tree
ct_terms=$scratch/ct-terms
mkdir -p "$ct_tree"
printf '%s\n' '# comment' zorbleft 'sub:quuxmont' 'exact:QZK(-[0-9]+)?' >"$ct_terms"
ct() {
    bash "$src/scripts/check-terms.sh" "$ct_terms" "$ct_tree" >"$scratch/ct-out" \
        2>"$scratch/stderr"
    rc=$?
    stderr=$(cat "$scratch/stderr")
}
ct_file() {
    rm -rf "$ct_tree"
    mkdir -p "$ct_tree"
    printf '%s\n' "$1" >"$ct_tree/a.rs"
}

for text in 'let foo_zorbleft_bar = 1;' 'fn zorbleft_hash() {}' 'a zorbleft.' \
    'fn QuuxmontHash() {}' 'let x = quuxmont_only;' 'see QZK-12' 'QZK_PLAN'; do
    case="check-terms.sh: finds \"$text\""
    ct_file "$text"
    ct
    expect_rc 1
    grep -qF "a.rs:1:$text" "$scratch/ct-out" || fail "no match reported"
done

for text in 'zorblefts and bzorbleft' 'qzk-12 or QZKX' 'nothing here'; do
    case="check-terms.sh: does not find \"$text\""
    ct_file "$text"
    ct
    expect_rc 0
done

case="check-terms.sh: checks file names"
ct_file ok
: >"$ct_tree/zorbleft_notes.md"
ct
expect_rc 1
grep -qx zorbleft_notes.md "$scratch/ct-out" || fail "file name not reported"

case="check-terms.sh: a terms file with no terms is a usage error"
ct_file ok
printf '# only a comment\n' >"$ct_terms"
ct
expect_rc 2

# --- nothing escaped the scratch paths -------------------------------------
case="scratch repository"
[ -e "$repo/data" ] && fail "a script wrote to $repo/data"

if [ "$failures" -gt 0 ]; then
    echo "$failures failure(s)"
    exit 1
fi
echo "all script tests passed"
