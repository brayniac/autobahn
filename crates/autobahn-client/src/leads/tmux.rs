//! The leads' own tmux server, on `<state_dir>/leads/tmux.sock`, behind
//! [`Mux`] so the loop is tested without tmux. Every call names the socket
//! with `-S`, so a person's own tmux server is never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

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

/// Which unit a pane's command runs in, as one read finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaneUnit {
    /// Not known: the pane or its process is gone, or this is not Linux.
    Unknown,
    /// The wrapper or `systemd-run` still runs: the command's unit is not
    /// final yet.
    Starting,
    /// The command runs in this unit; `None` when it has none of its own
    /// (it shares the tmux server's cgroup, whose journal is not the
    /// session's).
    Settled(Option<String>),
}

/// What a launch starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Launch {
    pub session: String,
    pub dir: PathBuf,
    pub env: Vec<(String, String)>,
    /// Variables removed from the command's environment, whatever the
    /// tmux server's own environment holds (AB-4113).
    pub unset: Vec<String>,
    pub argv: Vec<String>,
    /// The systemd scope to run the pane's command in, where the launch can
    /// start one (see [`wrapper_argv`]).
    pub unit: String,
    /// Extra `--property=` arguments for the scope, each one word
    /// (`--property=MemoryHigh=24576M`): the lead scope's memory bounds
    /// (`[host]`, AB-4231). Empty for none.
    pub props: Vec<String>,
}

/// The tmux operations the leads loop uses.
pub trait Mux {
    /// `tmux -V`.
    fn version(&self) -> Result<String>;
    fn pane(&self, session: &str) -> Pane;
    /// Names of the sessions on the socket.
    fn sessions(&self) -> Vec<String>;
    /// Start the session. It returns once tmux has started the pane; the
    /// pane's command reaches its unit later (see [`Mux::pane_unit`]).
    fn launch(&self, l: &Launch) -> Result<()>;
    /// The systemd unit the session's pane runs in, read once.
    fn pane_unit(&self, session: &str) -> PaneUnit;
    /// What systemd logged about an OOM kill in any of `units` since
    /// `since_ms`: `None` when nothing, or when the journal could not be
    /// read. It does not block the thread.
    fn oom(&self, units: &[String], since_ms: i64) -> impl Future<Output = Option<Oom>> + Send;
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
    /// How long a launch's tmux call may take; [`LAUNCH_TIMEOUT`] but in a
    /// test.
    pub launch_timeout: Duration,
}

/// How long the tmux call of a launch may take before it counts as failed.
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(10);

/// The platform's limit on a unix socket path, with its NUL.
pub const SOCKET_PATH_MAX: usize = if cfg!(target_os = "macos") { 104 } else { 108 };

