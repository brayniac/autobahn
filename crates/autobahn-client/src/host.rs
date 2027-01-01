//! The host gate (AB-4231; docs/design.md, "The host gate"): whether this
//! host can take one more agent, read fresh at every decision.
//!
//! The `[host]` table in client.toml ([`crate::config::HostConfig`]) sets a
//! floor of `MemAvailable`, a cap on agents (lead sessions plus jobs,
//! whoever dispatched them) and a settle time after each admission. The
//! leads loop defers a launch the gate holds (the round retries, like
//! budget gating), and a job's supervisor waits in the queue (`phase =
//! queued`, the `max_jobs` path). Both decide under `locks/host.lock` and
//! read the same numbers: [`available_mib`] from /proc/meminfo, the running
//! agents from this state directory's job states and its leads' tmux
//! server, and the time of the last admission from `locks/host-admitted`.

use std::path::{Path, PathBuf};
use std::process::Command;

use crate::config::HostConfig;
use crate::jobfiles::{self, LOCK_FILE, Layout, Phase};
use crate::procs;

/// Where Linux reports its memory. Other platforms have no such file, so
/// every reading there is `None` and only `max_agent_jobs` gates.
pub const MEMINFO: &str = "/proc/meminfo";

/// `MemAvailable` from the meminfo file at `path`, in MiB. `None` where the
/// file or the field is missing (macOS, or a kernel before 3.14).
pub fn available_mib(path: &Path) -> Option<u64> {
    field_mib(&std::fs::read_to_string(path).ok()?, "MemAvailable:")
}

/// `MemTotal` from the meminfo file at `path`, in MiB.
pub fn total_mib(path: &Path) -> Option<u64> {
    field_mib(&std::fs::read_to_string(path).ok()?, "MemTotal:")
}

/// A `<field>: <n> kB` line of /proc/meminfo, in MiB.
fn field_mib(text: &str, field: &str) -> Option<u64> {
    let rest = text.lines().find_map(|l| l.strip_prefix(field))?;
    let n: u64 = rest.trim().trim_end_matches("kB").trim().parse().ok()?;
    Some(n / 1024)
}

/// How long the `tmux list-panes` that counts the leads may take. It runs
/// under `locks/host.lock`, so a tmux that hangs would hold every admission
/// on this state directory, and a queued job's cancel and lease renewal
/// behind it, for as long as it hangs.
pub const LEADS_COUNT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// The agents running against this state directory: jobs past the queue and
/// not done whose owner is alive (minus `exclude`, the asker's own), plus
/// the lead sessions (see [`running_leads`]), and why the lead count is
/// from the lead records rather than tmux, if it is.
pub fn running_agents(
    state_dir: &Path,
    tmux: &Path,
    exclude: Option<&str>,
) -> (u32, Option<String>) {
    let (leads, fallback) = running_leads(state_dir, tmux);
    (running_jobs(state_dir, exclude) + leads, fallback)
}

/// The jobs of this state directory that hold or are about to hold
/// resources: every phase but `queued` and `done`, with a live owner.
pub fn running_jobs(state_dir: &Path, exclude: Option<&str>) -> u32 {
    let layout = Layout::new(state_dir);
    let mut n = 0;
    for id in layout.job_ids() {
        if Some(id.as_str()) == exclude {
            continue;
        }
        let ctl = layout.ctl(&id);
        let Ok(st) = jobfiles::read_state(&ctl) else {
            continue;
        };
        if st.phase == Phase::Done || st.phase == Phase::Queued {
            continue;
        }
        // `Ok(None)`: someone holds the lock, so the job's owner is alive.
        // A dead job is recovered by the queue loop, not counted here.
        if matches!(procs::try_lock_existing(&ctl.join(LOCK_FILE)), Ok(None)) {
            n += 1;
        }
    }
    n
}

