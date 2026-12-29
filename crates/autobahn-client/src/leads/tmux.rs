//! The leads' own tmux server, on `<state_dir>/leads/tmux.sock`, behind
//! [`Mux`] so the loop is tested without tmux. Every call names the socket
//! with `-S`, so a person's own tmux server is never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// A pane's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    /// No such session.
    Missing,
    /// The command exited; `remain-on-exit` kept the pane. A command ended
    /// by a signal has no `status`, and `signal` names the signal.
    Dead {
        status: Option<i32>,
        signal: Option<i32>,
    },
    Alive,
}

/// What systemd logged about an OOM kill in a unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Oom {
    /// "A process of this unit has been killed by the OOM killer": the
    /// kernel killed a process in the unit, which need not be the lead.
    Killed,
    /// "Failed with result 'oom-kill'": systemd then stopped the whole unit
    /// (`OOMPolicy=stop`, the policy of tmux's own scopes).
    Stopped,
}

/// What a launch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub session: String,
    pub dir: PathBuf,
    pub env: Vec<(String, String)>,
    pub argv: Vec<String>,
    /// The systemd scope to run the pane's command in, where the launch can
    /// start one (see [`wrapper_argv`]).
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
    /// the pane has one of its own (not the tmux server's).
    fn launch(&self, l: &Launch) -> Result<Option<String>>;
    /// What systemd logged about an OOM kill in `unit`: `None` when nothing,
    /// or when the journal could not be read.
    fn oom(&self, unit: &str) -> Option<Oom>;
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
}

/// The platform's limit on a unix socket path, with its NUL.
pub const SOCKET_PATH_MAX: usize = if cfg!(target_os = "macos") { 104 } else { 108 };

