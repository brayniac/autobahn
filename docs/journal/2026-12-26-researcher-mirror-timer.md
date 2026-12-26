---
status: shipped
opened: 2026-12-26
updated: 2026-12-26
task: AB-2544
branch: task/ab-2544
prs: []
---
# researcher: a mirror service and timer

## Goal

The PDF mirror (`mirror index` and `mirror fetch`) last ran on 2026-12-10, on
a machine that mounted the mirror share, before the researcher instance moved
to its VM. `mirror` opens the SQLite database directly, so it runs only where
the database lives. The share is now mounted on the VM (NFS, `/srv/arxiv`,
by hand); this makes the run a packaged daily job.

## What changed

- `crates/researcher/scripts/mirror.sh`: follows `daily.sh` (lib.sh,
  `INSTANCE` required in the package, log to `<logs>/mirror/<UTC date>.log`,
  exit 1 if a step failed). It exits 1 before any command when
  `RESEARCHER_MIRROR` is unset or the root lacks `.researcher-mirror`.
- `crates/researcher/debian/researcher-mirror.service` and
  `researcher-mirror.timer` (06:00 UTC, `Persistent=true`, installed
  disabled), listed in `crates/researcher/Cargo.toml`.
- README "Debian package", `docs/research-portal.md` and `CHANGELOG.md`.

## Decisions

- `--jobs 2`, in `mirror.sh` (`FETCH_JOBS` overrides): the root is a ZFS
  dataset whose write bursts stall the VM's SQLite
  (`2026-12-19-vm-disk-write-stalls.md`). The 2026-12-26 hand run, 25.3 GB at
  about 19 MB/s with 2 jobs, produced 4 slow statements.
- The root is not in the unit: `/etc/researcher/mirror.env`, like
  `daily.env`, so upgrades never touch it and a host with no share fails
  loudly instead of writing to a local directory.
- 06:00 UTC avoids the 14:00 daily run and the 10:12 backup.

## Ruled out

- `mirror extract` (617k PDFs pending): a separate decision.

## Left to do

- On the VM: write `mirror.env`, enable the timer, and watch the first run
  for slow statements. Reopen the job count if they rise.