/// The lead sessions alive on this state directory's tmux server
/// (`leads/tmux.sock`, run with the `tmux` binary at `tmux`): sessions
/// named `lead-*` with a pane whose command has not exited. A lead record
/// is not enough: with the leads service stopped nobody marks a dead
/// session's record ended, and it would hold a slot of the cap for good.
/// A session the service does not know (no record) counts too, as it
/// counts toward `max_concurrent`. No tmux server: none. tmux leaves its
/// socket file behind when the server exits, so a failed call asks the
/// socket itself ([`no_server`]), not only whether the file is there.
///
/// When tmux cannot say (it is missing, fails with the server up, or takes
/// over [`LEADS_COUNT_TIMEOUT`]), the count falls back to the lead
/// records not marked ended, and the second value says why, for the caller
/// to log. The records can count a dead session, never miss a live one the
/// service launched, so the cap errs toward holding.
pub fn running_leads(state_dir: &Path, tmux: &Path) -> (u32, Option<String>) {
    let socket = crate::leads::state::socket(state_dir);
    if !socket.exists() {
        return (0, None);
    }
    let mut c = Command::new(tmux);
    c.arg("-S")
        .arg(&socket)
        .args(["list-panes", "-a", "-F", "#{session_name} #{pane_dead}"]);
    let why = match crate::experiment::run_with_timeout(c, LEADS_COUNT_TIMEOUT) {
        Ok(out) if out.status.success() => {
            return (live_leads(&String::from_utf8_lossy(&out.stdout)), None);
        }
        Ok(_) if no_server(&socket) => return (0, None),
        Ok(out) => format!(
            "{} list-panes failed: {}",
            tmux.display(),
            String::from_utf8_lossy(&out.stderr).trim()
        ),
        Err(e) => format!("{} list-panes: {e:#}", tmux.display()),
    };
    let n = recorded_leads(state_dir);
    (
        n,
        Some(format!(
            "{why}; counting {n} lead session(s) from the lead records instead"
        )),
    )
}

/// Whether nothing listens on `socket`: a connection is refused (the
/// server exited and left the file) or the file is gone. Read from the
/// socket, not from tmux's message, which its version and locale change.
fn no_server(socket: &Path) -> bool {
    use std::io::ErrorKind::{ConnectionRefused, NotFound};
    std::os::unix::net::UnixStream::connect(socket)
        .is_err_and(|e| matches!(e.kind(), ConnectionRefused | NotFound))
}

/// The lead records with a session not marked ended.
fn recorded_leads(state_dir: &Path) -> u32 {
    crate::leads::state::project_keys(state_dir)
        .iter()
        .filter(|k| {
            crate::leads::state::ProjectDir::new(state_dir, k)
                .current()
                .is_some_and(|c| c.ended.is_none())
        })
        .count() as u32
}

/// The live `lead-*` sessions in `list-panes -a` output of
/// `#{session_name} #{pane_dead}` lines.
fn live_leads(text: &str) -> u32 {
    let mut live: Vec<&str> = text
        .lines()
        .filter_map(|l| l.rsplit_once(' '))
        .filter(|(s, dead)| s.starts_with("lead-") && *dead == "0")
        .map(|(s, _)| s)
        .collect();
    live.sort_unstable();
    live.dedup();
    live.len() as u32
}

/// `locks/host-admitted`: the time of the last admission, in ms since the
/// epoch, which the settle time counts from.
fn admitted_path(state_dir: &Path) -> PathBuf {
    Layout::new(state_dir).locks().join("host-admitted")
}

/// Take `locks/host.lock` without waiting: `None` while another admission
/// (a queued job leaving the queue, a lead launch) holds it. Every
/// admission decides under it, so two cannot pass one free slot or one
/// reading together.
pub fn try_lock(state_dir: &Path) -> std::io::Result<Option<std::fs::File>> {
    let layout = Layout::new(state_dir);
    std::fs::create_dir_all(layout.locks())?;
    procs::try_lock(&layout.host_lock())
}

/// Record an admission now, under `locks/host.lock`. Best effort: a
/// failed write only shortens the next settle.
pub fn record_admission(state_dir: &Path) {
    let p = admitted_path(state_dir);
    let _ = std::fs::write(&p, jobfiles::now_ms().to_string());
}

/// The ms since the last admission on this state directory, `None` for
/// none on record. A time after now (the clock was stepped back since)
/// counts as none: read as "just admitted", it would hold every admission
/// until the clock caught up with it.
pub fn since_admission_ms(state_dir: &Path) -> Option<u64> {
    let t: u64 = std::fs::read_to_string(admitted_path(state_dir))
        .ok()?
        .trim()
        .parse()
        .ok()?;
    jobfiles::now_ms().checked_sub(t)
}

/// What the gate reads at one decision.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Reading {
    /// MemAvailable in MiB; `None` on an OS without it.
    pub available_mib: Option<u64>,
    /// Lead sessions plus jobs running; 0, uncounted, without a cap.
    pub agents: u32,
    /// The ms since the last admission; `None` for none on record.
    pub since_admission_ms: Option<u64>,
}

