#!/bin/bash
# Mirror run: list the arXiv bucket folders that hold wanted papers
# (`mirror index`), then download the PDFs that are missing (`mirror fetch`),
# for researcher-mirror.service. `mirror` opens the database directly, so it
# runs on the machine that holds the instance.
#
# The mirror root comes from RESEARCHER_MIRROR (the service reads
# /etc/researcher/mirror.env, which the package does not ship) and is
# required. It must hold a `.researcher-mirror` file; without it, as when the
# share is not mounted, the script exits 1 before any command, naming the
# file, so the run fails where `systemctl status` shows it.
#
# FETCH_JOBS (default 2) is passed to `mirror fetch --jobs`. Keep it low on
# the VM: the mirror root is a dataset on a ZFS pool whose write bursts stall
# the VM's own SQLite (docs/journal/2026-12-19-vm-disk-write-stalls.md). A
# run at --jobs 2 stored 25.3 GB at about 19 MB/s and produced 4 slow
# statements; raise it only after watching those.
#
# Both commands run even when the first fails, as a failed index leaves the
# earlier listings to fetch from. Exits 1 if either failed. Each command
# records a kind = 'mirror' row in the runs table, which /api/v1/runs shows.
#
# Output is appended to $LOG_DIR/<UTC date the run started>.log, where LOG_DIR
# defaults to <the instance's log directory>/mirror. Run from anywhere; paths
# are relative to the directory above scripts/. RESEARCHER defaults as in
# daily.sh, and in the Debian package's copy INSTANCE is required.
set -u
INSTANCE=${INSTANCE:-}
if [ -n "$INSTANCE" ]; then
    INSTANCE=$(cd "$INSTANCE" && pwd -P) || exit 1
fi
cd "$(dirname "$0")/.." || exit 1
source scripts/lib.sh || exit 1
require_instance_if_packaged

RESEARCHER=${RESEARCHER:-$RESEARCHER_DEFAULT}
FETCH_JOBS=${FETCH_JOBS:-2}
ROOT=${RESEARCHER_MIRROR:-}
if ! [[ "$FETCH_JOBS" =~ ^[1-9][0-9]*$ ]]; then
    echo "FETCH_JOBS must be a positive whole number: $FETCH_JOBS" >&2
    exit 1
fi
if [ -z "$ROOT" ]; then
    echo "RESEARCHER_MIRROR is not set: name the mirror root, in the" \
        "environment or in /etc/researcher/mirror.env" >&2
    exit 1
fi
if [ ! -f "$ROOT/.researcher-mirror" ]; then
    echo "$ROOT/.researcher-mirror is missing: the mirror share is not" \
        "mounted, or the root is not a mirror (create the file in a" \
        "mounted root to mark it)" >&2
    exit 1
fi
if [ -n "$INSTANCE" ]; then
    r=("$RESEARCHER" --instance "$INSTANCE")
    if [ -n "${DB:-}" ]; then r+=(--db "$DB"); fi
    LOG_DIR=${LOG_DIR:-$("${r[@]}" instance get logs)/mirror} || exit 1
else
    unset RESEARCHER_INSTANCE
    DB=${DB:-data/researcher.db}
    r=("$RESEARCHER" --db "$DB")
    LOG_DIR=${LOG_DIR:-data/mirror}
fi
export NO_COLOR=1
mkdir -p "$LOG_DIR" || exit 1
exec >>"$LOG_DIR/$(date -u +%Y-%m-%d).log" 2>&1

echo "== $(date -u +%FT%TZ) start: mirror index, fetch to $ROOT, jobs $FETCH_JOBS"
status=0
if ! keep_awake "${r[@]}" mirror index; then
    echo "== mirror index failed"
    status=1
fi
if ! keep_awake "${r[@]}" mirror fetch --root "$ROOT" --jobs "$FETCH_JOBS"; then
    echo "== mirror fetch failed"
    status=1
fi
echo "== $(date -u +%FT%TZ) end, exit $status"
exit $status
