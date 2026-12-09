---
status: shipped
opened: 2026-12-07
updated: 2026-12-09
task: AB-144
branch: task/ab-144
prs: [80]
---
# exe_path_caps_a_long_executable_path read the child inside its execve

## Goal

`procs::sender_tests::exe_path_caps_a_long_executable_path`
(`crates/autobahn-client/src/procs.rs`) failed once on rack-ci, on PR #76
head c9d0be6, which does not touch procs.rs (SystemsLab experiment
01a251ac-aa54-71e8-eebc-e1205eb74506):

```
panicked at crates/autobahn-client/src/procs.rs:1013:9:
/home/anvil/src/target/debug/build/autobahn-client/7a02ca1ecfed418c/out/autobahn_client-7a02ca1ecfed418c is not a prefix of /tmp/autobahn-test-7911-78ea0ee3/tmp/.tmphBL1MQ/dddd.../sleeper
```

`exe_path(child.id())` returned the test binary's own path even though
`spawn()` had returned `Ok`. Find why and make the test wait it out.

Outcome: on Linux with glibc, `Command::spawn` without `pre_exec` uses
`posix_spawn`, whose `CLONE_VM | CLONE_VFORK` child releases the parent
inside `execve` before it switches to its new mm. Until the child runs
again, `/proc/<pid>/exe` names the parent's executable. The test now polls
for a readable path that is not its own (this change). Measured on Linux below.

## Mechanism

Read from source by the reviewer, not by running code:

- std (`library/std/src/sys/process/unix/unix.rs`, nightly-2026-11-01): a
  command with no `pre_exec` closure, uid, gid, groups, chroot or PATH in
  its env uses `posix_spawnp`. Anything else uses fork+exec.
- glibc 2.41 `sysdeps/unix/sysv/linux/spawni.c`: the child is
  `clone(CLONE_VM | CLONE_VFORK)`, and the parent resumes at `vfork_done`.
- Linux v6.12 `fs/exec.c`: `exec_mmap` calls `exec_mm_release` (which
  completes `vfork_done`) and then takes locks before setting
  `tsk->mm = mm`. `get_task_exe_file` (`kernel/fork.c`) reads
  `task->mm->exe_file`, so in that window it reads the shared parent mm.
- fork+exec has no window: the parent waits for EOF on a close-on-exec
  pipe, and `do_close_on_exec` runs after the mm switch.

## Measurements

The commands are in the specs stored with each SystemsLab experiment. An
x86 `debian-13-6.12` guest (kernel 6.12.116, 16 vCPU) ran the branch at
d979e02, the pre-rebase head, whose procs.rs test is identical to the one
merged, with an ignored Linux-only test appended to procs.rs. That test is
not in the tree. Each iteration spawns a copy of `/bin/sleep` and reads
`exe_path(child.id())` once (`nowait`), polls as the fix does (`wait`), or
spawns with a no-op `pre_exec` to force fork+exec (`fork`). "Contention"
means six threads looping `mprotect` on 256 MiB `MADV_NOHUGEPAGE` mappings.
The table counts reads that returned the test binary's path.

| Experiment | CPUs (`taskset`) | Mode | Contention | Own path |
| --- | --- | --- | --- | --- |
| 01a251ef | 16 | nowait | yes | 0 / 300 (twice) |
| 01a251ef | 16 | nowait | no | 0 / 300 |
| 01a251f1 | 2 | nowait | yes | 211 / 1000 |
| 01a251f1 | 1 | nowait | yes | 966 / 1000, 978 / 1000 |
| 01a251f1 | 1 | nowait | no | 999 / 1000 |
| 01a251f1 | 1 | fork | yes | 0 / 1000 |
| 01a251f1 | 1 | wait | yes | 0 / 1000 |

The window opens with CPU oversubscription. With one CPU the parent runs
before the child finishes `execve`. The 16-vCPU guest never showed it in 900
reads. Contention on the parent's mmap lock is not needed: one CPU without
it gave 999 of 1000. The fork-path control shows 0, and the poll shows 0
under the worst condition.

Corrected 2026-12-09 (AB-152, experiment 01a25801, autobahn doc
`experiments/ab-152-vfork-window-cpus`): "opens with CPU oversubscription"
is refuted as a statement that the window needs oversubscription. At 16
CPUs it appeared in 2 of 3000 spawns (0.07%), against 2985 of 3000 (99.5%)
at 1 CPU, so it is far more frequent with oversubscription and still occurs
without it. "Worst condition" is unsupported: the poll ran at 1 CPU with
contention, where 966 and 978 of 1000 first reads hit the window, and 1 CPU
without contention hit more often (999).

