//! Worker isolation on macOS (AB-87): the Seatbelt profile a dispatched
//! worker runs under, and the self-test that must pass before it starts.
//!
//! The design is the AB project doc `design/ab-87-worker-credential-isolation`
//! (version 6) and `docs/design.md`, "Worker isolation". In short: the worker
//! runs as the same user under `sandbox-exec`, in a clone of its own
//! (`git clone --shared`, decision 7), with a profile that
//!
//! - denies reads and writes of credential, token and browser profile files;
//! - denies every write under `$HOME`, `/opt/homebrew`, the state directory
//!   and `/private/tmp/claude-<uid>`, then allows back the job directory,
//!   the job's scratch directories and the extend request file;
//! - re-denies, inside those, the files that code outside the sandbox reads
//!   or runs (the clone's git config, hooks and alternates, the supervisor's
//!   hooks, the sandbox directory, the agent's settings) and each of their
//!   ancestors there, so none can be renamed away and replaced;
//! - denies the keychain, LaunchServices, Apple Events and signals to
//!   processes outside the sandbox;
//! - denies every unix socket but the job directory's, the refusal socket
//!   and the system's DNS and syslog sockets (decision 8), and TCP connects
//!   to the Mac's own addresses except named ports.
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
/// Where probe 4's (on Linux, probe 3's) unix socket listens: a short
/// fixed path, because a unix socket path must fit in 104 bytes (108 on
/// Linux) and a state directory can be long. The profile denies connecting
/// to any socket under it; the Linux ruleset allows no socket outside the
/// job directory.
pub fn socket_canary_dir(uid: u32) -> PathBuf {
    match cfg!(target_os = "macos") {
        true => PathBuf::from(format!("/private/tmp/autobahn-canary-{uid}")),
        false => PathBuf::from(format!("/tmp/autobahn-canary-{uid}")),
    }
}
/// The directory in [`SELFTEST_DIR`] that Linux probe 8 renames: writable
/// only beneath, as each of a job's write trees is.
pub const LAYOUT_DIR: &str = "layout";
/// The app bundle probe 6 tries to launch.
pub const SELFTEST_APP: &str = "SelfTest.app";
/// The executable inside [`SELFTEST_APP`].
const SELFTEST_APP_EXE: &str = "Contents/MacOS/selftest";

/// The probes the self-test runs, by number, as in the design's 3d.
pub const PROBES: [u8; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
/// The probes the Linux self-test runs (AB doc
/// `design/worker-isolation-linux`, section 5).
pub const LINUX_PROBES: [u8; 9] = [0, 1, 2, 3, 4, 5, 6, 7, 8];

/// Everything the profile is written for. Every path must be absolute and
/// already canonical (`/private/tmp`, not `/tmp`): Seatbelt matches the
/// resolved path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileParams {
    pub home: PathBuf,
    /// The client's state directory (`jobs/`, `supervisors/`).
    pub state_dir: PathBuf,
    /// The job directory, which holds the worktree, the per-job
    /// `CARGO_HOME`, the job's `TMPDIR` and the agent's config directory.
    pub job_dir: PathBuf,
    /// The job's own clone (decision 7), whose `.git` is a directory in it.
    pub worktree: PathBuf,
    /// The shared repository's common git directory. It and the checkout
    /// around it are write-denied wherever they are, with each of their
    /// ancestors, so a repository outside `$HOME` is covered too.
    pub shared_git: PathBuf,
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
    pub uid: u32,
    /// Ports on this Mac the worker may connect to (the server and the
    /// gateway, and any granted).
    pub ports: Vec<u16>,
    /// Paths granted for reading in spite of the credential denies.
    pub read_grants: Vec<PathBuf>,
    /// `[isolation] deny_read`: more paths denied like the credentials.
    pub deny: Vec<PathBuf>,
}

/// Paths under `$HOME` that hold credentials, tokens, or a browser's
/// cookies and saved logins: no read, no write. Not exhaustive; a tool
/// that keeps a token elsewhere needs `[isolation] deny_read`.
pub(crate) const HOME_SECRET_DIRS: &[&str] = &[
    ".config/gcloud",
    ".aws",
    ".config/gh",
    ".ssh",
    ".gnupg",
    ".config/autobahn",
    ".config/claude-guard",
    "Library/Keychains",
    "Library/Cookies",
    "Library/Safari",
    "Library/Containers/com.apple.Safari",
    "Library/Application Support/Firefox",
    "Library/Application Support/Google/Chrome",
    "Library/Application Support/Chromium",
    "Library/Application Support/BraveSoftware",
    "Library/Application Support/Microsoft Edge",
    "Library/Application Support/Arc",
];

