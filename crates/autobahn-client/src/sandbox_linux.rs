//! The Linux worker sandbox (AB-2516), the counterpart of `sandbox-exec -p`
//! on macOS (AB doc `design/worker-isolation-linux`, sections 2 to 4).
//!
//! Two halves:
//!
//! - [`RulesetSpec`] and [`job_spec`]: the Landlock ruleset as data, built
//!   at dispatch outside the sandbox. Landlock only allows, so the deny
//!   list of [`crate::sandbox`] becomes "allow the complement": every
//!   top-level entry but `/home`, and beneath `$HOME` every entry not
//!   denied, recursing into the ones that hold a denied path
//!   ([`read_rules`]).
//! - [`run_main`], `autobahn-client sandbox-run --spec <file> -- <program>`:
//!   a user, PID and mount namespace with its own `/proc`, a small init as
//!   pid 1, and for the program no capabilities, `no_new_privs`, a seccomp
//!   filter denying the kernel keyring calls and the Landlock ruleset.
//!   Linux only; elsewhere it refuses.
//!
//! `sandbox-run` refuses to run the program unrestricted: if the kernel
//! does not accept every right in [`HANDLED_FS`], [`HANDLED_NET`] and
//! [`SCOPED`], or a user namespace cannot be made, it exits
//! [`EXIT_REFUSED`] without starting the program.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

// Landlock rights (`linux/landlock.h`).
pub const FS_EXECUTE: u64 = 1 << 0;
pub const FS_WRITE_FILE: u64 = 1 << 1;
pub const FS_READ_FILE: u64 = 1 << 2;
pub const FS_READ_DIR: u64 = 1 << 3;
pub const FS_REMOVE_DIR: u64 = 1 << 4;
pub const FS_REMOVE_FILE: u64 = 1 << 5;
pub const FS_MAKE_CHAR: u64 = 1 << 6;
pub const FS_MAKE_DIR: u64 = 1 << 7;
pub const FS_MAKE_REG: u64 = 1 << 8;
pub const FS_MAKE_SOCK: u64 = 1 << 9;
pub const FS_MAKE_FIFO: u64 = 1 << 10;
pub const FS_MAKE_BLOCK: u64 = 1 << 11;
pub const FS_MAKE_SYM: u64 = 1 << 12;
pub const FS_REFER: u64 = 1 << 13;
pub const FS_TRUNCATE: u64 = 1 << 14;
pub const FS_IOCTL_DEV: u64 = 1 << 15;
pub const FS_RESOLVE_UNIX: u64 = 1 << 16;
pub const NET_CONNECT_TCP: u64 = 1 << 1;
pub const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
pub const SCOPE_SIGNAL: u64 = 1 << 1;

/// Every filesystem right up to and including `RESOLVE_UNIX` (bit 16).
pub const HANDLED_FS: u64 = (1 << 17) - 1;
/// TCP connect only: binding and UDP are not restricted (design section 3).
pub const HANDLED_NET: u64 = NET_CONNECT_TCP;
pub const SCOPED: u64 = SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL;

/// The rights Landlock lets a rule on a file (not a directory) carry.
const FILE_RIGHTS: u64 =
    FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV | FS_RESOLVE_UNIX;
/// A read tree: list, read and run beneath.
pub const READ_TREE_RIGHTS: u64 = FS_EXECUTE | FS_READ_FILE | FS_READ_DIR;
/// A read file: read and run, and no `READ_DIR`, so a directory given as a
/// read file cannot be listed.
pub const READ_FILE_RIGHTS: u64 = FS_EXECUTE | FS_READ_FILE;
/// A write tree: everything but making devices and connecting to sockets
/// (those are [`RulesetSpec::unix_sockets`]).
pub const WRITE_TREE_RIGHTS: u64 = HANDLED_FS & !(FS_MAKE_CHAR | FS_MAKE_BLOCK | FS_RESOLVE_UNIX);
/// A device tree (`/dev`): write existing files, make nothing. No
/// `IOCTL_DEV`: device ioctls on a device the program opens itself are
/// refused (descriptors inherited from outside are not affected).
pub const DEVICE_TREE_RIGHTS: u64 = FS_WRITE_FILE;

/// The exit status of `sandbox-run` when it refuses or fails before the
/// program starts.
pub const EXIT_REFUSED: i32 = 125;

/// Test mutations of `sandbox-run`, comma separated, honoured only by a
/// debug build: `no-pid-namespace`, `no-no-new-privs`, `no-cap-drop`,
/// `map-root`, `no-seccomp`, `reject-resolve-unix`. Each takes away one
/// property the spec cannot express, so `tests/sandbox_run.rs` can show
/// the test for it fails without it. The variable is removed from the
/// program's environment.
pub const MUTANT_ENV: &str = "AUTOBAHN_SANDBOX_RUN_MUTANT";

/// The Landlock ruleset `sandbox-run` applies, kept in the job's
/// `spec.json` and, for `sandbox-run --spec`, in the sandbox directory's
/// `ruleset.json`. Every path is absolute; a rule's rights are granted
/// beneath a directory and on a file. A path that does not exist when
/// `sandbox-run` starts gets no rule, so nothing beneath it is allowed (a
/// kept worktree's git status after the job's end removed its `tmp`, for
/// one); a write or device tree that is a symlink is an error.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RulesetSpec {
    /// [`READ_TREE_RIGHTS`] beneath each.
    #[serde(default)]
    pub read_trees: Vec<PathBuf>,
    /// [`READ_FILE_RIGHTS`] on each.
    #[serde(default)]
    pub read_files: Vec<PathBuf>,
    /// [`WRITE_TREE_RIGHTS`] beneath each. No right on the tree's parent
    /// comes with it, so the tree itself cannot be renamed or removed.
    #[serde(default)]
    pub write_trees: Vec<PathBuf>,
    /// [`DEVICE_TREE_RIGHTS`] beneath each.
    #[serde(default)]
    pub device_trees: Vec<PathBuf>,
    /// `RESOLVE_UNIX` beneath each directory and on each socket file:
    /// the pathname unix sockets the program may connect to.
    #[serde(default)]
    pub unix_sockets: Vec<PathBuf>,
    /// TCP ports the program may connect to, on any address.
    #[serde(default)]
    pub tcp_ports: Vec<u16>,
    /// Abstract unix sockets made outside the sandbox cannot be reached.
    #[serde(default = "yes")]
    pub scope_abstract_unix: bool,
    /// Processes outside the sandbox cannot be signalled.
    #[serde(default = "yes")]
    pub scope_signal: bool,
}

