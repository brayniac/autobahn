---
status: open
opened: 2026-12-19
updated: 2026-12-20
task: AB-1638
branch: task/ab-1638
prs: [252]
---

# What stalls writes on the research VM's disks

## Goal

Find why writes to three SQLite databases on the research VM stalled together
on 2026-12-18 from 15:02:40 UTC, and how often it happens. Follows
[writes through serve](2026-12-18-researcher-all-writes-through-serve.md),
which makes such a stall a retried write and does not remove it. Read only:
nothing on the hypervisor or the VM was changed.

## Result

The cause is other guests' write bursts on the hypervisor (`delta`). Both of
the VM's disks are zvols on the ZFS pool `spool`, and SystemsLab job guests
run from clones on the same pool. When a guest writes several GiB faster than
the pool can drain, writes from every guest on the pool wait. Outcome open:
the fix needs the owner's decision (below).

## Evidence

Measured, from logs and metrics already recorded:

- 2026-12-05 to 2026-12-19, the VM's journal has 1,234 `slow statement`
  warnings (1 s or more). Grouped with gaps under 60 s they are 624 stalls,
  118 of them with a statement of 5 s or more. They fall in every hour of the
  day, so no timer explains them.
- 117 of the 118 overlap the life of a job guest on delta (`zpool history`
  clone and destroy times). A guest existed 49% of the time. With the stall
  times shifted at random, 1,000 times, the median overlap was 34 and the
  largest 80.
- The other one, 2026-12-14 07:04:09 to 07:22:38 (longest statement 313 s),
  began 13 s after `zpool trim spool` was started on delta. The SSDs' HBA does
  not survive UNMAP to them; delta has been out of the trim schedule since
  that day (brayniac/infra 14d0bb1f). It is a separate, closed cause.
- With a guest present, the share of 30 s samples inside a stall of 5 s or
  more rises with delta's write rate: 0.7% at 10-20 MB/s, 4% at 20-80, 29% at
  80-120, 53% at 120-160. Without a guest it was 0% of 4,060 samples. Only 26
  of those were above 80 MB/s, and the metric sums all of delta's disks, so
  they may be writes to another pool.

The incident itself was a dose-response experiment on this effect, submitted
for other work. Its guest ran on delta from 15:01:00 to 15:16:43 and
repeatedly wrote 0, 1 or 4 GiB through the page cache:

- Delta's writes went from about 12 MB/s to 130-175 MB/s from 15:04 to 15:16.
  `spool` synced 77 transaction groups in those 943 s, about 12 s each,
  against about 3.5 s each during the guest before it.
- The first 4 GiB cell began at 15:02:50. A control in that guest, 64 KiB of
  `dd` with O_DIRECT and O_DSYNC, took a median of 34 s after 4 GiB (10
  cells, maximum 51 s) and 1 s after 0 or 1 GiB.
- No slow statement on the VM began in a 0 or 1 GiB cell. Those cells last 1
  to 2 s, so this is a weak control.
- The same script at the same time on hv03, whose disk is NVMe: median 1 s
  after 4 GiB, maximum 12 s.
- In the first 4 GiB cell the guest's disk completed under 2 MB in 24 s, with
  1.1 GB still dirty in the guest, while delta wrote 38 to 85 MB/s.

Mechanism, inferred from the numbers and ZFS's design, not observed during a
stall:

- `zfs_dirty_data_max` on delta is 4 GiB, counted per pool. Above 60% of it
  ZFS delays each write, and at 100% every writer to that pool waits for a
  transaction group to finish. 4 GiB at about 140 MB/s is 31 s, which matches the 34 s
  median. 1 GiB fits under the limit, which matches the missing effect.
- Since delta booted on 2026-12-14, `dmu_tx_dirty_delay` is 851,017 and
  `dmu_tx_dirty_over_max` is 1,237, so both limits have been reached.
- At 23:40:01 on 2026-12-19 a transaction group with 3.1 GB dirty, under the
  limit, took 19 s to sync, and the VM logged no slow statement. Busy drives
  alone did not stall it.
- `spool` drains slowly: two Samsung 860 EVO 4 TB (consumer SATA), 73% full,
  no separate log device, and not trimmed. How much each of these costs was
  not measured.

## Ruled out

- Contention between researcher's writers: three unrelated databases stall
  together, and so does a guest with no database. Reopen if a stall appears
  with no guest on delta.
- Scrubs, snapshots and backups at the incident: `spool` was last scrubbed on
  2026-12-05, its only snapshots are image snapshots, and no backup timer runs
  near 15:00 UTC.
- A failing drive: both SSDs pass SMART with no reallocated sectors, program
  failures or logged errors, and delta's kernel log has no I/O error or HBA
  reset since it booted on 2026-12-14. Reopen if one appears.
- A separate log device (SLOG) as the fix: the wait is for dirty data to
  drain, which a SLOG does not speed up. Read from ZFS's design, not tested.
- Raising `zfs_dirty_data_max`: it allows a larger burst before the wait and
  makes the wait longer.

## Proposed to the owner, not applied

1. Move the VM's two disks (70 GB) off `spool` to delta's root filesystem,
   865 GB free on two enterprise SATA SSDs. Recommended: it stops sharing a
   pool with job guests. Costs: a short outage; that filesystem is RAID 0, as
   `spool` is a stripe, so nightly backups stay the only copy; and it is not
   encrypted, where `spool` is. Check its write latency first. If dirty data
   on `spool` is the cause, stalls should stop; if they continue, this
   explanation is wrong.
2. Limit each job guest's write rate on delta below the drain rate (libvirt
   `iotune`). anvil has no such option today, so it needs a change there.
3. Send write-heavy jobs to hv03 rather than delta. No infrastructure change,
   but it relies on whoever submits the job.

## Left to do

- The owner's choice among the three.
- Optional: per-device latency and the throttle counters recorded during a
  stall, to confirm the mechanism.
