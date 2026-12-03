---
status: shipped
opened: 2026-12-02
updated: 2026-12-02
task: AB-94
branch: task/ab-94
prs: [25]
---
# rack-ci test check: ld OOM-killed linking autobahn-client test binaries

Status: shipped. The `rack-ci/test` check builds with
`CARGO_PROFILE_DEV_DEBUG=line-tables-only`. On the pi target that cut peak
guest memory from up to 3741 MiB to at most 3104 MiB (of 3918 MiB) and the
warm wall time from 815-910 s to 573-584 s.

## Goal

AB-94: `rack-ci/test` (`.rack-ci.toml` `[checks.test]`, `target = "pi"`)
failed three times (PR #20, #21, #22) because the linker was killed for
running out of memory. Each failure cost a rerun before a merge. Confirm the
cause from the logs, make the check reliable without slowing it much, and
keep every test running.

## Evidence

Two failed runs on host pi19, both linking `dispatch`:

- PR #20 at a217282, SystemsLab experiment
  `01a2398b-65a7-716f-7c19-356d83330ed5`;
- PR #21 at 6042007, experiment `01a239a6-ead0-714c-f7d1-bc387eb80d3a`.

From the PR #21 log (`systemslab logs --experiment 01a239a6-...`):

```
rack-ci: 3 cpu, 3 GiB, aarch64 6.12.116+deb13-cloud-arm64
...
"-o" "/home/anvil/src/target/debug/build/autobahn-client/86fbdb658213c297/out/dispatch-86fbdb658213c297"
= note: collect2: fatal error: ld terminated with signal 9 [Killed]
error: could not compile `autobahn-client` (test "dispatch") due to 1 previous error
Out of memory: Killed process 7263 (ld) total-vm:933448kB, anon-rss:842648kB, ...
```

The kernel's task dump at the kill shows three `ld` processes at about 820
MiB RSS each (207524, 210527 and 210662 4 KiB pages), three `rustc` at 160 to
240 MiB, and `cargo` at 200 MiB. PR #20's log has the same message for the
same output path (`anon-rss:852960kB`).

Of the `rack-ci/test` runs for this repository created at or after
2026-12-02 20:51 UTC and completed by 2026-12-03 02:16 UTC (`systemslab
experiment list -f created-at -f completed-at`), 13 passed and these 2
failed. Cancelled runs are excluded. A third run failed the same way after
this measurement started: PR #22 at 0cd324e on pi11 (experiment
`01a239da-136e-71fe-4d0d-f1908de7befe`, created 03:02), where ld was
OOM-killed linking `autobahn-client`'s `supervisor` test binary.

The pi target runs the check in a guest, not on the Pi host. The
experiment spec (artifact `experiment.json`) runs the check in an `anvil-vm`
guest: shape `a72.c`, image `debian-13-6.12`, `memory_gib = 4`. A probe in
the same guest (experiment `01a239b1-1de8-71b9-4a55-33d7c8ddc846`) showed
3918 MiB total, about 640 MiB used at idle, no swap, 3 CPUs, GNU ld 2.44 as
the only linker (no `ld.lld`, `mold` or `gold`; `clang` is present), rustc
1.100.0, and rustc routed through sccache with `incremental = false`. The
guest is destroyed after each run, so every run links every test binary.

## Measurement

Each arm ran `SIM_SEEDS=50 cargo test --locked --workspace --all-targets` on
main at 40a366e, in the same guest spec rack-ci uses, three times in one
guest with `rm -rf target` between iterations. A sampler read
`MemTotal - MemAvailable` and the summed RSS of `ld*` processes every 0.25 s.
Iteration 1 of a changed-flags arm starts with sccache cold for those flags;
the baseline's flags were already cached by earlier rack-ci runs. The spec
generator was a scratch script and is not in the tree. 40a366e is before
PR #21's autobahn-client additions; the PR head's own `rack-ci/test` run is
the first line-tables run on the current tree, which has 13 more tests than
40a366e.