fn yes() -> bool {
    true
}

impl RulesetSpec {
    /// Each path with the rights granted on it, in spec order.
    pub fn path_rules(&self) -> Vec<(&Path, u64, bool)> {
        let mut v = Vec::new();
        // (path, rights, whether a symlink there is an error)
        for p in &self.read_trees {
            v.push((p.as_path(), READ_TREE_RIGHTS, false));
        }
        for p in &self.read_files {
            v.push((p.as_path(), READ_FILE_RIGHTS, false));
        }
        for p in &self.write_trees {
            v.push((p.as_path(), WRITE_TREE_RIGHTS, true));
        }
        for p in &self.device_trees {
            v.push((p.as_path(), DEVICE_TREE_RIGHTS, true));
        }
        for p in &self.unix_sockets {
            v.push((p.as_path(), FS_RESOLVE_UNIX, false));
        }
        v
    }

    /// The scopes the ruleset is created with.
    pub fn scoped(&self) -> u64 {
        let mut s = 0;
        if self.scope_abstract_unix {
            s |= SCOPE_ABSTRACT_UNIX_SOCKET;
        }
        if self.scope_signal {
            s |= SCOPE_SIGNAL;
        }
        s
    }
}

/// Directories under `$HOME` denied on Linux besides
/// [`crate::sandbox::HOME_SECRET_DIRS`] (design section 3): browser
/// profiles and sccache's config.
pub const LINUX_HOME_SECRET_DIRS: &[&str] = &[
    ".mozilla",
    ".config/google-chrome",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".config/sccache",
];

/// What the complement walk denies and grants back.
#[derive(Debug, Clone)]
pub struct ReadWalk {
    /// `/` at dispatch; a scratch root in unit tests.
    pub root: PathBuf,
    /// Canonical `$HOME`.
    pub home: PathBuf,
    /// More absolute paths denied, with everything beneath them:
    /// `[isolation] deny_read`, the configured token file, the canary.
    pub deny: Vec<PathBuf>,
    /// `read` grants, allowed back in spite of the denies.
    pub grants: Vec<PathBuf>,
}

/// The read half of a ruleset.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReadRules {
    /// Directories with nothing denied beneath them.
    pub trees: Vec<PathBuf>,
    /// Files, and the grants.
    pub files: Vec<PathBuf>,
}

/// The read rules: from `root`, each entry is allowed whole unless it is
/// denied (left out) or holds a denied path (walked, and allowed entry by
/// entry, with no `READ_DIR` on itself). Explicitly denied paths split
/// their ancestors whether or not they exist, so a denied directory made
/// later is unreadable; the name patterns beneath `~/.config` split only
/// a directory where a match exists now. Symlinks get no rule: a path
/// through one is allowed where its target is. Every entry of `/home`
/// but the one leading to `$HOME` is denied.
///
/// The name patterns, as the macOS profile's regexes: `~/*.key|p12|pem`;
/// anything beneath `~/.config` whose name holds `token`, `secret` or
/// `credential` (denied with its subtree); in each `~/.claude*`
/// directory `autobahn-worker-token`, `.credentials*`, `.claude.json*` and
/// `backups`.
pub fn read_rules(w: &ReadWalk) -> std::io::Result<ReadRules> {
    let mut denied: BTreeSet<PathBuf> = BTreeSet::new();
    for d in crate::sandbox::HOME_SECRET_DIRS
        .iter()
        .chain(crate::sandbox::HOME_SECRET_FILES)
        .chain(LINUX_HOME_SECRET_DIRS)
    {
        denied.insert(w.home.join(d));
    }
    denied.extend(w.deny.iter().cloned());
    let ctx = Walk {
        w,
        denied,
        home_parent: w.root.join("home"),
        config: w.home.join(".config"),
    };
    let mut out = ReadRules::default();
    std::fs::read_dir(&w.root)?;
    ctx.walk(&w.root, &mut out);
    for g in &w.grants {
        match std::fs::metadata(g) {
            Ok(m) if m.is_dir() => out.trees.push(g.clone()),
            Ok(_) => out.files.push(g.clone()),
            Err(_) => {}
        }
    }
    out.trees.sort();
    out.trees.dedup();
    out.files.sort();
    out.files.dedup();
    Ok(out)
}

struct Walk<'a> {
    w: &'a ReadWalk,
    denied: BTreeSet<PathBuf>,
    home_parent: PathBuf,
    config: PathBuf,
}