/// How long a `systemd-run` or `journalctl` call may take before it counts
/// as failed.
const SYSTEMD_TIMEOUT: Duration = Duration::from_secs(10);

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
            launch_timeout: LAUNCH_TIMEOUT,
        }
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

    fn launch(&self, l: &Launch) -> Result<()> {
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
        // `-e` can only set a variable: an empty value is still set, and
        // left out, the server's own value is inherited. `env -u` removes
        // it for the command, in the lead's scope and without one.
        let mut argv = Vec::new();
        if !l.unset.is_empty() {
            argv.push("env".to_string());
            for v in &l.unset {
                argv.extend(["-u".to_string(), v.clone()]);
            }
            argv.push("--".to_string());
        }
        argv.extend(l.argv.iter().cloned());
        if wrap {
            c.args(wrapper_argv(&self.systemd_run, &l.unit, &l.props, &argv));
        } else {
            c.args(&argv);
        }
        // Bounded: the leads loop launches under `locks/host.lock` when
        // `[host]` gates (AB-4231), and a tmux that hangs would hold every
        // admission on the state directory. A launch that timed out may
        // still have started its session: kill it, so it is not left
        // running with no record (the next round would count it as a
        // session it does not know and leave it alone), and fail; the
        // round after launches again.
        let out = match crate::experiment::run_with_timeout(c, self.launch_timeout) {
            Ok(out) => out,
            Err(e) => {
                let mut k = self.cmd();
                k.args(["kill-session", "-t", &format!("={}", l.session)]);
                let _ = crate::experiment::run_with_timeout(k, self.launch_timeout);
                return Err(e).with_context(|| format!("running {}", self.bin.display()));
            }
        };
        if !out.status.success() {
            bail!(
                "tmux new-session: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn pane_unit(&self, session: &str) -> PaneUnit {
        if !cfg!(target_os = "linux") {
            return PaneUnit::Unknown;
        }
        let t = target(session);
        let Ok(out) = self.run(&[
            "list-panes",
            "-t",
            &t,
            "-F",
            "#{pane_dead} #{pane_pid} #{pid}",
        ]) else {
            return PaneUnit::Unknown;
        };
        let mut it = out.split_whitespace();
        let (Some("0"), Some(pid), Some(server)) = (it.next(), it.next(), it.next()) else {
            return PaneUnit::Unknown;
        };
        let read = |pid: &str, f: &str| std::fs::read(format!("/proc/{pid}/{f}")).ok();
        let Some(cgroup) = read(pid, "cgroup") else {
            return PaneUnit::Unknown;
        };
        let cmdline = read(pid, "cmdline").unwrap_or_default();
        // Between tmux's fork and its exec of the wrapper, the pane's pid
        // still shows the server's command line.
        let forked = cmdline.is_empty() || Some(&cmdline) == read(server, "cmdline").as_ref();
        if forked || still_starting(&cmdline, &self.systemd_run.display().to_string()) {
            return PaneUnit::Starting;
        }
        if read(server, "cgroup").as_ref() == Some(&cgroup) {
            return PaneUnit::Settled(None);
        }
        PaneUnit::Settled(unit_of_cgroup(&String::from_utf8_lossy(&cgroup)))
    }

    fn oom(&self, units: &[String], since_ms: i64) -> impl Future<Output = Option<Oom>> + Send {
        let units = units.to_vec();
        async move {
            if !cfg!(target_os = "linux") || units.is_empty() {
                return None;
            }
            let mut c = tokio::process::Command::new("journalctl");
            c.args(["--user", "--no-pager", "-q", "-o", "cat"]);
            c.arg(format!("--since=@{}", since_ms.div_euclid(1000)));
            for u in &units {
                c.arg("-u").arg(u);
            }
            c.stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .kill_on_drop(true);
            let out = tokio::time::timeout(SYSTEMD_TIMEOUT, c.output())
                .await
                .ok()?
                .ok()?;
            oom_in_journal(&String::from_utf8_lossy(&out.stdout))
        }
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
/// <systemd-run> <unit> <props> <argv>...`. `<props>` is the scope's extra
/// `--property=` arguments space-joined (the lead's memory bounds,
/// `[host]`, AB-4231), or empty; the wrapper word-splits it unquoted, which
/// is safe because each property is one word of configured digits. The
/// probe runs with the same properties, so a systemd that refuses one runs
/// the bare command (with the line naming why) rather than dying.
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
/// server's, by the clock: at most 10 s where the tmux server has
/// libsystemd mapped and a user bus in its environment (so it asks for a
/// scope), else at most 2 s (a Linux without systemd starts the lead after
/// those 2 s). It then tries the scope with `true`, in the tmux server's
/// environment, which is the one the lead gets (a user bus the service can
/// reach may be missing there), first with `--expand-environment=no` (whose
/// default for `--scope` a later systemd switches on, which would expand
/// `${...}` in the lead's prompt), then, for a systemd before 254 that does
/// not know the option, with `--quiet` again in its place. On success it
/// execs the command through `systemd-run --scope`, which execs it in turn:
/// the pane's pid and status are the command's. Otherwise it prints why to
/// the pane, one line, and execs the bare command.
const WRAPPER: &str = r#"s=2
if [ -n "$DBUS_SESSION_BUS_ADDRESS$XDG_RUNTIME_DIR" ] && grep -q libsystemd /proc/$PPID/maps 2>/dev/null; then
  s=10
fi
end=$(($(date +%s)+s))
while [ "$(date +%s)" -lt "$end" ] && [ "$(cat /proc/self/cgroup 2>/dev/null)" = "$(cat /proc/$PPID/cgroup 2>/dev/null)" ]; do
  sleep 0.02
done
run=$1 u=$2 m=$3
shift 3
t=
command -v timeout >/dev/null 2>&1 && t="timeout 10"
i=0
for x in --expand-environment=no --quiet; do
  i=$((i+1))
  if why=$($t "$run" --user --scope --quiet --collect "--unit=probe-$i-$u" --property=OOMPolicy=continue $m "$x" -- true </dev/null 2>&1); then
    exec "$run" --user --scope --quiet --collect "--unit=$u" --property=OOMPolicy=continue $m "$x" -- "$@"
  else
    r=$?
  fi
done
if [ -z "$why" ]; then
  why="systemd-run failed with status $r and no message"
  [ "$r" != 124 ] || why="systemd-run gave no answer within 10 s"
fi
echo "autobahn-client: no scope of its own with OOMPolicy=continue for this lead: $why" >&2
exec "$@"
"#;

/// The pane's argv on Linux: [`WRAPPER`] around `argv`, with `props` the
/// scope's extra `--property=` arguments.
pub fn wrapper_argv(
    systemd_run: &Path,
    unit: &str,
    props: &[String],
    argv: &[String],
) -> Vec<String> {
    let mut v = vec![
        "sh".to_string(),
        "-c".into(),
        WRAPPER.into(),
        WRAPPER_NAME.into(),
        systemd_run.display().to_string(),
        unit.into(),
        props.join(" "),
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
    // cmdline: 32 bytes, `sh -c <the start of WRAPPER>`, was seen (AB-3891,
    // journal).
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
    let place = match unit {
        Some(u) => format!("runs in {u}"),
        None => "has no systemd unit of its own".into(),
    };
    format!(
        "lead session {session} {place}, not in a scope of its own with OOMPolicy=continue \
         (started by a client without the scope wrapper, or systemd-run failed and the pane \
         says why), so an OOM kill of any process in it may stop the whole session"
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
        let v = wrapper_argv(Path::new("systemd-run"), &unit, &[], &argv);
        assert_eq!(&v[..2], ["sh", "-c"]);
        assert_eq!(v[3], WRAPPER_NAME);
        assert_eq!(&v[4..], ["systemd-run", &unit, "", "claude", "go on"]);
        let w = &v[2];
        assert!(w.contains("--property=OOMPolicy=continue"), "{w}");
        assert!(w.contains("/proc/$PPID/cgroup"), "{w}");
        assert!(w.contains("--expand-environment=no --quiet"), "{w}");
        assert!(w.contains("exec \"$@\""), "{w}");
        // The memory bounds of the lead's scope (`[host]`, AB-4231) ride in
        // `$3`, in the probe and the exec: `$m` sits between the policy
        // property and the `--expand-environment`/`--quiet` extra.
        let props: Vec<String> = vec![
            "--property=MemoryHigh=24576M".into(),
            "--property=MemoryMax=32768M".into(),
        ];
        let v = wrapper_argv(Path::new("systemd-run"), &unit, &props, &argv);
        assert_eq!(&v[4..6], ["systemd-run", &unit]);
        assert_eq!(
            v[6],
            "--property=MemoryHigh=24576M --property=MemoryMax=32768M"
        );
        assert_eq!(&v[7..], ["claude", "go on"]);
        assert_eq!(
            v[2].matches("--property=OOMPolicy=continue $m \"$x\"")
                .count(),
            2,
            "{}",
            v[2]
        );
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

    /// The wrapper, run with a stand-in for `systemd-run`: it says what went
    /// wrong, and still runs the command.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_wrapper_says_why_systemd_run_gave_no_scope() {
        let d = tempfile::tempdir().unwrap();
        // 124 is what `timeout` answers when it ended the command.
        for (body, want) in [
            ("exit 1", "systemd-run failed with status 1 and no message"),
            ("exit 124", "systemd-run gave no answer within 10 s"),
            ("echo no bus >&2; exit 1", "no bus"),
        ] {
            let run = d.path().join("run");
            crate::write_exe::write_exe(&run, &format!("#!/bin/sh\n{body}\n"));
            let out = Command::new("sh")
                .args(["-c", WRAPPER, WRAPPER_NAME])
                .arg(&run)
                .args(["u", "", "echo", "ran"])
                .output()
                .unwrap();
            let err = String::from_utf8_lossy(&out.stderr);
            assert!(
                err.trim_end().ends_with(&format!(": {want}")),
                "{body}: {err}"
            );
            assert_eq!(out.stdout, b"ran\n", "{body}");
        }
    }

    /// Skips a test that needs tmux and a user systemd, or fails it with
    /// `AUTOBAHN_TEST_SYSTEMD=1`, for a machine that has them
    /// (`test-support/skip.rs`).
    fn skip(why: &str) {
        crate::skip::skip(Some(crate::skip::SYSTEMD), why);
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

        /// Launch `cmd` in `session`; the unit asked for.
        fn launch(&self, session: &str, cmd: &str) -> String {
            self.launch_with(session, cmd, &[])
        }

        /// [`Server::launch`] with the scope's extra `--property=`
        /// arguments, which the wrapper puts after its own.
        fn launch_with(&self, session: &str, cmd: &str, props: &[&str]) -> String {
            let unit = scope_unit("TEST", &format!("{session}-{}", unique()));
            self.t
                .launch(&Launch {
                    session: session.into(),
                    dir: self.dir.path().into(),
                    env: vec![],
                    unset: vec![],
                    argv: vec!["sh".into(), "-c".into(), cmd.into()],
                    unit: unit.clone(),
                    props: props.iter().map(|p| p.to_string()).collect(),
                })
                .unwrap();
            unit
        }

        /// The pane's unit once it has settled, read every 50 ms for at
        /// most 60 s; `Unknown` when the pane is gone first.
        fn settled(&self, session: &str) -> PaneUnit {
            let start = std::time::Instant::now();
            loop {
                match self.t.pane_unit(session) {
                    PaneUnit::Starting if start.elapsed() < Duration::from_secs(60) => {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    u => return u,
                }
            }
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

    /// An executable `name` in `dir`, written by [`crate::write_exe`] so
    /// that no thread of this process holds it open for writing when it
    /// runs (ETXTBSY, AB-6180).
    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let p = dir.join(name);
        crate::write_exe::write_exe(&p, &format!("#!/bin/sh\n{body}\n"));
        p
    }

    /// N1 of the second AB-4231 review: a tmux that hangs fails the launch
    /// at the timeout, and the session it may have started is killed.
    #[test]
    fn a_launch_on_a_tmux_that_hangs_times_out() {
        let dir = tempfile::tempdir().unwrap();
        let calls = dir.path().join("calls");
        let bin = script(
            dir.path(),
            "tmux",
            &format!("echo \"$*\" >> {}; exec sleep 60", calls.display()),
        );
        let mut t = Tmux::new(bin, dir.path().join("t.sock"));
        t.launch_timeout = Duration::from_millis(500);
        let started = std::time::Instant::now();
        let err = t
            .launch(&Launch {
                session: "lead-AB".into(),
                dir: dir.path().into(),
                env: vec![],
                unset: vec![],
                argv: vec!["true".into()],
                unit: scope_unit("AB", "s"),
                props: vec![],
            })
            .unwrap_err();
        assert!(format!("{err:#}").contains("timed out"), "{err:#}");
        // The launch and the kill, each bounded.
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let calls = std::fs::read_to_string(&calls).unwrap();
        assert!(calls.contains("new-session"), "{calls}");
        assert!(calls.contains("kill-session -t =lead-AB"), "{calls}");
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
            let unit = s.launch("bare", "echo ran; sleep 1; exit 7");
            let got = s.settled("bare");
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
            assert!(
                matches!(&got, PaneUnit::Settled(u) if u.as_ref() != Some(&unit)),
                "{got:?}"
            );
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
        let unit = s.launch("nobus", "echo ran; sleep 1; exit 7");
        let got = s.settled("nobus");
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
        assert!(
            matches!(&got, PaneUnit::Settled(u) if u.as_ref() != Some(&unit)),
            "{got:?}"
        );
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
        let why = |session: &str| {
            format!(
                "{:?}: {}",
                s.t.pane(session),
                s.t.scrollback(session).unwrap_or_default().trim()
            )
        };
        let units: Vec<(String, String)> = (0..40)
            .map(|i| {
                let session = format!("race-{i}");
                let unit = s.launch(&session, "sleep 300");
                (session, unit)
            })
            .collect();
        for (session, unit) in &units {
            let got = s.settled(session);
            assert_eq!(
                got,
                PaneUnit::Settled(Some(unit.clone())),
                "{session}: {}",
                why(session)
            );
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

    /// AB-5451: with no tmux, the OOM test skips with one line naming it and
    /// the reason, and with `AUTOBAHN_TEST_SYSTEMD=1` it fails. Runs this
    /// binary again on that test, with a `PATH` that has only what the
    /// hygiene check needs (git and ps), so the machine is not changed.
    #[test]
    fn a_skip_fails_with_autobahn_test_systemd_and_prints_one_line_without() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let bin = tempfile::tempdir().unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        for tool in ["git", "ps"] {
            let found = path
                .split(':')
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.is_file())
                .unwrap_or_else(|| panic!("no {tool} on PATH"));
            std::os::unix::fs::symlink(found, bin.path().join(tool)).unwrap();
        }
        let name = "leads::tmux::tests::a_lead_scope_outlives_an_oom_kill_of_a_child";
        let var = crate::skip::SYSTEMD;
        let run = |set: bool| {
            let mut cmd = Command::new(std::env::current_exe().unwrap());
            cmd.args(["--exact", name])
                .env("PATH", bin.path())
                .env_remove(var);
            if set {
                cmd.env(var, "1");
            }
            let out = cmd.output().unwrap();
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            (out.status.success(), text)
        };
        let (ok, text) = run(true);
        assert!(!ok, "passed with {var}=1\n{text}");
        assert!(
            text.contains(&format!(
                "{var}=1, but {name} would skip: no tmux or python3"
            )),
            "{text}"
        );
        let (ok, text) = run(false);
        assert!(ok, "{text}");
        let lines = crate::skip::lines_in(&text);
        assert_eq!(
            lines,
            [format!("test skipped: {name}: no tmux or python3")],
            "{text}"
        );
    }

    /// A `systemd-run` before 254 does not know `--expand-environment`:
    /// the wrapper's second form still puts the lead in its scope.
    #[test]
    fn a_systemd_run_without_expand_environment_still_gives_the_scope() {
        if !cfg!(target_os = "linux") {
            return;
        }
        if !have("tmux", &["-V"]) {
            return skip("no tmux");
        }
        let s = Server::new(Some(
            "for a; do [ \"$a\" = --expand-environment=no ] && \
             { echo 'unrecognized option' >&2; exit 1; }; done; exec systemd-run \"$@\"",
        ));
        if let Err(why) = probe_scope(&s.t.systemd_run) {
            return skip(&why);
        }
        let unit = s.launch("old", "sleep 300");
        assert_eq!(
            s.settled("old"),
            PaneUnit::Settled(Some(unit)),
            "{}",
            s.t.scrollback("old").unwrap_or_default()
        );
    }

    /// How one run of the OOM scenario ([`oom_run`]) ended.
    #[derive(Debug)]
    enum OomRun {
        /// The shell outlived the child's kill and exited 7, and the
        /// journal has the kill.
        Passed,
        /// The kernel killed the shell as well, in a second kill: the pane
        /// ended with SIGKILL, and the journal has at least two kills in
        /// the scope and no stop of it for one. Not the scope's policy.
        SecondKill(String),
        /// The check failed; why.
        Failed(String),
        /// The scope's `memory.max` is not 200 MB.
        NoCap,
    }

    /// The OOM lines of `unit`'s user journal since `since_ms`: how many
    /// kills systemd logged, and whether it failed the unit for one.
    fn oom_lines(unit: &str, since_ms: i64) -> (usize, bool) {
        let out = Command::new("journalctl")
            .args(["--user", "--no-pager", "-q", "-o", "cat", "-u", unit])
            .arg(format!("--since=@{}", since_ms.div_euclid(1000)))
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output();
        let text = out
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
            .unwrap_or_default();
        (
            text.matches("killed by the OOM killer").count(),
            oom_in_journal(&text) == Some(Oom::Stopped),
        )
    }

    /// One run of the acceptance scenario (AB-3891): in a scope capped at
    /// 200 MB, a shell starts a child that asks for 400 MB, then exits 7.
    /// `props` go after the client's own scope options.
    fn oom_run(s: &Server, session: &str, props: &[&str]) -> OomRun {
        // The hog runs only in the capped scope: this machine runs other
        // work and is short of memory.
        let hog = "grep -q autobahn-lead-TEST /proc/self/cgroup || { echo not in the capped \
                   scope; exit 9; }; cg=$(sed -n 's/^0:://p' /proc/self/cgroup); \
                   [ \"$(cat \"/sys/fs/cgroup${cg}/memory.max\" 2>/dev/null)\" = 209715200 ] || \
                   { echo memory.max not 209715200; exit 10; }; \
                   python3 -c \"open('/proc/self/oom_score_adj', 'w')\
                   .write('1000'); bytearray(400 * 1024 * 1024)\"; echo child $?; sleep 1; \
                   exit 7";
        let since = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64;
        let unit = s.launch_with(session, hog, props);
        let pane = s.wait_dead(session);
        let screen = s.t.scrollback(session).unwrap_or_default();
        let dead = |status, signal| Pane::Dead { status, signal };
        if pane == dead(Some(10), None) {
            return OomRun::NoCap;
        }
        // The journal may lag the kill by a moment: read it until it has
        // a stop, or the kills this outcome needs, for at most 5 s.
        let want = if pane == dead(None, Some(9)) { 2 } else { 1 };
        let mut lines = (0, false);
        for _ in 0..50 {
            lines = oom_lines(&unit, since);
            if lines.1 || lines.0 >= want {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        // systemd logs a stop of the unit after the kill: wait for it a
        // little longer where the shell did not exit 7, so that a stop is
        // not taken for a second kill.
        if !lines.1 && pane != dead(Some(7), None) {
            std::thread::sleep(Duration::from_secs(2));
            let again = oom_lines(&unit, since);
            lines = (lines.0.max(again.0), again.1);
        }
        let (kills, stopped) = lines;
        let journal = format!("the journal of {unit}: {kills} kills, stopped {stopped}");
        // The client's own reader says the same of that journal.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let seen = rt.block_on(s.t.oom(std::slice::from_ref(&unit), since));
        let want = match (stopped, kills) {
            (true, _) => Some(Oom::Stopped),
            (false, 0) => None,
            _ => Some(Oom::Killed),
        };
        if seen != want {
            return OomRun::Failed(format!("Tmux::oom read {seen:?}; {journal}\n{screen}"));
        }
        if stopped {
            return OomRun::Failed(format!("systemd stopped the scope; {journal}\n{screen}"));
        }
        if pane == dead(None, Some(9)) && kills >= 2 {
            return OomRun::SecondKill(format!("{journal}\n{screen}"));
        }
        if pane != dead(Some(7), None) {
            return OomRun::Failed(format!("{pane:?}; {journal}\n{screen}"));
        }
        if !screen.contains("child 137") {
            return OomRun::Failed(format!("no child 137; {journal}\n{screen}"));
        }
        if kills == 0 {
            return OomRun::Failed(format!("no kill in {journal}\n{screen}"));
        }
        OomRun::Passed
    }

    /// The server of the OOM tests, with a `systemd-run` that caps the
    /// scope at 200 MB; why they skip where tmux, python3 or a user systemd
    /// that starts a scope is missing.
    fn oom_server() -> std::result::Result<Server, String> {
        if !have("tmux", &["-V"]) || !have("python3", &["-c", "pass"]) {
            return Err("no tmux or python3".into());
        }
        // The cap is the test's, added in front of the client's own options.
        let s = Server::new(Some(
            "exec systemd-run -p MemoryMax=200M -p MemorySwapMax=0 \"$@\"",
        ));
        probe_scope(&s.t.systemd_run)?;
        Ok(s)
    }

    /// How many times [`a_lead_scope_outlives_an_oom_kill_of_a_child`] runs
    /// the scenario when each run ends in a second kill.
    const OOM_TRIES: usize = 3;

    /// The acceptance run (AB-3891): a lead launched through the real tmux
    /// and systemd-run, in a scope capped at 200 MB, outlives the OOM kill
    /// of a child that asks for 400 MB, and the kill is found in the scope's
    /// journal. The child raises its own `oom_score_adj`, so it and not the
    /// lead's shell is the kernel's first victim. Under load the kernel can
    /// look again before the child's memory is freed and kill the shell
    /// too (AB-5504): a run that the journal shows as such a second kill,
    /// with no stop of the scope, is tried again, at most [`OOM_TRIES`]
    /// times in all. Skipped where tmux, a user systemd or python3 is
    /// missing, unless `AUTOBAHN_TEST_SYSTEMD=1`.
    #[test]
    fn a_lead_scope_outlives_an_oom_kill_of_a_child() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let s = match oom_server() {
            Ok(s) => s,
            Err(why) => return skip(&why),
        };
        for i in 1..=OOM_TRIES {
            match oom_run(&s, &format!("oom-{i}"), &[]) {
                OomRun::Passed => return,
                OomRun::NoCap => return skip("scope memory.max is not 209715200"),
                OomRun::Failed(why) => panic!("{why}"),
                OomRun::SecondKill(why) if i == OOM_TRIES => {
                    panic!("a second kill in each of {OOM_TRIES} runs; the last: {why}")
                }
                OomRun::SecondKill(why) => {
                    eprintln!("run {i} ended in a second kill, trying again: {why}");
                }
            }
        }
    }

    /// AB-5504: the check of [`a_lead_scope_outlives_an_oom_kill_of_a_child`]
    /// fails a scope whose OOM policy stops it, and does not take that for
    /// a second kill to try again. The test's property comes after the
    /// client's `OOMPolicy=continue`, so it is the one systemd keeps.
    #[test]
    fn the_oom_check_fails_a_scope_with_oom_policy_stop() {
        if !cfg!(target_os = "linux") {
            return;
        }
        let s = match oom_server() {
            Ok(s) => s,
            Err(why) => return skip(&why),
        };
        match oom_run(&s, "oom-stop", &["--property=OOMPolicy=stop"]) {
            OomRun::Failed(why) => assert!(why.contains("stopped the scope"), "{why}"),
            OomRun::NoCap => skip("scope memory.max is not 209715200"),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_long_socket_path_is_refused() {
        assert!(socket_problem(Path::new("/tmp/leads/tmux.sock")).is_none());
        let long = format!("/{}/tmux.sock", "x".repeat(SOCKET_PATH_MAX));
        assert!(socket_problem(Path::new(&long)).unwrap().contains("limit"));
    }
}
