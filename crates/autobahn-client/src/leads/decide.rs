//! Whether to launch a project's lead now (design sections 1, 4 and 8):
//! pure, so it is tested with a fake clock and a fake demand.

use std::time::Duration;

use super::server::{Demand, Reason};
use super::state::{Deaths, LastEnd, Launches};
use crate::config::LeadProject;

/// Deaths in a row after which the project is not launched again until a
/// reset.
pub const MAX_DEATHS: u32 = 3;
/// The first backoff after a death; it doubles with each death.
pub const FIRST_BACKOFF: Duration = Duration::from_secs(30 * 60);
/// The longest backoff.
pub const MAX_BACKOFF: Duration = Duration::from_secs(4 * 3600);
/// Consecutive passes with demand before a launch.
pub const DEBOUNCE_PASSES: u32 = 2;

/// The wait after the `count`th death in a row: 30 min, 1 h, 2 h, 4 h, 4 h.
pub fn backoff(count: u32) -> Duration {
    let shift = count.saturating_sub(1).min(16);
    FIRST_BACKOFF.saturating_mul(1 << shift).min(MAX_BACKOFF)
}

/// `d`, counted in whole minutes of `minute_ms` milliseconds each (60,000
/// outside tests).
pub fn scaled(d: Duration, minute_ms: i64) -> i64 {
    (d.as_secs() / 60) as i64 * minute_ms
}

/// The reasons that count: after a clean suspend, only those that became
/// true after that session's launch, or after its end for
/// `ready_dispatch`. The server dates that one from the newest handoff doc
/// version, and each lead writes a new one listing a still-waiting task
/// again, so filtering it by the launch would relaunch a lead for the same
/// task until the daily cap. Demand the lead was launched for and left
/// (owner questions it waits on) does not relaunch a lead every
/// cooldown; demand that arose while it ran counts, because a suspend takes
/// minutes and a reason arriving between the lead's last demand check and
/// its clean end goes unseen — filtering against the end dropped such a
/// reason forever and stalled the project (AB-3981; 48 seconds were
/// enough). The server's times are whole seconds, so a reason of the
/// launch's own second counts: a relaunch too many rather than a reason
/// lost. A `last_end` record written before AB-3981 has no launch time and
/// falls back to the end.
pub fn effective_reasons<'a>(d: &'a Demand, last: Option<&LastEnd>) -> Vec<&'a Reason> {
    d.reasons
        .iter()
        .filter(|r| match last {
            Some(e) if e.clean => {
                // The session's own handoff doc dates these: its listing
                // is not news to the next lead.
                let from = if r.kind == "ready_dispatch" {
                    e.at_ms
                } else {
                    e.filter_from()
                };
                r.since >= from.div_euclid(1000) * 1000
            }
            _ => true,
        })
        .collect()
}

/// The debounce counter after a pass that saw `d`.
pub fn next_count(prev: u32, d: &Demand, last: Option<&LastEnd>) -> u32 {
    if effective_reasons(d, last).is_empty() {
        0
    } else {
        prev.saturating_add(1)
    }
}

/// What one pass knows about one project.
pub struct Input<'a> {
    pub now_ms: i64,
    /// The length of a minute in ms: 60,000, shorter in tests.
    pub minute_ms: i64,
    pub project: &'a LeadProject,
    pub launches: &'a Launches,
    pub deaths: &'a Deaths,
    pub last_end: Option<&'a LastEnd>,
    pub demand: &'a Demand,
    /// The debounce counter, this pass included.
    pub passes: u32,
    /// Lead sessions on this client now, all projects.
    pub running: u32,
    pub max_concurrent: u32,
    /// A tmux session `lead-<KEY>` exists.
    pub has_session: bool,
    /// The owner's "disable" answer, if given.
    pub disabled: Option<&'a str>,
    /// Why launching is refused on this client (tmux missing, socket path,
    /// unsandboxed workers).
    pub refusal: Option<&'a str>,
    /// The automatic-work budget's word that the share is spent (AB-2514).
    pub over_budget: Option<&'a str>,
    /// The host gate's word that the host is at its memory floor or its
    /// agent cap (AB-4231). The round retries, as it does over budget.
    pub host_gate: Option<&'a str>,
    /// What the launch preflight found missing (AB-3647).
    pub preflight: Option<&'a str>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    Launch,
    Wait(String),
}

