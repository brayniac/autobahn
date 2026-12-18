#!/bin/bash
# Build the Debian package, install it, and run researcher-daily.service,
# researcher-post.service, researcher-feedback.service and
# researcher-serve.service against a scratch instance, in a disposable
# Debian 13 VM with systemd.
#
#   DISPOSABLE_VM=1 bash tests/package.sh       (from crates/researcher)
#
# It installs packages, creates and deletes the researcher user, writes
# /var/lib/researcher, /etc/researcher, /etc/systemd/system and /etc/fstab,
# and mounts an NFS export at /srv/digest-share, so it refuses to run
# without DISPOSABLE_VM=1. Never run it on a machine that is kept. It
# needs root through sudo and network access for apt and cargo.
#
# The service runs a fake RESEARCHER (set in /etc/researcher/daily.env) that
# records each call, passes `instance get` to the real /usr/bin/researcher,
# sends the judge's request to a local stub server, and writes the digest.
# Nothing contacts arXiv or a model server.
#
# Prints one "ok:" or "FAIL:" line per check and exits 1 if any failed.
set -u
if [ "${DISPOSABLE_VM:-}" != 1 ]; then
    echo "tests/package.sh changes the machine it runs on; set DISPOSABLE_VM=1 in a disposable VM" >&2
    exit 1
fi
cd "$(dirname "$0")/.." || exit 1
src=$PWD
failures=0
ok() { echo "ok: $*"; }
fail() { echo "FAIL: $*"; failures=$((failures + 1)); }
check() { # check DESCRIPTION COMMAND...
    local d=$1
    shift
    if "$@"; then ok "$d"; else fail "$d"; fi
}
step() { echo "== $(date -u +%FT%TZ) $*"; }

step "packages"
sudo apt-get update -qq
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq \
    nfs-kernel-server nfs-common git python3 curl binutils systemd >/dev/null \
    || { echo "apt-get install failed"; exit 1; }

step "build: the repository's .rack-release.sh as on a v<workspace version> tag"
root=$(cd ../.. && pwd)
version=$(sed -n '/^\[workspace\.package\]/,/^\[/s/^version *= *"\([0-9][^"]*\)".*/\1/p' "$root/Cargo.toml" | head -1)
# RESEARCHER_DEB=always: build this crate's version even if it is published.
release() { (cd "$root" && RESEARCHER_DEB=always RACK_CI_REF=refs/tags/$1 bash .rack-release.sh); }
release "v$version" || { echo "release script failed"; exit 1; }
deb=$(ls "$root"/dist/researcher_*.deb)
check "two .debs in dist/" [ "$(ls "$root"/dist/*.deb | wc -l)" = 2 ]
release v0.0.0-not-this >/dev/null 2>&1
check "the release script refuses a tag that is not v$version" [ $? -ne 0 ]
# The refusal comes before dist/ is cleared, so the package is still there.
check "a refused tag leaves dist/ alone" [ -f "$deb" ]

step "contents"
dpkg-deb -I "$deb"
dpkg-deb -c "$deb" | tee /tmp/contents
for f in ./usr/bin/researcher ./usr/share/researcher/scripts/daily.sh \
    ./usr/share/researcher/scripts/backfill.sh ./usr/share/researcher/scripts/lib.sh \
    ./usr/share/researcher/scripts/post.sh \
    ./usr/share/researcher/scripts/pull-profiles.sh \
    ./usr/lib/systemd/system/researcher-post.service \
    ./usr/lib/systemd/system/researcher-post.timer \
    ./usr/lib/systemd/system/researcher-feedback.service \
    ./usr/lib/systemd/system/researcher-feedback.timer \
    ./usr/share/researcher/packaged \
    ./usr/lib/systemd/system/researcher-daily.service \
    ./usr/lib/systemd/system/researcher-daily.timer \
    ./usr/lib/systemd/system/researcher-daily-retry.timer \
    ./usr/lib/systemd/system/researcher-serve.service; do
    check "package lists $f" grep -q " $f\$" /tmp/contents
done

