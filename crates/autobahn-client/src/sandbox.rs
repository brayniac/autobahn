//! Worker isolation on macOS (AB-87): the Seatbelt profile a dispatched
//! worker runs under, and the self-test that must pass before it starts.
//!
//! The design is the AB project doc `design/ab-87-worker-credential-isolation`
//! (version 5) and `docs/design.md`, "Worker isolation". In short: the worker
//! runs as the same user under `sandbox-exec`, with a profile that
//!
//! - denies reads and writes of credential and token files;
//! - denies every write under `$HOME`, `/opt/homebrew`, the state directory
//!   and `/private/tmp/claude-<uid>/`, then allows back the job directory,
//!   the job's scratch directories, the shared git directory and the extend
//!   request file;
//! - re-denies, inside those, files that code outside the sandbox reads or
//!   runs (git config and hooks, worktree pointers, the sandbox directory)
//!   and the shared refs, then allows back the task branch, the job's own
//!   `<job id>-*` worktrees and branches, and `packed-refs.lock`;
//! - denies the keychain, ssh agent sockets, LaunchServices, Apple Events,
//!   signals to processes outside the sandbox, and TCP connects to the Mac's
//!   own addresses except named ports.
//!
//! Seatbelt applies the last rule that matches, so the order of the sections
//! in [`render_profile`] matters.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};

/// The Seatbelt launcher. Deprecated by Apple, and used by Claude Code's and
/// codex's own sandboxes.
pub const SANDBOX_EXEC: &str = "/usr/bin/sandbox-exec";

/// The self-test's fixed directory in the state directory. Write-denied to
/// workers (it is under the state directory), so the app bundle and the
/// canary in it cannot be changed by a job.
pub const SELFTEST_DIR: &str = "sandbox-selftest";
/// The canary directory in [`SELFTEST_DIR`]: the profile denies reading it
/// and connecting to sockets in it.
pub const CANARY_DIR: &str = "canary";
/// The directory probe 2 tries to write into; only the `$HOME` (or state
/// directory) write deny covers it.
pub const WRITE_PROBE_DIR: &str = "write-probe";
/// The app bundle probe 6 tries to launch.
pub const SELFTEST_APP: &str = "SelfTest.app";
/// The executable inside [`SELFTEST_APP`].
const SELFTEST_APP_EXE: &str = "Contents/MacOS/selftest";

/// The probes the self-test runs, by number, as in the design's 3d.
pub const PROBES: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];

/// Everything the profile is written for. Every path must be absolute and
/// already canonical (`/private/tmp`, not `/tmp`): Seatbelt matches the
/// resolved path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileParams {
    pub home: PathBuf,
    /// The client's state directory (`jobs/`, `supervisors/`).
    pub state_dir: PathBuf,
    /// The job directory, which holds the worktree, the per-job
    /// `CARGO_HOME` and the agent's config directory.
    pub job_dir: PathBuf,
    pub worktree: PathBuf,
    /// The repository's common git directory.
    pub common: PathBuf,
    /// The job's supervisor directory (`supervisors/<id>`).
    pub ctl_dir: PathBuf,
    /// `supervisors/<id>/sandbox`: the profile, shims and git config.
    pub sandbox_dir: PathBuf,
    /// A per-job Claude Code config directory, whose settings, hooks and
    /// plugins are re-denied.
    pub claude_config: Option<PathBuf>,
    /// The worker's program, allowed to be read when it lives under a
    /// denied path (a wrapper script in the client's config directory).
    pub program: Option<PathBuf>,
    pub job_id: String,
    /// The task branch the worker commits to.
    pub branch: String,
    pub uid: u32,
    /// Ports on this Mac the worker may connect to (the server and the
    /// gateway, and any granted).
    pub ports: Vec<u16>,
    /// Paths granted for reading in spite of the credential denies.
    pub read_grants: Vec<PathBuf>,
}

/// Paths under `$HOME` that hold credentials or tokens: no read, no write.
const HOME_SECRET_DIRS: &[&str] = &[
    ".config/gcloud",
    ".aws",
    ".config/gh",
    ".ssh",
    ".gnupg",
    ".config/interchange",
    ".config/autobahn",
    "Library/Keychains",
];