impl Reading {
    /// A fresh reading for a dispatch under `host`: MemAvailable from
    /// `meminfo`, the last admission, and, only with `max_agent_jobs` set,
    /// every agent on this state directory but job `exclude`. With the
    /// reading, why the lead count fell back to the lead records, if it did
    /// (see [`running_leads`]).
    pub fn now(
        host: &HostConfig,
        state_dir: &Path,
        meminfo: &Path,
        tmux: &Path,
        exclude: Option<&str>,
    ) -> (Self, Option<String>) {
        let (agents, fallback) = if host.max_agent_jobs.is_some() {
            running_agents(state_dir, tmux, exclude)
        } else {
            (0, None)
        };
        (
            Self {
                available_mib: available_mib(meminfo),
                agents,
                since_admission_ms: since_admission_ms(state_dir),
            },
            fallback,
        )
    }
}

/// Which of the host's limits holds an admission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// `max_agent_jobs`.
    Cap,
    /// `min_available_mib`.
    Floor,
    /// `admission_settle_secs`: the last admission is too recent for
    /// MemAvailable to show what it uses.
    Settle,
}

impl Gate {
    /// The config key that sets the limit, which the log lines and notices
    /// name.
    pub fn key(self) -> &'static str {
        match self {
            Gate::Cap => "max_agent_jobs",
            Gate::Floor => "min_available_mib",
            Gate::Settle => "admission_settle_secs",
        }
    }
}

/// Why the gate holds: the limit, and the text naming it with the reading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hold {
    pub gate: Gate,
    pub why: String,
}

/// Why the gate holds one more agent, naming the gate and the reading, or
/// `None` for go. With the floor set but no reading (no /proc/meminfo),
/// the floor and the settle time do not gate: only the cap can, and the
/// caller logs the gap once; failing closed would stop every launch on
/// macOS for good.
///
/// The settle time is what makes the floor hold in a burst: MemAvailable
/// shows a new agent's memory only once it has started, so for
/// `admission_settle_secs` after an admission no other admission passes
/// the floor on the same, stale reading. The cap needs no settle: an
/// admitted job counts from `starting`, a lead from its tmux session.
pub fn blocked(host: &HostConfig, r: &Reading) -> Option<Hold> {
    if let Some(cap) = host.max_agent_jobs
        && r.agents >= cap
    {
        return Some(Hold {
            gate: Gate::Cap,
            why: format!(
                "max_agent_jobs: {} agent session(s) and job(s) running, at the cap of {cap}",
                r.agents
            ),
        });
    }
    let floor = host.min_available_mib?;
    let a = r.available_mib?;
    if a < floor {
        return Some(Hold {
            gate: Gate::Floor,
            why: format!("min_available_mib: {a} MiB available, under the floor of {floor} MiB"),
        });
    }
    let settle_ms = host.settle_secs().saturating_mul(1000);
    if let Some(since) = r.since_admission_ms
        && since < settle_ms
    {
        return Some(Hold {
            gate: Gate::Settle,
            why: format!(
                "admission_settle_secs: the last agent was admitted {} s ago, under the \
                 settle time of {} s, so {a} MiB available does not show it yet",
                since / 1000,
                settle_ms / 1000
            ),
        });
    }
    None
}

/// The one-line reading for `leads check`: what the gate sees now, and
/// whether it holds.
pub fn check_line(host: &HostConfig, r: &Reading) -> String {
    let mut parts = Vec::new();
    if let Some(floor) = host.min_available_mib {
        parts.push(match r.available_mib {
            Some(a) => format!("{a} MiB available (floor {floor} MiB)"),
            None => format!("no MemAvailable reading on this OS (floor {floor} MiB does not gate)"),
        });
    }
    if let Some(cap) = host.max_agent_jobs {
        parts.push(format!(
            "{} agent session(s) and job(s) running (cap {cap})",
            r.agents
        ));
    }
    match blocked(host, r) {
        Some(h) => format!(
            "{}; launches wait and dispatches queue: {}",
            parts.join(", "),
            h.why
        ),
        None => parts.join(", "),
    }
}