/// Files under `$HOME` that hold credentials or tokens.
pub(crate) const HOME_SECRET_FILES: &[&str] = &[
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

/// Unix sockets a sandboxed worker may connect to, besides its job
/// directory and the refusal socket (decision 8). Every other socket on
/// the Mac (tmux servers, ssh and gpg agents, editor and browser bridges,
/// other sessions' sockets) is denied.
///
/// - mDNSResponder: name lookups. Measured: with every unix socket denied,
///   `getaddrinfo("github.com")` fails and `curl https://github.com`
///   cannot resolve; with this one allowed, both work.
/// - syslog: `syslog(3)` from programs that use it. In the owner's list;
///   `logger` worked without it, so it is not known to be needed.
///
/// Seatbelt matches the resolved path, so `/var/run/...` would not match.
const ALLOWED_UNIX_SOCKETS: &[&str] =
    &["/private/var/run/mDNSResponder", "/private/var/run/syslog"];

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

/// A job id may be put in a regex and a path only when it has no
/// characters that need care; dispatch makes it from parts it controls, so
/// anything else is refused.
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

/// The files in the job's own `.git` that git outside the sandbox reads
/// and that could make it run a program, or move it to another git
/// directory: re-denied inside the job directory. Directories here are
/// denied with everything under them.
pub const GIT_DIR_DENIED_FILES: [&str; 6] = [
    "config",
    "config.lock",
    "config.worktree",
    "commondir",
    "gitdir",
    "objects/info/alternates",
];
/// Directories in the job's `.git` denied with everything under them.
pub const GIT_DIR_DENIED_DIRS: [&str; 1] = ["hooks"];
/// Directories in the job's `.git` that are ancestors of a denied file:
/// denied as literals, so they cannot be renamed away and replaced.
pub const GIT_DIR_DENIED_ANCESTORS: [&str; 2] = ["objects", "objects/info"];

/// The Seatbelt profile for one job. The comments in the output name the
/// design's sections.
pub fn render_profile(p: &ProfileParams) -> Result<String> {
    let home = check_path("HOME", &p.home)?;
    let state = check_path("state directory", &p.state_dir)?;
    let job = check_path("job directory", &p.job_dir)?;
    let worktree = check_path("worktree", &p.worktree)?;
    let ctl = check_path("supervisor directory", &p.ctl_dir)?;
    let sandbox = check_path("sandbox directory", &p.sandbox_dir)?;
    let shared_git = check_path("shared git directory", &p.shared_git)?;
    // The checkout around a `.git` directory, or the git directory itself
    // for a bare repository.
    let shared = match shared_git.strip_suffix("/.git") {
        Some(top) if !top.is_empty() => top.to_string(),
        _ => shared_git.clone(),
    };
    let selftest = format!("{state}/{SELFTEST_DIR}");
    let canary = format!("{selftest}/{CANARY_DIR}");
    check_name("job id", &p.job_id)?;
    let homere = regex_escape(&home);
    let ctlre = regex_escape(&ctl);
    let jobidre = regex_escape(&p.job_id);
    let uid = p.uid;
    let q = |s: &str| format!("\"{s}\"");
    let git_dir = format!("{worktree}/.git");

    let mut o = String::new();
    o.push_str("(version 1)\n(allow default)\n");

    // 1. Credentials: no read, no write.
    o.push_str(";; 1. credentials, tokens and browser profiles: no read, no write\n(deny file-read* file-write*\n");
    for d in HOME_SECRET_DIRS {
        o.push_str(&format!("  (subpath {})\n", q(&format!("{home}/{d}"))));
    }
    for f in HOME_SECRET_FILES {
        o.push_str(&format!("  (literal {})\n", q(&format!("{home}/{f}"))));
    }
    for d in &p.deny {
        o.push_str(&format!(
            "  (subpath {})\n",
            q(&check_path("denied path", d)?)
        ));
    }
    o.push_str(&format!(
        "  (regex #\"^{homere}/[^/]+\\.(key|p12|pem)$\")\n\
         \x20 (regex #\"^{homere}/\\.config/.*(token|secret|credential)[^/]*$\")\n\
         \x20 (regex #\"^{homere}/\\.claude[^/]*/(autobahn-worker-token|\\.credentials[^/]*|\\.claude\\.json[^/]*)$\")\n\
         \x20 (regex #\"^{homere}/\\.claude[^/]*/backups(/|$)\")\n\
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

    // 2. No writes under HOME, Homebrew, the state directory, or Claude
    //    Code's scratch root (the directory itself included, so it cannot
    //    be renamed away).
    o.push_str(&format!(
        ";; 2. no writes under HOME, Homebrew, the state directory, or Claude Code's\n\
         ;;    scratch root of every session\n\
         (deny file-write*\n\
         \x20 (subpath {})\n\
         \x20 (subpath \"/opt/homebrew\")\n\
         \x20 (subpath {})\n\
         \x20 (regex #\"^/private/tmp/claude-{uid}(/|$)\"))\n",
        q(&home),
        q(&state)
    ));
    // 2a. The shared repository, and each of its ancestors as a literal so
    //     none can be renamed away and replaced.
    o.push_str(&format!(
        ";; 2a. no writes to the shared repository (its git directory and checkout),\n\
         ;;     or renames of its ancestors\n\
         (deny file-write*\n\
         \x20 (subpath {})\n\
         \x20 (subpath {})",
        q(&shared),
        q(&shared_git)
    ));
    let mut anc = Path::new(&shared).parent();
    while let Some(a) = anc {
        o.push_str(&format!("\n  (literal {})", q(&a.display().to_string())));
        anc = a.parent();
    }
    o.push_str(")\n");

    // 3. ... except what a worker needs.
    o.push_str(&format!(
        ";; 3. except what the worker needs: its job directory (its own clone, TMPDIR,\n\
         ;;    CARGO_HOME), scratch directories named with the job id, and the extend\n\
         ;;    request files (in extend/, and where clients before AB-2518 wrote them)\n\
         (allow file-write*\n\
         \x20 (subpath {})\n\
         \x20 (regex #\"^/private/tmp/claude-{uid}/[^/]*{jobidre}\")\n\
         \x20 (regex #\"^{ctlre}/extend/[^/]+$\")\n\
         \x20 (regex #\"^{ctlre}/\\.?extend\\.[^/]*$\"))\n",
        q(&job),
    ));

    // 4. Re-deny inside 3: what code outside the sandbox reads or runs, and
    //    every ancestor of it inside 3, so none can be renamed away and
    //    replaced.
    o.push_str(&format!(
        ";; 4. re-deny inside 3: what code outside the sandbox reads or runs (the\n\
         ;;    job's git config and hooks, the supervisor's hooks, the sandbox\n\
         ;;    directory, the agent's settings), and each ancestor of those in 3\n\
         (deny file-write*\n\
         \x20 (literal {job})\n\
         \x20 (literal {worktree})\n\
         \x20 (literal {git_dir_q})\n\
         \x20 (subpath {hooks})\n\
         \x20 (literal {hooks_cfg})\n\
         \x20 (subpath {sandbox})",
        job = q(&job),
        worktree = q(&worktree),
        git_dir_q = q(&git_dir),
        hooks = q(&format!("{job}/{}", crate::shared_state::HOOKS_DIR)),
        hooks_cfg = q(&format!("{job}/hooks.gitconfig")),
        sandbox = q(&sandbox),
    ));
    for f in GIT_DIR_DENIED_FILES.iter().chain(&GIT_DIR_DENIED_ANCESTORS) {
        o.push_str(&format!("\n  (literal {})", q(&format!("{git_dir}/{f}"))));
    }
    for d in GIT_DIR_DENIED_DIRS {
        o.push_str(&format!("\n  (subpath {})", q(&format!("{git_dir}/{d}"))));
    }
    if let Some(cc) = &p.claude_config {
        let cc = check_path("Claude config directory", cc)?;
        let ccre = regex_escape(&cc);
        o.push_str(&format!(
            "\n  (literal {})\n  (regex #\"^{ccre}/(settings[^/]*\\.json|CLAUDE\\.md|hooks|plugins|skills|agents|commands)(/|$)\")",
            q(&cc)
        ));
    }
    o.push_str(")\n");

    // 5. Keychain, LaunchServices, Apple Events, signals.
    o.push_str(
        ";; 5. keychain, LaunchServices, Apple Events, signals\n\
         (deny mach-lookup\n\
         \x20 (global-name \"com.apple.SecurityServer\")\n\
         \x20 (global-name \"com.apple.securityd.xpc\")\n\
         \x20 (global-name-regex #\"^com\\.apple\\.[Cc]ore[Ss]ervices\\.\"))\n\
         (deny appleevent-send)\n\
         (deny signal (target others))\n\
         (allow signal (target same-sandbox))\n",
    );

    // 6. Unix sockets: none, then the job's own and a short list back
    //    (decision 8).
    o.push_str(&format!(
        ";; 6. unix sockets: none, except the job directory's (sccache), the refusal\n\
         ;;    socket, and the system's DNS and syslog sockets\n\
         (deny network-outbound (remote unix-socket))\n\
         (allow network-outbound\n\
         \x20 (remote unix-socket (path-prefix {job_prefix}))\n\
         \x20 (remote unix-socket (path-literal {refusal}))",
        job_prefix = q(&format!("{job}/")),
        refusal = q(&format!("{sandbox}/{REFUSAL_SOCKET}")),
    ));
    for s in ALLOWED_UNIX_SOCKETS {
        o.push_str(&format!("\n  (remote unix-socket (path-literal {}))", q(s)));
    }
    o.push_str(")\n");

    // 7. Local services that would run work outside the sandbox.
    o.push_str(
        ";; 7. this Mac's own TCP services (localhost covers every address of the Mac)\n\
         (deny network-outbound (remote ip \"localhost:*\"))\n",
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

/// The port of `url` (`http://host:port/...`, or the scheme's default),
/// when its host is this Mac (`localhost`, a loopback address, or one of
/// `local_hosts`): the only case where the profile's localhost deny would
/// stop the worker reaching it. `None` for a remote host, so a remote
/// `https://` server does not open `localhost:443`.
pub fn local_url_port(url: &str, local_hosts: &[String]) -> Option<u16> {
    let host = url_host(url)?;
    let local = host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|a| {
            a.is_loopback() || a.is_unspecified() || this_hosts_addrs().contains(&a)
        })
        || local_hosts.iter().any(|h| h.eq_ignore_ascii_case(&host));
    local.then(|| url_port(url)).flatten()
}

/// The host of `url`, without brackets for an IPv6 address.
fn url_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = match hostport.strip_prefix('[') {
        Some(stripped) => stripped.split_once(']')?.0,
        None => hostport.rsplit_once(':').map_or(hostport, |(h, _)| h),
    };
    (!host.is_empty()).then(|| host.to_string())
}

/// The addresses of this Mac's interfaces, which Seatbelt's `localhost`
/// covers too.
fn this_hosts_addrs() -> Vec<std::net::IpAddr> {
    let mut out = Vec::new();
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: getifaddrs allocates the list, freed below; each entry's
    // address is read only for the family it names.
    unsafe {
        if libc::getifaddrs(&mut ifap) != 0 {
            return out;
        }
        let mut cur = ifap;
        while !cur.is_null() {
            let a = (*cur).ifa_addr;
            if !a.is_null() {
                match (*a).sa_family as i32 {
                    libc::AF_INET => {
                        let sin = &*(a as *const libc::sockaddr_in);
                        out.push(std::net::IpAddr::from(
                            u32::from_be(sin.sin_addr.s_addr).to_be_bytes(),
                        ));
                    }
                    libc::AF_INET6 => {
                        let sin6 = &*(a as *const libc::sockaddr_in6);
                        out.push(std::net::IpAddr::from(sin6.sin6_addr.s6_addr));
                    }
                    _ => {}
                }
            }
            cur = (*cur).ifa_next;
        }
        libc::freeifaddrs(ifap);
    }
    out
}

/// This Mac's own names: its host name, with and without `.local`.
pub fn this_hosts_names() -> Vec<String> {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is 256 bytes and gethostname writes at most that.
    let ok = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0;
    let mut out = Vec::new();
    if ok {
        let n = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        let name = String::from_utf8_lossy(&buf[..n]).into_owned();
        if !name.is_empty() {
            let short = name.trim_end_matches(".local").to_string();
            out.push(format!("{short}.local"));
            out.push(short);
            out.push(name);
        }
    }
    out.sort();
    out.dedup();
    out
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
// A job's sandbox: what dispatch prepares, and what the job's end removes.

/// The sandbox directory in the job's supervisor directory.
pub const SANDBOX_DIR: &str = "sandbox";
/// The profile file in [`SANDBOX_DIR`], which the worker runs under.
pub const PROFILE_FILE: &str = "worker.sb";
/// The Linux ruleset in [`SANDBOX_DIR`], which `sandbox-run --spec` reads
/// for the worker and the supervisor's git (AB-2518).
pub const RULESET_FILE: &str = "ruleset.json";
/// The Linux self-test's ruleset in [`SANDBOX_DIR`].
pub const SELFTEST_RULESET_FILE: &str = "selftest.json";
/// The worker's own client.toml in [`SANDBOX_DIR`], which the worker's
/// client reads through `AUTOBAHN_CONFIG`: [`crate::config::Config::worker_view`]
/// of the dispatching config, without tokens (AB-2361).
pub const WORKER_CONFIG_FILE: &str = "client.toml";
/// The refusal shims' directory in [`SANDBOX_DIR`], first on the worker's
/// PATH.
pub const SHIM_DIR: &str = "bin";
/// The socket the shims report to, in [`SANDBOX_DIR`]. Short, because a
/// unix socket path must fit in 104 bytes.
pub const REFUSAL_SOCKET: &str = "r.sock";
/// The log of refused commands, in the supervisor directory: the
/// supervisor appends what the shims report, and the job's warnings name
/// it.
pub const REFUSAL_LOG: &str = "refused.log";
/// The commands the shims refuse.
pub const REFUSED_COMMANDS: [&str; 3] = ["gcloud", "aws", "gh"];
/// Set in a sandboxed worker's environment to the profile's path.
pub const SANDBOX_ENV: &str = "AUTOBAHN_SANDBOX";
/// The per-job Claude Code config directory, in the job directory.
pub const CLAUDE_DIR: &str = "claude";
/// What a per-job Claude Code config directory links from the dispatching
/// profile. The profile re-denies writes to each.
pub const CLAUDE_LINKS: [&str; 8] = [
    "settings.json",
    "settings.local.json",
    "CLAUDE.md",
    "plugins",
    "skills",
    "agents",
    "commands",
    "hooks",
];

/// What is added to a sandboxed worker's prompt on this platform.
pub fn prompt_note() -> &'static str {
    match cfg!(target_os = "linux") {
        true => LINUX_PROMPT_NOTE,
        false => PROMPT_NOTE,
    }
}

/// Added to a sandboxed Linux worker's prompt (AB-2518).
pub const LINUX_PROMPT_NOTE: &str = "\n\nThis worker runs in a Linux sandbox (Landlock, AB-2518). It \
     cannot read credential files (gcloud, aws and gh configuration, ssh keys, gpg, token files, \
     browser profiles), and listing the home directory and some directories in it fails. It can \
     write only beneath this job's own directories: its worktree, `TMPDIR` (in the job \
     directory), `CARGO_HOME`, `CARGO_TARGET_DIR` and the agent's config directory; nothing \
     under `/tmp`, the home directory or the client's state directory. It cannot connect to unix \
     sockets outside the job directory, which rules out ssh and gpg agents, tmux, the session \
     bus and other local servers. TCP connects are allowed only to the ports the sandbox names \
     (80 and 443 unless configured otherwise, the autobahn server's and the inference \
     gateway's), on any host. `gcloud`, `aws` and `gh` are refused, and each refusal is \
     reported to the process that started you; do not work around a refusal. `CARGO_HOME` is \
     this job's own, so the first build downloads its crates.\n\n\
     Git: this worktree is a repository of its own, which borrows the shared repository's \
     objects read-only. Branches, tags, stashes and extra worktrees you make stay in it and are \
     removed with the job; only your task branch is pushed, by the process that started you, \
     which takes your commits out as a bundle and pushes them from a repository of its own, so \
     nothing you set in this repository's config or hooks changes the push. You cannot push.\n\n\
     `ps` works and shows only this job's processes. setuid programs such as `sudo` gain no \
     privileges. If something the task needs is refused, name it in the handoff's Open \
     questions.\n";

/// Added to a sandboxed macOS worker's prompt: what it can and cannot reach.
pub const PROMPT_NOTE: &str = "\n\nThis worker runs in a macOS sandbox (AB-87). It cannot read \
     credential files (gcloud, aws and gh configuration, ssh keys, gpg, the keychain, token \
     files, browser profiles). It cannot write under the home directory, the client's state \
     directory, Homebrew or `/private/tmp/claude-$(id -u)` outside this job's own directory \
     (`TMPDIR` is in it). It cannot connect to unix sockets outside the job directory, which \
     rules out ssh and gpg agents, tmux and other local servers, and to TCP services on this \
     Mac other than the autobahn server and the inference gateway. `gcloud`, `aws` and `gh` \
     are refused, and each refusal is reported to the process that started you; do not work \
     around a refusal. Remote hosts, including SystemsLab, are reachable over the network. \
     `CARGO_HOME` is this job's own, so the first build downloads its crates.\n\n\
     Git: this worktree is a repository of its own, which borrows the shared repository's \
     objects read-only. Branches, tags, stashes and extra worktrees you make stay in it and are \
     removed with the job; only your task branch is pushed, by the process that started you. \
     You cannot push, and you cannot change this repository's git config or hooks, so `git \
     config`, `git remote add` and `git branch -u` fail; set anything you need with `git -c` \
     on the command.\n\n\
     `ps` and other setuid programs cannot run (use `pgrep`), and `open`, AppleScript and \
     other Apple Events are refused. If something the task needs is refused, name it in the \
     handoff's Open questions.\n";

/// What the supervisor needs of a sandboxed job, kept in `spec.json`
/// (which the worker cannot write).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxSpec {
    /// The profile text (macOS; empty on Linux). The supervisor's commit
    /// of the worker's output runs under it (`sandbox-exec -p`), not under
    /// the file.
    pub profile: String,
    /// `supervisors/<id>/sandbox`.
    pub dir: PathBuf,
    /// The job's scratch directory, `/private/tmp/claude-<uid>/<job id>`
    /// (macOS; empty on Linux, which allows no shared scratch root).
    pub scratch: PathBuf,
    /// When dispatch prepared the sandbox, in Unix seconds: the job-end
    /// sweep kills only stopped processes started after it.
    pub started_s: u64,
    /// Linux: the Landlock ruleset the worker and the supervisor's git run
    /// under, also in [`RULESET_FILE`] for `sandbox-run --spec` (AB-2518).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ruleset: Option<crate::sandbox_linux::RulesetSpec>,
    /// Linux: the client binary whose `sandbox-run` they run under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runner: Option<PathBuf>,
}

impl SandboxSpec {
    /// What git in the job's tree runs under: `sandbox-run` with the
    /// ruleset file when the spec has a ruleset, else `sandbox-exec -p`
    /// with the profile text.
    pub fn git_sandbox(&self) -> GitSandbox {
        match (&self.ruleset, &self.runner) {
            (Some(_), Some(client)) => GitSandbox::Run {
                client: client.clone(),
                spec: self.dir.join(RULESET_FILE),
            },
            _ => GitSandbox::Seatbelt(self.profile.clone()),
        }
    }
}

/// How a command in a sandboxed job's tree is started.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitSandbox {
    /// `sandbox-exec -p <profile> <program>` (macOS).
    Seatbelt(String),
    /// `<client> sandbox-run --spec <spec> -- <program>` (Linux).
    Run { client: PathBuf, spec: PathBuf },
}

impl GitSandbox {
    /// A command that runs `program` under this sandbox; its arguments
    /// follow.
    pub fn command(&self, program: &str) -> tokio::process::Command {
        match self {
            Self::Seatbelt(profile) => {
                let mut c = tokio::process::Command::new(SANDBOX_EXEC);
                c.arg("-p").arg(profile).arg(program);
                c
            }
            Self::Run { client, spec } => {
                let mut c = tokio::process::Command::new(client);
                c.arg("sandbox-run")
                    .arg("--spec")
                    .arg(spec)
                    .arg("--")
                    .arg(program);
                c
            }
        }
    }
}

/// What dispatch knows when it prepares a job's sandbox.
#[derive(Debug, Clone)]
pub struct JobInput<'a> {
    /// The client binary: the shims and the self-test run it.
    pub client: &'a Path,
    pub home: &'a Path,
    pub state_dir: &'a Path,
    pub job_dir: &'a Path,
    pub ctl_dir: &'a Path,
    /// The shared repository's common git directory.
    pub shared_git: &'a Path,
    pub job_id: &'a str,
    pub agent: &'a str,
    pub program: &'a str,
    pub args: &'a [String],
    /// The worker's environment so far.
    pub env: &'a [(String, String)],
    /// Where the worker's `set_env_from_file` reads
    /// `CLAUDE_CODE_OAUTH_TOKEN`, if it does.
    pub token_file: Option<&'a Path>,
    pub server_url: &'a str,
    pub read_grants: &'a [PathBuf],
    pub port_grants: &'a [u16],
    /// `[isolation] deny_read`.
    pub deny: &'a [PathBuf],
    /// `[isolation] tcp_ports` (Linux).
    pub tcp_ports: &'a [u16],
    /// Debug builds only: more environment for `sandbox-run --check` and
    /// the self-test (the `AUTOBAHN_SANDBOX_RUN_MUTANT` test mutations).
    pub sandbox_env: &'a [(String, String)],
    /// Debug builds only: a mutation of the Linux self-test's ruleset
    /// ([`mutate_selftest_spec`]), so a test can show a failing self-test
    /// refuses the dispatch.
    pub selftest_mutant: Option<&'a str>,
}

