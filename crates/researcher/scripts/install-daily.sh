#!/bin/bash
# macOS only: it uses launchd (launchctl, plutil) and BSD date. daily.sh
# and backfill.sh run on Linux too; schedule daily.sh there another way.
# Install, or with --uninstall remove, a launchd agent that runs
# scripts/daily.sh every day at HOUR:MINUTE local time (default 06:00). If
# the Mac is asleep at that time, launchd runs the job when it wakes; if it
# is off, or no one is logged in, that run is skipped. Reinstalling stops a
# run in progress.
# The agent sets daily.sh's START to START if given, else to the START of an
# agent already installed, else to 7 days before today (UTC). Papers first
# posted before START are not judged. URL, TOKEN_FILE, MODEL and JOBS work
# the same way, without the fallback: each is passed to daily.sh if given,
# else kept from the agent already installed, else left to daily.sh's
# defaults: JOBS 2; without INSTANCE, the inference gateway, its token
# file and daily.sh's model; with INSTANCE, the URL, model and token file
# in the instance's config.toml. TOKEN_FILE must be an absolute path and
# JOBS a positive number. To drop a kept setting, --uninstall and install
# again. A URL given without TOKEN_FILE drops the installed TOKEN_FILE, and
# an installed TOKEN_FILE of ~/.config/researcher/judge-token is not
# kept (daily.sh uses it for the gateway by default). Installing that file
# with a URL other than the gateway is refused. --uninstall prints the
# settings it had, since a later install would otherwise lose them.
#
# LABEL (default local.researcher.daily) names the agent, so agents with
# different labels are installed side by side; --uninstall removes the one
# LABEL names. INSTANCE, if set, is made absolute and passed to daily.sh, so
# the agent runs against that instance directory, and launchd's output goes
# to <the instance's log directory>/daily/launchd.log (this needs the
# release binary, to read the instance's config.toml); otherwise it goes to
# data/daily/launchd.log. Other daily.sh settings (DB, WINDOW_DAYS, ...)
# are not passed through; put them in the instance's config.toml or edit
# daily.sh's defaults.
#
# For testing, PLIST (default ~/Library/LaunchAgents/$LABEL.plist) sets the
# plist's path, and NO_LOAD=1 writes or removes the plist without loading
# or unloading anything in launchd.
#
# A second agent for an instance, at 07:30:
#   LABEL=local.researcher.work INSTANCE=~/research-work HOUR=7 MINUTE=30 \
#       scripts/install-daily.sh
set -eu
LABEL=${LABEL:-local.researcher.daily}
case "$LABEL" in
    '' | *[!A-Za-z0-9._-]*)
        echo "LABEL may hold only letters, digits, '.', '_' and '-': $LABEL" >&2
        exit 1
        ;;
esac
PLIST=${PLIST:-$HOME/Library/LaunchAgents/$LABEL.plist}
NO_LOAD=${NO_LOAD:-}
DOMAIN="gui/$(id -u)"
# Settings carried from an installed agent to its replacement.
KEPT="START URL TOKEN_FILE MODEL JOBS"
# Print the plist's value for the environment variable $1, or nothing.
installed() {
    plutil -extract "EnvironmentVariables.$1" raw -o - "$PLIST" 2>/dev/null || true
}