The rack-ci pi target is a 3-CPU aarch64 guest (kernel 6.12.116;
`.rack-ci.toml`, and the console log of 01a251ac). `cargo test --workspace`
runs each binary's tests on 3 threads, and many of them spawn processes. The
measurements above are x86_64; glibc's spawn code is the same on both
architectures, but nothing was measured on aarch64.

Verification of the shipped test: `cargo test -p autobahn-client --lib
--locked exe_path_caps` passed 50 of 50 at d979e02 (pre-rebase head, same
test) on the 16-vCPU guest
(01a251e8), and 20 of 20 on macOS after the comment change.

The appended test, for reproducing the table (run with `HAMMER_MODE`
`nowait`, `wait` or `fork`, `HAMMER=1` for contention, `HAMMER_ITERS`, under
`taskset -c 0`, and `-- --ignored --nocapture`):

```rust
#[cfg(all(test, target_os = "linux"))]
mod hammer {
    use super::*;
    use std::os::unix::process::CommandExt;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    #[test]
    #[ignore]
    fn hammer_exe_path() {
        let mode = std::env::var("HAMMER_MODE").unwrap();
        let hammer = std::env::var("HAMMER").map(|v| v == "1").unwrap_or(false);
        let iters: usize = std::env::var("HAMMER_ITERS").ok().and_then(|v| v.parse().ok()).unwrap_or(300);
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("sleeper");
        std::fs::copy("/bin/sleep", &bin).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        if hammer {
            for _ in 0..6 {
                let stop = stop.clone();
                threads.push(std::thread::spawn(move || unsafe {
                    let len = 256usize << 20;
                    let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0);
                    assert!(p != libc::MAP_FAILED);
                    libc::madvise(p, len, libc::MADV_NOHUGEPAGE);
                    std::ptr::write_bytes(p as *mut u8, 1, len);
                    let mut w = false;
                    while !stop.load(Ordering::Relaxed) {
                        let prot = if w { libc::PROT_READ | libc::PROT_WRITE } else { libc::PROT_READ };
                        libc::mprotect(p, len, prot);
                        w = !w;
                    }
                    libc::munmap(p, len);
                }));
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let own = exe_path(std::process::id() as i32);
        let mut same = 0;
        let mut none = 0;
        for _ in 0..iters {
            let mut cmd = std::process::Command::new(&bin);
            cmd.arg("20");
            if mode == "fork" {
                unsafe { cmd.pre_exec(|| Ok(())); }
            }
            let mut child = cmd.spawn().unwrap();
            let got = if mode == "wait" {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
                loop {
                    let got = exe_path(child.id() as i32);
                    if (got.is_some() && got != own) || std::time::Instant::now() >= deadline {
                        break got;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            } else {
                exe_path(child.id() as i32)
            };
            if got.is_none() { none += 1; } else if got == own { same += 1; }
            let _ = child.kill();
            let _ = child.wait();
        }
        stop.store(true, Ordering::Relaxed);
        for t in threads { t.join().unwrap(); }
        println!("HAMMER_RESULT mode={mode} hammer={hammer} same_as_own={same} none={none} of {iters}");
    }
}
```

## Decisions

- Keep the poll (5 ms interval, 5 s bound) and require `Some(path)` that
  differs from `exe_path(own pid)`. A `None` no longer ends the wait.
- No production change. The window only affects a `CLONE_VFORK` child
  between clone and the end of `execve`, and glibc's `posix_spawn` child
  sends no signals in that span. `SenderSlot::get` (procs.rs, around line
  832) reads the path when the slot is read, so a sender that execs or exits
  afterwards is reported by its later image or not at all; that limitation
  is unchanged.

## Ruled out

- The task's inferred cause, a delay before exec, was partly right: the
  child had not finished `execve`. But the window is on the `posix_spawn`
  path, after the vfork release. A 200 ms `pre_exec` sleep with no wait
  passed 20 of 20 (01a251e8), because `pre_exec` forces fork+exec, which
  waits past the mm switch. Reopen if std's spawn stops waiting for exec on
  the fork path.
- A forced `pre_exec` delay as the mutation check: it exercises the path
  that has no window (above). Reopen if std stops waiting for the
  close-on-exec EOF on the fork path.

## Review findings

- Attempt 01a251e7 (pre-rebase head d979e02) was rejected: its test comment said the child
  "is a fork of this test binary" until exec, and no mutation check had been
  shown. The comment now states the vfork window, and the table above is the
  mutation check: no wait on one CPU fails 966 to 999 of 1000.

## Left to do

Nothing for AB-144. A related latent flake, not observed: `std::fs::copy`
holds the copy's write fd. If another test thread forks while it is open,
the forked child can make the exec fail with ETXTBSY, and `spawn().unwrap()`
then panics. File it if it is ever seen.