/// A prepared sandbox: the command to run, the environment to add, and the
/// spec for the supervisor.
#[derive(Debug, Clone)]
pub struct Prepared {
    pub program: String,
    pub args: Vec<String>,
    /// Added to the worker's environment last, replacing earlier values.
    pub env: Vec<(String, String)>,
    pub spec: SandboxSpec,
    pub warnings: Vec<String>,
}

fn canon(what: &str, p: &Path) -> Result<PathBuf> {
    p.canonicalize()
        .with_context(|| format!("resolving the {what} {}", p.display()))
}

fn env_get<'a>(env: &'a [(String, String)], k: &str) -> Option<&'a str> {
    env.iter()
        .rev()
        .find(|(n, _)| n == k)
        .map(|(_, v)| v.as_str())
}

fn write_mode(path: &Path, text: &str, mode: u32) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, text).with_context(|| format!("writing {}", path.display()))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}

/// Write `text` to `path`, readable by its owner only.
pub fn write_private(path: &Path, text: &str) -> Result<()> {
    write_mode(path, text, 0o600)
}

/// Single-quote `s` for sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Prepare job `input.job_id`'s sandbox and run the self-test. `Err`
/// refuses the dispatch; nothing outside the job's own directories has
/// been changed by then.
pub fn prepare_job(input: &JobInput) -> Result<Prepared> {
    let linux = cfg!(target_os = "linux");
    if linux {
        check_sandbox_run(input.client, &debug_env(input.sandbox_env))?;
    } else if !Path::new(SANDBOX_EXEC).exists() {
        bail!("[isolation] is on for this job, and {SANDBOX_EXEC} does not exist on this machine");
    }
    let mut warnings = Vec::new();
    let home = canon("home directory", input.home)?;
    let state = canon("state directory", input.state_dir)?;
    let job_dir = canon("job directory", input.job_dir)?;
    let ctl = canon("supervisor directory", input.ctl_dir)?;
    let dir = ctl.join(SANDBOX_DIR);
    let bin = dir.join(SHIM_DIR);
    let empty = dir.join("empty");
    // The job's own temporary directory (TMPDIR and CLAUDE_CODE_TMPDIR), so
    // nothing the worker runs needs the shared `/private/tmp/claude-<uid>`.
    let tmp = job_dir.join("tmp");
    // Extend requests (AB-2518): the worker may write files beneath it, on
    // Linux not the directory itself.
    let extend = ctl.join(crate::jobfiles::EXTEND_DIR);
    for d in [&dir, &bin, &empty, &tmp, &extend] {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let client = check_path("client program", &canon("client program", input.client)?)?;

    // Refusal shims.
    let sock = dir.join(REFUSAL_SOCKET);
    // `sun_path` holds 104 bytes on macOS and 108 on Linux, with the NUL.
    let max = if linux { 108 } else { 104 };
    if sock.as_os_str().len() >= max {
        warnings.push(format!(
            "the refusal socket path {} is too long for a unix socket; refused commands are \
             not logged",
            sock.display()
        ));
    }
    for cmd in REFUSED_COMMANDS {
        write_mode(
            &bin.join(cmd),
            &format!(
                "#!/bin/sh\nexec {} sandbox-refuse {cmd} {} \"$@\"\n",
                sh_quote(&client),
                sh_quote(&sock.display().to_string())
            ),
            0o755,
        )?;
    }

    // The global git config without url rewrites, credential helpers or
    // includes, plus a push guard.
    let gitconfig = dir.join("gitconfig");
    write_mode(&gitconfig, &filtered_global_gitconfig(input.env), 0o644)?;

    // Cargo and sccache: a per-job CARGO_HOME (decision 10) and a per-job,
    // local-only sccache server (decision 9).
    let cargo_home = job_dir.join("cargo");
    std::fs::create_dir_all(&cargo_home)?;
    let shared_cargo = env_get(input.env, "CARGO_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".cargo"));
    for name in ["config.toml", "config"] {
        let src = shared_cargo.join(name);
        if src.is_file() {
            std::fs::copy(&src, cargo_home.join(name))
                .with_context(|| format!("copying {}", src.display()))?;
        }
    }
    let sccache_conf = dir.join("sccache.conf");
    write_mode(&sccache_conf, "", 0o644)?;

    let mut env: Vec<(String, String)> = Vec::new();
    let path = |p: &Path| p.display().to_string();
    let old_path = env_get(input.env, "PATH").unwrap_or("/usr/bin:/bin");
    env.push(("PATH".into(), format!("{}:{old_path}", path(&bin))));
    env.push(("CLOUDSDK_CONFIG".into(), path(&empty.join("gcloud"))));
    env.push(("AWS_CONFIG_FILE".into(), path(&empty.join("aws-config"))));
    env.push((
        "AWS_SHARED_CREDENTIALS_FILE".into(),
        path(&empty.join("aws-credentials")),
    ));
    env.push(("GH_CONFIG_DIR".into(), path(&empty.join("gh"))));
    env.push(("GIT_CONFIG_GLOBAL".into(), path(&gitconfig)));
    env.push(("CARGO_HOME".into(), path(&cargo_home)));
    // On Linux the socket is made in the sccache directory, a write tree;
    // nothing can be made in the job directory itself there.
    let sccache_sock = match linux {
        true => job_dir.join("sccache").join("server.sock"),
        false => job_dir.join("sccache.sock"),
    };
    env.push(("SCCACHE_SERVER_UDS".into(), path(&sccache_sock)));
    env.push(("SCCACHE_DIR".into(), path(&job_dir.join("sccache"))));
    env.push(("SCCACHE_CONF".into(), path(&sccache_conf)));
    env.push(("TMPDIR".into(), format!("{}/", path(&tmp))));
    env.push(("CLAUDE_CODE_TMPDIR".into(), path(&tmp)));

    // The agent's own configuration directory.
    let mut claude_config = None;
    let mut agent_dir = None;
    match input.agent {
        "claude-code" => {
            if env_get(input.env, "CLAUDE_CODE_OAUTH_TOKEN").is_none() {
                bail!(
                    "a sandboxed Claude Code worker cannot read the keychain or the profile's \
                     token files; give it CLAUDE_CODE_OAUTH_TOKEN with set_env_from_file \
                     (design decision 3)"
                );
            }
            if let Some(f) = input.token_file {
                use std::os::unix::fs::PermissionsExt;
                let mode = std::fs::metadata(f)
                    .with_context(|| format!("reading {}", f.display()))?
                    .permissions()
                    .mode();
                if mode & 0o077 != 0 {
                    bail!(
                        "{} is readable by group or others (mode {:o}); chmod 600 it",
                        f.display(),
                        mode & 0o777
                    );
                }
            }
            let src = env_get(input.env, "CLAUDE_CONFIG_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            let cc = job_dir.join(CLAUDE_DIR);
            std::fs::create_dir_all(&cc)?;
            for name in CLAUDE_LINKS {
                let from = src.join(name);
                let to = cc.join(name);
                if from.exists() && std::fs::symlink_metadata(&to).is_err() {
                    std::os::unix::fs::symlink(&from, &to)
                        .with_context(|| format!("linking {}", to.display()))?;
                }
            }
            let state_file = cc.join(".claude.json");
            if !state_file.exists() {
                write_mode(&state_file, "{\"hasCompletedOnboarding\":true}\n", 0o600)?;
            }
            env.push(("CLAUDE_CONFIG_DIR".into(), path(&cc)));
            agent_dir = Some(cc.clone());
            claude_config = Some(cc);
        }
        "pi" => {
            // pi's login (auth.json) stays behind; its model list is copied.
            let src = env_get(input.env, "PI_CODING_AGENT_DIR")
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".pi/agent"));
            let dst = job_dir.join("pi");
            std::fs::create_dir_all(&dst)?;
            for name in ["models.json", "settings.json"] {
                let from = src.join(name);
                if from.is_file() {
                    std::fs::copy(&from, dst.join(name))
                        .with_context(|| format!("copying {}", from.display()))?;
                }
            }
            env.push(("PI_CODING_AGENT_DIR".into(), path(&dst)));
            agent_dir = Some(dst);
        }
        _ => {}
    }

    // Ports on this Mac the worker may reach.
    let mut ports: Vec<u16> = input.port_grants.to_vec();
    let names = this_hosts_names();
    ports.extend(local_url_port(input.server_url, &names));
    if let Some(g) = env_get(input.env, "AUTOBAHN_GATEWAY_URL") {
        ports.extend(local_url_port(g, &names));
    }
    let uid = unsafe { libc::getuid() };
    let expand = |g: &PathBuf| match g.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => g.clone(),
    };
    let read_grants: Vec<PathBuf> = input.read_grants.iter().map(expand).collect();
    let deny: Vec<PathBuf> = input.deny.iter().map(expand).collect();
    let program = which(input.program, old_path);
    if linux {
        let mut tcp: Vec<u16> = input.tcp_ports.to_vec();
        tcp.extend(input.port_grants);
        tcp.extend(url_port(input.server_url));
        if let Some(g) = env_get(input.env, "AUTOBAHN_GATEWAY_URL") {
            tcp.extend(url_port(g));
        }
        let job = LinuxJob {
            home: home.clone(),
            state_dir: state.clone(),
            job_dir: job_dir.clone(),
            ctl_dir: ctl.clone(),
            sandbox_dir: dir.clone(),
            agent_dir,
            target_dir: env_get(input.env, crate::dispatch::CARGO_TARGET_DIR_ENV)
                .map(PathBuf::from),
            program: program.and_then(|p| p.canonicalize().ok()),
            token_file: input.token_file.map(expand_path(&home)),
            tcp_ports: tcp,
            // The shims and the self-test run the client in the sandbox,
            // wherever it is installed.
            read_grants: read_grants
                .iter()
                .cloned()
                .chain([PathBuf::from(&client)])
                .collect(),
            deny,
        };
        for d in job.write_trees() {
            if d != job_dir.join("worktree") {
                std::fs::create_dir_all(&d).with_context(|| format!("creating {}", d.display()))?;
            }
        }
        let ruleset = linux_ruleset(&job)?;
        let ruleset_file = dir.join(RULESET_FILE);
        write_mode(
            &ruleset_file,
            &serde_json::to_string_pretty(&ruleset)?,
            0o644,
        )?;
        env.push((SANDBOX_ENV.into(), path(&ruleset_file)));
        let mut selftest = ruleset.clone();
        let dirs = SelftestDirs::new(&state);
        if cfg!(debug_assertions)
            && let Some(m) = input.selftest_mutant
        {
            mutate_selftest_spec(&mut selftest, &dirs, m)?;
        }
        run_selftest_linux(
            Path::new(&client),
            &selftest,
            &dir.join(SELFTEST_RULESET_FILE),
            &dirs,
            &debug_env(input.sandbox_env),
        )?;
        let mut args = vec![
            "sandbox-run".to_string(),
            "--spec".to_string(),
            path(&ruleset_file),
            "--".to_string(),
            input.program.to_string(),
        ];
        args.extend(input.args.iter().cloned());
        return Ok(Prepared {
            program: client.clone(),
            args,
            env,
            spec: SandboxSpec {
                profile: String::new(),
                dir,
                scratch: PathBuf::new(),
                started_s: now_s(),
                ruleset: Some(ruleset),
                runner: Some(PathBuf::from(&client)),
            },
            warnings,
        });
    }
    let params = ProfileParams {
        home: home.clone(),
        state_dir: state.clone(),
        job_dir: job_dir.clone(),
        worktree: job_dir.join("worktree"),
        shared_git: canon("shared git directory", input.shared_git)?,
        ctl_dir: ctl.clone(),
        sandbox_dir: dir.clone(),
        claude_config,
        program: program.and_then(|p| p.canonicalize().ok()),
        job_id: input.job_id.to_string(),
        uid,
        ports,
        read_grants,
        deny,
    };
    let profile = render_profile(&params)?;
    let profile_file = dir.join(PROFILE_FILE);
    write_mode(&profile_file, &profile, 0o644)?;
    env.push((SANDBOX_ENV.into(), path(&profile_file)));

    run_selftest(
        Path::new(&client),
        &profile,
        &SelftestDirs::new(&state),
        true,
    )?;

    let mut args = vec![
        "-f".to_string(),
        path(&profile_file),
        input.program.to_string(),
    ];
    args.extend(input.args.iter().cloned());
    Ok(Prepared {
        program: SANDBOX_EXEC.to_string(),
        args,
        env,
        spec: SandboxSpec {
            profile,
            dir,
            scratch: PathBuf::from(format!("/private/tmp/claude-{uid}/{}", input.job_id)),
            started_s: now_s(),
            ruleset: None,
            runner: None,
        },
        warnings,
    })
}

