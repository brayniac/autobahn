//! The leads' own tmux server, on `<state_dir>/leads/tmux.sock`, behind
//! [`Mux`] so the loop is tested without tmux. Every call names the socket
//! with `-S`, so a person's own tmux server is never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};

/// A pane's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// No such session.
    Missing,
    /// The command exited; `remain-on-exit` kept the pane.
    Dead(Option<i32>),
    Alive,
}

/// What a launch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub session: String,
    pub dir: PathBuf,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
    /// The systemd scope to run the pane's command in, where the launch can
    /// ask for one (see [`scope_argv`]).
    pub unit: String,
}

/// The tmux operations the leads loop uses.
pub trait Mux {
    /// `tmux -V`.
    fn version(&self) -> Result<String>;
    fn pane(&self, session: &str) -> Pane;
    /// Names of the sessions on the socket.
    fn sessions(&self) -> Vec<String>;
    /// Start the session. Returns the systemd unit its pane runs in, when
    /// known.
    fn launch(&self, l: &Launch) -> Result<Option<String>>;
    /// Whether systemd logged an OOM kill in `unit`.
    fn oom_killed(&self, unit: &str) -> bool;
    /// The visible screen.
    fn screen(&self, session: &str) -> Result<String>;
    /// The whole scrollback.
    fn scrollback(&self, session: &str) -> Result<String>;
    /// Type `text` literally, then Enter.
    fn type_line(&self, session: &str, text: &str) -> Result<()>;
    fn kill(&self, session: &str) -> Result<()>;
}

/// The real tmux.
#[derive(Debug, Clone)]
pub struct Tmux {
    pub bin: PathBuf,
    pub socket: PathBuf,
    /// `systemd-run`, which puts a lead's command in a scope of its own.
    pub systemd_run: PathBuf,
    /// Whether `systemd-run --user --scope -p OOMPolicy=continue` works
    /// here, asked once at the first launch.
    scope_ok: OnceLock<bool>,
}

/// The platform's limit on a unix socket path, with its NUL.
pub const SOCKET_PATH_MAX: usize = if cfg!(target_os = "macos") { 104 } else { 108 };

/// Why `socket` cannot be a unix socket path here, if it cannot.
pub fn socket_problem(socket: &Path) -> Option<String> {
    let n = socket.as_os_str().len();
    (n >= SOCKET_PATH_MAX).then(|| {
        format!(
            "the leads' tmux socket {} is {n} bytes, over this platform's unix socket limit of \
             {} bytes; use a shorter state directory (--state-dir or AUTOBAHN_STATE_DIR)",
            socket.display(),
            SOCKET_PATH_MAX - 1
        )
    })
}

impl Tmux {
    pub fn new(bin: PathBuf, socket: PathBuf) -> Self {
        Self {
            bin,
            socket,
            systemd_run: "systemd-run".into(),
            scope_ok: OnceLock::new(),
        }
    }

    /// Whether a launch wraps its command in [`scope_argv`]. Off the first
    /// time it fails, with a log line; never on a system without systemd.
    fn scoped(&self) -> bool {
        *self
            .scope_ok
            .get_or_init(|| match probe_scope(&self.systemd_run) {
                Ok(()) => true,
                Err(why) => {
                    if cfg!(target_os = "linux") {
                        tracing::info!("leads: {}", fallback_line(&why));
                    }
                    false
                }
            })
    }