/// How long a `systemd-run` or `journalctl` call may take before it counts
/// as failed.
const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a launch waits for the pane's command to reach its final unit:
/// the wrapper's own wait (up to 10 s) and its probe (up to 10 s), with
/// margin.
const SETTLE: Duration = Duration::from_secs(25);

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
        }
    }

    /// The unit the session's pane runs in once the wrapper is done with
    /// it: `expected` as soon as the pane is in it, else whatever unit the
    /// pane has when its pid no longer runs tmux (before its exec), the
    /// wrapper or `systemd-run`, and the wrapper did not start the command
    /// through `systemd-run` (`AUTOBAHN_LEAD_SCOPE`),
    /// or [`SETTLE`] has passed. `None` when the pane is gone, has no unit,
    /// or shares the tmux server's cgroup (that unit's journal is not the
    /// session's).
    fn settled_unit(&self, session: &str, expected: &str) -> Option<String> {
        let t = target(session);
        let pid = self
            .run(&["list-panes", "-t", &t, "-F", "#{pane_pid}"])
            .ok()?
            .trim()
            .to_string();
        let server_pid = self
            .run(&["display-message", "-p", "-t", &t, "#{pid}"])
            .ok()
            .map(|p| p.trim().to_string());
        let server = server_pid
            .as_ref()
            .and_then(|p| std::fs::read_to_string(format!("/proc/{p}/cgroup")).ok());
        // A pane's pid between tmux's fork and its exec of the wrapper
        // still shows the server's command line.
        let server_cmdline = server_pid
            .and_then(|p| std::fs::read(format!("/proc/{p}/cmdline")).ok())
            .unwrap_or_default();
        let run = self.systemd_run.display().to_string();
        let start = Instant::now();
        let cgroup = loop {
            let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
            if unit_of_cgroup(&cg).as_deref() == Some(expected) {
                return Some(expected.to_string());
            }
            if start.elapsed() >= SETTLE {
                break cg;
            }
            let cmdline = std::fs::read(format!("/proc/{pid}/cmdline")).unwrap_or_default();
            let forked = cmdline.is_empty() || cmdline == server_cmdline;
            // `systemd-run --scope` can exec the command a moment before
            // the pid shows in the scope's cgroup; the wrapper marks that
            // path in the command's environment.
            let scoped = || {
                let env = std::fs::read(format!("/proc/{pid}/environ")).unwrap_or_default();
                env.split(|b| *b == 0)
                    .any(|v| v == format!("AUTOBAHN_LEAD_SCOPE={expected}").as_bytes())
            };
            if !(forked || still_starting(&cmdline, &run) || scoped()) {
                let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
                let shown: String = String::from_utf8_lossy(&cmdline).chars().take(60).collect();
                tracing::debug!(
                    "leads: pane {pid} of {session} settled after {:?}: {} bytes, {} args, \
                     args[3] {:?}, {shown:?}",
                    start.elapsed(),
                    cmdline.len(),
                    args.len(),
                    args.get(3).map(|a| String::from_utf8_lossy(a).into_owned())
                );
                break cg;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // A last look, in case the move into the scope was only late.
        let mut cgroup = cgroup;
        let grace = Instant::now();
        while grace.elapsed() < Duration::from_secs(2) {
            if unit_of_cgroup(&cgroup).as_deref() == Some(expected) {
                return Some(expected.to_string());
            }
            std::thread::sleep(Duration::from_millis(50));
            match std::fs::read_to_string(format!("/proc/{pid}/cgroup")) {
                Ok(cg) => cgroup = cg,
                Err(_) => break,
            }
        }
        if unit_of_cgroup(&cgroup).as_deref() == Some(expected) {
            return Some(expected.to_string());
        }
        if server.as_deref() == Some(cgroup.as_str()) {
            return None;
        }
        unit_of_cgroup(&cgroup)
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
        // No systemd off Linux: the bare command, as it always was.
        let wrap = cfg!(target_os = "linux");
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
        if wrap {
            let extra = extra_option(&self.systemd_run);
            c.args(wrapper_argv(&self.systemd_run, &l.unit, extra, &l.argv));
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
        if !wrap {
            return Ok(None);
        }
        let unit = self.settled_unit(&l.session, &l.unit);
        if unit.as_deref() != Some(l.unit.as_str()) {
            tracing::info!("leads: {}", fallback_line(&l.session, unit.as_deref()));
        }
        Ok(unit)
    }

    fn oom(&self, unit: &str) -> Option<Oom> {
        if !cfg!(target_os = "linux") {
            return None;
        }
        let mut c = Command::new("journalctl");
        c.args(["--user", "--no-pager", "-q", "-o", "cat", "-u", unit]);
        let out = crate::experiment::run_with_timeout(c, SYSTEMD_TIMEOUT).ok()?;
        oom_in_journal(&String::from_utf8_lossy(&out.stdout))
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

/// A `#{pane_dead} #{pane_dead_status} #{pane_dead_signal}` line. tmux
/// gives a status for a command that exited and a signal for one a signal
/// ended, never both.
fn parse_pane(line: &str) -> Pane {
    let mut it = line.split(' ');
    match it.next().filter(|s| !s.is_empty()) {
        Some("1") => Pane::Dead {
            status: it.next().and_then(|s| s.parse().ok()),
            signal: it.next().and_then(|s| s.parse().ok()),
        },
        Some(_) => Pane::Alive,
        None => Pane::Missing,
    }
}

/// The scope a lead's command runs in: `autobahn-lead-<KEY>-<uuid>.scope`.
pub fn scope_unit(key: &str, session: &str) -> String {
    format!("autobahn-lead-{}-{session}.scope", key.to_ascii_uppercase())
}

/// `$0` of the wrapper, by which a launch tells the wrapper's pid from the
/// lead's.
const WRAPPER_NAME: &str = "autobahn-lead-scope";

/// The wrapper the pane runs on Linux: `sh -c WRAPPER autobahn-lead-scope
/// <systemd-run> <unit> <option> <argv>...`.
///
/// tmux puts each pane in a `tmux-spawn-*.scope`, and the user manager's
/// `DefaultOOMPolicy` is `stop`: an OOM kill of any process in the scope
/// (a build, a test) stops all of it, the lead with it (AB-3891). In a
/// scope of its own with `continue`, only the kernel's victim dies. The
/// property cannot be set on a running scope (`set-property` refuses it),
/// so the command starts in a new scope.
///
/// tmux asks systemd for its scope after the fork and does not wait for it,
/// so a `systemd-run` started at once can lose the pid back to tmux's
/// scope. The wrapper first waits until its cgroup is no longer the tmux
/// server's: at most 10 s where the tmux server has libsystemd mapped and
/// a user bus in its environment (so it asks for a scope), else at most
/// 2 s. It exports the number of 20 ms waits as `AUTOBAHN_LEAD_SCOPE_WAIT`.
/// It then tries the scope with `true`, in the tmux server's environment,
/// which is the one the lead gets (a user bus the service can reach may be
/// missing there). On success it exports the unit as `AUTOBAHN_LEAD_SCOPE`
/// and execs the command through `systemd-run --scope`, which execs it in
/// turn: the pane's pid and status are the command's. Otherwise it prints
/// why to the pane and execs the bare command.
const WRAPPER: &str = r#"n=0 m=100
if [ -n "$DBUS_SESSION_BUS_ADDRESS$XDG_RUNTIME_DIR" ] && grep -q libsystemd /proc/$PPID/maps 2>/dev/null; then
  m=500
fi
while [ "$n" -lt "$m" ] && [ "$(cat /proc/self/cgroup 2>/dev/null)" = "$(cat /proc/$PPID/cgroup 2>/dev/null)" ]; do
  sleep 0.02; n=$((n+1))
done
run=$1 u=$2 x=$3
shift 3
t=
command -v timeout >/dev/null 2>&1 && t="timeout 10"
export AUTOBAHN_LEAD_SCOPE_WAIT=$n
if why=$($t "$run" --user --scope --quiet --collect "--unit=probe-$u" --property=OOMPolicy=continue "$x" -- true </dev/null 2>&1); then
  export AUTOBAHN_LEAD_SCOPE="$u"
  exec "$run" --user --scope --quiet --collect "--unit=$u" --property=OOMPolicy=continue "$x" -- "$@"
fi
echo "autobahn-client: no scope of its own with OOMPolicy=continue for this lead (waited $n): $why" >&2
exec "$@"
"#;

/// The pane's argv on Linux: [`WRAPPER`] around `argv`. `extra` is one more
/// `systemd-run` option, from [`extra_option`].
pub fn wrapper_argv(systemd_run: &Path, unit: &str, extra: &str, argv: &[String]) -> Vec<String> {
    let mut v = vec![
        "sh".to_string(),
        "-c".into(),
        WRAPPER.into(),
        WRAPPER_NAME.into(),
        systemd_run.display().to_string(),
        unit.into(),
        extra.into(),
    ];
    v.extend(argv.iter().cloned());
    v
}

/// Whether a pid's `/proc/<pid>/cmdline` is still the wrapper or
/// `systemd-run`, before the exec of the lead's command.
fn still_starting(cmdline: &[u8], systemd_run: &str) -> bool {
    let args: Vec<&[u8]> = cmdline.split(|b| *b == 0).collect();
    // A `systemd_run` that is a script runs as `sh <script>` a moment, and
    // may exec another `systemd-run`.
    let name = |a: &[u8]| -> Vec<u8> { a.rsplit(|b| *b == b'/').next().unwrap_or(a).to_vec() };
    let ours = name(systemd_run.as_bytes());
    // A read during the exec of `sh` can return only the start of its
    // cmdline: 32 bytes, `sh -c n=0 m=100...`, was seen (AB-3891, journal).
    let name_at = WRAPPER_NAME.as_bytes();
    let wrapper_start = args.len() >= 3
        && args[0].ends_with(b"sh")
        && args[1] == b"-c"
        && !args[2].is_empty()
        && WRAPPER.as_bytes().starts_with(args[2]);
    wrapper_start
        || cmdline.windows(name_at.len()).any(|w| w == name_at)
        || args.iter().take(2).any(|a| {
            let n = name(a);
            n == ours || n == b"systemd-run"
        })
}

/// `--expand-environment=no` where `systemd_run` knows it (systemd 254 and
/// later): its default for `--scope` is to be switched on in a later
/// release, which would expand `${...}` in the lead's prompt. Else
/// `--quiet`, which the wrapper passes already, as a harmless filler.
fn extra_option(systemd_run: &Path) -> &'static str {
    let mut c = Command::new(systemd_run);
    c.arg("--version");
    let version = crate::experiment::run_with_timeout(c, SYSTEMD_TIMEOUT)
        .ok()
        .and_then(|o| systemd_version(&String::from_utf8_lossy(&o.stdout)));
    if version.is_some_and(|v| v >= 254) {
        "--expand-environment=no"
    } else {
        "--quiet"
    }
}

/// N of a `systemd N (...)` first line.
fn systemd_version(text: &str) -> Option<u32> {
    let first = text.lines().next()?;
    first
        .strip_prefix("systemd ")?
        .split(' ')
        .next()?
        .parse()
        .ok()
}

/// Whether `systemd_run` can start a user scope with `OOMPolicy=continue`
/// from this process's environment: it runs `true` in one, as the wrapper
/// does from the tmux server's. Never on a system without systemd.
pub fn probe_scope(systemd_run: &Path) -> std::result::Result<(), String> {
    if !cfg!(target_os = "linux") {
        return Err("not Linux".into());
    }
    let mut c = Command::new(systemd_run);
    c.args([
        "--user",
        "--scope",
        "--quiet",
        "--collect",
        &format!(
            "--unit=autobahn-lead-probe-{}-{}.scope",
            std::process::id(),
            unique()
        ),
        "--property=OOMPolicy=continue",
        "--",
        "true",
    ]);
    let out = crate::experiment::run_with_timeout(c, SYSTEMD_TIMEOUT)
        .map_err(|e| format!("running {}: {e:#}", systemd_run.display()))?;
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

/// The log line of a launch whose pane is not in its own scope: `unit` is
/// the one it is in, if any.
pub fn fallback_line(session: &str, unit: Option<&str>) -> String {
    let wher = match unit {
        Some(u) => format!("runs in {u}"),
        None => "has no systemd unit of its own".into(),
    };
    format!(
        "lead session {session} {wher}, not in a scope of its own with OOMPolicy=continue \
         (systemd-run could not start one from the tmux server's environment), so an OOM \
         kill of any process in it may stop the whole session"
    )
}

/// The unit of a `/proc/<pid>/cgroup` (cgroup v2): the last path
/// component, when it is a `.scope` or `.service`.
pub fn unit_of_cgroup(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|l| l.strip_prefix("0::"))?;
    let last = path.trim().rsplit('/').next()?;
    (last.ends_with(".scope") || last.ends_with(".service")).then(|| last.to_string())
}

/// What a unit's journal (`journalctl -o cat`) records of an OOM kill.
pub fn oom_in_journal(text: &str) -> Option<Oom> {
    if text.contains("Failed with result 'oom-kill'") {
        Some(Oom::Stopped)
    } else if text.contains("killed by the OOM killer") {
        Some(Oom::Killed)
    } else {
        None
    }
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
    use std::sync::{Arc, Mutex};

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
    fn a_pane_ended_by_a_signal_has_the_signal_and_no_status() {
        assert_eq!(parse_pane("0  "), Pane::Alive);
        let dead = |status, signal| Pane::Dead { status, signal };
        assert_eq!(parse_pane("1 7 "), dead(Some(7), None));
        assert_eq!(parse_pane("1  15"), dead(None, Some(15)));
        assert_eq!(parse_pane("1  "), dead(None, None));
        assert_eq!(parse_pane(""), Pane::Missing);
    }

    #[test]
    fn the_wrapper_runs_the_command_in_a_scope_with_oom_policy_continue() {
        let argv = vec!["claude".to_string(), "go on".to_string()];
        let unit = scope_unit("ab", "u-1");
        assert_eq!(unit, "autobahn-lead-AB-u-1.scope");
        let v = wrapper_argv(Path::new("systemd-run"), &unit, "--quiet", &argv);
        assert_eq!(&v[..2], ["sh", "-c"]);
        assert_eq!(v[3], WRAPPER_NAME);
        assert_eq!(
            &v[4..],
            ["systemd-run", &unit, "--quiet", "claude", "go on"]
        );
        let w = &v[2];
        assert!(w.contains("--property=OOMPolicy=continue"), "{w}");
        assert!(w.contains("/proc/$PPID/cgroup"), "{w}");
        assert!(w.contains("exec \"$@\""), "{w}");
        assert_eq!(
            systemd_version("systemd 257 (257.13-1~deb13u1)\n+PAM\n"),
            Some(257)
        );
        assert_eq!(systemd_version("nope\n"), None);
    }

    #[test]
    fn a_pid_is_starting_until_it_runs_the_command() {
        let c = |a: &[&str]| a.join("\0").into_bytes();
        let run = "systemd-run";
        assert!(still_starting(
            &c(&["sh", "-c", WRAPPER, WRAPPER_NAME, run]),
            run
        ));
        assert!(still_starting(&c(&[run, "--user", "--scope"]), run));
        assert!(still_starting(&c(&["/bin/sh", run, "--user"]), run));
        // A partial read during the exec.
        assert!(still_starting(&c(&["sh", "-c", &WRAPPER[..10]]), run));
        assert!(!still_starting(&c(&["sh", "-c", "sleep 30"]), run));
        assert!(still_starting(
            &c(&["/usr/bin/systemd-run", "-p"]),
            "/tmp/x/run"
        ));
        assert!(!still_starting(&c(&["claude", "go on"]), run));
        assert!(!still_starting(&c(&["sh", "-c", "x", "sh"]), run));
    }

    #[test]
    fn a_unit_is_read_from_a_cgroup_and_an_oom_kill_from_its_journal() {
        let cg = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/\
                  tmux-spawn-6e.scope\n";
        assert_eq!(unit_of_cgroup(cg).as_deref(), Some("tmux-spawn-6e.scope"));
        assert_eq!(unit_of_cgroup("0::/\n"), None);
        assert_eq!(unit_of_cgroup("1:name=systemd:/x.scope\n"), None);
        // As systemd 257 logs it (AB-3891): a scope with OOMPolicy=stop.
        assert_eq!(
            oom_in_journal(
                "A process of this unit has been killed by the OOM killer.\n\
                 Failed with result 'oom-kill'.\n"
            ),
            Some(Oom::Stopped)
        );
        // With OOMPolicy=continue.
        assert_eq!(
            oom_in_journal("A process of this unit has been killed by the OOM killer.\n"),
            Some(Oom::Killed)
        );
        assert_eq!(oom_in_journal("Started run-u1.scope.\n"), None);
    }

    /// Whether a skip of a test that needs tmux and a user systemd is a
    /// failure: `AUTOBAHN_TEST_SYSTEMD=1`, for a machine that has them.
    fn skip(why: &str) {
        if std::env::var_os("AUTOBAHN_TEST_SYSTEMD").is_some_and(|v| v == "1") {
            panic!("AUTOBAHN_TEST_SYSTEMD=1 but: {why}");
        }
        eprintln!("skipped: {why}");
    }

    fn have(p: &str, a: &[&str]) -> bool {
        Command::new(p)
            .args(a)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// A Tmux on a socket of its own under a temporary directory, whose
    /// server is killed when it is dropped.
    struct Server {
        t: Tmux,
        dir: tempfile::TempDir,
    }

    impl Server {
        fn new(systemd_run: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let mut t = Tmux::new("tmux".into(), dir.path().join("t.sock"));
            if let Some(body) = systemd_run {
                t.systemd_run = script(dir.path(), "systemd-run", body);
            }
            Self { t, dir }
        }

        fn launch(&self, session: &str, cmd: &str) -> (String, Option<String>) {
            let unit = scope_unit("TEST", &format!("{session}-{}", unique()));
            let got = self
                .t
                .launch(&Launch {
                    session: session.into(),
                    dir: self.dir.path().into(),
                    env: vec![],
                    argv: vec!["sh".into(), "-c".into(), cmd.into()],
                    unit: unit.clone(),
                })
                .unwrap();
            (unit, got)
        }

        /// The pane once it is dead with a status or signal, waiting at
        /// most 10 s: tmux can mark a pane dead a moment before it has
        /// reaped the command.
        fn wait_dead(&self, session: &str) -> Pane {
            let mut pane = Pane::Alive;
            for _ in 0..100 {
                pane = self.t.pane(session);
                let reaped = !matches!(
                    pane,
                    Pane::Alive
                        | Pane::Dead {
                            status: None,
                            signal: None
                        }
                );
                if reaped {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            pane
        }

        fn pane_cgroup(&self, session: &str) -> String {
            let pid = self
                .t
                .run(&["list-panes", "-t", &target(session), "-F", "#{pane_pid}"])
                .unwrap();
            std::fs::read_to_string(format!("/proc/{}/cgroup", pid.trim())).unwrap_or_default()
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.t.run(&["kill-server"]);
        }
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    }

    /// The `tracing` lines `f` logs.
    fn logged<R>(f: impl FnOnce() -> R) -> (R, String) {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let w = buf.clone();
        let sub = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(move || w.clone())
            .finish();
        let r = tracing::subscriber::with_default(sub, f);
        let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        (r, text)
    }

    #[test]
    fn without_systemd_or_the_property_the_launch_runs_the_bare_command() {
        let missing = Path::new("/nonexistent/systemd-run");
        let why = probe_scope(missing).unwrap_err();
        if !cfg!(target_os = "linux") {
            assert_eq!(why, "not Linux");
            return;
        }
        assert!(why.contains("/nonexistent/systemd-run"), "{why}");
        if !have("tmux", &["-V"]) {
            return skip("no tmux");
        }
        // No systemd-run, and an old systemd that does not know the
        // property for a scope.
        for body in [
            "exit 127",
            "echo 'Unknown assignment: OOMPolicy=continue' >&2; exit 1",
        ] {
            let s = Server::new(Some(body));
            let ((unit, got), log) = logged(|| s.launch("bare", "echo ran; exit 7"));
            let pane = s.wait_dead("bare");
            let screen = s.t.scrollback("bare").unwrap_or_default();
            assert_eq!(
                pane,
                Pane::Dead {
                    status: Some(7),
                    signal: None
                },
                "{screen}"
            );
            assert!(screen.contains("ran"), "{screen}");
            assert!(screen.contains("no scope of its own"), "{screen}");
            assert_ne!(got.as_deref(), Some(unit.as_str()));
            assert!(log.contains("lead session bare"), "{log}");
            assert!(log.contains("OOMPolicy=continue"), "{log}");
        }
    }

    /// The service's environment can reach the user manager while the tmux
    /// server's cannot: the wrapper's probe runs in the pane, so the lead
    /// runs bare rather than dying with status 1.
    #[test]
    fn a_tmux_server_without_a_user_bus_runs_the_bare_command() {
        if !cfg!(target_os = "linux") {
            return;
        }
        if !have("tmux", &["-V"]) {
            return skip("no tmux");
        }
        let s = Server::new(None);
        let ok = Command::new("tmux")
            .arg("-S")
            .arg(&s.t.socket)
            .args(["new-session", "-d", "-s", "keep", "sleep 600"])
            .env_remove("XDG_RUNTIME_DIR")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        let ((unit, got), log) = logged(|| s.launch("nobus", "echo ran; exit 7"));
        let pane = s.wait_dead("nobus");
        let screen = s.t.scrollback("nobus").unwrap_or_default();
        assert_eq!(
            pane,
            Pane::Dead {
                status: Some(7),
                signal: None
            },
            "{screen}"
        );
        assert!(screen.contains("ran"), "{screen}");
        assert!(screen.contains("no scope of its own"), "{screen}");
        assert_ne!(got.as_deref(), Some(unit.as_str()));
        assert!(log.contains("lead session nobus"), "{log}");
    }

    /// tmux asks systemd for its own scope without waiting (AB-3891): each
    /// of many launches must end in the client's scope and stay there.
    #[test]
    fn every_launch_ends_in_the_clients_scope() {
        if !cfg!(target_os = "linux") {
            return;
        }
        if !have("tmux", &["-V"]) {
            return skip("no tmux");
        }
        if let Err(why) = probe_scope(Path::new("systemd-run")) {
            return skip(&why);
        }
        let s = Server::new(None);
        let mut units = vec![];
        let why = |session: &str| {
            let pid =
                s.t.run(&["list-panes", "-t", &target(session), "-F", "#{pane_pid}"])
                    .unwrap_or_default();
            let env = std::fs::read(format!("/proc/{}/environ", pid.trim())).unwrap_or_default();
            let waited = env
                .split(|b| *b == 0)
                .find(|v| v.starts_with(b"AUTOBAHN_LEAD_SCOPE_WAIT="))
                .map(|v| String::from_utf8_lossy(v).into_owned());
            let cmdline =
                std::fs::read(format!("/proc/{}/cmdline", pid.trim())).unwrap_or_default();
            std::thread::sleep(Duration::from_secs(1));
            format!(
                "{:?} {waited:?} cmdline {:?}, a second later {:?}: {}",
                s.t.pane(session),
                String::from_utf8_lossy(&cmdline),
                unit_of_cgroup(&s.pane_cgroup(session)),
                s.t.scrollback(session).unwrap_or_default().trim()
            )
        };
        for i in 0..40 {
            let session = format!("race-{i}");
            let ((unit, got), log) = logged(|| s.launch(&session, "sleep 300"));
            if log.contains("n=0 m=") {
                eprintln!("ODD settle on the wrapper: {log}");
            }
            assert_eq!(
                got.as_deref(),
                Some(unit.as_str()),
                "launch {i}: {log} {}",
                why(&session)
            );
            units.push((session, unit));
        }
        std::thread::sleep(Duration::from_millis(500));
        for (session, unit) in &units {
            let cg = s.pane_cgroup(session);
            assert_eq!(
                unit_of_cgroup(&cg).as_deref(),
                Some(unit.as_str()),
                "{cg} {}",
                why(session)
            );
        }
    }

    /// The acceptance run (AB-3891): a lead launched through the real tmux
    /// and systemd-run, in a scope capped at 200 MB, outlives the OOM kill
    /// of a child that asks for 1 GB, and the kill is found in the scope's
    /// journal. The child raises its own `oom_score_adj`, so it and not the
    /// lead's shell is the kernel's victim. Skipped where tmux, a user
    /// systemd or python3 is missing, unless `AUTOBAHN_TEST_SYSTEMD=1`.
    #[test]
    fn a_lead_scope_outlives_an_oom_kill_of_a_child() {
        if !cfg!(target_os = "linux") {
            return;
        }
        if !have("tmux", &["-V"]) || !have("python3", &["-c", "pass"]) {
            return skip("no tmux or python3");
        }
        // The cap is the test's, added in front of the client's own options.
        let s = Server::new(Some(
            "exec systemd-run -p MemoryMax=200M -p MemorySwapMax=0 \"$@\"",
        ));
        if let Err(why) = probe_scope(&s.t.systemd_run) {
            return skip(&why);
        }
        let hog = "python3 -c \"open('/proc/self/oom_score_adj', 'w').write('1000'); \
                   bytearray(1024 * 1024 * 1024)\"; echo child $?; sleep 1; exit 7";
        let (unit, got) = s.launch("oom", hog);
        assert_eq!(got.as_deref(), Some(unit.as_str()));
        let pane = s.wait_dead("oom");
        let screen = s.t.scrollback("oom").unwrap_or_default();
        assert_eq!(
            pane,
            Pane::Dead {
                status: Some(7),
                signal: None
            },
            "{screen}"
        );
        assert!(screen.contains("child 137"), "{screen}");
        // The journal may lag the kill by a moment.
        let mut seen = None;
        for _ in 0..50 {
            seen = s.t.oom(&unit);
            if seen.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert_eq!(seen, Some(Oom::Killed), "the journal of {unit}");
    }

    #[test]
    fn a_long_socket_path_is_refused() {
        assert!(socket_problem(Path::new("/tmp/leads/tmux.sock")).is_none());
        let long = format!("/{}/tmux.sock", "x".repeat(SOCKET_PATH_MAX));
        assert!(socket_problem(Path::new(&long)).unwrap().contains("limit"));
    }
}