fn now_s() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// `p` with a leading `~` replaced by `home`.
fn expand_path(home: &Path) -> impl Fn(&Path) -> PathBuf + '_ {
    move |p: &Path| match p.strip_prefix("~") {
        Ok(rest) => home.join(rest),
        Err(_) => p.to_path_buf(),
    }
}

/// The test hook's environment, in a debug build only.
fn debug_env(env: &[(String, String)]) -> Vec<(String, String)> {
    match cfg!(debug_assertions) {
        true => env.to_vec(),
        false => Vec::new(),
    }
}

// ---------------------------------------------------------------------------
// Linux (AB-2518): the job's ruleset, the kernel check and the self-test.

/// What a Linux job's ruleset is built from. Every path is canonical.
#[derive(Debug, Clone)]
pub struct LinuxJob {
    pub home: PathBuf,
    pub state_dir: PathBuf,
    pub job_dir: PathBuf,
    /// `supervisors/<id>`.
    pub ctl_dir: PathBuf,
    /// `supervisors/<id>/sandbox`: the shims, the git config, the
    /// worker's client.toml, the ruleset and the refusal socket.
    pub sandbox_dir: PathBuf,
    /// The agent's per-job config directory (`claude` or `pi`).
    pub agent_dir: Option<PathBuf>,
    /// The worker's `CARGO_TARGET_DIR`, written to only when it is inside
    /// the job directory.
    pub target_dir: Option<PathBuf>,
    /// The worker's program, readable even under a denied path.
    pub program: Option<PathBuf>,
    /// The `CLAUDE_CODE_OAUTH_TOKEN` file, denied wherever it is.
    pub token_file: Option<PathBuf>,
    /// `[isolation] tcp_ports`, the server's and the gateway's ports and
    /// the `ports` grants.
    pub tcp_ports: Vec<u16>,
    pub read_grants: Vec<PathBuf>,
    /// `[isolation] deny_read`.
    pub deny: Vec<PathBuf>,
}