impl Walk<'_> {
    /// Whether `p`, an entry of `parent` named `name`, is left out.
    fn is_denied(&self, p: &Path, parent: &Path, name: &str) -> bool {
        let home = &self.w.home;
        if self.denied.iter().any(|d| p.starts_with(d)) {
            return true;
        }
        // `/home` and its entries, but the path to `$HOME`.
        if (p == self.home_parent || parent == self.home_parent) && !home.starts_with(p) {
            return true;
        }
        if parent == home {
            for ext in [".key", ".p12", ".pem"] {
                if name.len() > ext.len() && name.ends_with(ext) {
                    return true;
                }
            }
        }
        if p.starts_with(&self.config)
            && p != self.config
            && ["token", "secret", "credential"]
                .iter()
                .any(|s| name.contains(s))
        {
            return true;
        }
        if self.is_claude_dir(parent)
            && (name == "autobahn-worker-token"
                || name == "backups"
                || name.starts_with(".credentials")
                || name.starts_with(".claude.json"))
        {
            return true;
        }
        false
    }

    /// A `~/.claude*` directory, where the Claude profile names are denied.
    fn is_claude_dir(&self, p: &Path) -> bool {
        p.parent() == Some(self.w.home.as_path())
            && p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(".claude"))
    }

    /// A directory walked whatever it holds now.
    fn always_split(&self, p: &Path) -> bool {
        self.w.home.starts_with(p)
            || p == self.home_parent
            || self.is_claude_dir(p)
            || self.denied.iter().any(|d| d.starts_with(p) && d != p)
    }

    /// Adds the rules for `dir`'s entries to `out`; returns whether
    /// anything beneath `dir` was left out.
    fn walk(&self, dir: &Path, out: &mut ReadRules) -> bool {
        let Ok(rd) = std::fs::read_dir(dir) else {
            // Unreadable: nothing beneath it is allowed.
            return true;
        };
        let mut names: Vec<_> = rd.filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
        names.sort();
        let mut denied = false;
        for name in names {
            let p = dir.join(&name);
            let Ok(md) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if md.file_type().is_symlink() {
                continue;
            }
            // A name that is not UTF-8 matches no pattern but is checked
            // against the explicit denies.
            let n = name.to_string_lossy();
            if self.is_denied(&p, dir, &n) {
                denied = true;
                continue;
            }
            if !md.is_dir() {
                out.files.push(p);
                continue;
            }
            if self.always_split(&p) {
                self.walk(&p, out);
                denied = true;
            } else if p.starts_with(&self.config) {
                let mut sub = ReadRules::default();
                if self.walk(&p, &mut sub) {
                    out.trees.extend(sub.trees);
                    out.files.extend(sub.files);
                    denied = true;
                } else {
                    out.trees.push(p);
                }
            } else {
                out.trees.push(p);
            }
        }
        denied
    }
}

/// What dispatch passes to [`job_spec`].
#[derive(Debug, Clone)]
pub struct JobRules {
    pub walk: ReadWalk,
    /// The job's writable trees: its worktree, `tmp`, `cargo`, `claude` or
    /// `pi`, sccache directory, `CARGO_TARGET_DIR` when inside the job
    /// directory, and `supervisors/<id>/extend/`. Never the job directory
    /// itself.
    pub write_trees: Vec<PathBuf>,
    /// Socket directories and files allowed: the job directory's and the
    /// refusal socket.
    pub unix_sockets: Vec<PathBuf>,
    pub tcp_ports: Vec<u16>,
}

/// The spec for a job: [`read_rules`], the write trees, write-only access
/// to existing files beneath `<root>/dev`, the sockets and ports, and both
/// scopes.
pub fn job_spec(j: &JobRules) -> std::io::Result<RulesetSpec> {
    let r = read_rules(&j.walk)?;
    let mut ports = j.tcp_ports.clone();
    ports.sort_unstable();
    ports.dedup();
    Ok(RulesetSpec {
        read_trees: r.trees,
        read_files: r.files,
        write_trees: j.write_trees.clone(),
        device_trees: vec![j.walk.root.join("dev")],
        unix_sockets: j.unix_sockets.clone(),
        tcp_ports: ports,
        scope_abstract_unix: true,
        scope_signal: true,
    })
}

/// The names of the rights in `fs`, `net` and `scoped`.
fn right_names(fs: u64, net: u64, scoped: u64) -> Vec<&'static str> {
    const FS: [&str; 17] = [
        "EXECUTE",
        "WRITE_FILE",
        "READ_FILE",
        "READ_DIR",
        "REMOVE_DIR",
        "REMOVE_FILE",
        "MAKE_CHAR",
        "MAKE_DIR",
        "MAKE_REG",
        "MAKE_SOCK",
        "MAKE_FIFO",
        "MAKE_BLOCK",
        "MAKE_SYM",
        "REFER",
        "TRUNCATE",
        "IOCTL_DEV",
        "RESOLVE_UNIX",
    ];
    let mut v = Vec::new();
    for (i, n) in FS.iter().enumerate() {
        if fs & (1 << i) != 0 {
            v.push(*n);
        }
    }
    if net & NET_CONNECT_TCP != 0 {
        v.push("NET_CONNECT_TCP");
    }
    if scoped & SCOPE_ABSTRACT_UNIX_SOCKET != 0 {
        v.push("SCOPE_ABSTRACT_UNIX_SOCKET");
    }
    if scoped & SCOPE_SIGNAL != 0 {
        v.push("SCOPE_SIGNAL");
    }
    v
}

/// Checks the kernel accepts every handled right and scope. `create` makes
/// (and closes) a ruleset handling `(fs, net, scoped)` and returns the
/// errno it failed with. On failure the error names each right the kernel
/// rejects, tried one at a time.
pub fn check_kernel(create: impl Fn(u64, u64, u64) -> Result<(), i32>) -> Result<(), String> {
    if create(HANDLED_FS, HANDLED_NET, SCOPED).is_ok() {
        return Ok(());
    }
    let mut missing = Vec::new();
    let mut unavailable = true;
    for i in 0..17 {
        match create(1 << i, 0, 0) {
            Ok(()) => unavailable = false,
            Err(e) if e == libc::ENOSYS || e == libc::EOPNOTSUPP => {}
            Err(_) => missing.extend(right_names(1 << i, 0, 0)),
        }
    }
    if unavailable {
        return Err(
            "sandbox-run: Landlock is not available in this kernel (not built, or not \
             in the lsm= list); refusing to run the program unrestricted"
                .into(),
        );
    }
    if create(0, HANDLED_NET, 0).is_err() {
        missing.extend(right_names(0, HANDLED_NET, 0));
    }
    for s in [SCOPE_ABSTRACT_UNIX_SOCKET, SCOPE_SIGNAL] {
        if create(0, 0, s).is_err() {
            missing.extend(right_names(0, 0, s));
        }
    }
    if missing.is_empty() {
        missing.push("the combination of handled rights");
    }
    Err(format!(
        "sandbox-run: this kernel's Landlock does not accept {}; refusing to run the program \
         unrestricted (a kernel with LANDLOCK_ACCESS_FS_RESOLVE_UNIX, Landlock ABI 9 or later, \
         is needed)",
        missing.join(", ")
    ))
}