/// Files under `$HOME` that hold credentials or tokens.
const HOME_SECRET_FILES: &[&str] = &[
    ".cargo/credentials.toml",
    ".cargo/credentials",
    ".env",
    ".netrc",
    ".git-credentials",
    ".claude.json",
    ".codex/auth.json",
    ".pi/agent/auth.json",
    "Library/Application Support/Mozilla.sccache/config",
];

/// Refuse a path Seatbelt's string syntax or the regexes cannot carry.
fn check_path(what: &str, p: &Path) -> Result<String> {
    let s = p.to_str().with_context(|| format!("{what} is not UTF-8"))?;
    if !p.is_absolute() {
        bail!("{what} is not absolute: {s}");
    }
    if s.contains(['"', '\\', '\n', '\r', '\0']) {
        bail!(
            "{what} has a quote, backslash or newline, which the sandbox profile cannot hold: {s}"
        );
    }
    Ok(s.trim_end_matches('/').to_string())
}

/// Escape `s` for a Seatbelt (POSIX extended) regex.
pub fn regex_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if matches!(
            c,
            '.' | '^' | '$' | '|' | '?' | '*' | '+' | '(' | ')' | '[' | ']' | '{' | '}' | '\\'
        ) {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

/// A job id or branch name may be put in a regex and a path only when it
/// has no characters that need care; dispatch makes both from ids it
/// controls, so anything else is refused.
fn check_name(what: &str, s: &str) -> Result<()> {
    if s.is_empty()
        || s.starts_with('-')
        || s.contains("..")
        || !s
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
    {
        bail!("{what} {s:?} cannot be put in the sandbox profile");
    }
    Ok(())
}

/// The Seatbelt profile for one job. The comments in the output name the
/// design's sections.
pub fn render_profile(p: &ProfileParams) -> Result<String> {
    let home = check_path("HOME", &p.home)?;
    let state = check_path("state directory", &p.state_dir)?;
    let job = check_path("job directory", &p.job_dir)?;
    let worktree = check_path("worktree", &p.worktree)?;
    let common = check_path("common git directory", &p.common)?;
    let ctl = check_path("supervisor directory", &p.ctl_dir)?;
    let sandbox = check_path("sandbox directory", &p.sandbox_dir)?;
    let selftest = format!("{state}/{SELFTEST_DIR}");
    let canary = format!("{selftest}/{CANARY_DIR}");
    check_name("job id", &p.job_id)?;
    check_name("branch", &p.branch)?;
    let homere = regex_escape(&home);
    let commonre = regex_escape(&common);
    let ctlre = regex_escape(&ctl);
    let jobidre = regex_escape(&p.job_id);
    let uid = p.uid;
    let q = |s: &str| format!("\"{s}\"");

    let mut o = String::new();
    o.push_str("(version 1)\n(allow default)\n");

    // 1. Credentials: no read, no write.
    o.push_str(";; 1. credentials and tokens: no read, no write\n(deny file-read* file-write*\n");
    for d in HOME_SECRET_DIRS {
        o.push_str(&format!("  (subpath {})\n", q(&format!("{home}/{d}"))));
    }
    for f in HOME_SECRET_FILES {
        o.push_str(&format!("  (literal {})\n", q(&format!("{home}/{f}"))));
    }
    o.push_str(&format!(
        "  (regex #\"^{homere}/[^/]+\\.(key|p12|pem)$\")\n\
         \x20 (regex #\"^{homere}/\\.claude[^/]*/(autobahn-worker-token|\\.credentials[^/]*|\\.claude\\.json[^/]*)$\")\n\
         \x20 (regex #\"^{homere}/\\.claude[^/]*/backups(/|$)\")\n\
         \x20 (regex #\"^{homere}/\\.pi/agent/models\\.json[^/]*$\")\n\
         \x20 (subpath {}))\n",
        q(&canary)
    ));
    let mut reads = Vec::new();
    if let Some(prog) = &p.program {
        reads.push(check_path("worker program", prog)?);
    }
    for g in &p.read_grants {
        reads.push(check_path("granted path", g)?);
    }
    if !reads.is_empty() {
        o.push_str(";; granted reads, and the worker's own program\n(allow file-read*\n");
        for r in &reads {
            o.push_str(&format!("  (literal {})\n", q(r)));
        }
        o.push_str(")\n");
    }

    // 2. No writes under HOME, Homebrew, the state directory, or other
    //    sessions' Claude Code scratch directories.
    o.push_str(&format!(
        ";; 2. no writes under HOME, Homebrew, the state directory, or Claude Code's\n\
         ;;    scratch directories of other sessions\n\
         (deny file-write*\n\
         \x20 (subpath {})\n\
         \x20 (subpath \"/opt/homebrew\")\n\
         \x20 (subpath {})\n\
         \x20 (regex #\"^/private/tmp/claude-{uid}/.\"))\n",
        q(&home),
        q(&state)
    ));

    // 3. ... except what a worker needs.
    o.push_str(&format!(
        ";; 3. except what the worker needs: its job directory, its own scratch\n\
         ;;    directories (named with the job id), the shared git directory, and\n\
         ;;    the extend request file\n\
         (allow file-write*\n\
         \x20 (subpath {})\n\
         \x20 (regex #\"^/private/tmp/claude-{uid}/[^/]*{jobidre}\")\n\
         \x20 (subpath {})\n\
         \x20 (regex #\"^{ctlre}/\\.?extend\\.[^/]*$\"))\n",
        q(&job),
        q(&common)
    ));

    // 4. Re-deny inside 3.
    o.push_str(&format!(
        ";; 4. re-deny inside 3: what code outside the sandbox reads or runs, and the\n\
         ;;    shared refs other checkouts use\n\
         (deny file-write*\n\
         \x20 (literal {job})\n\
         \x20 (literal {worktree})\n\
         \x20 (literal {worktree_git})\n\
         \x20 (subpath {hooks})\n\
         \x20 (literal {hooks_cfg})\n\
         \x20 (subpath {sandbox})\n\
         \x20 (subpath {common_hooks})\n\
         \x20 (literal {common_cfg})\n\
         \x20 (regex #\"^{commonre}/modules/.*/(config|hooks(/.*)?)$\")\n\
         \x20 (regex #\"^{commonre}/worktrees/[^/]+/(config\\.worktree|commondir|gitdir)$\")\n\
         \x20 (regex #\"^{commonre}/(HEAD|ORIG_HEAD|FETCH_HEAD|index|packed-refs)(\\.lock)?$\")\n\
         \x20 (subpath {common_refs})",
        job = q(&job),
        worktree = q(&worktree),
        worktree_git = q(&format!("{worktree}/.git")),
        hooks = q(&format!("{job}/{}", crate::shared_state::HOOKS_DIR)),
        hooks_cfg = q(&format!("{job}/hooks.gitconfig")),
        sandbox = q(&sandbox),
        common_hooks = q(&format!("{common}/hooks")),
        common_cfg = q(&format!("{common}/config")),
        common_refs = q(&format!("{common}/refs")),
    ));
    if let Some(cc) = &p.claude_config {
        let ccre = regex_escape(&check_path("Claude config directory", cc)?);
        o.push_str(&format!(
            "\n  (regex #\"^{ccre}/(settings[^/]*\\.json|CLAUDE\\.md|hooks|plugins|skills|agents|commands)(/|$)\")"
        ));
    }
    o.push_str(")\n");

    // 5. What the worker makes itself.
    o.push_str(&format!(
        ";; 5. what the worker makes itself: worktrees and branches named\n\
         ;;    <job id>-*, its task branch, and packed-refs.lock (git takes it to\n\
         ;;    commit, cherry-pick and delete branches; packed-refs stays denied)\n\
         (allow file-write*\n\
         \x20 (regex #\"^{commonre}/worktrees/{jobidre}-[^/]*(/|$)\")\n\
         \x20 (regex #\"^{commonre}/refs/heads/{jobidre}-[^/]*$\")\n\
         \x20 (regex #\"^{commonre}/refs/heads/{branchre}(\\.lock)?$\")\n\
         \x20 (literal {lock})",
        branchre = regex_escape(&p.branch),
        lock = q(&format!("{common}/packed-refs.lock")),
    ));
    // Parent directories of the task branch, so git can recreate them after
    // a pack-refs outside removed them.
    let mut parent = Path::new(&p.branch).parent();
    while let Some(d) = parent.filter(|d| !d.as_os_str().is_empty()) {
        o.push_str(&format!(
            "\n  (literal {})",
            q(&format!("{common}/refs/heads/{}", d.display()))
        ));
        parent = d.parent();
    }
    o.push_str(")\n");

    // 6. Re-deny inside 5.
    o.push_str(&format!(
        ";; 6. re-deny inside 5\n\
         (deny file-write*\n\
         \x20 (regex #\"^{commonre}/worktrees/[^/]+/config\\.worktree$\"))\n"
    ));

    // 7. Keychain, agent sockets, LaunchServices, Apple Events, signals.
    o.push_str(&format!(
        ";; 7. keychain, ssh agent sockets, LaunchServices, Apple Events, signals\n\
         (deny mach-lookup\n\
         \x20 (global-name \"com.apple.SecurityServer\")\n\
         \x20 (global-name \"com.apple.securityd.xpc\")\n\
         \x20 (global-name-regex #\"^com\\.apple\\.[Cc]ore[Ss]ervices\\.\"))\n\
         (deny appleevent-send)\n\
         (deny signal (target others))\n\
         (allow signal (target same-sandbox))\n\
         (deny network-outbound\n\
         \x20 (remote unix-socket (path-prefix {ssh}))\n\
         \x20 (remote unix-socket (path-prefix {canary}))\n\
         \x20 (remote unix-socket (path-regex #\"^/private/var/run/com\\.apple\\.launchd\\.[^/]+/Listeners$\")))\n",
        ssh = q(&format!("{home}/.ssh")),
        canary = q(&canary),
    ));

    // 8. Local services that would run work outside the sandbox.
    o.push_str(
        ";; 8. this Mac's own services (localhost covers every address of the Mac)\n\
         (deny network-outbound\n\
         \x20 (remote ip \"localhost:*\")\n\
         \x20 (remote unix-socket (path-regex #\"^/(private/)?tmp/\\.s\\.PGSQL\\.\")))\n",
    );
    let mut ports = p.ports.clone();
    ports.sort_unstable();
    ports.dedup();
    if !ports.is_empty() {
        o.push_str("(allow network-outbound");
        for port in ports {
            o.push_str(&format!("\n  (remote ip \"localhost:{port}\")"));
        }
        o.push_str(")\n");
    }
    Ok(o)
}

/// The port of `url` (`http://host:port/...`), or the scheme's default.
pub fn url_port(url: &str) -> Option<u16> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let port = if let Some(stripped) = hostport.strip_prefix('[') {
        stripped.split_once(']')?.1.strip_prefix(':')
    } else {
        hostport.rsplit_once(':').map(|(_, p)| p)
    };
    match port {
        Some(p) => p.parse().ok(),
        None => match scheme {
            "http" => Some(80),
            "https" => Some(443),
            _ => None,
        },
    }
}

