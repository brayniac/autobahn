//! Test hygiene for a test binary: isolate it from the machine it runs on and
//! fail the run if it leaves anything behind.
//!
//! Include it once per test binary (integration test or a crate's unit tests):
//!
//! ```ignore
//! #[path = "../../../test-support/hygiene.rs"]
//! mod hygiene;
//! ```
//!
//! Before `main` (while the process has one thread) it
//!
//! - removes the variables that change what a git command does
//!   (`GIT_CONFIG_COUNT`, `GIT_CONFIG_KEY_n`, `GIT_CONFIG_VALUE_n`,
//!   `GIT_CONFIG_PARAMETERS`, `GIT_DIR`, ...) and `AUTOBAHN_*` except the
//!   names in [`KEPT_VARS`], so the code under test sees the same
//!   environment whether or not the dispatcher that started the run set
//!   them;
//! - points `TMPDIR`, `HOME`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` at
//!   directories inside one sandbox directory, so a test that writes to
//!   `~/.config`, `~/.local/state` or the system temp dir lands in the
//!   sandbox;
//! - sets `GIT_CONFIG_NOSYSTEM=1` so the system git config does not apply; the
//!   redirected `HOME` and `XDG_CONFIG_HOME` exclude the global one;
//! - on Linux, makes this process a child subreaper (`prctl(PR_SET_CHILD_SUBREAPER)`),
//!   so a descendant whose parent exits is re-parented to this process
//!   instead of to init, and the process scan below still reaches it.
//!
//! At process exit it checks, and exits 101 with a report if
//!
//! - `TMPDIR` is not empty (a temp directory was leaked);
//! - `HOME` or an XDG directory is not empty (a test wrote outside its temp
//!   dir);
//! - the repository the crate is built in (or the one named by
//!   `HYGIENE_REPO`, which the tests of this module use) has a worktree
//!   registered inside the sandbox, or a config line naming it (a test used
//!   the real repository instead of a temp one);
//! - a process is still alive that is a descendant of this process, or whose
//!   command line names the sandbox directory (a path bounded by a non-name
//!   character, so a sibling sandbox with a longer name does not match), or
//!   that descends from such a process, and is not a zombie;
//! - `ps` cannot be run, so the process check could not be made.
//!
//! Then, whether or not anything was found, worktrees registered inside the
//! sandbox are removed (`git worktree remove --force <path>`; the check never
//! prunes other entries of the repository), the processes are killed and the
//! sandbox is deleted, so a failing run does not leave the leak behind.
//!
//! Limitations:
//!
//! - A process that detaches from this one (double fork, `nohup`, `setsid`)
//!   and does not name the sandbox in its arguments is found on Linux only,
//!   through the subreaper. macOS has no subreaper, so there such a process
//!   is re-parented to launchd and is not detected.
//! - On Linux, because of the subreaper, a descendant whose parent exits
//!   becomes a child of the test process, and when it exits it stays a zombie
//!   until the test process exits. `kill -0` succeeds on a zombie; a test that
//!   checks a pid is gone must treat a zombie as gone.
//! - If `git rev-parse` fails in the repository (not a checkout, or git
//!   refuses the directory as owned by another user), the repository checks
//!   are skipped without a report.
//! - A run ended by a signal skips the check and leaves its sandbox behind.
//! - If the sandbox cannot be created, the binary aborts before `main`.
//!
//! `git_command` builds `git -C dir args...` and calls `env_remove` for the
//! git variables still set in this process. After the scrub before `main`
//! there are none, so in a binary that includes this module it changes
//! nothing; `scrub_git_env` is the same removal for any `Command`.
//!
//! A test that runs its own binary again as a helper process (a sleeper, for
//! example) sets `HYGIENE_SKIP` in the helper's environment. When `TMPDIR`
//! is the `tmp` directory of a sandbox (its parent is named
//! `autobahn-test-*`), `init` then returns at once: no scrub, no sandbox of
//! its own and no exit check. The helper's environment is the one its
//! launcher gives it. The parent's exit check finds the helper as it finds
//! any other process (see Limitations). Outside a sandbox `HYGIENE_SKIP` is
//! ignored and removed with the other scrubbed variables, so a value left in
//! a shell turns hygiene off neither for the binary nor for the processes
//! its tests start.
//!
//! The scrub, the redirected directories and the checks are for Unix. The
//! start-up hook is `.init_array` (ELF) or `__mod_init_func` (macOS).