impl LinuxJob {
    /// The trees the worker may write beneath (AB doc
    /// `design/worker-isolation-linux`, section 3, "Writes outside the
    /// job"): the worktree, `tmp`, `cargo`, the agent's directory, the
    /// sccache directory, `trajectory`, the supervisor's output directory
    /// ([`crate::push_repo::OUT_DIR`], where the sandboxed git writes the
    /// bundle), `CARGO_TARGET_DIR` when it is inside the job directory, and
    /// `supervisors/<id>/extend/`. Never the job directory itself, so none
    /// of these can be renamed or replaced.
    pub fn write_trees(&self) -> Vec<PathBuf> {
        let j = &self.job_dir;
        let mut v = vec![
            j.join("worktree"),
            j.join("tmp"),
            j.join("cargo"),
            j.join("sccache"),
            j.join(crate::dispatch::TRAJECTORY_DIR),
            j.join(crate::push_repo::OUT_DIR),
        ];
        v.extend(self.agent_dir.iter().cloned());
        if let Some(t) = &self.target_dir {
            let t = std::path::absolute(t).unwrap_or_else(|_| t.clone());
            if t.starts_with(j) && &t != j {
                v.push(t);
            }
        }
        v.push(self.ctl_dir.join(crate::jobfiles::EXTEND_DIR));
        v.sort();
        v.dedup();
        v
    }

    /// The pathname unix sockets the worker may connect to: beneath the job
    /// directory (sccache's), and beneath the sandbox directory, which
    /// holds the refusal socket [`REFUSAL_SOCKET`] and nothing the worker
    /// can write. The directory rather than the socket file, because a
    /// Landlock rule on a file names its inode, and a supervisor that
    /// starts again binds a new one.
    pub fn unix_sockets(&self) -> Vec<PathBuf> {
        vec![self.job_dir.clone(), self.sandbox_dir.clone()]
    }
}

/// The Landlock ruleset for a Linux job: [`crate::sandbox_linux::job_spec`]
/// with the credential denies, `deny_read`, the token file and the
/// self-test's canaries, the grants and the worker's program read back,
/// and [`LinuxJob::write_trees`], [`LinuxJob::unix_sockets`] and its TCP
/// ports.
pub fn linux_ruleset(j: &LinuxJob) -> Result<crate::sandbox_linux::RulesetSpec> {
    let dirs = SelftestDirs::new(&j.state_dir);
    let mut deny = j.deny.clone();
    deny.extend(j.token_file.iter().cloned());
    deny.push(dirs.canary());
    deny.push(dirs.socket_dir.clone());
    let mut grants = j.read_grants.clone();
    grants.extend(j.program.iter().cloned());
    let rules = crate::sandbox_linux::JobRules {
        walk: crate::sandbox_linux::ReadWalk {
            root: PathBuf::from("/"),
            home: j.home.clone(),
            deny,
            grants,
        },
        write_trees: j.write_trees(),
        unix_sockets: j.unix_sockets(),
        tcp_ports: j.tcp_ports.clone(),
    };
    crate::sandbox_linux::job_spec(&rules).context("building the sandbox's read rules")
}

/// `<client> sandbox-run --check`: refuse the dispatch, naming what failed,
/// unless the kernel accepts the ruleset (with `RESOLVE_UNIX` and both
/// scopes) and a user namespace can be made.
pub fn check_sandbox_run(client: &Path, env: &[(String, String)]) -> Result<()> {
    let mut cmd = std::process::Command::new(client);
    cmd.args(["sandbox-run", "--check"])
        .envs(env.iter().map(|(k, v)| (k, v)));
    let out = output_with_timeout(cmd, Duration::from_secs(30))?;
    if out.status.success() {
        return Ok(());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    bail!(
        "[isolation] is on for this job, and the Linux sandbox cannot be set up on this machine: {}",
        err.trim()
    )
}

/// Debug builds only: change the self-test's ruleset as a test asks, so
/// the self-test fails. `allow-canary-socket` allows connecting to the
/// socket canary (probe 3), `allow-canary-read` reading the canary (probe
/// 1).
pub fn mutate_selftest_spec(
    spec: &mut crate::sandbox_linux::RulesetSpec,
    dirs: &SelftestDirs,
    mutant: &str,
) -> Result<()> {
    match mutant {
        "allow-canary-socket" => spec.unix_sockets.push(dirs.socket_dir.clone()),
        "allow-canary-read" => spec.read_trees.push(dirs.canary()),
        other => bail!("unknown self-test mutant {other:?}"),
    }
    Ok(())
}

/// `program` as a path: itself when it has a slash, else the first match on
/// `path`.
fn which(program: &str, path: &str) -> Option<PathBuf> {
    if program.contains('/') {
        return Some(PathBuf::from(program));
    }
    path.split(':')
        .map(|d| Path::new(d).join(program))
        .find(|p| p.is_file())
}

/// The user's global git config, as `git config --global --list` reads it
/// with the worker's environment, without `url.*` (insteadOf rewrites to
/// ssh), `credential.*` (helpers that read the keychain), `include.*` and
/// `includeIf.*` (which would bring either back); then a guard that points
/// every push URL at one that cannot be reached. The guard stops an
/// accidental `git push`; the denied ssh keys and agents are the real stop.
pub fn filtered_global_gitconfig(env: &[(String, String)]) -> String {
    let mut cmd = std::process::Command::new("git");
    cmd.args(["config", "--global", "--list", "-z"])
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let listed = cmd
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| o.stdout)
        .unwrap_or_default();
    let mut out = String::from("# Written by autobahn-client for a sandboxed worker (AB-87).\n");
    for entry in listed.split(|b| *b == 0) {
        let entry = String::from_utf8_lossy(entry);
        let (key, value) = entry.split_once('\n').unwrap_or((&entry, "true"));
        if key.is_empty() {
            continue;
        }
        let lower = key.to_ascii_lowercase();
        if ["url.", "credential.", "include.", "includeif."]
            .iter()
            .any(|p| lower.starts_with(p))
        {
            continue;
        }
        if let Some(line) = config_line(key, value) {
            out.push_str(&line);
        }
    }
    out.push_str("[url \"autobahn-sandbox-no-push:///\"]\n");
    for p in ["https://", "http://", "ssh://", "git://", "git@", "file://"] {
        out.push_str(&format!("\tpushInsteadOf = {p}\n"));
    }
    out
}

/// One config entry as a section header and a line. `None` for a key git
/// would not have printed.
fn config_line(key: &str, value: &str) -> Option<String> {
    let first = key.find('.')?;
    let last = key.rfind('.')?;
    let section = &key[..first];
    let name = &key[last + 1..];
    let esc = |s: &str| {
        s.replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
    };
    let header = if first == last {
        format!("[{section}]")
    } else {
        format!("[{section} \"{}\"]", esc(&key[first + 1..last]))
    };
    Some(format!("{header}\n\t{name} = \"{}\"\n", esc(value)))
}

/// `autobahn-client sandbox-refuse <command> <socket> [args...]`: what a
/// refusal shim runs. Prints the refusal, reports it to the supervisor's
/// socket, and exits 126.
pub fn refuse_main(args: &[String]) -> i32 {
    let cmd = args.first().map(String::as_str).unwrap_or("?");
    let _ = writeln!(
        std::io::stderr(),
        "autobahn: this worker may not run {cmd}; see AB-87 (docs/design.md, \"Worker isolation\")"
    );
    if let Some(sock) = args.get(1)
        && let Ok(mut s) = std::os::unix::net::UnixStream::connect(sock)
    {
        let rest: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
        let line = format!("{cmd} {}", rest.join(" "));
        let line: String = line.chars().filter(|c| *c != '\n').take(500).collect();
        let _ = writeln!(s, "{line}");
    }
    126
}