step "install with no researcher user"
sudo systemctl stop researcher-daily.timer 2>/dev/null
if getent passwd researcher >/dev/null; then sudo deluser --quiet researcher; fi
if getent group researcher >/dev/null; then sudo delgroup --quiet researcher; fi
sudo rm -rf /var/lib/researcher
sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq "$deb" >/dev/null \
    || { echo "install failed"; exit 1; }
check "postinst created the researcher user" getent passwd researcher
check "postinst created the researcher group" getent group researcher
check "the user is a system user" [ "$(id -u researcher)" -lt 1000 ]
check "/var/lib/researcher is owned by researcher" \
    [ "$(stat -c %U:%G /var/lib/researcher)" = researcher:researcher ]
for u in researcher-daily.timer researcher-daily-retry.timer \
    researcher-post.timer researcher-feedback.timer researcher-serve.service; do
    s=$(systemctl is-enabled "$u" 2>&1)
    check "$u is disabled ($s)" [ "$s" = disabled ]
    s=$(systemctl is-active "$u" 2>&1)
    check "$u is inactive ($s)" [ "$s" = inactive ]
done
for u in researcher-daily researcher-post researcher-feedback; do
    s=$(systemctl is-active $u.service 2>&1)
    check "$u.service did not run ($s)" [ "$s" = inactive ]
done
check "systemd-analyze verify accepts the units" sudo systemd-analyze verify \
    /usr/lib/systemd/system/researcher-daily.service \
    /usr/lib/systemd/system/researcher-daily.timer \
    /usr/lib/systemd/system/researcher-daily-retry.timer \
    /usr/lib/systemd/system/researcher-post.service \
    /usr/lib/systemd/system/researcher-post.timer \
    /usr/lib/systemd/system/researcher-feedback.service \
    /usr/lib/systemd/system/researcher-feedback.timer \
    /usr/lib/systemd/system/researcher-serve.service
sudo systemd-analyze calendar --iterations=2 '*-*-* 14:00:00 UTC' | sed 's/^/  /'
# check_calendar TIMER NORMALIZED MINUTES: the timer's OnCalendar=, as
# systemd reads it, and two successive times MINUTES apart, the first on a
# multiple of MINUTES past midnight.
check_calendar() {
    local expr out first second
    expr=$(sed -n 's/^OnCalendar=//p' "/usr/lib/systemd/system/$1")
    out=$(TZ=UTC systemd-analyze calendar --iterations=2 "$expr")
    sed 's/^/  /' <<<"$out"
    check "$1 is $2" grep -qxF "Normalized form: $2" <<<"$out"
    first=$(sed -n 's/.*Next elapse: ... \(.*\) UTC$/\1/p' <<<"$out" | head -1)
    second=$(sed -n 's/.*Iteration #2: ... \(.*\) UTC$/\1/p' <<<"$out")
    first=$(date -u -d "$first" +%s) second=$(date -u -d "$second" +%s)
    check "$1 elapses $3 minutes apart, from :00" \
        [ "$((second - first)) $((first % ($3 * 60)))" = "$(($3 * 60)) 0" ]
}
check_calendar researcher-post.timer '*-*-* *:00/2:00' 2
check_calendar researcher-feedback.timer '*-*-* *:00:00' 60
check_property() { # check_property UNIT PROPERTY VALUE
    local got
    got=$(systemctl show -p "$2" --value "$1")
    check "$1 has $2=$3 ($got)" [ "$got" = "$3" ]
}
check_property researcher-post.timer AccuracyUSec 1s
check_property researcher-post.service TimeoutStartUSec 10min
check_property researcher-feedback.service TimeoutStartUSec 30min