#![allow(dead_code, unsafe_code)]

use std::collections::BTreeSet;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

unsafe extern "C" {
    fn atexit(cb: extern "C" fn()) -> i32;
    fn _exit(code: i32) -> !;
    fn kill(pid: i32, sig: i32) -> i32;
    #[cfg(target_os = "linux")]
    fn prctl(option: i32, ...) -> i32;
}

#[cfg(target_os = "linux")]
const PR_SET_CHILD_SUBREAPER: i32 = 36;

/// Names git reads from the environment that change which repository or
/// config a command uses, or how it finds the repository. `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n` are
/// matched by prefix.
const GIT_VARS: &[&str] = &[
    "GIT_CONFIG_COUNT",
    "GIT_CONFIG_PARAMETERS",
    "GIT_CONFIG_GLOBAL",
    "GIT_CONFIG_SYSTEM",
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_PREFIX",
    "GIT_OBJECT_DIRECTORY",
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_NAMESPACE",
    "GIT_CEILING_DIRECTORIES",
    "GIT_DISCOVERY_ACROSS_FILESYSTEM",
];

/// `AUTOBAHN_*` names the scrub keeps: each makes a test that would skip
/// fail, or turns a test on, so a run on a machine meant to run them says
/// so (AB-5451). Only these names: other `AUTOBAHN_TEST_*` variables are
/// test hooks a stray environment must not set. `test-support/skip.rs`
/// reads the first two.
pub const KEPT_VARS: &[&str] = &[
    "AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN",
    "AUTOBAHN_TEST_SYSTEMD",
    "AUTOBAHN_TEST_LAUNCHSERVICES",
];

/// Whether the scrub before `main` removes `k`.
fn is_scrubbed(k: &str) -> bool {
    is_git_var(k) || (k.starts_with("AUTOBAHN_") && !KEPT_VARS.contains(&k)) || k == "HYGIENE_SKIP"
}

fn is_git_var(k: &str) -> bool {
    GIT_VARS.contains(&k) || k.starts_with("GIT_CONFIG_KEY_") || k.starts_with("GIT_CONFIG_VALUE_")
}

/// Remove from `cmd` every variable that changes which repository or config
/// git uses.
pub fn scrub_git_env(cmd: &mut Command) -> &mut Command {
    for (k, _) in std::env::vars_os() {
        if k.to_str().is_some_and(is_git_var) {
            cmd.env_remove(k);
        }
    }
    cmd
}

/// A `git -C dir args...` command with a clean git environment.
pub fn git_command(dir: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(dir).args(args);
    scrub_git_env(&mut cmd);
    cmd
}

struct Sandbox {
    root: PathBuf,
    /// `root` after symlinks are resolved (macOS reports `/private/var/...`).
    canonical: PathBuf,
    tmp: PathBuf,
    home: PathBuf,
    config: PathBuf,
    state: PathBuf,
    /// The repository this crate is built in, if it is in one.
    real_common_dir: Option<PathBuf>,
}

static SANDBOX: OnceLock<Sandbox> = OnceLock::new();

#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(not(target_os = "macos"), unsafe(link_section = ".init_array"))]
static INIT: extern "C" fn() = init;

/// Whether `TMPDIR` is a sandbox's `tmp` directory.
fn in_sandbox_tmp() -> bool {
    let tmp = std::env::temp_dir();
    tmp.file_name().is_some_and(|n| n == "tmp")
        && tmp
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("autobahn-test-"))
}

