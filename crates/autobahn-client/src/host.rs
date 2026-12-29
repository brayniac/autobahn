//! The host gate (AB-4231; docs/design.md, "The host gate"): whether this
//! host can take one more agent, read fresh at every decision.
//!
//! The `[host]` table in client.toml ([`crate::config::HostConfig`]) sets a
//! floor of `MemAvailable` and a cap on agents (lead sessions plus jobs,
//! whoever dispatched them). The leads loop defers a launch the gate holds
//! (the round retries, like budget gating), and a job's supervisor waits in
//! the queue (`phase = queued`, the `max_jobs` path). Both read the same
//! two numbers: [`available_mib`] from /proc/meminfo, and the running
//! agents from this state directory's job states and lead records.

use std::path::Path;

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

/// The agents running against this state directory: jobs past the queue and
/// not done whose owner is alive (minus `exclude`, the asker's own), plus
/// lead sessions on record that have not ended. A job still `dispatching`
/// counts: its supervisor is about to run. Lead sessions the service does
/// not know (a foreign tmux session) are not counted here; the leads loop
/// adds them to its own count.
pub fn running_agents(state_dir: &Path, exclude: Option<&str>) -> u32 {
    running_jobs(state_dir, exclude) + running_leads(state_dir)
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

/// The lead sessions on record that have not ended.
pub fn running_leads(state_dir: &Path) -> u32 {
    crate::leads::state::project_keys(state_dir)
        .into_iter()
        .filter(|k| {
            crate::leads::state::ProjectDir::new(state_dir, k)
                .current()
                .is_some_and(|c| c.ended.is_none())
        })
        .count() as u32
}

/// Why the gate holds one more agent, naming the gate and the reading, or
/// `None` for go. With the floor set but no reading (no /proc/meminfo),
/// the floor does not gate: only the cap can, and the caller logs the gap
/// once; failing closed would stop every launch on macOS for good.
pub fn blocked(host: &HostConfig, available_mib: Option<u64>, agents: u32) -> Option<String> {
    if let Some(cap) = host.max_agent_jobs
        && agents >= cap
    {
        return Some(format!(
            "max_agent_jobs: {agents} agent session(s) and job(s) running, at the cap of {cap}"
        ));
    }
    if let Some(floor) = host.min_available_mib
        && let Some(a) = available_mib
        && a < floor
    {
        return Some(format!(
            "min_available_mib: {a} MiB available, under the floor of {floor} MiB"
        ));
    }
    None
}

/// The one-line reading for `leads check` and the notices: what the gate
/// sees now, and whether it holds.
pub fn check_line(host: &HostConfig, available_mib: Option<u64>, agents: u32) -> String {
    let mut parts = Vec::new();
    if let Some(floor) = host.min_available_mib {
        parts.push(match available_mib {
            Some(a) => format!("{a} MiB available (floor {floor} MiB)"),
            None => format!("no MemAvailable reading on this OS (floor {floor} MiB does not gate)"),
        });
    }
    if let Some(cap) = host.max_agent_jobs {
        parts.push(format!(
            "{agents} agent session(s) and job(s) running (cap {cap})"
        ));
    }
    match blocked(host, available_mib, agents) {
        Some(why) => format!(
            "{}; launches wait and dispatches queue: {why}",
            parts.join(", ")
        ),
        None => parts.join(", "),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(toml: &str) -> HostConfig {
        toml::from_str(toml).unwrap()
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
        let why = blocked(&h, Some(4096), 0).unwrap();
        assert!(
            why.contains("min_available_mib") && why.contains("4096"),
            "{why}"
        );
        let why = blocked(&h, Some(16384), 2).unwrap();
        assert!(
            why.contains("max_agent_jobs") && why.contains("cap of 2"),
            "{why}"
        );
        assert_eq!(blocked(&h, Some(16384), 1), None);
        // The exact floor passes; one under does not.
        assert_eq!(blocked(&h, Some(8192), 0), None);
        assert!(blocked(&h, Some(8191), 0).is_some());
        // No reading: the floor does not gate (macOS would never launch).
        assert_eq!(blocked(&h, None, 1), None);
        // No gate configured.
        assert_eq!(blocked(&HostConfig::default(), Some(1), 1000), None);
    }

    #[test]
    fn the_check_line_shows_the_reading_and_the_hold() {
        let h = host("min_available_mib = 8192\nmax_agent_jobs = 2");
        let line = check_line(&h, Some(4096), 1);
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
        let line = check_line(&h, Some(16384), 1);
        assert!(!line.contains("wait"), "{line}");
        let line = check_line(&h, None, 1);
        assert!(line.contains("no MemAvailable reading"), "{line}");
    }
}
