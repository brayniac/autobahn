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
/// Where probe 4's unix socket listens: a short fixed path, because a unix
/// socket path must fit in 104 bytes and a state directory can be long.
/// The profile denies connecting to any socket under it.
pub fn socket_canary_dir(uid: u32) -> PathBuf {
    PathBuf::from(format!("/private/tmp/autobahn-canary-{uid}"))
}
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
         \x20 (remote unix-socket (path-prefix {sock_canary}))\n\
         \x20 (remote unix-socket (path-regex #\"^/private/var/run/com\\.apple\\.launchd\\.[^/]+/Listeners$\")))\n",
        ssh = q(&format!("{home}/.ssh")),
        canary = q(&canary),
        sock_canary = q(&socket_canary_dir(uid).display().to_string()),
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
// A job's sandbox: what dispatch prepares, and what the job's end removes.

/// The sandbox directory in the job's supervisor directory.
pub const SANDBOX_DIR: &str = "sandbox";
/// The profile file in [`SANDBOX_DIR`], which the worker runs under.
pub const PROFILE_FILE: &str = "worker.sb";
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

/// Added to a sandboxed worker's prompt: what it can and cannot reach.
pub const PROMPT_NOTE: &str = "\n\nThis worker runs in a macOS sandbox (AB-87). It cannot read \
     credential files (gcloud, aws and gh configuration, ssh keys and agents, the keychain, \
     token files), cannot write under the home directory, the client's state directory or \
     Homebrew outside this job's own directory, and cannot connect to services on this Mac \
     other than the autobahn server and the inference gateway. `gcloud`, `aws` and `gh` are \
     refused, and each refusal is reported to the process that started you; do not work \
     around a refusal. Remote hosts, including SystemsLab, are reachable over the network. \
     `CARGO_HOME` is this job's own, so the first build downloads its crates.\n\n\
     Git: commit on your task branch. You cannot create, move or delete other branches, tags \
     or remote-tracking refs, so `git fetch` updates only `FETCH_HEAD`, and you cannot push; \
     the process that started you pushes. Create other worktrees only at \
     `/private/tmp/claude-$(id -u)/$AUTOBAHN_WORKER/$AUTOBAHN_WORKER-<name>` on a branch named \
     `$AUTOBAHN_WORKER-<name>`; they and those branches are removed when the job ends. Do not \
     use `git stash`, whose ref is shared: use `git stash create` and `git stash apply <sha>`, \
     or a WIP commit.\n\n\
     `ps` and other setuid programs cannot run (use `pgrep`), and `open`, AppleScript and \
     other Apple Events are refused. If something the task needs is refused, name it in the \
     handoff's Open questions.\n";

/// What the supervisor needs of a sandboxed job, kept in `spec.json`
/// (which the worker cannot write).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxSpec {
    /// The profile text. The supervisor's commit of the worker's output
    /// runs under it (`sandbox-exec -p`), not under the file.
    pub profile: String,
    /// `supervisors/<id>/sandbox`.
    pub dir: PathBuf,
    /// The repository's common git directory.
    pub common: PathBuf,
    /// The job's scratch directory, `/private/tmp/claude-<uid>/<job id>`.
    pub scratch: PathBuf,
    /// When dispatch prepared the sandbox, in Unix seconds: the job-end
    /// sweep kills only stopped processes started after it.
    pub started_s: u64,
    /// Whether `<common>/packed-refs.lock` existed then.
    pub packed_refs_lock_before: bool,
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
    pub common: &'a Path,
    pub job_id: &'a str,
    pub branch: &'a str,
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

/// Single-quote `s` for sh.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Prepare job `input.job_id`'s sandbox and run the self-test. `Err`
/// refuses the dispatch; nothing outside the job's own directories has
/// been changed by then.
pub fn prepare_job(input: &JobInput) -> Result<Prepared> {
    if !Path::new(SANDBOX_EXEC).exists() {
        bail!("[isolation] is on for this job, and {SANDBOX_EXEC} does not exist on this machine");
    }
    let mut warnings = Vec::new();
    let home = canon("home directory", input.home)?;
    let state = canon("state directory", input.state_dir)?;
    let job_dir = canon("job directory", input.job_dir)?;
    let ctl = canon("supervisor directory", input.ctl_dir)?;
    let common = canon("common git directory", input.common)?;
    let dir = ctl.join(SANDBOX_DIR);
    let bin = dir.join(SHIM_DIR);
    let empty = dir.join("empty");
    for d in [&dir, &bin, &empty] {
        std::fs::create_dir_all(d).with_context(|| format!("creating {}", d.display()))?;
    }
    let client = check_path("client program", &canon("client program", input.client)?)?;

    // Refusal shims.
    let sock = dir.join(REFUSAL_SOCKET);
    if sock.as_os_str().len() >= 104 {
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
    env.push((
        "SCCACHE_SERVER_UDS".into(),
        path(&job_dir.join("sccache.sock")),
    ));
    env.push(("SCCACHE_DIR".into(), path(&job_dir.join("sccache"))));
    env.push(("SCCACHE_CONF".into(), path(&sccache_conf)));

    // The agent's own configuration directory.
    let mut claude_config = None;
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
        }
        _ => {}
    }

    // Ports on this Mac the worker may reach.
    let mut ports: Vec<u16> = input.port_grants.to_vec();
    ports.extend(url_port(input.server_url));
    if let Some(g) = env_get(input.env, "AUTOBAHN_GATEWAY_URL") {
        ports.extend(url_port(g));
    }
    let uid = unsafe { libc::getuid() };
    let mut read_grants = Vec::new();
    for g in input.read_grants {
        let g = match g.strip_prefix("~") {
            Ok(rest) => home.join(rest),
            Err(_) => g.clone(),
        };
        read_grants.push(g);
    }
    let program = which(input.program, old_path);
    let params = ProfileParams {
        home: home.clone(),
        state_dir: state.clone(),
        job_dir: job_dir.clone(),
        worktree: job_dir.join("worktree"),
        common: common.clone(),
        ctl_dir: ctl.clone(),
        sandbox_dir: dir.clone(),
        claude_config,
        program: program.and_then(|p| p.canonicalize().ok()),
        job_id: input.job_id.to_string(),
        branch: input.branch.to_string(),
        uid,
        ports,
        read_grants,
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
    let started_s = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(Prepared {
        program: SANDBOX_EXEC.to_string(),
        args,
        env,
        spec: SandboxSpec {
            profile,
            dir,
            packed_refs_lock_before: common.join("packed-refs.lock").exists(),
            common,
            scratch: PathBuf::from(format!("/private/tmp/claude-{uid}/{}", input.job_id)),
            started_s,
        },
        warnings,
    })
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
/// and the worktrees in it, the `<job id>-*` branches, a `packed-refs.lock`
/// it left, and stopped processes LaunchServices left for it. Returns notes
/// for the job's warnings. Git runs outside the sandbox with hooks off,
/// and never inside a worktree the worker made.
pub async fn cleanup_job(spec: &SandboxSpec, job_id: &str, repo_root: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    if spec.scratch.exists()
        && let Err(e) = std::fs::remove_dir_all(&spec.scratch)
    {
        notes.push(format!("removing {}: {e}", spec.scratch.display()));
    }
    if let Ok(repo) = crate::git::Repo::open(repo_root).await {
        let repo = repo.with_hooks_path(PathBuf::from("/dev/null"));
        let _ = repo.git(&["worktree", "prune"]).await;
        let pattern = format!("refs/heads/{job_id}-*");
        if let Ok(list) = repo
            .git(&["for-each-ref", "--format=%(refname:strip=2)", &pattern])
            .await
        {
            for b in list
                .lines()
                .filter(|b| b.starts_with(&format!("{job_id}-")))
            {
                if let Err(e) = repo.git(&["branch", "-D", "--", b]).await {
                    notes.push(format!("deleting the job's branch {b}: {e:#}"));
                }
            }
        }
    }
    notes.extend(remove_packed_refs_lock(spec));
    notes.extend(sweep_stopped(spec.started_s));
    notes
}

/// Remove `<common>/packed-refs.lock` when the job created it: absent at
/// the start, modified since, and untouched for 5 s (so not a lock git
/// outside the job holds right now).
fn remove_packed_refs_lock(spec: &SandboxSpec) -> Option<String> {
    let lock = spec.common.join("packed-refs.lock");
    if spec.packed_refs_lock_before {
        return None;
    }
    let m = std::fs::metadata(&lock).ok()?;
    let mtime = m
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    if mtime < spec.started_s {
        return None;
    }
    let age = std::time::SystemTime::now()
        .duration_since(m.modified().ok()?)
        .unwrap_or_default();
    if age < Duration::from_secs(5) {
        return Some(format!(
            "{} was written in the last 5 s and is left in place; if no git command is \
             running in that repository, remove it",
            lock.display()
        ));
    }
    match std::fs::remove_file(&lock) {
        Ok(()) => Some(format!(
            "removed {}, which the job left behind",
            lock.display()
        )),
        Err(e) => Some(format!("removing {}: {e}", lock.display())),
    }
}

/// One process the stopped-process sweep considered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stopped {
    pub pid: i32,
    pub path: String,
    pub killed: bool,
}

/// Kill this user's processes that are stopped, have PPID 1, started at or
/// after `since_s` and have used no CPU time: what a refused `open` leaves
/// (design doc, 2d and 4). Name every other stopped PPID-1 process started
/// since then without killing it.
pub fn sweep_stopped(since_s: u64) -> Vec<String> {
    let found = stopped_since(since_s);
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
            "stopped processes started during the job, not killed because they have used CPU \
             time: {}",
            kept.join(", ")
        ));
    }
    notes
}