| arm | env | iter | wall s | peak used MiB | peak ld RSS sum MiB | max concurrent ld |
| --- | --- | --- | --- | --- | --- | --- |
| baseline | none | 1 | 910 | 3643 | 2299 | 3 |
| | | 2 | 815 | 3351 | 2079 | 3 |
| | | 3 | 876 | 3741 | 2524 | 3 |
| line tables | `CARGO_PROFILE_DEV_DEBUG=line-tables-only` | 1 (cold) | 965 | 3104 | 1767 | 3 |
| | | 2 | 573 | 2970 | 1691 | 3 |
| | | 3 | 584 | 3012 | 1736 | 3 |
| two jobs | `CARGO_BUILD_JOBS=2` | 1 | 813 | 2927 | 1589 | 2 |
| | | 2 | 772 | 2829 | 1747 | 2 |
| | | 3 | 773 | 2769 | 1694 | 2 |
| no debug | `CARGO_PROFILE_DEV_DEBUG=false` | 1 (cold) | 994 | 2900 | 1536 | 3 |
| | | 2 | 524 | 2809 | 1542 | 3 |
| | | 3 | 535 | 2651 | 1390 | 3 |

Experiments: baseline `01a239b2-800a-71a3-f963-62c02fdb3b2e`, line tables
`01a239b2-806a-716f-06c4-33d85cb1a69a`, two jobs
`01a239b2-80ec-7169-fd32-143ccf02edf9`, no debug
`01a239c2-4b36-71d4-194a-263073a694a8`.

Every iteration of every arm ran 20 test targets with 382 passed, 0 failed
and 2 ignored. The 2 ignored tests are the two marked `#[ignore]` in the
tree (`crates/autobahn-server/tests/sim/main.rs:90`,
`crates/autobahn-client/tests/supervisor.rs:188`), ignored in every arm.

Three more line-tables runs, one per fresh guest as rack-ci runs them:
all three passed with no OOM.

| experiment | host | wall s | peak used MiB | peak ld RSS sum MiB |
| --- | --- | --- | --- | --- |
| `01a239db-857f-7101-a2bc-bc1bafc21c66` | pi02 | 593 | 3062 | 1724 |
| `01a239db-85f7-7156-4eef-58763f35dca2` | pi12 | 585 | 2972 | 1569 |
| `01a239db-867a-713c-cd0c-a475520990a6` | pi13 | 591 | 2620 | 1256 |

The baseline did not OOM in these three iterations. Its peak left 177 MiB
free, and the failures show that a slightly worse overlap of three links
crosses the limit. These numbers rest on one guest per arm; the 0.25 s
sampler can miss a peak shorter than that.

## Decisions

- Line tables only, set in the check's command, not in `Cargo.toml`. It cut
  the peak by 400 to 700 MiB, and warm runs were about 290 s faster than the
  baseline, likely because sccache moves and ld reads less debug info (not
  measured separately). Backtraces from failing tests keep file and line. A
  local `cargo test` keeps full debug info for debuggers.

## Ruled out

- `CARGO_BUILD_JOBS=2`: a peak similar to line tables (2769-2927 MiB) but
  warm runs took 772-813 s, about 190 s slower than line tables, because it
  also limits rustc. Reopen if line tables stops being enough; the two can
  be combined.
- `debug = false`: about 240 MiB lower than line tables (161-361 MiB per
  iteration) and about 50 s faster warm,
  but panics in CI lose line numbers in backtraces. Reopen if the line-tables
  peak grows past about 3500 MiB.
- A lighter linker (lld, mold): neither is installed in the guest image.
  Reopen if host-setup's `guest-images/rust.sh` adds one.
- Moving the check to `x86`: not tried. It would also change the
  architecture CI tests on; the smaller change was enough. Reopen if the pi
  guest cannot fit the check with both line tables and `CARGO_BUILD_JOBS=2`.
- Splitting `autobahn-client`'s test binaries: the OOM is three large
  binaries linking at once, not one outsized binary, and every binary links
  the same dependency set, so splitting adds links. Merging the client's
  integration tests into fewer binaries would cut the number of links but is
  a test-layout change; not tried. Reopen if line tables stops being enough.

## Acceptance

AB-94's acceptance asks for three consecutive green `rack-ci/test` runs of
the same head. Rerunning a rack-ci commit status is the rack owner's step
(`rack-ci build` on delta), so the AB-94 attempt review in autobahn
accepted the three fresh-guest SystemsLab runs above in their place: they
use rack-ci's guest spec (shape `a72.c`, `memory_gib = 4`,
`debian-13-6.12`) and the check's command with the new variable. The PR's
own `rack-ci/test` run is the fourth.

## Left to do

- None.