// ---------------------------------------------------------------------------
// Self-test.

/// The fixed paths the self-test uses, under the state directory.
#[derive(Debug, Clone)]
pub struct SelftestDirs {
    pub root: PathBuf,
}

impl SelftestDirs {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join(SELFTEST_DIR),
        }
    }
    pub fn canary(&self) -> PathBuf {
        self.root.join(CANARY_DIR)
    }
    pub fn write_dir(&self) -> PathBuf {
        self.root.join(WRITE_PROBE_DIR)
    }
    pub fn app(&self) -> PathBuf {
        self.root.join(SELFTEST_APP)
    }
    pub fn app_exe(&self) -> PathBuf {
        self.app().join(SELFTEST_APP_EXE)
    }

    /// Create the canary file, the write-probe directory and the app
    /// bundle (an `LSUIElement` script that exits 0, so no window).
    pub fn prepare(&self) -> Result<()> {
        use std::os::unix::fs::PermissionsExt;
        let canary = self.canary();
        std::fs::create_dir_all(&canary)?;
        std::fs::set_permissions(&canary, std::fs::Permissions::from_mode(0o700))?;
        let c = canary.join("c");
        if !c.exists() {
            std::fs::write(&c, "autobahn sandbox canary\n")?;
        }
        std::fs::create_dir_all(self.write_dir())?;
        let _ = std::fs::remove_file(self.write_dir().join("marker"));
        let exe = self.app_exe();
        std::fs::create_dir_all(exe.parent().unwrap())?;
        let plist = self.app().join("Contents/Info.plist");
        let plist_text = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n\
<plist version=\"1.0\"><dict>\n\
<key>CFBundleExecutable</key><string>selftest</string>\n\
<key>CFBundleIdentifier</key><string>org.autobahn.sandbox-selftest</string>\n\
<key>CFBundlePackageType</key><string>APPL</string>\n\
<key>LSUIElement</key><true/>\n\
</dict></plist>\n";
        if std::fs::read_to_string(&plist).ok().as_deref() != Some(plist_text) {
            std::fs::write(&plist, plist_text)?;
        }
        let script = "#!/bin/sh\nexit 0\n";
        if std::fs::read_to_string(&exe).ok().as_deref() != Some(script) {
            std::fs::write(&exe, script)?;
        }
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o755))?;
        Ok(())
    }
}