step "reinstall over an existing user, and over a hand-made user and directory"
uid=$(id -u researcher)
sudo dpkg -i "$deb" >/dev/null || fail "reinstall"
check "reinstall keeps the uid" [ "$(id -u researcher)" = "$uid" ]
# Purge, so the next install is a first install, as on a host that never had
# the package.
sudo dpkg -P researcher >/dev/null
sudo deluser --quiet researcher
getent group researcher >/dev/null && sudo delgroup --quiet researcher
# As on the autobahn VM: a system user made by hand, and the instance
# directory holding files the package must leave alone.
sudo adduser --system --group --uid 160 --home /nonexistent --no-create-home researcher >/dev/null
sudo chown root:root /var/lib/researcher
sudo install -d -o root -g root /var/lib/researcher/keep
sudo dpkg -i "$deb" >/dev/null || fail "install over a hand-made user"
check "install keeps the hand-made user's uid" [ "$(id -u researcher)" = 160 ]
check "install sets the owner of /var/lib/researcher" \
    [ "$(stat -c %U /var/lib/researcher)" = researcher ]
check "install leaves what is under /var/lib/researcher alone" \
    [ "$(sudo stat -c %U /var/lib/researcher/keep)" = root ]
sudo rmdir /var/lib/researcher/keep

step "upgrade with the timer enabled"
# A 0.1.1 package whose timer description differs, to see the new unit
# file load.
cp debian/researcher-daily.timer /tmp/timer.orig
sed -i 's/^Description=Start/Description=UPGRADED Start/' debian/researcher-daily.timer
rm -rf /tmp/up && mkdir /tmp/up
cargo deb -p researcher --no-build --deb-version 0.1.1-1 --output /tmp/up/ >/dev/null 2>&1 \
    || fail "build the 0.1.1 package"
