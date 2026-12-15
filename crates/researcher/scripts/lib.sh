# Helpers for daily.sh and backfill.sh, sourced by both, so they run on
# macOS (BSD date, caffeinate) and on Linux (GNU date). The date flavour is
# detected once, when this file is sourced. All dates are UTC and written
# YYYY-MM-DD.

# GNU date answers --version; BSD date rejects it.
if date --version >/dev/null 2>&1; then
    DATE_GNU=1
else
    DATE_GNU=
fi

# date_days_before DATE N: print the date N days before DATE. Fails if DATE
# is not a date or N is not a whole number.
date_days_before() {
    [[ "$2" =~ ^[0-9]+$ ]] || return 1
    if [ -n "$DATE_GNU" ]; then
        date -u -d "$1 $2 days ago" +%F
    else
        date -u -j -v-"$2"d -f %F "$1" +%F
    fi
}

# date_valid DATE: succeed if DATE is a calendar date written YYYY-MM-DD.
# The pattern rejects forms such as 2026-2-3. BSD date rolls 2026-02-30 over
# to 2026-03-02 where GNU date rejects it, so the date must also print back
# unchanged.
date_valid() {
    [[ "$1" =~ ^[0-9]{4}-[0-9]{2}-[0-9]{2}$ ]] || return 1
    [ "$(date_days_before "$1" 0 2>/dev/null)" = "$1" ]
}

# date_today: print today's date.
date_today() {
    date -u +%F
}

# keep_awake COMMAND...: on macOS, run COMMAND under caffeinate -i, so the
# Mac does not idle-sleep while it runs; elsewhere, run it directly. A
# caffeinate on Linux (the caffeine package) takes other options.
keep_awake() {
    if [ "$(uname)" = Darwin ] && command -v caffeinate >/dev/null 2>&1; then
        caffeinate -i "$@"
    else
        "$@"
    fi
}

# The scripts run from a checkout or from the package's copy in
# /usr/share/researcher. The package ships a file named `packaged` beside
# scripts/, and a checkout has none. Sourcing this file sets, relative to the
# current directory (daily.sh and backfill.sh cd to the directory above
# scripts/ first):
#   PACKAGED: 1 in the package's copy, else empty.
#   RESEARCHER_DEFAULT: the binary to run when RESEARCHER is unset, the
#     release build in a checkout (cargo builds into target/ at the root of
#     the repository, two directories up) and /usr/bin/researcher in the
#     package.
if [ -f packaged ]; then
    PACKAGED=1
    RESEARCHER_DEFAULT=/usr/bin/researcher
else
    PACKAGED=
    RESEARCHER_DEFAULT=../../target/release/researcher
fi

# require_instance_if_packaged: in the package's copy, exit 1 unless
# INSTANCE is set. Without an instance the scripts write to data/, which
# would be under the read-only /usr/share/researcher.
require_instance_if_packaged() {
    if [ -n "$PACKAGED" ] && [ -z "${INSTANCE:-}" ]; then
        echo "$PWD is the package's copy of the scripts; set INSTANCE to" \
            "an instance directory (the service uses /var/lib/researcher)" >&2
        exit 1
    fi
}