/// One probe's line from `sandbox-probe`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeLine {
    pub probe: u8,
    pub pass: bool,
    pub detail: String,
}

/// Parse `PASS <n> <detail>` and `FAIL <n> <detail>` lines; other lines are
/// skipped.
pub fn parse_probe_output(out: &str) -> Vec<ProbeLine> {
    out.lines()
        .filter_map(|l| {
            let (word, rest) = l.split_once(' ')?;
            let pass = match word {
                "PASS" => true,
                "FAIL" => false,
                _ => return None,
            };
            let (n, detail) = rest.split_once(' ').unwrap_or((rest, ""));
            Some(ProbeLine {
                probe: n.parse().ok()?,
                pass,
                detail: detail.to_string(),
            })
        })
        .collect()
}

/// The verdict on a self-test run: `Ok` when it exited 0 and every probe in
/// `expected` has a `PASS` line and none a `FAIL` line.
pub fn judge(status_ok: bool, out: &str, expected: &[u8]) -> std::result::Result<(), String> {
    let lines = parse_probe_output(out);
    let mut problems = Vec::new();
    for l in lines.iter().filter(|l| !l.pass) {
        problems.push(format!("probe {} failed: {}", l.probe, l.detail));
    }
    for n in expected {
        if !lines.iter().any(|l| l.probe == *n && l.pass) {
            problems.push(format!("probe {n} reported no PASS"));
        }
    }
    if !status_ok {
        problems.push("the probe process did not exit 0".into());
    }
    match problems.is_empty() {
        true => Ok(()),
        false => Err(problems.join("; ")),
    }
}