pub fn decide(i: &Input) -> Verdict {
    let ms = |d: Duration| scaled(d, i.minute_ms);
    let wait = |s: String| Verdict::Wait(s);
    if let Some(why) = i.disabled {
        return wait(format!("disabled on this client: {}", why.trim()));
    }
    // The server's off switch (AB-3708). A new server also refuses the
    // reservation; this check holds against an older one.
    if !i.demand.settings.enabled {
        return wait(
            "lead.enabled = false in the project's lead settings on the server \
             (update_project); no automatic lead"
                .into(),
        );
    }
    if i.deaths.count >= MAX_DEATHS {
        return wait(format!(
            "stopped after {} deaths in a row; `autobahn-client leads reset` or the owner's \
             answer restarts it",
            i.deaths.count
        ));
    }
    if let Some(r) = i.refusal {
        return wait(format!("refused: {r}"));
    }
    if let Some(p) = i.preflight {
        return wait(format!("the launch preflight failed: {p}"));
    }
    if let Some(b) = i.over_budget {
        return wait(format!("no budget for automatic work: {b}"));
    }
    if let Some(g) = i.host_gate {
        return wait(format!("the host gate holds the launch: {g}"));
    }
    if i.has_session {
        return wait("a tmux session for it exists".into());
    }
    if let Some(l) = &i.demand.lead_lease {
        let what = if l.reserved { "reserved" } else { "held" };
        return wait(format!("the lead lease is {what} by session {}", l.session));
    }
    if !i.demand.capable {
        let why = i
            .demand
            .capable_note
            .clone()
            .unwrap_or_else(|| format!("missing {}", i.demand.missing.join(", ")));
        return wait(format!("this client is not capable: {why}"));
    }
    let reasons = effective_reasons(i.demand, i.last_end);
    let Some(oldest) = reasons.iter().map(|r| r.since).min() else {
        return wait("no demand".into());
    };
    if i.passes < DEBOUNCE_PASSES {
        return wait(format!(
            "demand seen on {} of {DEBOUNCE_PASSES} passes",
            i.passes
        ));
    }
    if i.now_ms - oldest < ms(i.project.start_after()) {
        return wait("the oldest reason is newer than start_after_minutes".into());
    }
    if let Some(e) = i.last_end
        && i.now_ms - e.at_ms < ms(i.project.min_gap())
    {
        return wait("within min_gap_minutes of the last session's end".into());
    }
    if let Some(next) = i.deaths.next_ms
        && i.now_ms < next
    {
        return wait(format!(
            "backing off after {} death(s) until {}",
            i.deaths.count,
            super::rfc3339(next)
        ));
    }
    if i.launches.today(i.now_ms) >= i.project.max_sessions_per_day() {
        return wait("max_sessions_per_day reached".into());
    }
    if i.running >= i.max_concurrent {
        return wait(format!(
            "max_concurrent ({}) leads running",
            i.max_concurrent
        ));
    }
    Verdict::Launch
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leads::server::Lease;

    const MIN: i64 = 60_000;
    const NOW: i64 = 1_000 * MIN;

    fn project() -> LeadProject {
        toml::from_str("repo = \"/r\"").unwrap()
    }

    fn demand(since: &[i64]) -> Demand {
        Demand {
            needed: !since.is_empty(),
            reasons: since
                .iter()
                .map(|s| Reason {
                    kind: "review".into(),
                    task: "AB-1".into(),
                    since: *s,
                })
                .collect(),
            capable: true,
            ..Default::default()
        }
    }

    struct Case {
        project: LeadProject,
        launches: Launches,
        deaths: Deaths,
        last_end: Option<LastEnd>,
        demand: Demand,
        passes: u32,
        running: u32,
        has_session: bool,
        disabled: Option<String>,
        refusal: Option<String>,
        over_budget: Option<String>,
        host_gate: Option<String>,
        preflight: Option<String>,
        now: i64,
    }

    impl Case {
        fn new() -> Self {
            Case {
                project: project(),
                launches: Launches::default(),
                deaths: Deaths::default(),
                last_end: None,
                demand: demand(&[NOW - 20 * MIN]),
                passes: 2,
                running: 0,
                has_session: false,
                disabled: None,
                refusal: None,
                over_budget: None,
                host_gate: None,
                preflight: None,
                now: NOW,
            }
        }
        fn run(&self) -> Verdict {
            decide(&Input {
                now_ms: self.now,
                minute_ms: MIN,
                project: &self.project,
                launches: &self.launches,
                deaths: &self.deaths,
                last_end: self.last_end.as_ref(),
                demand: &self.demand,
                passes: self.passes,
                running: self.running,
                max_concurrent: 2,
                has_session: self.has_session,
                disabled: self.disabled.as_deref(),
                refusal: self.refusal.as_deref(),
                over_budget: self.over_budget.as_deref(),
                host_gate: self.host_gate.as_deref(),
                preflight: self.preflight.as_deref(),
            })
        }
        fn waits(&self, what: &str) {
            match self.run() {
                Verdict::Wait(w) => assert!(w.contains(what), "{w} lacks {what}"),
                Verdict::Launch => panic!("launched; expected a wait for {what}"),
            }
        }
    }

    #[test]
    fn launches_with_old_enough_demand_on_two_passes() {
        assert_eq!(Case::new().run(), Verdict::Launch);
    }

    #[test]
    fn lead_enabled_false_on_the_server_waits_and_names_the_setting() {
        let mut c = Case::new();
        c.demand.settings.enabled = false;
        c.waits("lead.enabled = false");
        c.demand.settings.enabled = true;
        assert_eq!(c.run(), Verdict::Launch);
    }

    #[test]
    fn a_demand_without_settings_counts_as_enabled() {
        let d: Demand = serde_json::from_str(r#"{"needed": true}"#).unwrap();
        assert!(d.settings.enabled);
        let d: Demand =
            serde_json::from_str(r#"{"settings": {"enabled": false, "requires": []}}"#).unwrap();
        assert!(!d.settings.enabled);
    }

    #[test]
    fn debounce_needs_two_consecutive_passes() {
        let d = demand(&[NOW - 20 * MIN]);
        assert_eq!(next_count(0, &d, None), 1);
        assert_eq!(next_count(1, &d, None), 2);
        assert_eq!(next_count(2, &demand(&[]), None), 0);
        let mut c = Case::new();
        c.passes = 1;
        c.waits("1 of 2 passes");
    }

    #[test]
    fn the_oldest_reason_must_be_older_than_start_after() {
        let mut c = Case::new();
        c.demand = demand(&[NOW - 9 * MIN, NOW - MIN]);
        c.waits("start_after");
        c.demand = demand(&[NOW - 10 * MIN, NOW - MIN]);
        assert_eq!(c.run(), Verdict::Launch);
    }

    #[test]
    fn cooldown_after_any_end() {
        let mut c = Case::new();
        c.last_end = Some(LastEnd {
            at_ms: NOW - 29 * MIN,
            clean: false,
            session: "s".into(),
            reason: None,
            started_ms: None,
        });
        c.waits("min_gap");
        c.last_end.as_mut().unwrap().at_ms = NOW - 30 * MIN;
        assert_eq!(c.run(), Verdict::Launch);
    }

    #[test]
    fn after_a_clean_suspend_only_reasons_after_its_launch_count() {
        let mut c = Case::new();
        c.last_end = Some(LastEnd {
            at_ms: NOW - 40 * MIN,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(NOW - 50 * MIN),
        });
        // The reason the last lead was launched for.
        c.demand = demand(&[NOW - 60 * MIN]);
        assert_eq!(next_count(1, &c.demand, c.last_end.as_ref()), 0);
        c.waits("no demand");
        // One that arose while it ran (launched -50, ended -40) counts:
        // the suspending lead may never have seen it (AB-3981).
        c.demand = demand(&[NOW - 60 * MIN, NOW - 45 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
        // A record from before AB-3981 has no launch time and filters
        // against the end.
        c.last_end.as_mut().unwrap().started_ms = None;
        assert_eq!(next_count(1, &c.demand, c.last_end.as_ref()), 0);
        c.waits("no demand");
        // A new reason after the end, old enough.
        c.demand = demand(&[NOW - 60 * MIN, NOW - 15 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
        // After a death, the old reason counts again.
        c.last_end.as_mut().unwrap().clean = false;
        c.demand = demand(&[NOW - 60 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
    }

    #[test]
    fn daily_cap_and_max_concurrent() {
        let mut c = Case::new();
        for i in 0..6 {
            c.launches.push(NOW - (i + 1) * MIN);
        }
        c.waits("max_sessions_per_day");
        // Yesterday's launches do not count.
        let mut c = Case::new();
        c.launches.push(NOW - 25 * 60 * MIN);
        assert_eq!(c.run(), Verdict::Launch);
        c.running = 2;
        c.waits("max_concurrent");
    }

    #[test]
    fn no_launch_while_a_lease_is_held_or_not_capable_or_a_session_exists() {
        let mut c = Case::new();
        c.demand.lead_lease = Some(Lease {
            session: "x".into(),
            holder: "a".into(),
            client: None,
            reserved: false,
        });
        c.waits("held by session x");
        let mut c = Case::new();
        c.demand.capable = false;
        c.demand.missing = vec!["os:macos".into()];
        c.waits("missing os:macos");
        let mut c = Case::new();
        c.has_session = true;
        c.waits("tmux session");
    }

    #[test]
    fn backoff_doubles_to_four_hours_and_three_deaths_stop() {
        let m = |n| backoff(n).as_secs() / 60;
        assert_eq!([m(1), m(2), m(3), m(4), m(9)], [30, 60, 120, 240, 240]);
        let mut c = Case::new();
        c.deaths = Deaths {
            count: 2,
            next_ms: Some(NOW + MIN),
            ..Default::default()
        };
        c.waits("backing off after 2");
        c.deaths.next_ms = Some(NOW);
        assert_eq!(c.run(), Verdict::Launch);
        c.deaths.count = 3;
        c.waits("3 deaths in a row");
    }

    #[test]
    fn refusals_and_disable_win() {
        let mut c = Case::new();
        c.refusal = Some("headless worker(s) claude run without [isolation]".into());
        c.waits("refused: headless");
        let mut c = Case::new();
        c.disabled = Some("owner answered disable".into());
        c.waits("disabled on this client");
    }

    #[test]
    fn a_spent_budget_stops_launches() {
        let mut c = Case::new();
        c.over_budget = Some("the automatic share (50%) is spent".into());
        c.waits("no budget for automatic work");
        c.over_budget = None;
        assert_eq!(c.run(), Verdict::Launch);
    }

    /// AB-4231: the host gate defers a launch as the budget does; the
    /// round retries.
    #[test]
    fn the_host_gate_defers_a_launch() {
        let mut c = Case::new();
        c.host_gate =
            Some("min_available_mib: 4096 MiB available, under the floor of 8192 MiB".into());
        c.waits("the host gate holds the launch: min_available_mib: 4096 MiB");
        c.host_gate = Some("max_agent_jobs: 12 agent session(s) and job(s) running".into());
        c.waits("max_agent_jobs");
        c.host_gate = None;
        assert_eq!(c.run(), Verdict::Launch);
    }

    #[test]
    fn a_failed_preflight_stops_launches() {
        let mut c = Case::new();
        c.preflight = Some("credentials: expired".into());
        c.waits("the launch preflight failed: credentials: expired");
        c.preflight = None;
        assert_eq!(c.run(), Verdict::Launch);
    }
}