/// A job in `running` whose owner is alive while the returned lock is held,
/// for tests of the agent count.
#[cfg(test)]
pub(crate) fn fake_running_job(state_dir: &Path, id: &str) -> std::fs::File {
    use crate::config::Billing;
    use crate::dispatch::{Job, JobState};
    let layout = Layout::new(state_dir);
    let ctl = layout.ctl(id);
    std::fs::create_dir_all(&ctl).unwrap();
    let job = Job {
        id: id.into(),
        task: "AB-1".into(),
        worker: "w".into(),
        agent: "claude".into(),
        model: None,
        billing: Billing::Local,
        state: JobState::Running,
        branch: String::new(),
        base: String::new(),
        base_commit: String::new(),
        warnings: Vec::new(),
        worktree: state_dir.join("wt"),
        cleaned_up: false,
        repo: state_dir.join("repo"),
        log: state_dir.join("log"),
        exit_code: None,
        error: None,
        code: None,
        handoff: None,
        attempt: None,
        phase: None,
        end: None,
        queue: None,
        deadline_ms: None,
        max_deadline_ms: None,
        last_progress_ms: None,
        last_progress: None,
        stopped_after_result: false,
        group: None,
        group_slot: None,
        role: None,
    };
    let mut st = jobfiles::State::new(job, "ready".into(), "w".into());
    st.phase = Phase::Running;
    jobfiles::write_state(&ctl, &mut st, false).unwrap();
    procs::try_lock(&ctl.join(LOCK_FILE)).unwrap().unwrap()
}