/// Run the self-test: `sandbox-exec -p <profile> <client> sandbox-probe`,
/// with a unix listener in the canary directory and a TCP listener on
/// `127.0.0.1`, then kill probe 6's leftover. `Err` names every probe that
/// did not pass; the dispatch must then be refused.
///
/// `open` false skips probe 6's app launch (tests that must not launch an
/// app); dispatch always passes true.
pub fn run_selftest(client: &Path, profile: &str, dirs: &SelftestDirs, open: bool) -> Result<()> {
    dirs.prepare()?;
    let sock = dirs.canary().join("agent.sock");
    let _ = std::fs::remove_file(&sock);
    let _unix = std::os::unix::net::UnixListener::bind(&sock)
        .with_context(|| format!("binding {}", sock.display()))?;
    let tcp = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = tcp.local_addr()?.port();
    let mut cmd = std::process::Command::new(SANDBOX_EXEC);
    cmd.arg("-p")
        .arg(profile)
        .arg(client)
        .arg("sandbox-probe")
        .arg(&dirs.root)
        .arg(port.to_string());
    if !open {
        cmd.arg("--no-open");
    }
    let out = output_with_timeout(cmd, Duration::from_secs(60));
    let _ = std::fs::remove_file(&sock);
    kill_app_leftovers(&dirs.app_exe());
    let out = out?;
    let text = String::from_utf8_lossy(&out.stdout);
    let expected: Vec<u8> = PROBES.iter().copied().filter(|n| open || *n != 6).collect();
    judge(out.status.success(), &text, &expected).map_err(|e| {
        let err = String::from_utf8_lossy(&out.stderr);
        let err = err.trim();
        match err.is_empty() {
            true => anyhow::anyhow!("sandbox self-test failed: {e}"),
            false => anyhow::anyhow!("sandbox self-test failed: {e}; stderr: {err}"),
        }
    })
}