if [ "${1:-}" = --uninstall ]; then
    old=()
    if [ -f "$PLIST" ]; then
        for k in $KEPT; do
            v=$(installed "$k")
            if [ -n "$v" ]; then old+=("$(printf '%s=%q' "$k" "$v")"); fi
        done
    fi
    if [ -z "$NO_LOAD" ]; then
        launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
    fi
    rm -f "$PLIST"
    echo "removed $LABEL"
    if [ ${#old[@]} -gt 0 ]; then
        echo "its settings were ${old[*]}; pass them when reinstalling to keep them"
    fi
    exit 0
fi

HOUR=${HOUR:-6}
MINUTE=${MINUTE:-0}
case "$HOUR" in '' | *[!0-9]*) echo "HOUR must be a number" >&2; exit 1 ;; esac
case "$MINUTE" in '' | *[!0-9]*) echo "MINUTE must be a number" >&2; exit 1 ;; esac
HOUR=$((10#$HOUR))
MINUTE=$((10#$MINUTE))
if [ "$HOUR" -gt 23 ] || [ "$MINUTE" -gt 59 ]; then
    echo "HOUR must be 0-23 and MINUTE 0-59" >&2
    exit 1
fi
# A new URL drops the installed TOKEN_FILE unless TOKEN_FILE is given too,
# so a token meant for the old server is not sent to the new one.
url_given=${URL:+1}
token_file_given=${TOKEN_FILE:+1}
for k in $KEPT; do
    if [ -z "${!k:-}" ] && [ -f "$PLIST" ]; then
        printf -v "$k" '%s' "$(installed "$k")"
    fi
done
if [ -n "$url_given" ] && [ -z "$token_file_given" ]; then TOKEN_FILE=; fi
# daily.sh defaults to the gateway's token file for the gateway only, so a
# carried copy of that path adds nothing and could follow a URL elsewhere.
gateway_token_file=${HOME:-}/.config/researcher/judge-token
if [ -z "$token_file_given" ] && [ "${TOKEN_FILE:-}" = "$gateway_token_file" ]; then
    TOKEN_FILE=
fi
if [ "${TOKEN_FILE:-}" = "$gateway_token_file" ] && [ -n "${URL:-}" ] \
    && [ "${URL%/}" != http://127.0.0.1:8090/v1 ]; then
    echo "TOKEN_FILE is the gateway's token, and URL is not the gateway: $URL" >&2
    exit 1
fi
START=${START:-$(date -u -v-7d +%F)}
if [ "$(date -u -j -f %F "$START" +%F 2>/dev/null)" != "$START" ]; then
    echo "START must be a date, YYYY-MM-DD: $START" >&2
    exit 1
fi
if [[ "$START" > "$(date -u +%F)" ]]; then
    echo "START is in the future: $START" >&2
    exit 1
fi
case "${TOKEN_FILE:-/}" in
    /*) ;;
    *) echo "TOKEN_FILE must be an absolute path: $TOKEN_FILE" >&2; exit 1 ;;
esac
case "${JOBS:-1}" in
    '' | 0* | *[!0-9]*) echo "JOBS must be a positive number: $JOBS" >&2; exit 1 ;;
esac
SCRIPT="$(cd "$(dirname "$0")" && pwd -P)/daily.sh"
REPO="$(dirname "$(dirname "$SCRIPT")")"
[ -x "$SCRIPT" ] || { echo "$SCRIPT is not executable" >&2; exit 1; }

INSTANCE=${INSTANCE:-}
ENV="<key>START</key><string>$START</string>"
if [ -n "$INSTANCE" ]; then
    INSTANCE=$(cd "$INSTANCE" && pwd -P)
    RESEARCHER=${RESEARCHER:-$REPO/../../target/release/researcher}
    LOGS=$("$RESEARCHER" --instance "$INSTANCE" instance get logs)/daily
    ENV="$ENV<key>INSTANCE</key><string>$INSTANCE</string>"
else
    LOGS=$REPO/data/daily
fi

mkdir -p "$(dirname "$PLIST")" "$LOGS"
TMP="$PLIST.tmp"
cat >"$TMP" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key><string>$LABEL</string>
    <key>ProgramArguments</key>
    <array><string>$SCRIPT</string></array>
    <key>EnvironmentVariables</key>
    <dict>$ENV</dict>
    <key>StartCalendarInterval</key>
    <dict>
        <key>Hour</key><integer>$HOUR</integer>
        <key>Minute</key><integer>$MINUTE</integer>
    </dict>
    <key>StandardOutPath</key><string>$LOGS/launchd.log</string>
    <key>StandardErrorPath</key><string>$LOGS/launchd.log</string>
</dict>
</plist>
PLIST
if ! plutil -lint "$TMP" >/dev/null; then
    rm -f "$TMP"
    echo "the generated plist is not valid (does the repository or instance path contain & or <?)" >&2
    exit 1
fi
# plutil escapes these values, so they may hold any character.
passed=""
for k in URL TOKEN_FILE MODEL JOBS; do
    if [ -n "${!k:-}" ]; then
        plutil -insert "EnvironmentVariables.$k" -string "${!k}" "$TMP"
        passed="$passed $k=${!k}"
    fi
done
mv "$TMP" "$PLIST"
if [ -n "$NO_LOAD" ]; then
    echo "wrote $PLIST (NO_LOAD: not loaded), with START=$START${INSTANCE:+ INSTANCE=$INSTANCE}$passed"
    exit 0
fi
launchctl bootout "$DOMAIN/$LABEL" 2>/dev/null || true
# bootout returns before the job is gone; bootstrap fails until it is.
for _ in $(seq 50); do
    launchctl print "$DOMAIN/$LABEL" >/dev/null 2>&1 || break
    sleep 0.1
done
if ! launchctl bootstrap "$DOMAIN" "$PLIST"; then
    echo "bootstrap failed; $PLIST is in place and loads at the next login, or run this script again" >&2
    exit 1
fi
echo "installed $LABEL: $SCRIPT daily at $(printf '%02d:%02d' "$HOUR" "$MINUTE"), with START=$START${INSTANCE:+ INSTANCE=$INSTANCE}$passed"
