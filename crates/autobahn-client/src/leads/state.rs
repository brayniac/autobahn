//! What the leads loop keeps on disk for each project, under
//! `<state_dir>/leads/<KEY>/`, so it survives a config change and a service
//! restart (design `design/lead-sessions-in-tmux`, section 2):
//!
//! - `current`: the running session (uuid, start time, argv) and how far its
//!   wind-down has gone;
//! - `launches`: the launch times of the last two UTC days, for the daily
//!   cap;
//! - `deaths`: the consecutive death count and the next allowed launch;
//! - `last_end`: when the last session ended and whether it was clean;
//! - `question`: the owner question the client asked after 3 deaths;
//! - `disabled`: the owner answered "disable" (removed by `leads reset`);
//! - `stop`: `leads stop` asked for a wind-down;
//! - `reserve`: the loop keeps the day's last launch for new demand
//!   (AB-4263), for `leads` to show.
//!
//! Only the debounce counter is kept in memory.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// One UTC day in ms.
pub const DAY_MS: i64 = 24 * 3600 * 1000;

/// The socket of the leads' own tmux server.
pub fn socket(state_dir: &Path) -> PathBuf {
    root(state_dir).join("tmux.sock")
}

/// `<state_dir>/leads`.
pub fn root(state_dir: &Path) -> PathBuf {
    state_dir.join("leads")
}

/// The tmux session name of `key`'s lead.
pub fn session_name(key: &str) -> String {
    format!("lead-{}", key.to_ascii_uppercase())
}

/// A running (or ended, not yet classified) session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Current {
    /// `AUTOBAHN_LEAD_SESSION`.
    pub session: String,
    pub started_ms: i64,
    pub argv: Vec<String>,
    /// The client id it was launched with.
    pub client: String,
    /// The `[subscriptions]` entry the session was launched under (the
    /// launch routing's choice among `[leads] subscriptions`, AB-3041),
    /// also in its environment as `AUTOBAHN_LEAD_SUBSCRIPTION`; `dispatch`
    /// confines the session to workers on it or local ones (AB-3126).
    /// `None`: launched under none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription: Option<String>,
    /// Why the launch routing chose that subscription (AB-3041), so the
    /// record of a launch names the pool and the reason.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscription_reason: Option<String>,
    /// The `CLAUDE_CONFIG_DIR` the launch set (the chosen subscription's
    /// profile, AB-3041, else the service's own), where the session's
    /// transcript is. `None`: the launch set none, so the CLI's default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
    /// The lead's own claim converted the launch reservation into the lease.
    #[serde(default)]
    pub converted: bool,
    /// The tasks the server's demand reasons named, of any kind, when the
    /// session was launched (AB-4867), sorted. `None` in a record written
    /// before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_for: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wind_down: Option<WindDown>,
    /// When the client typed `/exit` into a session that had released its
    /// lease and sat at its prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_sent_ms: Option<i64>,
    /// When the client typed the suspend instruction into a session that
    /// released its lease without a suspend handoff doc (AB-3818), instead
    /// of `/exit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suspend_nudge_ms: Option<i64>,
    /// When the client typed `/exit` into a session that wrote its
    /// suspend handoff doc after its lease expired and sat at its prompt,
    /// so its `release_lead` was refused (AB-4334). Such a session ends
    /// clean like a released one. Cleared if it claims the lease again.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_lease_exit_ms: Option<i64>,
    /// The systemd unit the pane runs in, as the last round read it: the
    /// `autobahn-lead-*.scope` the client asked for, or tmux's own
    /// `tmux-spawn-*.scope` (AB-3891).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unit: Option<String>,
    /// Set when the session is gone and its end not yet classified (the
    /// server could not be asked).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<Ended>,
}

/// A wind-down the client started.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindDown {
    pub reason: String,
    pub since_ms: i64,
    /// When the suspend instruction was typed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sent_ms: Option<i64>,
}