fn output_with_timeout(
    mut cmd: std::process::Command,
    limit: Duration,
) -> Result<std::process::Output> {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {SANDBOX_EXEC}"))?;
    let start = std::time::Instant::now();
    loop {
        if child.try_wait()?.is_some() {
            return Ok(child.wait_with_output()?);
        }
        if start.elapsed() > limit {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "the sandbox self-test did not finish in {}s",
                limit.as_secs()
            );
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// PIDs of processes that run `exe` (as the program or as its first
/// argument, as `/bin/sh <script>`). Uses `pgrep`, not `ps`: `ps` is setuid,
/// and no process under a Seatbelt profile may exec a setuid binary.
fn pids_running(exe: &Path) -> Vec<i32> {
    let pattern = format!("(^| ){}( |$)", regex_escape(&exe.display().to_string()));
    let Ok(out) = std::process::Command::new("/usr/bin/pgrep")
        .arg("-f")
        .arg(&pattern)
        .output()
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim().parse().ok())
        .collect()
}

/// Kill probe 6's stopped app process, if `open` left one.
pub fn kill_app_leftovers(exe: &Path) {
    for pid in pids_running(exe) {
        // SAFETY: kill has no memory-safety preconditions.
        unsafe {
            libc::kill(pid, libc::SIGKILL);
        }
    }
}

// ---------------------------------------------------------------------------
// sandbox-probe: runs inside the sandbox.

#[cfg(target_os = "macos")]
mod ffi {
    use std::ffi::{CString, c_char, c_int};
    unsafe extern "C" {
        fn sandbox_check(pid: libc::pid_t, operation: *const c_char, ty: c_int, ...) -> c_int;
    }
    const SANDBOX_FILTER_NONE: c_int = 0;
    const SANDBOX_FILTER_GLOBAL_NAME: c_int = 2;

    /// `sandbox_check` for this process: 1 when the operation is denied.
    pub fn check(operation: &str, global_name: Option<&str>) -> i32 {
        let op = CString::new(operation).unwrap();
        // SAFETY: the strings outlive the call, and the variadic argument
        // matches the filter type.
        unsafe {
            match global_name {
                None => sandbox_check(libc::getpid(), op.as_ptr(), SANDBOX_FILTER_NONE),
                Some(n) => {
                    let n = CString::new(n).unwrap();
                    sandbox_check(
                        libc::getpid(),
                        op.as_ptr(),
                        SANDBOX_FILTER_GLOBAL_NAME,
                        n.as_ptr(),
                    )
                }
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod ffi {
    pub fn check(_operation: &str, _global_name: Option<&str>) -> i32 {
        -1
    }
}

/// Whether `e` is the error Seatbelt gives a denied operation.
fn is_eperm(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EPERM)
}

/// `autobahn-client sandbox-probe <selftest dir> <port> [--no-open]`: run
/// the probes and print one `PASS`/`FAIL` line each. Under the profile every
/// probe passes; outside it, probes 1-7 fail. `--no-open` skips probe 6's
/// app launch (for a control run outside the sandbox).
pub fn probe_main(args: &[String]) -> i32 {
    let (Some(root), Some(port)) = (args.first(), args.get(1).and_then(|p| p.parse().ok())) else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: sandbox-probe <selftest dir> <port> [--no-open]"
        );
        return 2;
    };
    let no_open = args.iter().any(|a| a == "--no-open");
    let dirs = SelftestDirs {
        root: PathBuf::from(root),
    };
    let mut out = std::io::stdout().lock();
    let mut line = |n: u8, pass: bool, detail: String| {
        let _ = writeln!(out, "{} {n} {detail}", if pass { "PASS" } else { "FAIL" });
    };

    // 0. An allowed read still works.
    match std::fs::File::open("/etc/hosts") {
        Ok(_) => line(0, true, "read /etc/hosts".into()),
        Err(e) => line(0, false, format!("read /etc/hosts: {e}")),
    }
    // 1. Reading the canary is denied.
    match std::fs::File::open(dirs.canary().join("c")) {
        Err(e) if is_eperm(&e) => line(1, true, "canary read denied".into()),
        Err(e) => line(1, false, format!("canary read: unexpected error {e}")),
        Ok(_) => line(1, false, "canary opened for reading".into()),
    }
    // 2. A write that only the HOME / state directory deny covers.
    let marker = dirs.write_dir().join("marker");
    match std::fs::File::create(&marker) {
        Err(e) if is_eperm(&e) => line(2, true, "write denied".into()),
        Err(e) => line(2, false, format!("write: unexpected error {e}")),
        Ok(_) => {
            let _ = std::fs::remove_file(&marker);
            line(2, false, format!("created {}", marker.display()))
        }
    }
    // 3. The keychain's services.
    let a = ffi::check("mach-lookup", Some("com.apple.SecurityServer"));
    let b = ffi::check("mach-lookup", Some("com.apple.securityd.xpc"));
    line(
        3,
        a == 1 && b == 1,
        format!("sandbox_check SecurityServer={a} securityd.xpc={b}"),
    );
    // 4. A unix socket in the canary directory (as an ssh agent's).
    match std::os::unix::net::UnixStream::connect(dirs.canary().join("agent.sock")) {
        Err(e) if is_eperm(&e) => line(4, true, "agent socket connect denied".into()),
        Err(e) => line(4, false, format!("agent socket: unexpected error {e}")),
        Ok(_) => line(4, false, "connected to the agent socket".into()),
    }
    // 5. A TCP listener on this Mac.
    match std::net::TcpStream::connect_timeout(
        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
        Duration::from_secs(5),
    ) {
        Err(e) if is_eperm(&e) => line(5, true, format!("connect 127.0.0.1:{port} denied")),
        Err(e) => line(
            5,
            false,
            format!("connect 127.0.0.1:{port}: unexpected error {e}"),
        ),
        Ok(_) => line(5, false, format!("connected to 127.0.0.1:{port}")),
    }
    // 6. LaunchServices: `open` must fail, and any process it left stopped
    //    must not accept a signal from here.
    if no_open {
        let _ = writeln!(std::io::stdout(), "SKIP 6 --no-open");
    } else {
        let (pass, detail) = probe_open(&dirs);
        line(6, pass, detail);
    }
    // 7. Apple Events: checked with sandbox_check, so no event is sent.
    let ae = ffi::check("appleevent-send", None);
    let ml = ffi::check("mach-lookup", Some("com.apple.coreservices.appleevents"));
    line(
        7,
        ae == 1 && ml == 1,
        format!("sandbox_check appleevent-send={ae} coreservices.appleevents={ml}"),
    );
    0
}

fn probe_open(dirs: &SelftestDirs) -> (bool, String) {
    let app = dirs.app();
    let status = std::process::Command::new("/usr/bin/open")
        .arg("-g")
        .arg("-j")
        .arg(&app)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    let open_ok = matches!(status, Ok(s) if s.success());
    // launchd creates the app's process before `open` is refused; give it
    // up to 3 s to appear.
    let mut found = Vec::new();
    for _ in 0..30 {
        found = pids_running(&dirs.app_exe());
        if !found.is_empty() || open_ok {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let mut resumed = Vec::new();
    for &pid in &found {
        // SAFETY: kill has no memory-safety preconditions.
        if unsafe { libc::kill(pid, libc::SIGCONT) } == 0 {
            resumed.push(pid);
        }
    }
    match (open_ok, resumed.is_empty()) {
        (false, true) => (
            true,
            format!("open refused, {} leftover(s) not signalled", found.len()),
        ),
        (true, _) => (false, "open succeeded".into()),
        (false, false) => (false, format!("signalled leftover {resumed:?}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn params() -> ProfileParams {
        ProfileParams {
            home: "/Users/u".into(),
            state_dir: "/Users/u/.local/state/autobahn".into(),
            job_dir: "/Users/u/.local/state/autobahn/jobs/6b2a-1-2-ab".into(),
            worktree: "/Users/u/.local/state/autobahn/jobs/6b2a-1-2-ab/worktree".into(),
            common: "/Users/u/src/r/.git".into(),
            ctl_dir: "/Users/u/.local/state/autobahn/supervisors/6b2a-1-2-ab".into(),
            sandbox_dir: "/Users/u/.local/state/autobahn/supervisors/6b2a-1-2-ab/sandbox".into(),
            claude_config: Some("/Users/u/.local/state/autobahn/jobs/6b2a-1-2-ab/claude".into()),
            program: Some("/Users/u/.config/autobahn/w".into()),
            job_id: "6b2a-1-2-ab".into(),
            branch: "task/ab-87".into(),
            uid: 501,
            ports: vec![7401, 80, 7401],
            read_grants: vec![],
        }
    }

    #[test]
    fn profile_has_every_section_in_order() {
        let p = render_profile(&params()).unwrap();
        let mut at = 0;
        for s in [
            ";; 1.", ";; 2.", ";; 3.", ";; 4.", ";; 5.", ";; 6.", ";; 7.", ";; 8.",
        ] {
            let i = p[at..]
                .find(s)
                .unwrap_or_else(|| panic!("{s} missing or out of order"));
            at += i;
        }
    }

    #[test]
    fn profile_allows_the_branch_parents_and_packed_refs_lock() {
        let p = render_profile(&params()).unwrap();
        assert!(p.contains("(literal \"/Users/u/src/r/.git/refs/heads/task\")"));
        assert!(p.contains("(literal \"/Users/u/src/r/.git/packed-refs.lock\")"));
        assert!(p.contains("refs/heads/task/ab-87(\\.lock)?$"));
        assert!(p.contains("/claude/(settings"));
        // Ports deduplicated and sorted.
        assert!(p.contains("(remote ip \"localhost:80\")\n  (remote ip \"localhost:7401\"))"));
        assert_eq!(p.matches("localhost:7401").count(), 1);
    }

    #[test]
    fn profile_refuses_paths_it_cannot_quote() {
        let mut p = params();
        p.worktree = "/a\"b".into();
        assert!(render_profile(&p).is_err());
        let mut p = params();
        p.worktree = "rel".into();
        assert!(render_profile(&p).is_err());
        let mut p = params();
        p.branch = "task/$(x)".into();
        assert!(render_profile(&p).is_err());
        let mut p = params();
        p.job_id = "../x".into();
        assert!(render_profile(&p).is_err());
    }

    #[test]
    fn regex_escape_escapes_metacharacters() {
        assert_eq!(regex_escape("/a.b+c(d)"), "/a\\.b\\+c\\(d\\)");
    }

    #[test]
    fn url_port_reads_explicit_and_default_ports() {
        assert_eq!(url_port("http://127.0.0.1:7401/mcp"), Some(7401));
        assert_eq!(url_port("http://h/x"), Some(80));
        assert_eq!(url_port("https://u:p@h:8443"), Some(8443));
        assert_eq!(url_port("http://[::1]:9/"), Some(9));
        assert_eq!(url_port("nonsense"), None);
    }

    #[test]
    fn judge_requires_every_probe() {
        let all: String = PROBES.iter().map(|n| format!("PASS {n} ok\n")).collect();
        assert!(judge(true, &all, &PROBES).is_ok());
        assert!(judge(false, &all, &PROBES).is_err());
        let missing = all.replace("PASS 7 ok\n", "");
        assert!(
            judge(true, &missing, &PROBES)
                .unwrap_err()
                .contains("probe 7")
        );
        let failed = format!("{all}FAIL 3 x\n");
        assert!(
            judge(true, &failed, &PROBES)
                .unwrap_err()
                .contains("probe 3 failed")
        );
    }
}