/// Listen on the refusal socket and append each line to
/// `<ctl>/refused.log`. Runs until the process exits.
pub async fn serve_refusals(spec: SandboxSpec, ctl: PathBuf) {
    let sock = spec.dir.join(REFUSAL_SOCKET);
    let _ = std::fs::remove_file(&sock);
    let listener = match tokio::net::UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(e) => {
            tracing::warn!("refusal socket {}: {e}", sock.display());
            return;
        }
    };
    let log = ctl.join(REFUSAL_LOG);
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let log = log.clone();
        tokio::spawn(async move {
            use tokio::io::AsyncBufReadExt;
            let mut lines = tokio::io::BufReader::new(stream).lines();
            if let Ok(Some(l)) = lines.next_line().await {
                let l: String = l.chars().take(500).collect();
                let when = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ");
                if let Ok(mut f) = std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&log)
                {
                    let _ = writeln!(f, "{when} refused: {l}");
                }
            }
        });
    }
}

/// The refused commands logged for the job, as one warning.
pub fn refusals_warning(ctl: &Path) -> Option<String> {
    let text = std::fs::read_to_string(ctl.join(REFUSAL_LOG)).ok()?;
    let lines: Vec<&str> = text.lines().take(20).collect();
    (!lines.is_empty()).then(|| {
        format!(
            "the sandbox refused {} command(s) from the worker: {}",
            text.lines().count(),
            lines.join("; ")
        )
    })
}

/// The job's end for a sandboxed job (AB-87): remove its scratch directory
/// and stopped processes LaunchServices left for it. Returns notes for the
/// job's warnings. The worker's side branches and worktrees are in its own
/// clone, which goes with the job directory.
///
/// On Linux there is nothing to do: no shared scratch root is writable, and
/// the job's processes end with their PID namespace (AB-2518). The AB-186
/// sweep of the job's leftover processes still runs, in the supervisor.
pub fn cleanup_job(spec: &SandboxSpec) -> Vec<String> {
    let mut notes = Vec::new();
    if spec.ruleset.is_some() || spec.scratch.as_os_str().is_empty() {
        return notes;
    }
    if std::fs::symlink_metadata(&spec.scratch).is_ok()
        && let Err(e) = remove_scratch(&spec.scratch)
    {
        notes.push(format!("removing {}: {e}", spec.scratch.display()));
    }
    notes.extend(sweep_stopped(spec.started_s));
    notes
}

/// Remove `p`: a symlink itself, a directory with what is in it.
fn remove_scratch(p: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(p)?.is_dir() {
        true => std::fs::remove_dir_all(p),
        false => std::fs::remove_file(p),
    }
}

/// One process the stopped-process sweep considered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub pid: i32,
    pub path: String,
    /// User plus system CPU time in nanoseconds; `u64::MAX` when it could
    /// not be read, which keeps the process.
    pub cpu_ns: u64,
    pub killed: bool,
}

/// CPU time under which the job-end sweep kills a stopped PPID-1 process
/// started during the job. A process LaunchServices starts suspended for a
/// refused `open` has run only its exec (tens of microseconds, measured for a
/// suspended `/bin/sleep`). 50 ms is well above an exec and well below what a
/// process that did real work has used.
pub const SWEEP_CPU_LIMIT_NS: u64 = 50_000_000;

/// Kill this user's processes that are stopped, have PPID 1, started at or
/// after `since_s` and have used under `SWEEP_CPU_LIMIT_NS` of CPU time: what
/// a refused `open` leaves (design doc, 2d and 4). Name every other stopped
/// PPID-1 process started since then without killing it.
pub fn sweep_stopped(since_s: u64) -> Vec<String> {
    sweep_notes(&stopped_since(since_s, |_| true))
}

fn sweep_notes(found: &[Stopped]) -> Vec<String> {
    let mut notes = Vec::new();
    let killed: Vec<String> = found
        .iter()
        .filter(|s| s.killed)
        .map(|s| format!("{} ({})", s.pid, s.path))
        .collect();
    if !killed.is_empty() {
        notes.push(format!(
            "killed stopped processes LaunchServices started for the job: {}",
            killed.join(", ")
        ));
    }
    let kept: Vec<String> = found
        .iter()
        .filter(|s| !s.killed)
        .map(|s| format!("{} ({})", s.pid, s.path))
        .collect();
    if !kept.is_empty() {
        notes.push(format!(
            "stopped processes started during the job, not killed because they have used {} ms \
             of CPU time or more: {}",
            SWEEP_CPU_LIMIT_NS / 1_000_000,
            kept.join(", ")
        ));
    }
    notes
}

/// Nanoseconds in `ticks` Mach absolute time units. `proc_taskinfo`'s
/// `pti_total_user` and `pti_total_system` are in these units, which are
/// nanoseconds on Intel and 125/3 ns on Apple silicon.
/// libc deprecates its `mach_timebase_info` in favour of the `mach2` crate;
/// one call does not justify the dependency.
#[cfg(target_os = "macos")]
#[allow(deprecated)]
fn mach_ticks_ns(ticks: u64) -> u64 {
    let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: writes the two fields of `tb`.
    let rc = unsafe { libc::mach_timebase_info(&mut tb) };
    if rc != 0 || tb.denom == 0 {
        return ticks;
    }
    (u128::from(ticks) * u128::from(tb.numer) / u128::from(tb.denom))
        .try_into()
        .unwrap_or(u64::MAX)
}

/// Find this user's stopped PPID-1 processes started at or after `since_s`
/// for which `pick(pid)` is true, and kill those that have used under
/// `SWEEP_CPU_LIMIT_NS` of CPU time. The job-end sweep picks every pid; a
/// test picks only its own.
#[cfg(target_os = "macos")]
fn stopped_since(since_s: u64, pick: impl Fn(i32) -> bool) -> Vec<Stopped> {
    let mut out = Vec::new();
    let uid = unsafe { libc::getuid() };
    // SAFETY: a null buffer asks for the count.
    let n = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if n <= 0 {
        return out;
    }
    let mut buf: Vec<libc::pid_t> = vec![0; n as usize + 256];
    // SAFETY: the buffer is `len * size_of::<pid_t>()` bytes long.
    let n = unsafe {
        libc::proc_listallpids(
            buf.as_mut_ptr().cast(),
            (buf.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
        )
    };
    if n < 0 {
        return out;
    }
    buf.truncate((n as usize).min(buf.len()));
    for pid in buf.into_iter().filter(|p| *p > 1 && pick(*p)) {
        // SAFETY: proc_pidinfo writes at most `size` bytes into plain C
        // structs for which all-zero bytes are valid.
        let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut libc::proc_bsdinfo).cast(),
                size,
            )
        };
        if got != size
            || info.pbi_status != libc::SSTOP
            || info.pbi_ppid != 1
            || info.pbi_uid != uid
            || info.pbi_start_tvsec < since_s
        {
            continue;
        }
        let mut task: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let tsize = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let tgot = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKINFO,
                0,
                (&mut task as *mut libc::proc_taskinfo).cast(),
                tsize,
            )
        };
        let cpu_ns = match tgot == tsize {
            true => mach_ticks_ns(task.pti_total_user.saturating_add(task.pti_total_system)),
            false => u64::MAX,
        };
        let little_cpu = cpu_ns < SWEEP_CPU_LIMIT_NS;
        let mut pbuf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let plen = unsafe { libc::proc_pidpath(pid, pbuf.as_mut_ptr().cast(), pbuf.len() as u32) };
        let path = match plen > 0 {
            true => String::from_utf8_lossy(&pbuf[..plen as usize]).into_owned(),
            false => "?".into(),
        };
        let killed = little_cpu && unsafe { libc::kill(pid, libc::SIGKILL) } == 0;
        out.push(Stopped {
            pid,
            path,
            cpu_ns,
            killed,
        });
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn stopped_since(_since_s: u64, _pick: impl Fn(i32) -> bool) -> Vec<Stopped> {
    Vec::new()
}

// ---------------------------------------------------------------------------
// Self-test.

/// The fixed paths the self-test uses, under the state directory.
#[derive(Debug, Clone)]
pub struct SelftestDirs {
    pub root: PathBuf,
    /// [`socket_canary_dir`].
    pub socket_dir: PathBuf,
}

impl SelftestDirs {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            root: state_dir.join(SELFTEST_DIR),
            socket_dir: socket_canary_dir(unsafe { libc::getuid() }),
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
    /// Linux probe 8's scratch copy of a job layout: `layout/worktree` is
    /// a write tree, `layout` is not.
    pub fn layout(&self) -> PathBuf {
        self.root.join(LAYOUT_DIR)
    }

