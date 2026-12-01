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
//!   `GIT_CONFIG_PARAMETERS`, `GIT_DIR`, ...) and `AUTOBAHN_*`, so the code
//!   under test sees the same environment whether or not the dispatcher that
//!   started the run set them;
//! - points `TMPDIR`, `HOME`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` at
//!   directories inside one sandbox directory, so a test that writes to
//!   `~/.config`, `~/.local/state` or the system temp dir lands in the
//!   sandbox, and sets `GIT_CONFIG_NOSYSTEM=1` so no global git config applies.
//!
//! At process exit it checks, and exits 101 with a report if
//!
//! - `TMPDIR` is not empty (a temp directory was leaked);
//! - `HOME` or an XDG directory is not empty (a test wrote outside its temp
//!   dir);
//! - the repository the crate is built in has a worktree registered inside
//!   the sandbox, or a config line naming it (a test used the real repository
//!   instead of a temp one);
//! - a process started by the run is still alive: a descendant of this
//!   process, or any process whose command line names the sandbox (a worker
//!   that detached from its parent still has the sandbox path in its
//!   arguments).
//!
//! The report is followed by cleanup: registered worktrees are removed, the
//! processes are killed and the sandbox is deleted, so a failing run does not
//! leave the leak behind.
//!
//! `scrub_git_env` is for a `Command` the test builds itself; the process-wide
//! scrub above already covers it, and the call keeps a helper correct if it is
//! copied into a test that does not include this module.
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
}

/// Names git reads from the environment that change which repository or
/// config a command uses. `GIT_CONFIG_KEY_n` and `GIT_CONFIG_VALUE_n` are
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
];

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

extern "C" fn init() {
    let scrub: Vec<OsString> = std::env::vars_os()
        .filter_map(|(k, _)| {
            let s = k.to_str()?;
            (is_git_var(s) || s.starts_with("AUTOBAHN_")).then_some(k)
        })
        .collect();
    for k in scrub {
        // SAFETY: runs before main, while the process has one thread.
        unsafe { std::env::remove_var(k) };
    }
    let base = std::env::temp_dir();
    let root = base.join(format!("autobahn-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let mk = |n: &str| {
        let p = root.join(n);
        std::fs::create_dir_all(&p).expect("creating the test sandbox");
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
    let real_common_dir = option_env!("CARGO_MANIFEST_DIR").and_then(|d| {
        let out = git_command(
            Path::new(d),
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

/// Config lines of the real repository that name the sandbox.
fn real_config_lines(sb: &Sandbox) -> Vec<String> {
    let Some(common) = &sb.real_common_dir else {
        return vec![];
    };
    let Ok(text) = std::fs::read_to_string(common.join("config")) else {
        return vec![];
    };
    let (a, b) = (
        sb.root.display().to_string(),
        sb.canonical.display().to_string(),
    );
    text.lines()
        .filter(|l| l.contains(&a) || l.contains(&b))
        .map(|l| l.trim().to_string())
        .collect()
}

/// Processes started by this run that are still alive: `(pid, command)`.
fn live_children(sb: &Sandbox) -> Vec<(i32, String)> {
    let me = std::process::id() as i32;
    let Ok(ps) = Command::new("ps")
        .args(["-A", "-ww", "-o", "pid=,ppid=,command="])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
    else {
        return vec![];
    };
    let ps_pid = ps.id() as i32;
    let Ok(out) = ps.wait_with_output() else {
        return vec![];
    };
    let mut rows = Vec::new();
    for l in String::from_utf8_lossy(&out.stdout).lines() {
        let mut it = l.split_whitespace();
        let (Some(p), Some(pp)) = (it.next(), it.next()) else {
            continue;
        };
        let (Ok(p), Ok(pp)) = (p.parse::<i32>(), pp.parse::<i32>()) else {
            continue;
        };
        let cmd = it.collect::<Vec<_>>().join(" ");
        rows.push((p, pp, cmd));
    }
    let (a, b) = (
        sb.root.display().to_string(),
        sb.canonical.display().to_string(),
    );
    // This process, any process that names the sandbox, and everything
    // started by either.
    let mut family: BTreeSet<i32> = BTreeSet::from([me]);
    for (p, _, cmd) in &rows {
        if *p != ps_pid && (cmd.contains(&a) || cmd.contains(&b)) {
            family.insert(*p);
        }
    }
    loop {
        let before = family.len();
        for (p, pp, _) in &rows {
            if family.contains(pp) {
                family.insert(*p);
            }
        }
        if family.len() == before {
            break;
        }
    }
    rows.into_iter()
        .filter(|(p, _, _)| *p != me && *p != ps_pid && family.contains(p))
        .map(|(p, _, cmd)| (p, cmd))
        .collect()
}

extern "C" fn check() {
    let Some(sb) = SANDBOX.get() else {
        return;
    };
    let mut problems = Vec::new();
    // A child can still be shutting down when the last test returns.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut children = live_children(sb);
    while !children.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        children = live_children(sb);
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
        if !worktrees.is_empty() {
            let _ = git_command(common, &["worktree", "prune"]).status();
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