const USAGE: &str = "usage: autobahn-client sandbox-run --spec <file> -- <program> [args...]\n\
                     \x20      autobahn-client sandbox-run --check";

/// `sandbox-run --spec <file> -- <program> <args>`. Returns the program's
/// exit status (128 plus the signal if it was killed), or
/// [`EXIT_REFUSED`] if the sandbox could not be set up.
///
/// `sandbox-run --check` runs only the checks: the kernel accepts every
/// handled right and scope, and a child can make the user, PID and mount
/// namespace. It exits 0, or [`EXIT_REFUSED`] with a message naming what
/// failed (dispatch's first check, AB-2518).
pub fn run_main(args: &[String]) -> i32 {
    #[cfg(not(target_os = "linux"))]
    {
        let _ = args;
        imp::unsupported()
    }
    #[cfg(target_os = "linux")]
    run_linux(args)
}

#[cfg(target_os = "linux")]
fn run_linux(args: &[String]) -> i32 {
    if args == ["--check"] {
        return imp::check();
    }
    let (spec_path, program) = match parse_args(args) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("sandbox-run: {e}\n{USAGE}");
            return 2;
        }
    };
    imp::run(&spec_path, &program)
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_args(args: &[String]) -> Result<(PathBuf, Vec<String>), String> {
    let mut spec = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--spec" => {
                spec = Some(PathBuf::from(args.get(i + 1).ok_or("--spec needs a file")?));
                i += 2;
            }
            "--" => {
                let program = args[i + 1..].to_vec();
                if program.is_empty() {
                    return Err("no program given".into());
                }
                return Ok((spec.ok_or("--spec is required")?, program));
            }
            a => return Err(format!("unexpected argument {a:?}")),
        }
    }
    Err("missing -- before the program".into())
}

/// Reads and parses a spec file.
pub fn read_spec(path: &Path) -> Result<RulesetSpec, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("cannot read spec {}: {e}", path.display()))?;
    serde_json::from_str(&text).map_err(|e| format!("bad spec {}: {e}", path.display()))
}

#[cfg(not(target_os = "linux"))]
mod imp {
    pub fn unsupported() -> i32 {
        eprintln!(
            "sandbox-run: Linux only (it uses Landlock and Linux namespaces); on macOS \
             the worker sandbox is sandbox-exec"
        );
        super::EXIT_REFUSED
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    use std::path::Path;
    use std::sync::atomic::{AtomicI32, Ordering};

    use super::*;

    #[derive(Default)]
    struct Mutants {
        no_pid_namespace: bool,
        no_no_new_privs: bool,
        no_cap_drop: bool,
        map_root: bool,
        no_seccomp: bool,
        reject_resolve_unix: bool,
    }

    fn mutants() -> Result<Mutants, String> {
        let mut m = Mutants::default();
        if !cfg!(debug_assertions) {
            return Ok(m);
        }
        let Ok(v) = std::env::var(MUTANT_ENV) else {
            return Ok(m);
        };
        for name in v.split(',').filter(|s| !s.is_empty()) {
            match name {
                "no-pid-namespace" => m.no_pid_namespace = true,
                "no-no-new-privs" => m.no_no_new_privs = true,
                "no-cap-drop" => m.no_cap_drop = true,
                "map-root" => m.map_root = true,
                "no-seccomp" => m.no_seccomp = true,
                "reject-resolve-unix" => m.reject_resolve_unix = true,
                other => return Err(format!("unknown {MUTANT_ENV} entry {other:?}")),
            }
        }
        Ok(m)
    }

    fn errno() -> i32 {
        std::io::Error::last_os_error().raw_os_error().unwrap_or(0)
    }

    /// `struct landlock_ruleset_attr` up to `scoped` (ABI 6); the kernel
    /// accepts the shorter size.
    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
        scoped: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    #[repr(C)]
    struct NetPortAttr {
        allowed_access: u64,
        port: u64,
    }

    const RULE_PATH_BENEATH: libc::c_int = 1;
    const RULE_NET_PORT: libc::c_int = 2;

    fn create_ruleset(fs: u64, net: u64, scoped: u64) -> Result<i32, i32> {
        let attr = RulesetAttr {
            handled_access_fs: fs,
            handled_access_net: net,
            scoped,
        };
        let fd = unsafe {
            libc::syscall(
                libc::SYS_landlock_create_ruleset,
                &attr as *const RulesetAttr,
                std::mem::size_of::<RulesetAttr>(),
                0u32,
            )
        };
        if fd < 0 { Err(errno()) } else { Ok(fd as i32) }
    }

    fn probe(fs: u64, net: u64, scoped: u64) -> Result<(), i32> {
        let fd = create_ruleset(fs, net, scoped)?;
        unsafe { libc::close(fd) };
        Ok(())
    }

    /// The program's pid for the outer process and the init: where the
    /// forwarded signals go.
    static CHILD: AtomicI32 = AtomicI32::new(0);
    const FORWARDED: [libc::c_int; 3] = [libc::SIGTERM, libc::SIGINT, libc::SIGHUP];

    extern "C" fn forward(sig: libc::c_int) {
        let pid = CHILD.load(Ordering::SeqCst);
        if pid > 0 {
            unsafe { libc::kill(pid, sig) };
        }
    }

    fn forwarded_set() -> libc::sigset_t {
        unsafe {
            let mut s: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut s);
            for sig in FORWARDED {
                libc::sigaddset(&mut s, sig);
            }
            s
        }
    }

    fn block_forwarded(how: libc::c_int) {
        let s = forwarded_set();
        unsafe { libc::sigprocmask(how, &s, std::ptr::null_mut()) };
    }

    /// Installs [`forward`] for the forwarded signals, or the default.
    fn set_handlers(fwd: bool) {
        for sig in FORWARDED {
            unsafe {
                let mut sa: libc::sigaction = std::mem::zeroed();
                sa.sa_sigaction = if fwd {
                    forward as extern "C" fn(libc::c_int) as usize
                } else {
                    libc::SIG_DFL
                };
                sa.sa_flags = libc::SA_RESTART;
                libc::sigemptyset(&mut sa.sa_mask);
                libc::sigaction(sig, &sa, std::ptr::null_mut());
            }
        }
    }