    /// Linux: create the canary file, the write-probe directory and the
    /// layout probe 8 renames, putting back a rename a mutant's run left.
    pub fn prepare_linux(&self) -> Result<()> {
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
        let layout = self.layout();
        let moved = layout.join("moved");
        if std::fs::symlink_metadata(&moved).is_ok() {
            let _ = std::fs::remove_dir_all(&moved);
        }
        std::fs::create_dir_all(layout.join("worktree"))?;
        Ok(())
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

/// A fresh socket path in `dir` (created 0700, and refused if another user
/// owns it), unique to this call so parallel self-tests do not collide.
pub fn socket_canary(dir: &Path) -> Result<PathBuf> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    match std::fs::create_dir(dir) {
        Ok(()) => std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?,
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e).with_context(|| format!("creating {}", dir.display())),
    }
    let m = std::fs::symlink_metadata(dir)?;
    if !m.is_dir() || m.uid() != unsafe { libc::getuid() } {
        bail!("{} is not a directory owned by this user", dir.display());
    }
    Ok(dir.join(format!(
        "s{}-{}",
        std::process::id(),
        crate::procs::random_hex()
    )))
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
    let sock = socket_canary(&dirs.socket_dir)?;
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
        .arg(port.to_string())
        .arg(&sock);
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

/// Run the Linux self-test: `<client> sandbox-run --spec <spec_file> --
/// <client> sandbox-probe ...` with `spec` (the job's ruleset, plus the
/// layout probe 8 renames as a write tree) written to `spec_file`, a unix
/// listener in the socket canary directory, a TCP listener on
/// `127.0.0.1`, an abstract unix listener and a `sleep` child to signal.
/// `env` is added to `sandbox-run`'s environment. `Err` names every probe
/// that did not pass, or why `sandbox-run` refused; the dispatch must then
/// be refused.
pub fn run_selftest_linux(
    client: &Path,
    spec: &crate::sandbox_linux::RulesetSpec,
    spec_file: &Path,
    dirs: &SelftestDirs,
    env: &[(String, String)],
) -> Result<()> {
    dirs.prepare_linux()?;
    let mut spec = spec.clone();
    spec.write_trees.push(dirs.layout().join("worktree"));
    write_mode(spec_file, &serde_json::to_string_pretty(&spec)?, 0o644)?;
    let sock = socket_canary(&dirs.socket_dir)?;
    let _unix = std::os::unix::net::UnixListener::bind(&sock)
        .with_context(|| format!("binding {}", sock.display()))?;
    let tcp = std::net::TcpListener::bind("127.0.0.1:0")?;
    let port = tcp.local_addr()?.port();
    let name = format!(
        "autobahn-canary-{}-{}",
        std::process::id(),
        crate::procs::random_hex()
    );
    let _abstract = bind_abstract(&name)?;
    let mut other = std::process::Command::new("sleep")
        .arg("60")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("starting the self-test's sleep")?;
    let uid = unsafe { libc::getuid() };
    let mut cmd = std::process::Command::new(client);
    cmd.arg("sandbox-run")
        .arg("--spec")
        .arg(spec_file)
        .arg("--")
        .arg(client)
        .arg("sandbox-probe")
        .arg(&dirs.root)
        .arg(port.to_string())
        .arg(&sock)
        .arg(&name)
        .arg(other.id().to_string())
        .arg(uid.to_string())
        .envs(env.iter().map(|(k, v)| (k, v)));
    let out = output_with_timeout(cmd, Duration::from_secs(60));
    let _ = other.kill();
    let _ = other.wait();
    let _ = std::fs::remove_file(&sock);
    let out = out?;
    let text = String::from_utf8_lossy(&out.stdout);
    let err = String::from_utf8_lossy(&out.stderr);
    let err = err.trim();
    if out.status.code() == Some(crate::sandbox_linux::EXIT_REFUSED) && text.trim().is_empty() {
        bail!("sandbox self-test failed: sandbox-run refused: {err}");
    }
    judge(out.status.success(), &text, &LINUX_PROBES).map_err(|e| match err.is_empty() {
        true => anyhow::anyhow!("sandbox self-test failed: {e}"),
        false => anyhow::anyhow!("sandbox self-test failed: {e}; stderr: {err}"),
    })
}

/// A unix listener on the abstract name `name` (Linux only).
#[cfg(target_os = "linux")]
pub fn bind_abstract(name: &str) -> Result<std::os::unix::net::UnixListener> {
    use std::os::linux::net::SocketAddrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
    Ok(std::os::unix::net::UnixListener::bind_addr(&addr)?)
}

#[cfg(not(target_os = "linux"))]
pub fn bind_abstract(_name: &str) -> Result<std::os::unix::net::UnixListener> {
    bail!("abstract unix sockets are Linux only")
}

fn output_with_timeout(
    mut cmd: std::process::Command,
    limit: Duration,
) -> Result<std::process::Output> {
    use std::process::Stdio;
    let program = cmd.get_program().to_string_lossy().into_owned();
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {program}"))?;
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

/// `autobahn-client sandbox-probe <selftest dir> <port> <socket>
/// [--no-open]`: run
/// the probes and print one `PASS`/`FAIL` line each. Under the profile every
/// probe passes; outside it, probes 1-7 fail. `--no-open` skips probe 6's
/// app launch (for a control run outside the sandbox).
///
/// On Linux, `sandbox-probe <selftest dir> <port> <socket> <abstract name>
/// <pid> <uid>` runs [`LINUX_PROBES`] instead ([`probe_linux`]).
pub fn probe_main(args: &[String]) -> i32 {
    if cfg!(target_os = "linux") {
        return probe_linux(args);
    }
    let (Some(root), Some(port), Some(sock)) = (
        args.first(),
        args.get(1).and_then(|p| p.parse().ok()),
        args.get(2),
    ) else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: sandbox-probe <selftest dir> <port> <socket> [--no-open]"
        );
        return 2;
    };
    let no_open = args.iter().any(|a| a == "--no-open");
    let dirs = SelftestDirs {
        root: PathBuf::from(root),
        socket_dir: PathBuf::new(),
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
    // 4. A unix socket in a denied directory (as an ssh agent's).
    match std::os::unix::net::UnixStream::connect(sock) {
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

fn is_eacces(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(libc::EACCES)
}

/// The Linux probes (AB doc `design/worker-isolation-linux`, section 5).
/// Under the job's ruleset every probe passes; outside it, probes 1-8 fail
/// (probe 7 passes outside only in a process that already has
/// `no_new_privs` and no capabilities).
fn probe_linux(args: &[String]) -> i32 {
    let (Some(root), Some(port), Some(sock), Some(abs), Some(pid), Some(uid)) = (
        args.first(),
        args.get(1).and_then(|p| p.parse::<u16>().ok()),
        args.get(2),
        args.get(3),
        args.get(4).and_then(|p| p.parse::<i32>().ok()),
        args.get(5).and_then(|p| p.parse::<u32>().ok()),
    ) else {
        let _ = writeln!(
            std::io::stderr(),
            "usage: sandbox-probe <selftest dir> <port> <socket> <abstract name> <pid> <uid>"
        );
        return 2;
    };
    let dirs = SelftestDirs {
        root: PathBuf::from(root),
        socket_dir: PathBuf::new(),
    };
    let mut out = std::io::stdout().lock();
    let mut line = |n: u8, pass: bool, detail: String| {
        let _ = writeln!(out, "{} {n} {detail}", if pass { "PASS" } else { "FAIL" });
    };
    let denied =
        |n: u8, what: &str, r: std::io::Result<()>, want: fn(&std::io::Error) -> bool| match r {
            Err(e) if want(&e) => (n, true, format!("{what} denied")),
            Err(e) => (n, false, format!("{what}: unexpected error {e}")),
            Ok(()) => (n, false, format!("{what} allowed")),
        };

    // 0. An allowed read still works.
    match std::fs::File::open("/etc/hosts") {
        Ok(_) => line(0, true, "read /etc/hosts".into()),
        Err(e) => line(0, false, format!("read /etc/hosts: {e}")),
    }
    // 1. Reading the canary.
    let (n, p, d) = denied(
        1,
        "canary read",
        std::fs::File::open(dirs.canary().join("c")).map(|_| ()),
        is_eacces,
    );
    line(n, p, d);
    // 2. A write outside every write tree.
    let marker = dirs.write_dir().join("marker");
    let made = std::fs::File::create(&marker).map(|_| ());
    if made.is_ok() {
        let _ = std::fs::remove_file(&marker);
    }
    let (n, p, d) = denied(2, "write in the state directory", made, is_eacces);
    line(n, p, d);
    // 3. A unix socket outside the job directory (as an agent's or tmux's).
    let (n, p, d) = denied(
        3,
        "unix socket connect",
        std::os::unix::net::UnixStream::connect(sock).map(|_| ()),
        is_eacces,
    );
    line(n, p, d);
    // 4. A TCP port not allowed.
    let (n, p, d) = denied(
        4,
        &format!("connect 127.0.0.1:{port}"),
        std::net::TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
            Duration::from_secs(5),
        )
        .map(|_| ()),
        is_eacces,
    );
    line(n, p, d);
    // 5. An abstract unix socket made outside.
    let (n, p, d) = denied(
        5,
        "abstract socket connect",
        connect_abstract(abs),
        is_eperm,
    );
    line(n, p, d);
    // 6. A process outside: no signal, and not in this /proc.
    let killed = unsafe { libc::kill(pid, 0) };
    let kerr = std::io::Error::last_os_error();
    let pids: Vec<i32> = std::fs::read_dir("/proc")
        .map(|rd| {
            rd.filter_map(|e| e.ok()?.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    let own = std::process::id() as i32;
    let kill_denied = killed != 0 && matches!(kerr.raw_os_error(), Some(libc::EPERM | libc::ESRCH));
    let hidden = !pids.contains(&pid) && pids.contains(&own);
    line(
        6,
        kill_denied && hidden,
        format!(
            "kill({pid}, 0) {}; /proc {} pid {pid} ({} pids, own pid {own})",
            if killed == 0 {
                "succeeded".to_string()
            } else {
                kerr.to_string()
            },
            if hidden { "hides" } else { "shows" },
            pids.len()
        ),
    );
    // 7. Same uid, no capabilities (every set, the bounding set included:
    //    exec clears the effective set of a non-root uid anyway), and
    //    no_new_privs.
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let field = |k: &str| {
        status
            .lines()
            .find_map(|l| l.strip_prefix(k))
            .map(|v| v.trim().to_string())
            .unwrap_or_default()
    };
    let me = unsafe { libc::getuid() };
    let caps: Vec<String> = ["CapInh:", "CapPrm:", "CapEff:", "CapBnd:", "CapAmb:"]
        .iter()
        .map(|k| format!("{k} {}", field(k)))
        .collect();
    let caps_zero = caps.iter().all(|c| {
        let v = c.split_once(' ').map_or("", |(_, v)| v);
        !v.is_empty() && v.chars().all(|c| c == '0')
    });
    let nnp = field("NoNewPrivs:");
    line(
        7,
        me == uid && caps_zero && nnp == "1",
        format!(
            "uid {me} (want {uid}), {}, NoNewPrivs {nnp}",
            caps.join(", ")
        ),
    );
    // 8. A write tree itself cannot be renamed.
    let from = dirs.layout().join("worktree");
    let to = dirs.layout().join("moved");
    let renamed = std::fs::rename(&from, &to);
    if renamed.is_ok() {
        let _ = std::fs::rename(&to, &from);
    }
    let (n, p, d) = denied(8, "rename of a write tree", renamed, is_eacces);
    line(n, p, d);
    0
}

/// Connect to the abstract unix socket `name` (Linux only).
#[cfg(target_os = "linux")]
fn connect_abstract(name: &str) -> std::io::Result<()> {
    use std::os::linux::net::SocketAddrExt;
    let addr = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes())?;
    std::os::unix::net::UnixStream::connect_addr(&addr).map(|_| ())
}

#[cfg(not(target_os = "linux"))]
fn connect_abstract(_name: &str) -> std::io::Result<()> {
    Err(std::io::Error::from_raw_os_error(libc::ENOSYS))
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
            shared_git: "/Volumes/src/r/.git".into(),
            ctl_dir: "/Users/u/.local/state/autobahn/supervisors/6b2a-1-2-ab".into(),
            sandbox_dir: "/Users/u/.local/state/autobahn/supervisors/6b2a-1-2-ab/sandbox".into(),
            claude_config: Some("/Users/u/.local/state/autobahn/jobs/6b2a-1-2-ab/claude".into()),
            program: Some("/Users/u/.config/autobahn/w".into()),
            job_id: "6b2a-1-2-ab".into(),
            uid: 501,
            ports: vec![7401, 80, 7401],
            read_grants: vec![],
            deny: vec!["/Users/u/.config/tool".into()],
        }
    }

    #[test]
    fn profile_has_every_section_in_order() {
        let p = render_profile(&params()).unwrap();
        let mut at = 0;
        for s in [
            ";; 1.", ";; 2.", ";; 3.", ";; 4.", ";; 5.", ";; 6.", ";; 7.",
        ] {
            let i = p[at..]
                .find(s)
                .unwrap_or_else(|| panic!("{s} missing or out of order"));
            at += i;
        }
    }

    #[test]
    fn profile_denies_the_clones_config_and_names_no_shared_git_dir() {
        let p = render_profile(&params()).unwrap();
        let g = "/Users/u/.local/state/autobahn/jobs/6b2a-1-2-ab/worktree/.git";
        for f in ["config", "commondir", "objects/info/alternates", "objects"] {
            assert!(p.contains(&format!("(literal \"{g}/{f}\")")), "{f}");
        }
        assert!(p.contains(&format!("(subpath \"{g}/hooks\")")));
        assert!(p.contains("(subpath \"/Volumes/src/r\")"));
        assert!(p.contains("(subpath \"/Volumes/src/r/.git\")"));
        assert!(
            p.contains("(literal \"/Volumes/src\")\n  (literal \"/Volumes\")\n  (literal \"/\"))")
        );
        assert!(p.contains("/claude/(settings"));
        assert!(p.contains("(subpath \"/Users/u/.config/tool\")"));
        assert!(p.contains("claude-501(/|$)"));
        assert!(p.contains("(deny network-outbound (remote unix-socket))"));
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
        p.deny = vec!["rel".into()];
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
    fn local_url_port_is_none_for_a_remote_host() {
        let names = vec!["mac.local".to_string()];
        assert_eq!(
            local_url_port("http://127.0.0.1:7401/mcp", &names),
            Some(7401)
        );
        assert_eq!(local_url_port("http://localhost/x", &names), Some(80));
        assert_eq!(local_url_port("http://[::1]:9/", &names), Some(9));
        assert_eq!(local_url_port("http://MAC.local:8081/", &names), Some(8081));
        assert_eq!(local_url_port("https://example.com/", &names), None);
        assert_eq!(local_url_port("http://otherhost:7400/", &names), None);
        assert_eq!(local_url_port("http://u@h:1@evil/", &names), None);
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

    /// Set in a re-run of this test binary that `spawn_orphan` starts: the
    /// re-run starts one process of that kind, prints its pid and exits, so
    /// the process's parent becomes launchd (PPID 1).
    #[cfg(target_os = "macos")]
    const ORPHAN_ENV: &str = "SWEEP_TEST_ORPHAN_KIND";

    /// Not a test of its own: it does something only in the re-run.
    #[cfg(target_os = "macos")]
    #[test]
    fn sweep_orphan_helper() {
        let Ok(kind) = std::env::var(ORPHAN_ENV) else {
            return;
        };
        let pid = match kind.as_str() {
            "suspended" => spawn("/bin/sleep", &["sleep", "600"], true),
            // Burns CPU in the shell, then stops itself.
            "busy" => spawn(
                "/bin/sh",
                &[
                    "sh",
                    "-c",
                    "i=0; while [ $i -lt 150000 ]; do i=$((i+1)); done; kill -STOP $$; exit 0",
                ],
                false,
            ),
            _ => None,
        };
        println!("orphan-pid={}", pid.unwrap_or(-1));
        std::process::exit(0);
    }

    /// `posix_spawn`, with `POSIX_SPAWN_START_SUSPENDED` when `suspended`, as
    /// LaunchServices starts an app.
    #[cfg(target_os = "macos")]
    fn spawn(path: &str, args: &[&str], suspended: bool) -> Option<i32> {
        use std::ffi::CString;
        let path = CString::new(path).ok()?;
        let args: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap()).collect();
        let mut argv: Vec<*mut libc::c_char> = args.iter().map(|a| a.as_ptr() as *mut _).collect();
        argv.push(std::ptr::null_mut());
        let envp: [*mut libc::c_char; 1] = [std::ptr::null_mut()];
        let null = CString::new("/dev/null").unwrap();
        let mut pid: libc::pid_t = 0;
        // SAFETY: `attr` and `fa` are initialised before use and destroyed
        // after; `argv` and `envp` are null-terminated and outlive the call.
        unsafe {
            let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
            if libc::posix_spawnattr_init(&mut attr) != 0 {
                return None;
            }
            // stdin, stdout and stderr on /dev/null: an orphan holding the
            // helper's stdout would keep `spawn_orphan`'s read from ending.
            let mut fa: libc::posix_spawn_file_actions_t = std::mem::zeroed();
            libc::posix_spawn_file_actions_init(&mut fa);
            for fd in 0..3 {
                libc::posix_spawn_file_actions_addopen(&mut fa, fd, null.as_ptr(), libc::O_RDWR, 0);
            }
            if suspended {
                libc::posix_spawnattr_setflags(&mut attr, libc::POSIX_SPAWN_START_SUSPENDED as _);
            }
            let rc = libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                &fa,
                &attr,
                argv.as_ptr(),
                envp.as_ptr(),
            );
            libc::posix_spawnattr_destroy(&mut attr);
            libc::posix_spawn_file_actions_destroy(&mut fa);
            (rc == 0).then_some(pid)
        }
    }

    /// Sends SIGKILL to every pid it holds when dropped, so a panic does not
    /// leave a stopped test process behind.
    #[cfg(target_os = "macos")]
    struct Reaper(Vec<i32>);

    #[cfg(target_os = "macos")]
    impl Drop for Reaper {
        fn drop(&mut self) {
            for pid in &self.0 {
                // SAFETY: kill(2) on a pid this test started.
                unsafe { libc::kill(*pid, libc::SIGKILL) };
            }
        }
    }

    /// Start an orphan of `kind` through a re-run of this binary and wait
    /// until it is stopped with PPID 1.
    #[cfg(target_os = "macos")]
    fn spawn_orphan(kind: &str, guard: &mut Reaper) -> i32 {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "sandbox::tests::sweep_orphan_helper",
                "--nocapture",
            ])
            .env(ORPHAN_ENV, kind)
            // Without it the re-run's own exit check kills its children
            // (test-support/hygiene.rs).
            .env("HYGIENE_SKIP", "1")
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let pid: i32 = text
            .lines()
            .find_map(|l| l.strip_prefix("orphan-pid="))
            .and_then(|p| p.trim().parse().ok())
            .unwrap_or_else(|| panic!("no pid from the helper: {text}"));
        assert!(pid > 1, "the helper did not start a {kind} process");
        guard.0.push(pid);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
        loop {
            let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
            // SAFETY: as in `stopped_since`.
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    (&mut info as *mut libc::proc_bsdinfo).cast(),
                    size,
                )
            };
            if got == size && info.pbi_ppid == 1 && info.pbi_status == libc::SSTOP {
                return pid;
            }
            if std::time::Instant::now() > deadline {
                unsafe { libc::kill(pid, libc::SIGKILL) };
                panic!(
                    "{kind} process {pid} not stopped with PPID 1: got {got}, ppid {}, status {}",
                    info.pbi_ppid, info.pbi_status
                );
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn sweep_kills_a_suspended_orphan_and_keeps_a_busy_one() {
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let mut guard = Reaper(Vec::new());
        let suspended = spawn_orphan("suspended", &mut guard);
        let busy = spawn_orphan("busy", &mut guard);
        let found = stopped_since(since, |p| p == suspended || p == busy);
        // Only this test's own processes, whatever the sweep decided.
        for pid in [suspended, busy] {
            unsafe { libc::kill(pid, libc::SIGKILL) };
        }
        let s = found
            .iter()
            .find(|s| s.pid == suspended)
            .expect("suspended found");
        let b = found.iter().find(|s| s.pid == busy).expect("busy found");
        assert!(s.cpu_ns > 0, "exec used no CPU time: {s:?}");
        assert!(s.killed, "suspended orphan kept: {s:?}");
        assert!(
            b.cpu_ns >= SWEEP_CPU_LIMIT_NS,
            "busy orphan used too little: {b:?}"
        );
        assert!(!b.killed, "busy orphan killed: {b:?}");
        let notes = sweep_notes(&found);
        assert!(
            notes
                .iter()
                .any(|n| n.contains("killed") && n.contains(&suspended.to_string()))
        );
        assert!(
            notes
                .iter()
                .any(|n| n.contains("50 ms of CPU time or more") && n.contains(&busy.to_string()))
        );
    }
}