extern "C" fn init() {
    if std::env::var_os("HYGIENE_SKIP").is_some() && in_sandbox_tmp() {
        return;
    }
    let scrub: Vec<OsString> = std::env::vars_os()
        .filter_map(|(k, _)| {
            let s = k.to_str()?;
            is_scrubbed(s).then_some(k)
        })
        .collect();
    for k in scrub {
        // SAFETY: runs before main, while the process has one thread.
        unsafe { std::env::remove_var(k) };
    }
    let base = std::env::temp_dir();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.subsec_nanos() ^ (d.as_secs() as u32));
    let root = base.join(format!("autobahn-test-{}-{nanos:08x}", std::process::id()));
    // `create_dir`, not `create_dir_all`: fail rather than reuse a directory
    // that already exists, which another user could have prepared.
    std::fs::create_dir(&root).expect("creating the test sandbox");
    let mk = |n: &str| {
        let p = root.join(n);
        std::fs::create_dir(&p).expect("creating the test sandbox");
        p
    };
    let (tmp, home, config, state) = (mk("tmp"), mk("home"), mk("config"), mk("state"));
    let canonical = root.canonicalize().unwrap_or_else(|_| root.clone());
    // SAFETY: as above.
    unsafe {
        std::env::set_var("TMPDIR", &tmp);
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", &config);
        std::env::set_var("XDG_STATE_HOME", &state);
        std::env::set_var("GIT_CONFIG_NOSYSTEM", "1");
    }
    // SAFETY: `PR_SET_CHILD_SUBREAPER` takes one integer argument.
    #[cfg(target_os = "linux")]
    unsafe {
        prctl(PR_SET_CHILD_SUBREAPER, 1_u64);
    }
    let repo = std::env::var_os("HYGIENE_REPO")
        .map(PathBuf::from)
        .or_else(|| option_env!("CARGO_MANIFEST_DIR").map(PathBuf::from));
    let real_common_dir = repo.and_then(|d| {
        let out = git_command(
            &d,
            &["rev-parse", "--path-format=absolute", "--git-common-dir"],
        )
        .stderr(Stdio::null())
        .output()
        .ok()?;
        out.status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    });
    let _ = SANDBOX.set(Sandbox {
        root,
        canonical,
        tmp,
        home,
        config,
        state,
        real_common_dir,
    });
    // SAFETY: `check` is an `extern "C" fn()` that does not unwind.
    unsafe { atexit(check) };
}