#[cfg(target_os = "macos")]
fn stopped_since(since_s: u64) -> Vec<Stopped> {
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
    for pid in buf.into_iter().filter(|p| *p > 1) {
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
        let no_cpu = tgot == tsize && task.pti_total_user == 0 && task.pti_total_system == 0;
        let mut pbuf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let plen = unsafe { libc::proc_pidpath(pid, pbuf.as_mut_ptr().cast(), pbuf.len() as u32) };
        let path = match plen > 0 {
            true => String::from_utf8_lossy(&pbuf[..plen as usize]).into_owned(),
            false => "?".into(),
        };
        let killed = no_cpu && unsafe { libc::kill(pid, libc::SIGKILL) } == 0;
        out.push(Stopped { pid, path, killed });
    }
    out
}

#[cfg(not(target_os = "macos"))]
fn stopped_since(_since_s: u64) -> Vec<Stopped> {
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

/// `autobahn-client sandbox-probe <selftest dir> <port> <socket>
/// [--no-open]`: run
/// the probes and print one `PASS`/`FAIL` line each. Under the profile every
/// probe passes; outside it, probes 1-7 fail. `--no-open` skips probe 6's
/// app launch (for a control run outside the sandbox).
pub fn probe_main(args: &[String]) -> i32 {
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
