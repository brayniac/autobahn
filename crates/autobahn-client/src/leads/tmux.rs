//! The leads' own tmux server, on `<state_dir>/leads/tmux.sock`, behind
//! [`Mux`] so the loop is tested without tmux. Every call names the socket
//! with `-S`, so a person's own tmux server is never touched.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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
    /// Variables removed from the command's environment, whatever the
    /// tmux server's own environment holds (AB-4113).
    pub unset: Vec<String>,
    pub argv: Vec<String>,
}

/// The tmux operations the leads loop uses.
pub trait Mux {
    /// `tmux -V`.
    fn version(&self) -> Result<String>;
    fn pane(&self, session: &str) -> Pane;
    /// Names of the sessions on the socket.
    fn sessions(&self) -> Vec<String>;
    fn launch(&self, l: &Launch) -> Result<()>;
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
            "#{pane_dead} #{pane_dead_status}",
        ]) else {
            return Pane::Missing;
        };
        let line = out.lines().next().unwrap_or_default();
        let mut it = line.split_whitespace();
        match it.next() {
            Some("1") => Pane::Dead(it.next().and_then(|s| s.parse().ok())),
            Some(_) => Pane::Alive,
            None => Pane::Missing,
        }
    }

    fn sessions(&self) -> Vec<String> {
        self.run(&["list-sessions", "-F", "#{session_name}"])
            .map(|o| o.lines().map(String::from).collect())
            .unwrap_or_default()
    }

    fn launch(&self, l: &Launch) -> Result<()> {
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
        // it for the command.
        if !l.unset.is_empty() {
            c.arg("env");
            for v in &l.unset {
                c.arg("-u").arg(v);
            }
            c.arg("--");
        }
        c.args(&l.argv);
        let out = c
            .output()
            .with_context(|| format!("running {}", self.bin.display()))?;
        if !out.status.success() {
            bail!(
                "tmux new-session: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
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
    fn a_long_socket_path_is_refused() {
        assert!(socket_problem(Path::new("/tmp/leads/tmux.sock")).is_none());
        let long = format!("/{}/tmux.sock", "x".repeat(SOCKET_PATH_MAX));
        assert!(socket_problem(Path::new(&long)).unwrap().contains("limit"));
    }
}
