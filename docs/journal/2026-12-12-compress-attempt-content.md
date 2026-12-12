---
status: shipped
opened: 2026-12-12
updated: 2026-12-12
task: AB-184
branch: task/ab-184
prs: []
---
# Store attempt trajectories and diffs zstd-compressed

## Goal

The server VM's 20G root disk filled on 2026-12-12 at about 05:55Z, and
server calls failed with `database error: (code: 13) database or disk is
full`. 16G was pre-upgrade database copies in `/root`, one per release from
0.1.6 to 0.1.24, written by the CHANGELOG backup snippet (0.1.8, "Upgrading
from 0.1.7"), which never removes one. The live database was 1.6G. The old
copies were deleted and the disk grown to 50G outside this repository.

`dbstat` on a copy of the production database (figures from the task, not
re-measured): `attempts` 1,506 MB of 1,564 MB; within it `trajectory`
1,319 MB, `diff` 170 MB, `prompt` 11 MB. Both columns were plain TEXT.

The owner decided to keep trajectories in the database, compressed with zstd,
in place of moving them to files, so backup and restore stay as they are.

## What landed

- `crates/autobahn-server/src/service/content.rs`: `encode` (zstd level 3),
  `decode` (reads a zstd frame or plain text, told apart by the frame magic
  `28 B5 2F FD`, which no UTF-8 string starts with), and
  `Service::compress_attempt_content`, which rewrites TEXT values as BLOBs,
  16 rows per write transaction, compressing outside the lock.
- `record_attempt` (`service/training.rs`) compresses trajectory and diff on
  a blocking thread before the write transaction. `backfill_usage` and
  `training_attempts` (which the export uses) decode. No other code reads the
  two columns' content: `attempt_usage` reads `attempt_turns`, and
  `content_stored` is an `IS NOT NULL` test, true for either form.
- `serve` runs `compress_attempt_content` in the background at startup;
  `autobahn-server attempts-compress` runs it in the foreground
  (`main.rs`).
- CHANGELOG, Unreleased: an "Upgrading from 0.1.25" section with backup,
  prune and rollback snippets keeping copies in `/srv/autobahn/backups/`
  and running SQLite only on local disk, a free-space check on
  `/var/lib/autobahn` and the NFS directory (twice `autobahn.db` plus
  `autobahn.db-wal`), a VACUUM snippet, what to do when the background
  compression fails, and what 0.1.25 does with compressed rows. design.md, "Stored
  form of trajectories and diffs".

## Measurements

All on a copy of the production database (1,419 attempts, 1,643,581,440
bytes), on an Apple M4 Max, one run each. The VM was not reachable, so its
times are unknown.

| Step | Result |
| --- | --- |
| zstd CLI per row, `-T1`, trajectories (1,384,126,313 B) | level 1: 319.1 MB, 2.0 s; level 3: 278.8 MB, 2.7 s; level 9: 259.6 MB, 8.5 s; level 19: 250.7 MB, 214.6 s |
| zstd CLI per row, `-T1`, diffs (179,186,141 B) | level 1: 41.1 MB; level 3: 38.8 MB, 0.7 s; level 9: 35.1 MB, 2.1 s; level 19: 32.2 MB, 55.7 s |
| `attempts-compress`, release build | 1,415 rows, 1,563,312,454 B of text to 317,377,702 B (4.93x), 11.2 s wall, 177 MB peak footprint |
| `VACUUM` with the sqlite3 CLI | file 1,643,610,112 B to 397,000,704 B, 3.0 s; `quick_check` ok; `attempts` 333 MB in `dbstat` |

MB here is 10^6 bytes. The task's `dbstat` figures are MiB: 1,384,126,313 B
of trajectory text is 1,320 MiB, and 179,186,141 B of diffs is 171 MiB.

Byte identity on the copy: `training-export` from the uncompressed copy and
from the compressed one produced identical `sft.jsonl`, `claims.jsonl`,
`dpo_handoff.jsonl` and `dpo_attempts.jsonl` (`diff -r`; only
`manifest.json`'s `generated_at` differed). A script decompressed all 2,823
stored values with the zstd CLI and compared them with the original text: 0
mismatches.

## Decisions

- In-place rewrite of the same columns, in place of a new BLOB column with a
  backfill. SQLite keeps a BLOB as a BLOB in a TEXT-affinity column, so a
  value's own storage class says which form it is, and a mixed table needs no
  extra column. A new column would need the old one dropped afterwards, and
  `ALTER TABLE DROP COLUMN` rewrites the table, adding a second full pass.
- No sqlx migration. SQL has no zstd function, so the rewrite is Rust code
  either way. It runs after startup in batches, not inside `Service::open`,
  so startup does not wait for it and each write lock is held for one batch.
  11.2 s on the copy would have been tolerable at startup, but the VM's time
  is unknown.
- Level 3. Level 9 saves 7% more on trajectories for three times the CPU;
  level 19 saves 10% for 80 times.
- Diffs compressed too: 179 MB to 39 MB. Prompts left as TEXT: at 11 MB
  they are not worth the change. (`prompt_sha256` is computed from the
  request, `service/training.rs:440`, and only `training_attempts` reads the
  stored prompt.)
- `MAX_TRAJECTORY_BYTES` and `MAX_DIFF_BYTES` limit the uncompressed text,
  which is what a reader gets back and what the export holds in memory.
- VACUUM is left to the operator (CHANGELOG snippet), with the service
  stopped. Running it from `serve` would hold an exclusive lock for the
  duration and needs free space the server cannot check.
- Upgrade copies are named `autobahn-upgrade-<version>.db`, so the prune
  glob cannot match a nightly copy (`autobahn-<UTC stamp>.db.zst`) in the
  same directory, and the nightly prune (`find -name 'autobahn-*.db.zst'`)
  cannot match an upgrade copy.
- The backup and rollback snippets never open a SQLite file on the NFS
  export. `.backup` of a WAL database writes a WAL-mode file, and opening it
  creates `-wal` and `-shm` beside it; SQLite in WAL mode does not work over
  NFS. The backup runs `VACUUM INTO` to a temporary file in
  `/var/lib/autobahn` (a rollback-journal file, header bytes 18-19 `01 01`),
  verifies it there, copies it to `/srv/autobahn/backups/` as `.part`,
  compares it with `cmp`, and renames it. This follows brayniac/infra's
  nightly `autobahn-backup` (`host-setup/install-autobahn-server`), which
  also runs `VACUUM INTO` to local disk and renames a `.part` file on NFS.
  The snippet uses `cp` and a rename on NFS in place of a `mv` across file
  systems: the export squashes every user to `autobahn`, and I don't know
  whether GNU `mv` run as root exits non-zero when it cannot set root as
  the owner there. The rollback copies the backup to local disk, verifies
  it there, and installs it from there. Free space is checked on both file
  systems the snippet writes to. Root can write to
  `/srv/autobahn/backups/`: the export is `all_squash` with anonuid set to
  the `autobahn` user, so files land owned by `autobahn` (measured by the
  lead on the VM, 2026-12-12).

## Ruled out

- Moving trajectories to files: the owner's decision (task AB-184), since
  the database stays the only store to back up. Reopen if the compressed
  database outgrows the disk again.
- Compressing inside a sqlx migration: not possible in SQL. Reopen if a zstd
  SQLite extension is loaded by the server.

## Verification

- `cargo test -p autobahn-server --test training text_and_compressed
  backfill_reads` and `cargo test -p autobahn-server --lib content`.
- Mutation checks, each reverted:
  - `decode` treats every value as text (`if false && is_compressed`): both
    integration tests fail at `training_attempts`.
  - The backfill compresses each value without its last byte: the read-back
    after compression in `text_and_compressed_content_read_back_identical`
    fails (`training.rs:1837`).
  - `record_attempt` stores `s.as_bytes().to_vec()` (the text as a BLOB,
    not compressed): before the magic-byte assertion the whole suite
    passed; with it, `text_and_compressed_content_read_back_identical`
    fails with `("7B227479", "2D780A2B")` against
    `("28B52FFD", "28B52FFD")`.
- The CHANGELOG snippets were run under `dash -e` on macOS with a GNU-style
  `stat` shim and a `df` shim for free space, against a small WAL database
  whose rows were all still in `-wal`: a verified backup (500 tasks, mode
  0600, header `01 01`, nothing but the `.db` in the NFS stand-in);
  refusals for an existing backup, `.part` or temporary file, a missing
  directory, too little free space on either file system, a missing
  database and no sqlite3; failures of `VACUUM INTO`, of the integrity
  check and of `cmp`, each leaving no file behind; prune keeping the 2
  newest upgrade copies and no nightly copy; rollback refusals (no backup,
  temporary file exists, low space, `cmp`, integrity, no `tasks` table, no
  sqlite3) and the command sequence with `systemctl`, `apt` and `install`
  shimmed. Not run against a real NFS mount.

## Left to do

- Time the background compression and VACUUM on the VM, and the backup
  snippet's `VACUUM INTO` plus copy to `/srv/autobahn/backups/`. For
  comparison, the lead measured `.backup` of the 1.6 GB database straight
  to the NFS directory at 9.1 s on 2026-12-12; the snippet no longer does
  that.