/// End a job of [`fake_running_job`] by its phase. Dropping its lock is
/// not enough in a test: a child another test thread forks before its exec
/// holds the lock's descriptor until then (as in AB-1281).
#[cfg(test)]
pub(crate) fn end_fake_job(state_dir: &Path, id: &str) {
    let ctl = Layout::new(state_dir).ctl(id);
    let mut st = jobfiles::read_state(&ctl).unwrap();
    st.phase = Phase::Done;
    jobfiles::write_state(&ctl, &mut st, false).unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(toml: &str) -> HostConfig {
        toml::from_str(toml).unwrap()
    }

    fn r(available_mib: Option<u64>, agents: u32) -> Reading {
        Reading {
            available_mib,
            agents,
            since_admission_ms: None,
        }
    }

    #[test]
    fn meminfo_fields_parse_in_mib() {
        let text = "MemTotal:       131072000 kB\nMemFree:        1000 kB\n\
                    MemAvailable:   16777216 kB\n";
        assert_eq!(field_mib(text, "MemTotal:"), Some(128000));
        assert_eq!(field_mib(text, "MemAvailable:"), Some(16384));
        assert_eq!(field_mib(text, "SwapTotal:"), None);
        assert_eq!(field_mib("MemAvailable: x kB\n", "MemAvailable:"), None);
        let f = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(f.path(), text).unwrap();
        assert_eq!(available_mib(f.path()), Some(16384));
        assert_eq!(total_mib(f.path()), Some(128000));
        assert_eq!(available_mib(Path::new("/nonexistent/meminfo")), None);
    }

    #[test]
    fn the_gate_names_the_limit_it_holds_on() {
        let h = host("min_available_mib = 8192\nmax_agent_jobs = 2");
        let hold = blocked(&h, &r(Some(4096), 0)).unwrap();
        assert_eq!(hold.gate, Gate::Floor);
        assert!(
            hold.why.contains("min_available_mib") && hold.why.contains("4096"),
            "{hold:?}"
        );
        let hold = blocked(&h, &r(Some(16384), 2)).unwrap();
        assert_eq!(hold.gate, Gate::Cap);
        assert!(hold.why.contains("cap of 2"), "{hold:?}");
        assert_eq!(blocked(&h, &r(Some(16384), 1)), None);
        // The exact floor passes; one under does not.
        assert_eq!(blocked(&h, &r(Some(8192), 0)), None);
        assert!(blocked(&h, &r(Some(8191), 0)).is_some());
        // No reading: the floor does not gate (macOS would never launch).
        assert_eq!(blocked(&h, &r(None, 1)), None);
        // No gate configured.
        assert_eq!(blocked(&HostConfig::default(), &r(Some(1), 1000)), None);
    }

    /// B3 of the AB-4231 review: right after an admission the floor holds
    /// the next one for the settle time, however much the stale reading
    /// shows; the cap alone needs no settle.
    #[test]
    fn an_admission_holds_the_floor_for_the_settle_time() {
        let h = host("min_available_mib = 8192\nadmission_settle_secs = 30");
        let mut rd = r(Some(65536), 0);
        rd.since_admission_ms = Some(5_000);
        let hold = blocked(&h, &rd).unwrap();
        assert_eq!(hold.gate, Gate::Settle);
        assert!(hold.why.contains("admitted 5 s ago"), "{hold:?}");
        rd.since_admission_ms = Some(30_000);
        assert_eq!(blocked(&h, &rd), None);
        rd.since_admission_ms = None;
        assert_eq!(blocked(&h, &rd), None);
        // The default settle time is 30 s once the floor is set.
        let h = host("min_available_mib = 8192");
        rd.since_admission_ms = Some(29_999);
        assert_eq!(blocked(&h, &rd).map(|x| x.gate), Some(Gate::Settle));
        // 0 turns it off; no floor, or no reading, means no settle.
        let h = host("min_available_mib = 8192\nadmission_settle_secs = 0");
        assert_eq!(blocked(&h, &rd), None);
        let h = host("max_agent_jobs = 4");
        assert_eq!(blocked(&h, &rd), None);
        let h = host("min_available_mib = 8192");
        rd.available_mib = None;
        assert_eq!(blocked(&h, &rd), None);
    }

    #[test]
    fn running_jobs_count_live_owners_only() {
        let d = tempfile::tempdir().unwrap();
        let _a = fake_running_job(d.path(), "a");
        let _b = fake_running_job(d.path(), "b");
        assert_eq!(running_jobs(d.path(), None), 2);
        assert_eq!(running_jobs(d.path(), Some("a")), 1);
        end_fake_job(d.path(), "a");
        assert_eq!(running_jobs(d.path(), None), 1);
    }

    #[test]
    fn admissions_are_recorded_under_the_lock() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(since_admission_ms(d.path()), None);
        let l = try_lock(d.path()).unwrap().unwrap();
        assert!(try_lock(d.path()).unwrap().is_none());
        record_admission(d.path());
        drop(l);
        assert!(since_admission_ms(d.path()).unwrap() < 60_000);
        // Free again, once any child another test thread forked with the
        // descriptor has exec'd (AB-1281).
        let t = std::time::Instant::now();
        while try_lock(d.path()).unwrap().is_none() {
            assert!(t.elapsed() < std::time::Duration::from_secs(10));
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
    }

    /// M5 of the AB-4231 review: a lead counts while its pane runs, not
    /// while its record says so.
    #[test]
    fn only_live_lead_panes_count() {
        let text = "lead-AB 0\nlead-WEB 1\nother 0\nlead-X 0\nlead-X 0\n";
        assert_eq!(live_leads(text), 2);
        assert_eq!(live_leads(""), 0);
        let d = tempfile::tempdir().unwrap();
        // No tmux server on the state directory: none.
        assert_eq!(running_leads(d.path(), Path::new("tmux")), (0, None));
    }

    /// A lead record with a session, ended or not.
    fn lead_record(state_dir: &Path, key: &str, ended: bool) {
        let mut c: crate::leads::state::Current = serde_json::from_value(serde_json::json!({
            "session": format!("s-{key}"),
            "started_ms": 1,
            "argv": ["claude"],
            "client": "c",
            "converted": false,
        }))
        .unwrap();
        if ended {
            c.ended = serde_json::from_value(serde_json::json!({ "at_ms": 2 })).unwrap();
        }
        let pd = crate::leads::state::ProjectDir::new(state_dir, key);
        std::fs::create_dir_all(&pd.dir).unwrap();
        pd.set_current(Some(&c)).unwrap();
    }

    /// A `tmux` stand-in in `dir`. [`crate::write_exe`] writes it, so no
    /// thread of this process holds it open for writing when it runs
    /// (ETXTBSY, AB-6180).
    fn script(dir: &Path, body: &str) -> std::path::PathBuf {
        let p = dir.join("tmux");
        crate::write_exe::write_exe(&p, &format!("#!/bin/sh\n{body}\n"));
        p
    }

    /// N1 and N3 of the second AB-4231 review: a tmux that hangs holds the
    /// count for [`LEADS_COUNT_TIMEOUT`] at most, and a tmux that cannot
    /// say falls back to the lead records, with the reason to log.
    #[test]
    fn a_tmux_that_hangs_or_fails_falls_back_to_the_lead_records() {
        let d = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::leads::state::root(d.path())).unwrap();
        // A server that is up: something listens on the socket.
        let _server =
            std::os::unix::net::UnixListener::bind(crate::leads::state::socket(d.path())).unwrap();
        lead_record(d.path(), "AB", false);
        lead_record(d.path(), "WEB", true);
        let ok = script(bin.path(), "echo 'lead-AB 0'; echo 'lead-X 0'");
        assert_eq!(running_leads(d.path(), &ok), (2, None));
        let fails = script(bin.path(), "echo protocol mismatch >&2; exit 1");
        let (n, why) = running_leads(d.path(), &fails);
        assert_eq!(n, 1);
        let why = why.unwrap();
        assert!(
            why.contains("protocol mismatch") && why.contains("lead records"),
            "{why}"
        );
        let (n, why) = running_leads(d.path(), Path::new("/nonexistent/tmux"));
        assert_eq!((n, why.is_some()), (1, true));
        let hangs = script(bin.path(), "exec sleep 60");
        let t = std::time::Instant::now();
        let (n, why) = running_leads(d.path(), &hangs);
        // An absolute bound, so a longer timeout fails the test.
        assert!(
            t.elapsed() < std::time::Duration::from_secs(10),
            "{:?}",
            t.elapsed()
        );
        assert_eq!(n, 1);
        assert!(why.unwrap().contains("timed out"));
    }

    /// P1 of the third AB-4231 review: a tmux server that exited leaves
    /// its socket file, and a record nobody ended must not hold a slot of
    /// the cap then.
    #[test]
    fn a_tmux_server_that_is_gone_has_no_leads() {
        let d = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::leads::state::root(d.path())).unwrap();
        let socket = crate::leads::state::socket(d.path());
        lead_record(d.path(), "AB", false);
        let fails = script(bin.path(), "echo gone >&2; exit 1");
        let server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        assert_eq!(running_leads(d.path(), &fails).0, 1);
        // Dropping a listener keeps its file, as tmux does.
        drop(server);
        assert!(socket.exists());
        assert_eq!(running_leads(d.path(), &fails), (0, None));
    }

    /// N1 of the second AB-4231 review: with only the floor set, the
    /// reading counts no agents and runs no tmux.
    #[test]
    fn a_reading_without_the_cap_runs_no_tmux() {
        let d = tempfile::tempdir().unwrap();
        let bin = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(crate::leads::state::root(d.path())).unwrap();
        std::fs::write(crate::leads::state::socket(d.path()), "").unwrap();
        let ran = bin.path().join("ran");
        let tmux = script(
            bin.path(),
            &format!("touch {}; echo 'lead-AB 0'", ran.display()),
        );
        let _job = fake_running_job(d.path(), "a");
        let meminfo = Path::new("/nonexistent/meminfo");
        let (r, _) = Reading::now(
            &host("min_available_mib = 1"),
            d.path(),
            meminfo,
            &tmux,
            None,
        );
        assert_eq!(r.agents, 0);
        assert!(!ran.exists());
        let (r, _) = Reading::now(&host("max_agent_jobs = 9"), d.path(), meminfo, &tmux, None);
        assert_eq!(r.agents, 2);
        assert!(ran.exists());
    }

    /// N2 of the second AB-4231 review: an admission time after now (the
    /// clock stepped back) is no record, not "just admitted".
    #[test]
    fn an_admission_in_the_future_is_no_record() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(Layout::new(d.path()).locks()).unwrap();
        let later = jobfiles::now_ms() + 3_600_000;
        std::fs::write(admitted_path(d.path()), later.to_string()).unwrap();
        assert_eq!(since_admission_ms(d.path()), None);
        let h = host("min_available_mib = 8192");
        let rd = Reading {
            available_mib: Some(65536),
            agents: 0,
            since_admission_ms: since_admission_ms(d.path()),
        };
        assert_eq!(blocked(&h, &rd), None);
    }

    #[test]
    fn the_check_line_shows_the_reading_and_the_hold() {
        let h = host("min_available_mib = 8192\nmax_agent_jobs = 2");
        let line = check_line(&h, &r(Some(4096), 1));
        assert!(
            line.contains("4096 MiB available (floor 8192 MiB)"),
            "{line}"
        );
        assert!(
            line.contains("1 agent session(s) and job(s) running (cap 2)"),
            "{line}"
        );
        assert!(
            line.contains("launches wait and dispatches queue"),
            "{line}"
        );
        let line = check_line(&h, &r(Some(16384), 1));
        assert!(!line.contains("wait"), "{line}");
        let line = check_line(&h, &r(None, 1));
        assert!(line.contains("no MemAvailable reading"), "{line}");
    }
}