/// Every path under `dir`, relative to it; empty if `dir` is empty.
fn entries(dir: &Path) -> Vec<String> {
    fn walk(base: &Path, dir: &Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let p = e.path();
            out.push(p.strip_prefix(base).unwrap_or(&p).display().to_string());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                walk(base, &p, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

fn list(title: &str, dir: &Path, problems: &mut Vec<String>) {
    let e = entries(dir);
    if !e.is_empty() {
        let shown: Vec<_> = e.iter().take(20).cloned().collect();
        problems.push(format!(
            "{title}: {} left in {} ({}{})",
            e.len(),
            dir.display(),
            shown.join(", "),
            if e.len() > shown.len() { ", ..." } else { "" }
        ));
    }
}

/// Worktree paths registered in the real repository that are inside the
/// sandbox.
fn real_worktrees(sb: &Sandbox) -> Vec<PathBuf> {
    let Some(common) = &sb.real_common_dir else {
        return vec![];
    };
    let Ok(out) = git_command(common, &["worktree", "list", "--porcelain"])
        .stderr(Stdio::null())
        .output()
    else {
        return vec![];
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("worktree "))
        .map(PathBuf::from)
        .filter(|p| p.starts_with(&sb.root) || p.starts_with(&sb.canonical))
        .collect()
}

/// True if `text` contains `path` as a whole path: the next character is not
/// part of a file name, so `/tmp/autobahn-test-12-ab` does not match
/// `/tmp/autobahn-test-12-abc/x`.
fn mentions(text: &str, path: &str) -> bool {
    let mut from = 0;
    while let Some(i) = text[from..].find(path) {
        let end = from + i + path.len();
        match text[end..].chars().next() {
            Some(c) if c.is_alphanumeric() || c == '-' || c == '_' || c == '.' => {}
            _ => return true,
        }
        from = end;
    }
    false
}

fn names_sandbox(text: &str, sb: &Sandbox) -> bool {
    mentions(text, &sb.root.display().to_string())
        || mentions(text, &sb.canonical.display().to_string())
}

/// One `ps` row.
struct Row {
    pid: i32,
    ppid: i32,
    stat: String,
    cmd: String,
}

fn parse_ps(text: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    for l in text.lines() {
        let mut it = l.split_whitespace();
        let (Some(p), Some(pp), Some(stat)) = (it.next(), it.next(), it.next()) else {
            continue;
        };
        let (Ok(pid), Ok(ppid)) = (p.parse::<i32>(), pp.parse::<i32>()) else {
            continue;
        };
        rows.push(Row {
            pid,
            ppid,
            stat: stat.to_string(),
            cmd: it.collect::<Vec<_>>().join(" "),
        });
    }
    rows
}

/// Rows that are `me`'s descendants or name the sandbox (or are descendants
/// of such a process), excluding `me`, `ps_pid` and zombies (which are
/// already dead and only need their parent to reap them).
fn leaked(rows: &[Row], me: i32, ps_pid: i32, names: impl Fn(&str) -> bool) -> Vec<(i32, String)> {
    let mut family: BTreeSet<i32> = BTreeSet::from([me]);
    for r in rows {
        if r.pid != ps_pid && names(&r.cmd) {
            family.insert(r.pid);
        }
    }
    loop {
        let before = family.len();
        for r in rows {
            if family.contains(&r.ppid) {
                family.insert(r.pid);
            }
        }
        if family.len() == before {
            break;
        }
    }
    rows.iter()
        .filter(|r| r.pid != me && r.pid != ps_pid && !r.stat.starts_with('Z'))
        .filter(|r| family.contains(&r.pid))
        .map(|r| (r.pid, r.cmd.clone()))
        .collect()
}

/// Config lines of the real repository that name the sandbox.
fn real_config_lines(sb: &Sandbox) -> Vec<String> {
    let Some(common) = &sb.real_common_dir else {
        return vec![];
    };
    let Ok(text) = std::fs::read_to_string(common.join("config")) else {
        return vec![];
    };
    text.lines()
        .filter(|l| names_sandbox(l, sb))
        .map(|l| l.trim().to_string())
        .collect()
}

/// Processes started by this run that are still alive: `(pid, command)`.
/// An error if `ps` cannot be run, so a machine without it fails the check
/// instead of passing it with no processes seen.
fn live_children(sb: &Sandbox) -> Result<Vec<(i32, String)>, String> {
    let me = std::process::id() as i32;
    let ps = Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,ppid=,stat=,command="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("could not run ps: {e}"))?;
    let ps_pid = ps.id() as i32;
    let out = ps
        .wait_with_output()
        .map_err(|e| format!("could not run ps: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ps -A -ww -o pid=,ppid=,stat=,command= failed: {}",
            out.status
        ));
    }
    let rows = parse_ps(&String::from_utf8_lossy(&out.stdout));
    Ok(leaked(&rows, me, ps_pid, |cmd| names_sandbox(cmd, sb)))
}

/// Selection logic of the process scan, for the tests of this module: the
/// `(pid, command)` of each leaked process in `ps_text` (columns
/// `pid ppid stat command`) for a sandbox at `root`.
pub fn leaked_in(ps_text: &str, me: i32, root: &str) -> Vec<(i32, String)> {
    leaked(&parse_ps(ps_text), me, -1, |cmd| mentions(cmd, root))
}

extern "C" fn check() {
    let Some(sb) = SANDBOX.get() else {
        return;
    };
    let mut problems = Vec::new();
    // A child can still be shutting down when the last test returns.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut children = live_children(sb).unwrap_or_else(|e| {
        problems.push(e);
        vec![]
    });
    while !children.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        // On a failed `ps`, keep the last list rather than report none.
        let Ok(c) = live_children(sb) else { break };
        children = c;
    }
    for (pid, cmd) in &children {
        problems.push(format!("child process {pid} still running: {cmd}"));
    }
    list("temp dir leaked", &sb.tmp, &mut problems);
    list("test wrote to HOME", &sb.home, &mut problems);
    list("test wrote to XDG_CONFIG_HOME", &sb.config, &mut problems);
    list("test wrote to XDG_STATE_HOME", &sb.state, &mut problems);
    let worktrees = real_worktrees(sb);
    for w in &worktrees {
        problems.push(format!(
            "worktree {} is registered in the real repository",
            w.display()
        ));
    }
    for l in real_config_lines(sb) {
        problems.push(format!(
            "the real repository's config names the sandbox: {l}"
        ));
    }

    // Clean up whether or not anything was found.
    for (pid, _) in &children {
        // SAFETY: kill(2) with a pid read from ps.
        unsafe { kill(*pid, 9) };
    }
    if let Some(common) = &sb.real_common_dir {
        for w in &worktrees {
            let _ = git_command(
                common,
                &["worktree", "remove", "--force", &w.to_string_lossy()],
            )
            .stderr(Stdio::null())
            .status();
        }
    }
    let _ = std::fs::remove_dir_all(&sb.root);

    if !problems.is_empty() {
        eprintln!("\ntest hygiene: this run left things behind:");
        for p in &problems {
            eprintln!("  - {p}");
        }
        // SAFETY: exit from an atexit handler without running the others.
        unsafe { _exit(101) };
    }
}