/// How a session ended, before it is classified.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ended {
    pub at_ms: i64,
    /// `#{pane_dead_status}`; none when the session vanished or was killed.
    #[serde(default)]
    pub status: Option<i32>,
    /// Why the client ended it, if it did.
    #[serde(default)]
    pub killed: Option<String>,
    /// The saved scrollback.
    #[serde(default)]
    pub log: Option<PathBuf>,
    /// It was killed at an interactive prompt the launch preflight does not
    /// know (AB-3709).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub prompt: bool,
    /// `#{pane_dead_signal}`: the signal that ended the pane's command. It
    /// names a death; whether the end was clean is read from `status` alone
    /// (AB-3891).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    /// What systemd logged of an OOM kill in the session's unit (AB-3891).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oom: Option<super::tmux::Oom>,
    /// It was killed at the claim deadline with its subscription's
    /// usage-limit banner on its pane (AB-4996): the subscription's state,
    /// not the lead's, so the death does not count toward the keeps-dying
    /// halt, up to a bound (see [`Deaths::limit_count`]).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub limit: bool,
    /// Dated reset timestamp parsed from a usage-limit banner or menu
    /// (AB-6546), used to back off until reset instead of retrying every
    /// four hours when the account is not known to be unspent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_reset_ms: Option<i64>,
}

/// The loop's last word that the day's last launch is kept for new demand
/// (AB-4263): written when that holds a launch back, kept through another
/// gate's wait while the reserve still binds (AB-4676), removed once it does
/// not or the project's leads are off on the server, and stale past
/// `until_ms`, the UTC midnight it ends.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reserve {
    pub since_ms: i64,
    pub until_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Launches {
    pub times_ms: Vec<i64>,
}

impl Launches {
    /// Launches on `now`'s UTC day.
    pub fn today(&self, now_ms: i64) -> u32 {
        let day = now_ms.div_euclid(DAY_MS);
        self.times_ms
            .iter()
            .filter(|t| t.div_euclid(DAY_MS) == day)
            .count() as u32
    }