cp /tmp/timer.orig debian/researcher-daily.timer
sudo systemctl enable researcher-daily.timer 2>/dev/null
sudo chgrp root /var/lib/researcher
before=$(systemctl show -p InvocationID --value researcher-daily.service)
sudo dpkg -i /tmp/up/*.deb >/dev/null || fail "upgrade to 0.1.1"
check "upgraded to 0.1.1" [ "$(dpkg-query -W -f '${Version}' researcher)" = 0.1.1-1 ]
s=$(systemctl is-enabled researcher-daily.timer 2>&1)
check "the upgrade keeps the timer enabled ($s)" [ "$s" = enabled ]
s=$(systemctl is-active researcher-daily.timer 2>&1)
check "the upgrade does not start the timer ($s)" [ "$s" = inactive ]
check "the upgrade does not start the service" \
    [ "$(systemctl show -p InvocationID --value researcher-daily.service)" = "$before" ]
check "the upgrade's unit file is loaded" \
    sh -c "systemctl show -p Description --value researcher-daily.timer | grep -q UPGRADED"
check "the upgrade leaves the group of /var/lib/researcher" \
    [ "$(stat -c %G /var/lib/researcher)" = root ]
sudo systemctl disable researcher-daily.timer 2>/dev/null
sudo dpkg -i "$deb" >/dev/null || fail "downgrade to the release build"
sudo chgrp researcher /var/lib/researcher

step "the package's copy of daily.sh requires INSTANCE"
out=$(sudo -u researcher /usr/share/researcher/scripts/daily.sh 2>&1)
rc=$?
check "daily.sh without INSTANCE exits 1 (exit $rc: $out)" [ $rc = 1 ]
out=$(sudo -u researcher /usr/share/researcher/scripts/post.sh post 2>&1)
rc=$?
check "post.sh without INSTANCE exits 1 (exit $rc: $out)" [ $rc = 1 ]
check "and writes nothing under /usr/share/researcher" [ ! -e /usr/share/researcher/data ]

step "scratch instance: NFS share, profiles checkout, stub server, fake researcher"
sudo install -d -o researcher -g researcher /export/digest
echo "/export/digest 127.0.0.1(rw,sync,no_subtree_check)" | sudo tee /etc/exports >/dev/null
sudo systemctl restart nfs-kernel-server
sudo install -d /srv/digest-share
echo "127.0.0.1:/export/digest /srv/digest-share nfs hard,vers=4.2,x-systemd.mount-timeout=20 0 0" \
    | sudo tee -a /etc/fstab >/dev/null
sudo systemctl daemon-reload
sudo mount /srv/digest-share || fail "NFS mount"
check "/srv/digest-share is an NFS mount" grep -q ' /srv/digest-share nfs' /proc/mounts
sudo -u researcher mkdir -p /srv/digest-share/digest
# The share is outside the instance directory, so the daily unit needs a
# drop-in that requires its mount and lets the unit write it.
sudo install -d /etc/systemd/system/researcher-daily.service.d
sudo tee /etc/systemd/system/researcher-daily.service.d/digest-share.conf >/dev/null <<'UNIT'
[Unit]
RequiresMountsFor=/srv/digest-share

[Service]
ReadWritePaths=/srv/digest-share
UNIT
sudo systemctl daemon-reload

# The profiles: a bare repository the checkout pulls from.
sudo install -d -o researcher -g researcher /opt/profiles.git
sudo -u researcher git init -q --bare -b main /opt/profiles.git
tmp=$(sudo -u researcher mktemp -d)
# match post refuses a profiles directory with no profile in it.
sudo -u researcher mkdir "$tmp/profiles"
sudo -u researcher tee "$tmp/profiles/netstack.toml" <profiles/examples/netstack.toml >/dev/null
sudo -u researcher sh -c "cd $tmp && git init -q -b main && git add -A && git -c user.name=t -c user.email=t@t commit -qm one && git push -q /opt/profiles.git main"
sudo -u researcher git clone -q /opt/profiles.git /var/lib/researcher/profiles-repo
sudo -u researcher sh -c "cd $tmp && echo two > second && git add second && git -c user.name=t -c user.email=t@t commit -qm two && git push -q /opt/profiles.git main"
want_head=$(sudo -u researcher git -C /opt/profiles.git rev-parse main)

sudo -u researcher tee /var/lib/researcher/config.toml >/dev/null <<'TOML'
profiles = "profiles-repo/profiles"
digest = "/srv/digest-share/digest"

[judge]
url = "http://127.0.0.1:8099/v1"
model = "stub"
TOML
sudo -u researcher /usr/bin/researcher --instance /var/lib/researcher instance get digest \
    >/tmp/got-digest 2>&1
check "the real binary reads the instance's digest path ($(cat /tmp/got-digest))" \
    [ "$(cat /tmp/got-digest)" = /srv/digest-share/digest ]

# The stub server answers every request with a fixed JSON body, except on
# /mcp, where it answers enough of autobahn's handshake to connect.
cat >/tmp/stub.py <<'PY'
import http.server, json
class H(http.server.BaseHTTPRequestHandler):
    def do_GET(self): self.reply()
    def do_POST(self):
        msg = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path != "/mcp": return self.reply()
        ident = json.loads(msg).get("id")
        if ident is None: return self.send(202, b"")
        self.send(200, json.dumps({"jsonrpc": "2.0", "id": ident, "result": {}}).encode())
    def reply(self):
        self.send(200, json.dumps({"stub": True, "path": self.path}).encode())
    def send(self, status, body):
        self.send_response(status); self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers(); self.wfile.write(body)
http.server.HTTPServer(("127.0.0.1", 8099), H).serve_forever()
PY
python3 /tmp/stub.py >/tmp/stub.log 2>&1 &
stub=$!

sudo tee /usr/local/bin/fake-researcher >/dev/null <<'SH'
#!/bin/bash
# Record the call, the user and the environment the service gave.
calls=/var/lib/researcher/calls
echo "user=$(id -un) INSTANCE=${INSTANCE:-} HOME=${HOME:-} START=${START:-} $*" >>"$calls"
# ProtectSystem=strict: a directory the user owns outside ReadWritePaths is
# read-only to the service.
if touch /opt/profiles.git/probe 2>/dev/null; then
    rm -f /opt/profiles.git/probe; echo probe=writable >>"$calls"
else
    echo probe=readonly >>"$calls"
fi
if [ "$3 $4" = "instance get" ]; then exec /usr/bin/researcher "$@"; fi
# A file fake-rc holds the exit status of match post and match feedback.
case "$3 $4" in
    "match post" | "match feedback")
        [ -f /var/lib/researcher/fake-rc ] && exit "$(cat /var/lib/researcher/fake-rc)" ;;
esac
case "$3 $4" in
    "match judge") curl -sf -X POST http://127.0.0.1:8099/v1/chat/completions >>"$calls" \
        && echo >>"$calls" ;;
    "match digest")
        out=; while [ $# -gt 0 ]; do [ "$1" = --out ] && out=$2; shift; done
        mkdir -p "$(dirname "$out")" && echo "# fake digest" >"$out" ;;
esac
exit 0
SH
sudo chmod 755 /usr/local/bin/fake-researcher
printf 'RESEARCHER=/usr/local/bin/fake-researcher\nSTART=%s\n' "$(date -u +%F)" \
    | sudo tee /etc/researcher/daily.env >/dev/null

step "systemctl start researcher-daily.service"
today=$(date -u +%F)
sudo systemctl start researcher-daily.service
check "the service run succeeded" [ "$(systemctl show -p Result --value researcher-daily.service)" = success ]
sudo journalctl -u researcher-daily.service --no-pager | tail -20 | sed 's/^/  journal: /'
sudo cat /var/lib/researcher/calls | sed 's/^/  call: /'
check "daily.sh ran as the researcher user" \
    sudo grep -q "^user=researcher INSTANCE=/var/lib/researcher HOME=/var/lib/researcher START=$today .* fetch" \
    /var/lib/researcher/calls
check "the judge reached the stub server" sudo grep -q '"stub": true' /var/lib/researcher/calls
check "the log is under the instance" sudo test -s "/var/lib/researcher/logs/daily/$today.log"
sudo cat "/var/lib/researcher/logs/daily/$today.log" | sed 's/^/  log: /'
check "the digest is on the NFS share" test -s "/srv/digest-share/digest/$today.md"
check "git pull updated the profiles checkout" \
    [ "$(sudo -u researcher git -C /var/lib/researcher/profiles-repo rev-parse HEAD)" = "$want_head" ]

step "a failed pull is logged and the run continues"
sudo mv /opt/profiles.git /opt/profiles.git.away
sudo rm -f /var/lib/researcher/calls
since=$(date '+%F %T')
sudo systemctl start researcher-daily.service
check "the run succeeded after a failed pull" \
    [ "$(systemctl show -p Result --value researcher-daily.service)" = success ]
sudo journalctl -u researcher-daily.service --since "$since" --no-pager | sed 's/^/  journal: /'
check "the journal has git's error" \
    sudo sh -c "journalctl -u researcher-daily.service --since '$since' --no-pager | grep -q 'fatal:'"
check "daily.sh still ran" sudo grep -q ' fetch' /var/lib/researcher/calls
check "a second digest that day takes the T name" \
    sh -c "ls /srv/digest-share/digest/${today}T*Z.md >/dev/null 2>&1"
sudo mv /opt/profiles.git.away /opt/profiles.git

check "ProtectSystem kept /opt read-only to the service" \
    sudo sh -c "grep -q probe=readonly /var/lib/researcher/calls && ! grep -q probe=writable /var/lib/researcher/calls"

step "post and feedback services with post_from unset: nothing runs"
# systemd unloads a oneshot that succeeded, and systemctl show then prints
# the defaults (success, 0). A loaded unit that orders itself after the two
# services keeps their results.
printf '[Unit]\nDescription=keep the results\nAfter=researcher-post.service researcher-feedback.service\n' \
    | sudo tee /run/systemd/system/keep-results.target >/dev/null
sudo systemctl daemon-reload
sudo systemctl start keep-results.target
# run_unit UNIT: start it and print systemctl's exit status, then the unit's
# result and status. A start that fails on a dependency runs nothing and
# leaves the status of the run before, so the first figure is needed.
run_unit() {
    sudo systemctl reset-failed "$1" 2>/dev/null
    sudo systemctl start "$1" 2>/dev/null
    local rc=$?
    echo "$rc $(systemctl show -p Result --value "$1") $(systemctl show -p ExecMainStatus --value "$1")"
}
sudo rm -f /var/lib/researcher/calls
for u in post feedback; do
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service succeeds ($got)" [ "$got" = "0 success 0" ]
done
check "it ran only instance get" \
    sudo sh -c "! grep -q ' match ' /var/lib/researcher/calls && grep -q 'instance get post-from' /var/lib/researcher/calls"

step "post and feedback services with post_from set, against the fake"
sudo cp /var/lib/researcher/config.toml /tmp/config.toml.no-post
echo fake-autobahn-token | sudo -u researcher tee /var/lib/researcher/autobahn-token >/dev/null
# The URL is the stub server.
printf '\n[autobahn]\nurl = "http://127.0.0.1:8099"\ntoken_file = "autobahn-token"\npost_from = "2026-01-01"\n' \
    | sudo -u researcher tee -a /var/lib/researcher/config.toml >/dev/null
sudo rm -f /var/lib/researcher/calls
for u in post feedback; do
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service succeeds ($got)" [ "$got" = "0 success 0" ]
done
check "post ran match post --if-free --skip-old as researcher" \
    sudo grep -q "^user=researcher INSTANCE=/var/lib/researcher HOME=/var/lib/researcher .* match post --if-free --skip-old$" \
    /var/lib/researcher/calls
check "feedback ran match feedback --if-free" \
    sudo grep -q " match feedback --if-free$" /var/lib/researcher/calls
for u in post feedback; do
    echo 3 | sudo tee /var/lib/researcher/fake-rc >/dev/null
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service: exit 3 is success ($got)" [ "$got" = "0 success 3" ]
    echo 1 | sudo tee /var/lib/researcher/fake-rc >/dev/null
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service: exit 1 is a failure ($got)" [ "$got" = "1 exit-code 1" ]
done
sudo rm -f /var/lib/researcher/fake-rc

step "post and feedback services with the real binary, under the sandbox"
sudo cp /etc/researcher/daily.env /tmp/daily.env.fake
sudo sed -i '/^RESEARCHER=/d' /etc/researcher/daily.env
for u in post feedback; do
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service succeeds ($got)" [ "$got" = "0 success 0" ]
    lock=/var/lib/researcher/researcher.db.$u-lock
    check "it made $lock" sudo test -e "$lock"
    # Hold the lock as another run would. File::try_lock is flock on Linux.
    sudo -u researcher flock "$lock" sleep 60 &
    holder=$!
    for _ in $(seq 50); do
        sudo -u researcher flock -n "$lock" true || break
        sleep 0.1
    done
    got=$(run_unit researcher-$u.service)
    check "researcher-$u.service with its lock held ($got)" [ "$got" = "0 success 3" ]
    sudo pkill -u researcher -f "sleep 60"
    wait "$holder" 2>/dev/null
done
sudo journalctl -u researcher-post.service -u researcher-feedback.service --no-pager \
    | tail -20 | sed 's/^/  journal: /'
check "the journal says the run was skipped" \
    sudo sh -c "journalctl -u researcher-post.service --no-pager | grep -q 'post-lock is locked); skipping'"
sudo cp /tmp/daily.env.fake /etc/researcher/daily.env

step "the share configured but not mounted: the service does not run"
sudo umount /srv/digest-share
sudo systemctl stop nfs-kernel-server
sudo rm -f /var/lib/researcher/calls
sudo timeout 120 systemctl start researcher-daily.service
rc=$?
check "start fails without the share (systemctl exit $rc)" [ $rc -ne 0 ]
check "daily.sh did not run" sudo test ! -e /var/lib/researcher/calls
check "nothing was written under the unmounted mount point" [ -z "$(ls -A /srv/digest-share)" ]
got=$(run_unit researcher-post.service)
check "researcher-post.service runs without the share ($got)" [ "$got" = "0 success 0" ]
sudo cp /tmp/config.toml.no-post /var/lib/researcher/config.toml
sudo systemctl start nfs-kernel-server
sudo mount /srv/digest-share

step "researcher-serve.service: no default address"
serve_refuses() { # serve_refuses DESCRIPTION
    local since
    since=$(date '+%F %T')
    sudo systemctl start researcher-serve.service
    local rc=$?
    check "$1: start fails (systemctl exit $rc)" [ $rc -ne 0 ]
    # Restart=on-failure would keep retrying.
    sudo systemctl stop researcher-serve.service
    sudo systemctl reset-failed researcher-serve.service 2>/dev/null
    check "$1: the journal says LISTEN is not set" \
        sudo sh -c "journalctl -u researcher-serve.service --since '$since' --no-pager | grep -q 'LISTEN is not set'"
}
sudo rm -f /etc/researcher/serve.env
serve_refuses "no serve.env"
echo "# no address" | sudo tee /etc/researcher/serve.env >/dev/null
serve_refuses "serve.env without LISTEN"

step "researcher-serve.service: serves under the sandbox"
# stats creates the database, then exits 1 because nothing was harvested.
# With no -shm or -wal, serve has to make them.
sudo -u researcher /usr/bin/researcher --instance /var/lib/researcher stats >/dev/null 2>&1
check "the database exists" sudo test -s /var/lib/researcher/researcher.db
sudo rm -f /var/lib/researcher/researcher.db-shm /var/lib/researcher/researcher.db-wal
echo LISTEN=127.0.0.1:7440 | sudo tee /etc/researcher/serve.env >/dev/null
sudo systemctl start researcher-serve.service || fail "start researcher-serve.service"
body=$(curl -s --max-time 10 --retry 10 --retry-connrefused --retry-delay 1 http://127.0.0.1:7440/stream)
check "GET /stream answers ($body)" grep -q '"end"' <<<"$body"
check "serve is active" [ "$(systemctl is-active researcher-serve.service)" = active ]
# researcher-serve.service sets User=researcher; without it systemd runs
# serve as root.
check "the unit's User is researcher" \
    [ "$(systemctl show -p User --value researcher-serve.service)" = researcher ]
serve_pid=$(systemctl show -p MainPID --value researcher-serve.service)
serve_user=$(ps -o user= -p "$serve_pid" | tr -d ' ')
check "serve's process (pid $serve_pid) runs as researcher ($serve_user)" \
    [ "$serve_user" = researcher ]
sudo journalctl -u researcher-serve.service --no-pager | tail -10 | sed 's/^/  journal: /'

sudo systemctl stop keep-results.target
sudo rm /run/systemd/system/keep-results.target
sudo systemctl daemon-reload

step "the post and feedback timers start their services"
sudo systemctl start researcher-post.timer researcher-feedback.timer
for u in post feedback; do
    s=$(systemctl is-active researcher-$u.timer 2>&1)
    check "researcher-$u.timer is active ($s)" [ "$s" = active ]
done
# post_from is unset again, so the run is instance get and exit 0.
before=$(systemctl show -p InvocationID --value researcher-post.service)
for _ in $(seq 130); do
    [ "$(systemctl show -p InvocationID --value researcher-post.service)" != "$before" ] && break
    sleep 1
done
check "the post timer started its service within 130 s" \
    [ "$(systemctl show -p InvocationID --value researcher-post.service)" != "$before" ]

step "remove and purge"
sudo systemctl start researcher-daily.timer
sudo dpkg -r researcher >/dev/null || fail "remove"
s=$(systemctl is-active researcher-daily.timer 2>&1)
check "remove stops the timer ($s)" [ "$s" != active ]
for u in post feedback; do
    s=$(systemctl is-active researcher-$u.timer 2>&1)
    check "remove stops researcher-$u.timer ($s)" [ "$s" != active ]
done
s=$(systemctl is-active researcher-serve.service 2>&1)
check "remove stops serve ($s)" [ "$s" != active ]
sudo dpkg -P researcher >/dev/null || fail "purge"
check "purge leaves the instance directory" sudo test -e /var/lib/researcher/config.toml
check "purge leaves the user" getent passwd researcher

kill "$stub" 2>/dev/null
if [ "$failures" -gt 0 ]; then
    echo "$failures failure(s)"
    exit 1
fi
echo "all package checks passed"