    /// The systemd unit of the session's pane process, from its cgroup.
    fn pane_unit(&self, session: &str) -> Option<String> {
        let pid = self
            .run(&["list-panes", "-t", &target(session), "-F", "#{pane_pid}"])
            .ok()?;
        let cg = std::fs::read_to_string(format!("/proc/{}/cgroup", pid.trim())).ok()?;
        unit_of_cgroup(&cg)
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(&self.bin);
        c.arg("-S").arg(&self.socket);
        c.stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Result<String> {
        let out = self
            .cmd()
            .args(args)
            .output()
            .with_context(|| format!("running {}", self.bin.display()))?;
        if !out.status.success() {
            bail!(
                "tmux {}: {}",
                args.first().unwrap_or(&""),
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

/// An exact-match target for a session's pane.
fn target(session: &str) -> String {
    format!("={session}:")
}

impl Mux for Tmux {
    fn version(&self) -> Result<String> {
        let out = Command::new(&self.bin)
            .arg("-V")
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("running {} -V", self.bin.display()))?;
        if !out.status.success() {
            bail!("{} -V failed", self.bin.display());
        }
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    }

    fn pane(&self, session: &str) -> Pane {
        let Ok(out) = self.run(&[
            "list-panes",
            "-t",
            &target(session),
            "-F",
            "#{pane_dead} #{pane_dead_status} #{pane_dead_signal}",
        ]) else {
            return Pane::Missing;
        };
        parse_pane(out.lines().next().unwrap_or_default())
    }

    fn sessions(&self) -> Vec<String> {
        self.run(&["list-sessions", "-F", "#{session_name}"])
            .map(|o| o.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    fn launch(&self, l: &Launch) -> Result<Option<String>> {
        let scoped = self.scoped();
        if let Some(dir) = self.socket.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // One tmux call: the options are set on the server before the
        // session exists, so a command that exits at once still leaves its
        // pane (remain-on-exit) and its scrollback.
        let mut c = self.cmd();
        c.args(["start-server", ";"]);
        c.args(["set-option", "-g", "remain-on-exit", "on", ";"]);
        c.args(["set-option", "-g", "history-limit", "100000", ";"]);
        c.args([
            "new-session",
            "-d",
            "-s",
            &l.session,
            "-x",
            "200",
            "-y",
            "50",
        ]);
        c.arg("-c").arg(&l.dir);
        for (k, v) in &l.env {
            c.arg("-e").arg(format!("{k}={v}"));
        }
        c.arg("--");
        if scoped {
            c.args(scope_argv(&self.systemd_run, &l.unit, &l.argv));
        } else {
            c.args(&l.argv);
        }
        let out = c
            .output()
            .with_context(|| format!("running {}", self.bin.display()))?;
        if !out.status.success() {
            bail!(
                "tmux new-session: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        if scoped {
            return Ok(Some(l.unit.clone()));
        }
        // tmux built with systemd support puts the pane in a
        // `tmux-spawn-*.scope` of its own, before the command runs.
        Ok(self.pane_unit(&l.session))
    }

    fn oom_killed(&self, unit: &str) -> bool {
        if !cfg!(target_os = "linux") {
            return false;
        }
        Command::new("journalctl")
            .args(["--user", "--no-pager", "-q", "-o", "cat", "-u", unit])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .is_ok_and(|o| oom_in_journal(&String::from_utf8_lossy(&o.stdout)))
    }

    fn screen(&self, session: &str) -> Result<String> {
        self.run(&["capture-pane", "-p", "-t", &target(session)])
    }

    fn scrollback(&self, session: &str) -> Result<String> {
        self.run(&[
            "capture-pane",
            "-p",
            "-S",
            "-",
            "-E",
            "-",
            "-t",
            &target(session),
        ])
    }

    fn type_line(&self, session: &str, text: &str) -> Result<()> {
        let t = target(session);
        self.run(&["send-keys", "-t", &t, "-l", text])?;
        self.run(&["send-keys", "-t", &t, "Enter"])?;
        Ok(())
    }

    fn kill(&self, session: &str) -> Result<()> {
        self.run(&["kill-session", "-t", &format!("={session}")])
            .map(|_| ())
    }
}

/// A `#{pane_dead} #{pane_dead_status} #{pane_dead_signal}` line. A pane
/// ended by a signal has no status; it is reported as a shell would, 128
/// plus the signal, so a stop by systemd (SIGTERM) reads 143.
fn parse_pane(line: &str) -> Pane {
    let mut it = line.split(' ');
    match it.next().filter(|s| !s.is_empty()) {
        Some("1") => {
            let status = it.next().and_then(|s| s.parse().ok());
            let signal = it.next().and_then(|s| s.parse::<i32>().ok());
            Pane::Dead(status.or(signal.map(|n| 128 + n)))
        }
        Some(_) => Pane::Alive,
        None => Pane::Missing,
    }
}

/// The scope a lead's command runs in: `autobahn-lead-<KEY>-<uuid>.scope`.
pub fn scope_unit(key: &str, session: &str) -> String {
    format!("autobahn-lead-{}-{session}.scope", key.to_ascii_uppercase())
}

/// `argv` run in a transient user scope `unit` with `OOMPolicy=continue`.
///
/// tmux puts each pane in a `tmux-spawn-*.scope`, and the user manager's
/// `DefaultOOMPolicy` is `stop`: an OOM kill of any process in the scope
/// (a build, a test) stops all of it, the lead with it (AB-3891). With
/// `continue` the kernel's victim alone dies. The property cannot be set
/// on a running scope (`set-property` refuses it), so the command starts in
/// a new scope; `systemd-run --scope` execs `argv`, so the pane's status
/// is the command's.
pub fn scope_argv(systemd_run: &Path, unit: &str, argv: &[String]) -> Vec<String> {
    let mut v = vec![
        systemd_run.display().to_string(),
        "--user".into(),
        "--scope".into(),
        "--quiet".into(),
        "--collect".into(),
        format!("--unit={unit}"),
        "--property=OOMPolicy=continue".into(),
        "--".into(),
    ];
    v.extend(argv.iter().cloned());
    v
}

/// Whether `systemd_run` can start a user scope with `OOMPolicy=continue`:
/// it runs `true` in one. Never on a system without systemd.
pub fn probe_scope(systemd_run: &Path) -> std::result::Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("not Linux".into());
    }
    let argv = scope_argv(
        systemd_run,
        &format!(
            "autobahn-lead-probe-{}-{}.scope",
            std::process::id(),
            unique()
        ),
        &["true".into()],
    );
    let out = Command::new(&argv[0])
        .args(&argv[1..])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("running {}: {e}", systemd_run.display()))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "{} --user --scope -p OOMPolicy=continue failed ({}): {}",
            systemd_run.display(),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

/// A part of a unit name no other call uses: a scope's name can be taken
/// until systemd has collected the last one.
fn unique() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{ns:x}-{n}")
}

/// The log line of a launch that falls back to the bare command.
pub fn fallback_line(why: &str) -> String {
    format!(
        "lead sessions start without a scope of their own with OOMPolicy=continue, so an \
         OOM kill of any process in a pane may stop the whole session: {why}"
    )
}

/// The unit of a `/proc/<pid>/cgroup` (cgroup v2): the last path
/// component, when it is a `.scope` or `.service`.
pub fn unit_of_cgroup(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let last = path.trim().rsplit('/').next()?;
    (last.ends_with(".scope") || last.ends_with(".service")).then(|| last.to_string())
}

/// Whether a unit's journal (`journalctl -o cat`) records an OOM kill.
pub fn oom_in_journal(text: &str) -> bool {
    text.lines().any(|l| {
        l.contains("killed by the OOM killer") || l.contains("Failed with result 'oom-kill'")
    })
}

/// Whether a screen shows the agent CLI waiting for input: a prompt marker
/// (`>` or `❯`, alone or inside the input box) on one of its last lines,
/// and no sign of a turn in progress ("esc to interrupt").
pub fn at_prompt(screen: &str) -> bool {
    if screen.contains("esc to interrupt") {
        return false;
    }
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|l| !l.trim().is_empty())
        .collect();
    lines.iter().rev().take(12).any(|l| {
        let t = l.trim_start_matches(|c: char| c.is_whitespace() || c == '│' || c == '|');
        t.starts_with('>') || t.starts_with('❯')
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_is_seen_only_without_a_turn_running() {
        assert!(at_prompt(
            "hello\n╭────╮\n│ > \n╰────╯\n  ? for shortcuts\n"
        ));
        assert!(at_prompt("done\n❯ \n"));
        assert!(!at_prompt("✻ Thinking… (esc to interrupt)\n│ > \n"));
        assert!(!at_prompt("working\n"));
    }

    #[test]
    fn a_pane_ended_by_a_signal_reads_as_128_plus_the_signal() {
        assert_eq!(parse_pane("0  "), Pane::Alive);
        assert_eq!(parse_pane("1 7 "), Pane::Dead(Some(7)));
        assert_eq!(parse_pane("1  15"), Pane::Dead(Some(143)));
        assert_eq!(parse_pane("1  "), Pane::Dead(None));
        assert_eq!(parse_pane(""), Pane::Missing);
    }

    #[test]
    fn the_scope_runs_the_command_with_oom_policy_continue() {
        let argv = vec!["claude".to_string(), "go on".to_string()];
        let unit = scope_unit("ab", "u-1");
        assert_eq!(unit, "autobahn-lead-AB-u-1.scope");
        let v = scope_argv(Path::new("systemd-run"), &unit, &argv);
        assert_eq!(v[0], "systemd-run");
        assert!(v.contains(&"--scope".to_string()));
        assert!(v.contains(&"--user".to_string()));
        assert!(v.contains(&"--property=OOMPolicy=continue".to_string()));
        assert!(v.contains(&format!("--unit={unit}")));
        assert_eq!(&v[v.len() - 3..], ["--", "claude", "go on"]);
    }

    #[test]
    fn a_unit_is_read_from_a_cgroup_and_an_oom_kill_from_its_journal() {
        let cg = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                  tmux-spawn-6e.scope\n";
        assert_eq!(unit_of_cgroup(cg).as_deref(), Some("tmux-spawn-6e.scope"));
        assert_eq!(unit_of_cgroup("0::/\n"), None);
        assert_eq!(unit_of_cgroup("1:name=systemd:/x.scope\n"), None);
        // As systemd 257 logs it (AB-3891).
        assert!(oom_in_journal(
            "A process of this unit has been killed by the OOM killer.\n\
             Failed with result 'oom-kill'.\n"
        ));
        assert!(!oom_in_journal("Started run-u1.scope.\n"));
    }

    /// A Tmux whose systemd-run is `systemd_run`, on a socket under `dir`.
    fn tmux_in(dir: &Path, systemd_run: PathBuf) -> Tmux {
        let mut t = Tmux::new("tmux".into(), dir.join("t.sock"));
        t.systemd_run = systemd_run;
        t
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    #[test]
    fn without_systemd_or_the_property_the_launch_runs_the_bare_command() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmux_in(tmp.path(), tmp.path().join("no-systemd-run"));
        let why = probe_scope(&missing.systemd_run).unwrap_err();
        assert!(!missing.scoped());
        // An old systemd that does not know the property for a scope.
        let refuses = script(
            tmp.path(),
            "systemd-run",
            "echo 'Unknown assignment: OOMPolicy=continue' >&2; exit 1",
        );
        let old = tmux_in(tmp.path(), refuses);
        let why_old = probe_scope(&old.systemd_run).unwrap_err();
        assert!(!old.scoped());
        if cfg!(target_os = "linux") {
            assert!(why.contains("no-systemd-run"), "{why}");
            assert!(why_old.contains("Unknown assignment"), "{why_old}");
            let line = fallback_line(&why_old);
            assert!(line.contains("OOMPolicy=continue"), "{line}");
            assert!(line.contains("Unknown assignment"), "{line}");
        } else {
            assert_eq!(why, "not Linux");
        }
    }

    /// The acceptance run (AB-3891): a lead launched through the real tmux
    /// and systemd-run, in a scope capped at 100 MB, outlives the OOM kill
    /// of a child that asks for 300 MB, and the kill is found in the
    /// scope's journal. Skipped where tmux, a user systemd or python3 is
    /// missing.
    #[test]
    fn a_lead_scope_outlives_an_oom_kill_of_a_child() {
        let tmp = tempfile::tempdir().unwrap();
        let have = |p: &str, a: &[&str]| {
            Command::new(p)
                .args(a)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        };
        if !have("tmux", &["-V"]) || !have("python3", &["-c", "pass"]) {
            eprintln!("skipped: no tmux or python3");
            return;
        }
        // The cap is the test's, added in front of the client's own options.
        let capped = script(
            tmp.path(),
            "systemd-run",
            "exec systemd-run -p MemoryMax=100M -p MemorySwapMax=0 \"$@\"",
        );
        let t = tmux_in(tmp.path(), capped);
        if let Err(why) = probe_scope(&t.systemd_run) {
            eprintln!("skipped: {why}");
            return;
        }
        let session = format!("oom-{}", std::process::id());
        let unit = scope_unit("TEST", &format!("{session}-{}", unique()));
        let hog = "python3 -c 'bytearray(300 * 1024 * 1024)'; \
                   echo child $?; sleep 1; exit 7";
        let got = t
            .launch(&Launch {
                session: session.clone(),
                dir: tmp.path().into(),
                env: vec![],
                argv: vec!["sh".into(), "-c".into(), hog.into()],
                unit: unit.clone(),
            })
            .unwrap();
        assert_eq!(got.as_deref(), Some(unit.as_str()));
        let mut pane = Pane::Alive;
        for _ in 0..100 {
            pane = t.pane(&session);
            if pane != Pane::Alive {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        let screen = t.scrollback(&session).unwrap_or_default();
        let _ = t.run(&["kill-server"]);
        assert_eq!(pane, Pane::Dead(Some(7)), "{screen}");
        assert!(screen.contains("child 137"), "{screen}");
        // The journal may lag the kill by a moment.
        let mut seen = false;
        for _ in 0..50 {
            seen = t.oom_killed(&unit);
            if seen {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        assert!(seen, "no OOM kill in the journal of {unit}");
    }

    #[test]
    fn a_long_socket_path_is_refused() {
        assert!(socket_problem(Path::new("/tmp/leads/tmux.sock")).is_none());
        let long = format!("/{}/tmux.sock", "x".repeat(SOCKET_PATH_MAX));
        assert!(socket_problem(Path::new(&long)).unwrap().contains("limit"));
    }
}