    /// Add a launch at `now`, keeping two days.
    pub fn push(&mut self, now_ms: i64) {
        self.times_ms.retain(|t| *t > now_ms - 2 * DAY_MS);
        self.times_ms.push(now_ms);
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deaths {
    /// Deaths in a row.
    pub count: u32,
    /// Sessions in a row killed at the usage-limit banner (AB-4996). They
    /// set the backoff and are not in `count`, except past
    /// [`LIMIT_DEATHS_UNCOUNTED`] while the account reads as unspent, when
    /// the banner is likely false. A clean end or a death without the
    /// banner resets it.
    ///
    /// [`LIMIT_DEATHS_UNCOUNTED`]: super::decide::LIMIT_DEATHS_UNCOUNTED
    #[serde(default, skip_serializing_if = "is_zero")]
    pub limit_count: u32,
    /// No launch before this.
    #[serde(default)]
    pub next_ms: Option<i64>,
    /// The last death was at an interactive prompt the launch preflight
    /// does not know (AB-3709), which counts as all [`MAX_DEATHS`] at once.
    ///
    /// [`MAX_DEATHS`]: super::decide::MAX_DEATHS
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub at_prompt: bool,
    /// The last dead session's `CLAUDE_CONFIG_DIR` (AB-3041), so the owner
    /// question names the login the prompt is to be answered in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<PathBuf>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Deaths {
    /// What a backoff follows, for the wait's text and `leads list`.
    pub fn backed_off_for(&self) -> String {
        let limit = format!(
            "{} session(s) in a row stopped at the usage limit",
            self.limit_count
        );
        match (self.count, self.limit_count) {
            (n, 0) => format!("{n} death(s)"),
            (0, _) => limit,
            (n, _) => format!("{n} death(s), {limit}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastEnd {
    pub at_ms: i64,
    pub clean: bool,
    pub session: String,
    /// Why a session died, as the death's log line says it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// When the ended session was launched. A clean end filters demand
    /// reasons against this, so a reason that arose while the session ran
    /// is not presumed handled (AB-3981); a `ready_dispatch` for a task in
    /// `launched_for` is filtered against `at_ms`. Either holds for
    /// `[leads] stale_demand_minutes` after `at_ms` only (AB-4263). See
    /// [`super::decide::sort_reasons`]. A record written before AB-3981
    /// lacks it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub started_ms: Option<i64>,
    /// [`Current::launched_for`] of the ended session: the tasks its
    /// launch's demand named (AB-4867). `None` in a record written before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_for: Option<Vec<String>>,
}

impl LastEnd {
    /// The demand filter's boundary after a clean end, for every reason but
    /// a `ready_dispatch` for a task the session was launched for (which
    /// uses `at_ms`, see [`Self::was_launched_for`]): the ended session's
    /// launch, or its end for a record written before AB-3981.
    pub fn filter_from(&self) -> i64 {
        self.started_ms.unwrap_or(self.at_ms)
    }

    /// Whether a demand reason named `task` when the ended session was
    /// launched (AB-4867). A record that does not say counts every task,
    /// the filter before AB-4867.
    pub fn was_launched_for(&self, task: &str) -> bool {
        self.launched_for
            .as_ref()
            .is_none_or(|l| l.iter().any(|t| t == task))
    }
}

/// The owner question the client asked about a project whose lead keeps
/// dying.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Asked {
    pub task: String,
    pub question: String,
}

/// `<state_dir>/leads/<KEY>/`, one project's files.
#[derive(Debug, Clone)]
pub struct ProjectDir {
    pub key: String,
    pub dir: PathBuf,
}

impl ProjectDir {
    pub fn new(state_dir: &Path, key: &str) -> Self {
        let key = key.to_ascii_uppercase();
        Self {
            dir: root(state_dir).join(&key),
            key,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    pub fn current(&self) -> Option<Current> {
        read(&self.path("current"))
    }
    pub fn set_current(&self, c: Option<&Current>) -> Result<()> {
        write_or_remove(&self.path("current"), c)
    }
    pub fn launches(&self) -> Launches {
        read(&self.path("launches")).unwrap_or_default()
    }
    pub fn set_launches(&self, l: &Launches) -> Result<()> {
        write(&self.path("launches"), l)
    }
    pub fn deaths(&self) -> Deaths {
        read(&self.path("deaths")).unwrap_or_default()
    }
    pub fn set_deaths(&self, d: &Deaths) -> Result<()> {
        write(&self.path("deaths"), d)
    }
    pub fn last_end(&self) -> Option<LastEnd> {
        read(&self.path("last_end"))
    }
    pub fn set_last_end(&self, e: &LastEnd) -> Result<()> {
        write(&self.path("last_end"), e)
    }
    /// The reserve record, if it still binds at `now_ms`.
    pub fn reserve(&self, now_ms: i64) -> Option<Reserve> {
        read::<Reserve>(&self.path("reserve")).filter(|r| now_ms < r.until_ms)
    }
    pub fn set_reserve(&self, r: Option<&Reserve>) -> Result<()> {
        write_or_remove(&self.path("reserve"), r)
    }
    pub fn asked(&self) -> Option<Asked> {
        read(&self.path("question"))
    }
    pub fn set_asked(&self, a: Option<&Asked>) -> Result<()> {
        write_or_remove(&self.path("question"), a)
    }
    /// Why the project is disabled on this client, if it is.
    pub fn disabled(&self) -> Option<String> {
        std::fs::read_to_string(self.path("disabled")).ok()
    }
    pub fn set_disabled(&self, why: Option<&str>) -> Result<()> {
        match why {
            Some(w) => write_text(&self.path("disabled"), w),
            None => remove(&self.path("disabled")),
        }
    }
    /// `leads stop` asked for a wind-down.
    pub fn stop_requested(&self) -> bool {
        self.path("stop").exists()
    }
    pub fn set_stop(&self, on: bool) -> Result<()> {
        match on {
            true => write_text(&self.path("stop"), "leads stop\n"),
            false => remove(&self.path("stop")),
        }
    }

    /// `leads reset`: deaths, the question and the disable answer cleared.
    /// Launches stay, so a reset does not skip the daily cap.
    pub fn reset(&self) -> Result<()> {
        self.set_deaths(&Deaths::default())?;
        self.set_asked(None)?;
        self.set_disabled(None)
    }

    /// Where the scrollback of a session started at `started_ms` goes.
    pub fn log_path(&self, started_ms: i64, session: &str) -> PathBuf {
        let t = chrono::DateTime::from_timestamp_millis(started_ms)
            .map(|t| t.format("%Y%m%dT%H%M%SZ").to_string())
            .unwrap_or_else(|| started_ms.to_string());
        self.dir.join(format!("{t}-{session}.log"))
    }
}

/// The owner task the launch preflight opened about the lead login
/// (AB-3647), kept until a check passes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CredentialsTask {
    /// `expired` (no launch) or `expiring` (a warning).
    pub kind: String,
    pub project: String,
    pub task: String,
    /// The `ask_owner` action asked on the task (AB-3986), if the ask
    /// succeeded; `None` also for a task from before actions existed.
    #[serde(default)]
    pub question: Option<String>,
}

fn credentials_task_path(state_dir: &Path) -> PathBuf {
    root(state_dir).join("credentials-task.json")
}

pub fn credentials_task(state_dir: &Path) -> Option<CredentialsTask> {
    read(&credentials_task_path(state_dir))
}

pub fn set_credentials_task(state_dir: &Path, t: Option<&CredentialsTask>) -> Result<()> {
    write_or_remove(&credentials_task_path(state_dir), t)
}

/// Keys of the project directories under `<state_dir>/leads/`.
pub fn project_keys(state_dir: &Path) -> Vec<String> {
    let Ok(rd) = std::fs::read_dir(root(state_dir)) else {
        return Vec::new();
    };
    let mut keys: Vec<String> = rd
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .filter_map(|e| e.file_name().to_str().map(String::from))
        .filter(|n| !n.starts_with('.') && n != "notices")
        .collect();
    keys.sort();
    keys
}

fn read<T: DeserializeOwned>(p: &Path) -> Option<T> {
    let text = std::fs::read_to_string(p).ok()?;
    match serde_json::from_str(&text) {
        Ok(v) => Some(v),
        Err(e) => {
            tracing::warn!("leads: {} does not parse: {e}", p.display());
            None
        }
    }
}

fn write<T: Serialize>(p: &Path, v: &T) -> Result<()> {
    let text = serde_json::to_string_pretty(v)?;
    write_text(p, &(text + "\n"))
}

fn write_or_remove<T: Serialize>(p: &Path, v: Option<&T>) -> Result<()> {
    match v {
        Some(v) => write(p, v),
        None => remove(p),
    }
}

pub(crate) fn write_text(p: &Path, text: &str) -> Result<()> {
    let dir = p.parent().context("a state file has a parent")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let tmp = dir.join(format!(
        ".{}.tmp",
        p.file_name().and_then(|n| n.to_str()).unwrap_or("f")
    ));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, p).with_context(|| format!("writing {}", p.display()))
}

fn remove(p: &Path) -> Result<()> {
    match std::fs::remove_file(p) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("removing {}", p.display())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_round_trip_and_reset_keeps_launches() {
        let tmp = tempfile::tempdir().unwrap();
        let p = ProjectDir::new(tmp.path(), "ab");
        assert_eq!(p.key, "AB");
        assert!(p.current().is_none());
        let c = Current {
            session: "s".into(),
            started_ms: 5,
            argv: vec!["claude".into()],
            client: "c".into(),
            subscription: Some("anthropic".into()),
            subscription_reason: Some("the only pool".into()),
            profile: None,
            converted: false,
            launched_for: Some(vec!["AB-2".into()]),
            wind_down: None,
            exit_sent_ms: None,
            suspend_nudge_ms: None,
            lost_lease_exit_ms: None,
            unit: Some("autobahn-lead-AB-s.scope".into()),
            ended: None,
        };
        p.set_current(Some(&c)).unwrap();
        assert_eq!(p.current(), Some(c));
        let mut l = Launches::default();
        l.push(DAY_MS + 1);
        l.push(DAY_MS + 2);
        p.set_launches(&l).unwrap();
        p.set_deaths(&Deaths {
            count: 2,
            next_ms: Some(9),
            ..Default::default()
        })
        .unwrap();
        // A record written before AB-4996 has no limit count.
        let text = std::fs::read_to_string(p.path("deaths")).unwrap();
        assert!(!text.contains("limit_count"), "{text}");
        assert_eq!(p.deaths().limit_count, 0);
        p.set_disabled(Some("owner")).unwrap();
        p.reset().unwrap();
        assert_eq!(p.deaths(), Deaths::default());
        assert!(p.disabled().is_none());
        assert_eq!(p.launches().today(DAY_MS + 3), 2);
        assert_eq!(p.launches().today(2 * DAY_MS + 3), 0);
        assert_eq!(project_keys(tmp.path()), ["AB"]);
    }
}
