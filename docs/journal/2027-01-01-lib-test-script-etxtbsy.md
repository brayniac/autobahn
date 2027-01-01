---
status: shipped
opened: 2027-01-01
updated: 2027-01-01
task: AB-6180
branch: task/ab-6180
prs: []
---

# Lib tests that write a script and run it at once: ETXTBSY

## Goal

rack-ci/test failed three times on 2027-01-01 on tests that the pull
requests did not touch: on PR #360 and #377,
`host::tests::a_tmux_that_hangs_or_fails_falls_back_to_the_lead_records`, and
on PR #383, `host::tests::a_tmux_server_that_is_gone_has_no_leads`
(`crates/autobahn-client/src/host.rs`). Both got the lead-record fallback
with the reason `tmux list-panes: Text file busy (os error 26)` where the
stand-in `tmux` should have answered. Cargo stops at the failed binary, so
no client integration test and no server test ran on those heads.

Outcome: every lib test that writes a script and runs it now writes it with
the existing `test-support/write_exe.rs` helper (AB-1307, fbb93d6e, #236).
A stress run shows the old write failing and the helper not (below).

## Mechanism

The test's `script` helper wrote the stand-in with `std::fs::write` and
set mode 0o755, and the code under test ran it at once. While
`std::fs::write` holds the file open for writing, a child that another test
thread spawns inherits that descriptor. `O_CLOEXEC` closes it only at that
child's exec, and for as long as any process holds a write descriptor to a
file, `execve` of it fails with ETXTBSY. The helper has a `sh` child write
the file (`cat > "$1"`). `sh` is single-threaded and starts nothing while it
writes, so once it has exited no process holds the descriptor. It is the
window the last section of
[2026-12-07-exe-path-vfork-window.md](2026-12-07-exe-path-vfork-window.md)
names for `std::fs::copy`, and the one `copy_exe` in
`crates/autobahn-client/tests/supervisor.rs` avoids with `cp`.

## Measurements

A temporary `#[ignore]` lib test, not in the tree (code below), run on an
8-CPU x86_64 Linux machine (kernel 7.2, glibc 2.41) with a load average near
80: six threads loop on `Command::new("true").status()`, and four threads
each, for 25 s, write a new `#!/bin/sh\nexit 0` script, run it, and count
the spawns that fail with ETXTBSY. `STRESS_MODE=old` writes as the old
helper did; `new` uses `write_exe`.

| Mode | Script runs | ETXTBSY | Background spawns | Result |
| --- | --- | --- | --- | --- |
| old (`std::fs::write`) | 15720 | 167 (1.06%) | 32220 | fails |
| new (`write_exe`) | 4937 | 0 | 34187 | passes |

The new mode runs fewer scripts in the same time because each write is an
extra `sh` spawn. At the old mode's rate, 4937 runs would have shown about
52 failures.

```rust
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn old_write(p: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(p, body).unwrap();
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[ignore]
fn stress_txtbsy() {
    let mode = std::env::var("STRESS_MODE").unwrap();
    let secs: u64 = std::env::var("STRESS_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(20);
    let stop = Arc::new(AtomicBool::new(false));
    let spawns = Arc::new(AtomicUsize::new(0));
    let mut spawners = Vec::new();
    for _ in 0..6 {
        let stop = stop.clone();
        let spawns = spawns.clone();
        spawners.push(std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let _ = Command::new("true").status();
                spawns.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    let runs = Arc::new(AtomicUsize::new(0));
    let busy = Arc::new(AtomicUsize::new(0));
    let dir = tempfile::tempdir().unwrap();
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut writers = Vec::new();
    for w in 0..4 {
        let (mode, runs, busy) = (mode.clone(), runs.clone(), busy.clone());
        let p = dir.path().join(format!("s{w}"));
        writers.push(std::thread::spawn(move || {
            let mut i = 0u64;
            while Instant::now() < deadline {
                let q = p.with_extension(i.to_string());
                i += 1;
                let body = "#!/bin/sh\nexit 0\n";
                if mode == "old" {
                    old_write(&q, body);
                } else {
                    crate::write_exe::write_exe(&q, body);
                }
                if let Err(e) = Command::new(&q).status() {
                    if e.raw_os_error() == Some(libc::ETXTBSY) {
                        busy.fetch_add(1, Ordering::Relaxed);
                    }
                }
                runs.fetch_add(1, Ordering::Relaxed);
                let _ = std::fs::remove_file(&q);
            }
        }));
    }
    for w in writers {
        w.join().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    for s in spawners {
        s.join().unwrap();
    }
    let (r, b) = (runs.load(Ordering::Relaxed), busy.load(Ordering::Relaxed));
    println!("STRESS_RESULT mode={mode} runs={r} etxtbsy={b} spawns={}", spawns.load(Ordering::Relaxed));
    assert_eq!(b, 0, "{b} of {r} execs failed with ETXTBSY");
}
```

Run with `mod stress_txtbsy;` under `#[cfg(test)]` in `lib.rs`, then
`STRESS_MODE=old STRESS_SECS=25 <lib test binary> stress_txtbsy --ignored
--nocapture`. The code that ran also counted spawn errors other than
ETXTBSY, in both modes 0; that counter is left out above.

## What changed

Each of these wrote a script with `std::fs::write` and ran it in the same
test; each now calls `crate::write_exe::write_exe`:

- `host.rs` `tests::script` (the `tmux` stand-in of both failed tests);
- `leads/tmux.rs` `tests::script` and
  `the_wrapper_says_why_systemd_run_gave_no_scope`;
- `git.rs` `job_tree_git_starts_no_promisor_upload_pack` (the planted
  `upload-pack`);
- `submodule_stat.rs`
  `a_staged_change_is_found_without_running_a_planted_filter` (the planted
  filter; the test expects it not to run, but an exec refused with ETXTBSY
  would hide a run).

`experiment.rs`, `maintain/tests.rs` and `supervisor.rs` already used it.

Verification: `cargo test --locked -p autobahn-client --lib` at 1554583d:
755 passed, 0 failed, 1 ignored; and the stress run above.

## Decisions

- Use the helper that exists (`test-support/write_exe.rs`, included in the
  lib as `crate::write_exe` in `lib.rs`) rather than a `cp` of a file written
  elsewhere: the integration tests already use it, and its doc comment states
  the mechanism.
- No retry on ETXTBSY in the product code, as the task asked.

## Ruled out

- `shared_state.rs` `an_executable_hook_becomes_a_wrapper_that_runs_the_original_path`
  writes an executable hook with `std::fs::write` but never runs it: it reads
  the wrapper. Left as it is. Reopen if it starts running the hook.
- `sandbox.rs` `SelftestDirs::prepare` writes an executable with
  `std::fs::write`, but it is product code (the macOS self-test's app
  bundle), and no Linux lib test runs it. Left as it is.
- `shared_state.rs` `write_executable` (product code) writes the job's hook
  wrappers in-process too, and the service spawns git on other threads. No
  lib test runs a hook it wrote. Not changed here; see "Left to do".

## Left to do

- The product's `write_executable` (`shared_state.rs`) has the same window:
  a wrapper written while another runtime thread spawns a child could be
  refused by git with ETXTBSY on first use. Not observed. File it if seen.