    /// An exit status for a wait status.
    fn exit_code(status: libc::c_int) -> i32 {
        if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            EXIT_REFUSED
        }
    }

    /// Forks with the forwarded signals blocked; the parent records the
    /// child in [`CHILD`] and forwards to it. Returns the child's pid in
    /// the parent and 0 in the child, which starts with default handlers
    /// and an empty mask.
    fn fork_forwarding() -> Result<libc::pid_t, String> {
        block_forwarded(libc::SIG_BLOCK);
        let pid = unsafe { libc::fork() };
        if pid < 0 {
            return Err(format!("fork: {}", std::io::Error::last_os_error()));
        }
        if pid == 0 {
            CHILD.store(0, Ordering::SeqCst);
            set_handlers(false);
        } else {
            CHILD.store(pid, Ordering::SeqCst);
            set_handlers(true);
        }
        block_forwarded(libc::SIG_UNBLOCK);
        Ok(pid)
    }

    fn wait_for(pid: libc::pid_t) -> i32 {
        loop {
            let mut status = 0;
            let r = unsafe { libc::waitpid(pid, &mut status, 0) };
            if r == pid {
                return exit_code(status);
            }
            if r < 0 && errno() != libc::EINTR {
                return EXIT_REFUSED;
            }
        }
    }

    fn write_file(path: &str, text: &str) -> Result<(), String> {
        std::fs::write(path, text).map_err(|e| format!("write {path}: {e}"))
    }

    pub fn run(spec_path: &Path, program: &[String]) -> i32 {
        match setup_and_run(spec_path, program) {
            Ok(code) => code,
            Err(e) => {
                eprintln!("sandbox-run: {e}");
                EXIT_REFUSED
            }
        }
    }

    /// The kernel's Landlock rights and the seccomp filter, as
    /// `sandbox-run` checks them before anything else.
    fn preflight(m: &Mutants) -> Result<(), String> {
        let reject = m.reject_resolve_unix;
        check_kernel(|fs, net, scoped| {
            if reject && fs & FS_RESOLVE_UNIX != 0 {
                return Err(libc::EINVAL);
            }
            probe(fs, net, scoped)
        })?;
        if keyring_filter().is_none() {
            return Err("no seccomp filter for this architecture; refusing".into());
        }
        Ok(())
    }

    /// Unshare the user, mount and (unless the mutant) PID namespaces and
    /// map the caller's uid and gid.
    fn enter_namespaces(m: &Mutants) -> Result<(), String> {
        let uid = unsafe { libc::getuid() };
        let gid = unsafe { libc::getgid() };
        let mut flags = libc::CLONE_NEWUSER | libc::CLONE_NEWNS;
        if !m.no_pid_namespace {
            flags |= libc::CLONE_NEWPID;
        }
        if unsafe { libc::unshare(flags) } != 0 {
            return Err(format!(
                "cannot make a user, PID and mount namespace: {}; refusing to run the program \
                 unrestricted (unprivileged user namespaces must be enabled)",
                std::io::Error::last_os_error()
            ));
        }
        let inside = if m.map_root { 0 } else { uid };
        let inside_g = if m.map_root { 0 } else { gid };
        write_file("/proc/self/setgroups", "deny")?;
        write_file("/proc/self/uid_map", &format!("{inside} {uid} 1\n"))?;
        write_file("/proc/self/gid_map", &format!("{inside_g} {gid} 1\n"))?;
        Ok(())
    }

    /// `sandbox-run --check`: [`preflight`], then [`enter_namespaces`] in
    /// a forked child, which exits at once.
    pub fn check() -> i32 {
        let r = (|| -> Result<(), String> {
            let m = mutants()?;
            preflight(&m)?;
            let pid = unsafe { libc::fork() };
            if pid < 0 {
                return Err(format!("fork: {}", std::io::Error::last_os_error()));
            }
            if pid == 0 {
                let code = match enter_namespaces(&m) {
                    Ok(()) => 0,
                    Err(e) => {
                        eprintln!("sandbox-run: {e}");
                        EXIT_REFUSED
                    }
                };
                unsafe { libc::_exit(code) };
            }
            match wait_for(pid) {
                0 => Ok(()),
                // The child printed why.
                _ => Err("the namespace check failed".into()),
            }
        })();
        match r {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("sandbox-run: {e}");
                EXIT_REFUSED
            }
        }
    }

    fn setup_and_run(spec_path: &Path, program: &[String]) -> Result<i32, String> {
        let m = mutants()?;
        let spec = read_spec(spec_path)?;
        preflight(&m)?;
        enter_namespaces(&m)?;

        let init = fork_forwarding()?;
        if init == 0 {
            let code = match init_main(&spec, program, &m) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("sandbox-run: {e}");
                    EXIT_REFUSED
                }
            };
            unsafe { libc::_exit(code) };
        }
        Ok(wait_for(init))
    }

    /// pid 1 of the namespace: its mounts, its `/proc`, then the program as
    /// its child. Exits with the program's status; the kernel then kills
    /// whatever is left in the namespace.
    fn init_main(spec: &RulesetSpec, program: &[String], m: &Mutants) -> Result<i32, String> {
        // If the outer process dies, so does the namespace.
        unsafe { libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) };
        let none = std::ptr::null::<libc::c_char>();
        let root = c"/";
        if unsafe {
            libc::mount(
                none,
                root.as_ptr(),
                none,
                libc::MS_REC | libc::MS_PRIVATE,
                std::ptr::null(),
            )
        } != 0
        {
            return Err(format!(
                "make mounts private: {}",
                std::io::Error::last_os_error()
            ));
        }
        if !m.no_pid_namespace {
            let proc_ = c"proc";
            let target = c"/proc";
            if unsafe {
                libc::mount(
                    proc_.as_ptr(),
                    target.as_ptr(),
                    proc_.as_ptr(),
                    libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC,
                    std::ptr::null(),
                )
            } != 0
            {
                return Err(format!("mount /proc: {}", std::io::Error::last_os_error()));
            }
        }
        let child = fork_forwarding()?;
        if child == 0 {
            let e = restrict_and_exec(spec, program, m);
            eprintln!("sandbox-run: {e}");
            unsafe {
                libc::_exit(if e.starts_with("exec ") {
                    127
                } else {
                    EXIT_REFUSED
                })
            };
        }
        // Reap every child until the program exits.
        loop {
            let mut status = 0;
            let r = unsafe { libc::waitpid(-1, &mut status, 0) };
            if r == child {
                return Ok(exit_code(status));
            }
            if r < 0 && errno() == libc::ECHILD {
                return Ok(EXIT_REFUSED);
            }
        }
    }

    /// Builds the ruleset (after `/proc` is mounted, so its rule names
    /// the namespace's `/proc`), drops privileges and execs. Returns only
    /// on failure.
    fn restrict_and_exec(spec: &RulesetSpec, program: &[String], m: &Mutants) -> String {
        let ruleset = match build_ruleset(spec) {
            Ok(fd) => fd,
            Err(e) => return e,
        };
        if !m.no_cap_drop {
            // The bounding set, then ambient: both need capabilities this
            // process holds in its user namespace until the capset below.
            for cap in 0..64 {
                if unsafe { libc::prctl(libc::PR_CAPBSET_DROP, cap, 0, 0, 0) } != 0 {
                    if errno() == libc::EINVAL {
                        break;
                    }
                    return format!("drop capability {cap}: {}", std::io::Error::last_os_error());
                }
            }
            if unsafe {
                libc::prctl(
                    libc::PR_CAP_AMBIENT,
                    libc::PR_CAP_AMBIENT_CLEAR_ALL,
                    0,
                    0,
                    0,
                )
            } != 0
            {
                return format!(
                    "clear ambient capabilities: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        if !m.no_no_new_privs && unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0
        {
            return format!("set no_new_privs: {}", std::io::Error::last_os_error());
        }
        if !m.no_seccomp {
            let filter = keyring_filter().expect("checked before unshare");
            let prog = SockFprog {
                len: filter.len() as u16,
                filter: filter.as_ptr(),
            };
            if unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &prog as *const SockFprog,
                    0,
                    0,
                )
            } != 0
            {
                return format!(
                    "install seccomp filter: {}",
                    std::io::Error::last_os_error()
                );
            }
        }
        if unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) } != 0 {
            return format!(
                "landlock_restrict_self: {}",
                std::io::Error::last_os_error()
            );
        }
        unsafe { libc::close(ruleset) };
        if !m.no_cap_drop {
            let mut hdr = CapHeader {
                version: 0x2008_0522,
                pid: 0,
            };
            let data = [CapData::default(), CapData::default()];
            if unsafe { libc::syscall(libc::SYS_capset, &mut hdr as *mut CapHeader, data.as_ptr()) }
                != 0
            {
                return format!("drop capabilities: {}", std::io::Error::last_os_error());
            }
        }
        let e = std::process::Command::new(&program[0])
            .args(&program[1..])
            .env_remove(MUTANT_ENV)
            .exec();
        format!("exec {}: {e}", program[0])
    }

    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    /// Opens `p` without following a final symlink.
    fn open_path(p: &Path) -> std::io::Result<i32> {
        let c = CString::new(p.as_os_str().as_bytes())
            .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
        let fd = unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW,
            )
        };
        if fd < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(fd)
        }
    }

    fn build_ruleset(spec: &RulesetSpec) -> Result<i32, String> {
        let ruleset = create_ruleset(HANDLED_FS, HANDLED_NET, spec.scoped())
            .map_err(|e| format!("landlock_create_ruleset: errno {e}"))?;
        for (path, rights, required) in spec.path_rules() {
            if !path.is_absolute() {
                return Err(format!("spec path {} is not absolute", path.display()));
            }
            let fd = match open_path(path) {
                Ok(fd) => fd,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(format!("open {}: {e}", path.display())),
            };
            let mut st: libc::stat = unsafe { std::mem::zeroed() };
            if unsafe { libc::fstat(fd, &mut st) } != 0 {
                unsafe { libc::close(fd) };
                return Err(format!("stat {}", path.display()));
            }
            let kind = st.st_mode & libc::S_IFMT;
            if kind == libc::S_IFLNK {
                // A symlink gets no rule; see `read_rules`.
                unsafe { libc::close(fd) };
                if required {
                    return Err(format!("{} is a symlink", path.display()));
                }
                continue;
            }
            let allowed = if kind == libc::S_IFDIR {
                rights
            } else {
                rights & FILE_RIGHTS
            };
            if allowed == 0 {
                unsafe { libc::close(fd) };
                continue;
            }
            let attr = PathBeneathAttr {
                allowed_access: allowed,
                parent_fd: fd,
            };
            let r = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset,
                    RULE_PATH_BENEATH,
                    &attr as *const PathBeneathAttr,
                    0u32,
                )
            };
            let err = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            if r != 0 {
                return Err(format!("landlock rule for {}: {err}", path.display()));
            }
        }
        for port in &spec.tcp_ports {
            let attr = NetPortAttr {
                allowed_access: NET_CONNECT_TCP,
                port: u64::from(*port),
            };
            let r = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    ruleset,
                    RULE_NET_PORT,
                    &attr as *const NetPortAttr,
                    0u32,
                )
            };
            if r != 0 {
                return Err(format!(
                    "landlock rule for TCP port {port}: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(ruleset)
    }

    // seccomp: deny the kernel keyring calls with EPERM.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SockFilter {
        code: u16,
        jt: u8,
        jf: u8,
        k: u32,
    }

    #[repr(C)]
    struct SockFprog {
        len: u16,
        filter: *const SockFilter,
    }

    /// `BPF_LD | BPF_W | BPF_ABS` (the first two are 0).
    const BPF_LD_W_ABS: u16 = 0x20;
    const BPF_JEQ_K: u16 = 0x05 | 0x10;
    const BPF_AND_K: u16 = 0x04 | 0x50;
    const BPF_RET_K: u16 = 0x06;
    const RET_ALLOW: u32 = 0x7fff_0000;
    const RET_ERRNO: u32 = 0x0005_0000;
    const RET_KILL_PROCESS: u32 = 0x8000_0000;
    /// `offsetof(struct seccomp_data, arch)`; `nr` is at 0.
    const ARCH_OFFSET: u32 = 4;

    /// (audit arch, mask applied to the syscall number, [add_key,
    /// request_key, keyctl]) for each ABI a process here can call with.
    #[cfg(target_arch = "x86_64")]
    const KEYRING_SYSCALLS: &[(u32, u32, [u32; 3])] = &[
        // x86_64, and x32 (its numbers carry bit 30).
        (0xc000_003e, !0x4000_0000, [248, 249, 250]),
        // i386
        (0x4000_0003, !0, [286, 287, 288]),
    ];
    #[cfg(target_arch = "aarch64")]
    const KEYRING_SYSCALLS: &[(u32, u32, [u32; 3])] = &[
        (0xc000_00b7, !0, [217, 218, 219]),
        // 32-bit ARM (EABI)
        (0x4000_0028, !0, [309, 310, 311]),
    ];
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const KEYRING_SYSCALLS: &[(u32, u32, [u32; 3])] = &[];

    /// The filter: for each known ABI, keyring calls get `EPERM` and the
    /// rest are allowed; a call from any other ABI kills the process.
    /// `None` on an architecture this does not know.
    fn keyring_filter() -> Option<Vec<SockFilter>> {
        if KEYRING_SYSCALLS.is_empty() {
            return None;
        }
        let st = |code, k| SockFilter {
            code,
            jt: 0,
            jf: 0,
            k,
        };
        let mut f = Vec::new();
        // Indexes of the jumps to the deny return, patched below.
        let mut to_deny = Vec::new();
        for (arch, mask, nrs) in KEYRING_SYSCALLS {
            f.push(st(BPF_LD_W_ABS, ARCH_OFFSET));
            let body = 1 + usize::from(*mask != !0) + nrs.len() + 1;
            f.push(SockFilter {
                code: BPF_JEQ_K,
                jt: 0,
                jf: body as u8,
                k: *arch,
            });
            f.push(st(BPF_LD_W_ABS, 0));
            if *mask != !0 {
                f.push(st(BPF_AND_K, *mask));
            }
            for nr in nrs {
                to_deny.push(f.len());
                f.push(SockFilter {
                    code: BPF_JEQ_K,
                    jt: 0,
                    jf: 0,
                    k: *nr,
                });
            }
            f.push(st(BPF_RET_K, RET_ALLOW));
        }
        f.push(st(BPF_RET_K, RET_KILL_PROCESS));
        let deny = f.len();
        f.push(st(BPF_RET_K, RET_ERRNO | libc::EPERM as u32));
        for i in to_deny {
            f[i].jt = (deny - i - 1) as u8;
        }
        Some(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn touch(p: &Path) {
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, "x").unwrap();
    }

    /// Whether some rule covers `p`.
    fn covered(r: &ReadRules, p: &Path) -> bool {
        r.files.iter().any(|f| f == p) || r.trees.iter().any(|t| p.starts_with(t))
    }

    struct Scratch {
        _tmp: tempfile::TempDir,
        root: PathBuf,
        home: PathBuf,
    }

    /// A scratch root with `usr/`, `etc/`, another user's home and a
    /// scratch `$HOME` holding secrets and ordinary files.
    fn scratch() -> Scratch {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let home = root.join("home/u");
        for f in [
            "usr/bin/sh",
            "etc/hosts",
            "home/other/.bashrc",
            "home/u/.ssh/id_ed25519",
            "home/u/.config/gh/hosts.yml",
            "home/u/.config/foo/api-token",
            "home/u/.config/foo/settings.toml",
            "home/u/.config/bar/deep/x.conf",
            "home/u/.config/baz/n/my-secret-file",
            "home/u/.config/baz/n/ok",
            "home/u/.claude-x/autobahn-worker-token",
            "home/u/.claude-x/.credentials.json",
            "home/u/.claude-x/settings.json",
            "home/u/.claude-x/backups/b1",
            "home/u/a.pem",
            "home/u/notes.txt",
            "home/u/src/project/main.rs",
            "home/u/.cargo/registry/index/x",
            "home/u/.cargo/credentials.toml",
            "home/u/.mozilla/firefox/cookies.sqlite",
            "home/u/granted.key",
            "home/u/.local/state/autobahn/sandbox-selftest/canary/c",
            "home/u/.local/state/autobahn/jobs/j/worktree/f",
        ] {
            touch(&root.join(f));
        }
        std::os::unix::fs::symlink(root.join("home/u/.ssh"), root.join("home/u/ssh-link")).unwrap();
        std::os::unix::fs::symlink("usr/bin", root.join("bin")).unwrap();
        Scratch {
            _tmp: tmp,
            root,
            home,
        }
    }

    fn walk(s: &Scratch) -> ReadRules {
        read_rules(&ReadWalk {
            root: s.root.clone(),
            home: s.home.clone(),
            deny: vec![s.home.join(".local/state/autobahn/sandbox-selftest/canary")],
            grants: vec![s.home.join("granted.key")],
        })
        .unwrap()
    }

    #[test]
    fn complement_walk_leaves_out_every_denied_path() {
        let s = scratch();
        let r = walk(&s);
        let h = &s.home;
        for d in [
            h.join(".ssh"),
            h.join(".ssh/id_ed25519"),
            h.join(".config/gh/hosts.yml"),
            h.join(".config/foo/api-token"),
            h.join(".config/baz/n/my-secret-file"),
            h.join(".claude-x/autobahn-worker-token"),
            h.join(".claude-x/.credentials.json"),
            h.join(".claude-x/backups/b1"),
            h.join("a.pem"),
            h.join(".cargo/credentials.toml"),
            h.join(".mozilla/firefox/cookies.sqlite"),
            h.join(".local/state/autobahn/sandbox-selftest/canary/c"),
            s.root.join("home/other/.bashrc"),
            // Not there now, denied when made: their parents are split.
            h.join(".aws/credentials"),
            h.join(".config/gcloud/x"),
            h.join(".netrc"),
            h.join(".claude-x/.claude.json"),
            h.join("new.key"),
        ] {
            assert!(!covered(&r, &d), "{} is covered: {r:#?}", d.display());
        }
        // No rule names a symlink (which would grant its target).
        assert!(!covered(&r, &h.join("ssh-link")));
        assert!(!covered(&r, &s.root.join("bin")));
    }

    #[test]
    fn complement_walk_covers_every_ordinary_file() {
        let s = scratch();
        let r = walk(&s);
        let h = &s.home;
        for f in [
            s.root.join("usr/bin/sh"),
            s.root.join("etc/hosts"),
            h.join("notes.txt"),
            h.join("src/project/main.rs"),
            h.join(".config/foo/settings.toml"),
            h.join(".config/bar/deep/x.conf"),
            h.join(".config/baz/n/ok"),
            h.join(".claude-x/settings.json"),
            h.join(".cargo/registry/index/x"),
            h.join(".local/state/autobahn/jobs/j/worktree/f"),
        ] {
            assert!(covered(&r, &f), "{} is not covered: {r:#?}", f.display());
        }
        // READ_DIR only where nothing beneath is denied: a directory with
        // no denied child is one tree, a split one is not a tree.
        for t in [
            s.root.join("usr"),
            h.join("src"),
            h.join(".config/bar"),
            h.join(".cargo/registry"),
        ] {
            assert!(r.trees.contains(&t), "{} is not a tree", t.display());
        }
        for split in [
            s.root.clone(),
            s.root.join("home"),
            h.clone(),
            h.join(".config"),
            h.join(".config/foo"),
            h.join(".config/baz"),
            h.join(".claude-x"),
            h.join(".cargo"),
        ] {
            assert!(
                !r.trees.iter().any(|t| split.starts_with(t)),
                "{} is inside a tree",
                split.display()
            );
        }
    }

    #[test]
    fn complement_walk_adds_read_grants() {
        let s = scratch();
        let r = walk(&s);
        assert!(r.files.contains(&s.home.join("granted.key")));
        // Without the grant the name pattern denies it.
        let mut w = ReadWalk {
            root: s.root.clone(),
            home: s.home.clone(),
            deny: vec![],
            grants: vec![],
        };
        assert!(!covered(
            &read_rules(&w).unwrap(),
            &s.home.join("granted.key")
        ));
        w.grants.push(s.home.join(".ssh"));
        assert!(read_rules(&w).unwrap().trees.contains(&s.home.join(".ssh")));
    }

    #[test]
    fn job_spec_adds_writes_devices_and_scopes() {
        let s = scratch();
        let wt = s.home.join(".local/state/autobahn/jobs/j/worktree");
        let spec = job_spec(&JobRules {
            walk: ReadWalk {
                root: s.root.clone(),
                home: s.home.clone(),
                deny: vec![],
                grants: vec![],
            },
            write_trees: vec![wt.clone()],
            unix_sockets: vec![wt.clone()],
            tcp_ports: vec![443, 80, 443],
        })
        .unwrap();
        assert_eq!(spec.write_trees, vec![wt.clone()]);
        assert_eq!(spec.device_trees, vec![s.root.join("dev")]);
        assert_eq!(spec.tcp_ports, vec![80, 443]);
        assert_eq!(spec.scoped(), SCOPED);
        // The spec round-trips through JSON, and the scopes default on.
        let text = serde_json::to_string(&spec).unwrap();
        assert_eq!(serde_json::from_str::<RulesetSpec>(&text).unwrap(), spec);
        let bare: RulesetSpec = serde_json::from_str("{}").unwrap();
        assert_eq!(bare.scoped(), SCOPED);
        assert!(serde_json::from_str::<RulesetSpec>(r#"{"reads":[]}"#).is_err());
        // The device tree makes nothing; the write tree makes no devices.
        assert_eq!(DEVICE_TREE_RIGHTS & (FS_MAKE_REG | FS_MAKE_DIR), 0);
        assert_eq!(WRITE_TREE_RIGHTS & (FS_MAKE_CHAR | FS_MAKE_BLOCK), 0);
    }

    #[test]
    fn check_kernel_refuses_without_resolve_unix() {
        // A 6.12-class kernel: everything but RESOLVE_UNIX.
        let no_resolve = |fs: u64, _net: u64, _s: u64| {
            if fs & FS_RESOLVE_UNIX != 0 {
                Err(libc::EINVAL)
            } else {
                Ok(())
            }
        };
        let e = check_kernel(no_resolve).unwrap_err();
        assert!(e.contains("RESOLVE_UNIX"), "{e}");
        assert!(e.contains("refusing"), "{e}");
        assert!(!e.contains("REFER"), "{e}");
        // No signal scope.
        let e = check_kernel(|_fs: u64, _n: u64, s: u64| {
            if s & SCOPE_SIGNAL != 0 {
                Err(libc::EINVAL)
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(e.contains("SCOPE_SIGNAL"), "{e}");
        // No Landlock at all.
        let e = check_kernel(|_: u64, _: u64, _: u64| Err(libc::EOPNOTSUPP)).unwrap_err();
        assert!(e.contains("not available"), "{e}");
        assert!(check_kernel(|_: u64, _: u64, _: u64| Ok(())).is_ok());
    }

    #[test]
    fn parse_args_needs_spec_and_program() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            parse_args(&a(&["--spec", "s.json", "--", "sh", "-c", "x"])).unwrap(),
            (PathBuf::from("s.json"), a(&["sh", "-c", "x"]))
        );
        assert!(parse_args(&a(&["--", "sh"])).is_err());
        assert!(parse_args(&a(&["--spec", "s.json", "--"])).is_err());
        assert!(parse_args(&a(&["--spec", "s.json", "sh"])).is_err());
    }
}
