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
/// Deaths in a row at the usage-limit banner that are never counted toward
/// [`MAX_DEATHS`] (AB-4996). The backoffs after them add up to 7.5 hours,
/// longer than the subscription's 5-hour window, which the weekly reading
/// does not show. So the next one has outlasted that window, and it is
/// counted when the account reads under [`LIMIT_READS_UNSPENT`].
pub const LIMIT_DEATHS_UNCOUNTED: u32 = 4;
/// The used percentage of the weekly limit under which the account is
/// plainly not spent (AB-4996): well under 100, since the reading is up to
/// 5 minutes old and may be rounded.
pub const LIMIT_READS_UNSPENT: f64 = 90.0;
/// Consecutive passes with demand before a launch.
pub const DEBOUNCE_PASSES: u32 = 2;

/// The wait after the `count`th death in a row: 30 min, 1 h, 2 h, 4 h, 4 h.
pub fn backoff(count: u32) -> Duration {
    let shift = count.saturating_sub(1).min(16);
    FIRST_BACKOFF.saturating_mul(1 << shift).min(MAX_BACKOFF)
}

/// `d`, counted in whole minutes of `minute_ms` milliseconds each (60,000
/// outside tests). Saturates: a huge `stale_demand_minutes`, set to mean
/// "never expire", must not wrap to a window in the past (AB-4263).
pub fn scaled(d: Duration, minute_ms: i64) -> i64 {
    i64::try_from(d.as_secs() / 60)
        .unwrap_or(i64::MAX)
        .saturating_mul(minute_ms)
}

/// The server's demand reasons as the filter sorts them after the last
/// end (AB-3981, AB-4263).
///
/// After a clean end the session is presumed to have handled a reason
/// that became true before its launch, or before its end for a
/// `ready_dispatch` whose task a reason named when it was launched
/// ([`LastEnd::was_launched_for`]). The server dates that one from the
/// newest handoff doc version, and each lead writes a new one listing a
/// still-waiting task again, so filtering it by the launch would relaunch
/// a lead for the same task at every cooldown. A task the session was not
/// launched for, which its own handoff lists, is filtered by the launch
/// like any other reason, so a suspend's Next dispatches start the next
/// lead (AB-4867); that lead is launched for the task, and its listing of
/// it again is held. Such a listing, dated before the end, is
/// [`Sorted::listed`]: it launches a lead but does not take the day's
/// last launch, which a list that changes each session would otherwise
/// spend. Demand that arose while it ran counts, because
/// a suspend takes minutes and a reason arriving between the lead's last
/// demand check and its clean end goes unseen (AB-3981; 48 seconds were
/// enough). The server's times are whole seconds, so a reason of the
/// boundary's own second counts: a relaunch too many rather than a reason
/// lost. A `last_end` record written before AB-3981 has no launch time and
/// falls back to the end.
///
/// The presumption holds for `stale_demand` after the end and no longer
/// (AB-4263): a lead may defer a reason on purpose, and the window keeps it
/// from launching lead after lead for it, but a lead may also drop one (an
/// owner's answer carried out without `apply_answer`, a review it never
/// got to, the listed work a suspend dates), and a reason still there past
/// the window launches a lead again.
#[derive(Debug, Default)]
pub struct Sorted<'a> {
    /// Not presumed handled: no clean end, or newer than its boundary.
    pub fresh: Vec<&'a Reason>,
    /// A `ready_dispatch` for a task the ended session was not launched
    /// for, dated from its launch on and before its end: the ended lead's
    /// own handoff listing it (AB-4867). It counts toward a launch, but,
    /// like an expired reason, not toward the day's last one.
    pub listed: Vec<&'a Reason>,
    /// Presumed handled, inside the window: they hold no launch.
    pub held: Vec<&'a Reason>,
    /// Presumed handled, but the window has passed: they count again.
    pub expired: Vec<&'a Reason>,
    /// When the window ends (or ended): the clean end plus
    /// `stale_demand`. `None` without a clean end.
    pub expires_ms: Option<i64>,
}

impl<'a> Sorted<'a> {
    /// The reasons that count toward a launch.
    pub fn effective(&self) -> Vec<&'a Reason> {
        self.fresh
            .iter()
            .chain(&self.listed)
            .chain(&self.expired)
            .copied()
            .collect()
    }
}

/// Sort `d`'s reasons at `now_ms` against `last`, with `stale_ms` the
/// window, already scaled to the loop's minute.
pub fn sort_reasons<'a>(
    d: &'a Demand,
    last: Option<&LastEnd>,
    now_ms: i64,
    stale_ms: i64,
) -> Sorted<'a> {
    let mut out = Sorted::default();
    let Some(e) = last.filter(|e| e.clean) else {
        out.fresh = d.reasons.iter().collect();
        return out;
    };
    let expires = e.at_ms.saturating_add(stale_ms);
    out.expires_ms = Some(expires);
    let second = |ms: i64| ms.div_euclid(1000) * 1000;
    for r in &d.reasons {
        let listing = r.kind == "ready_dispatch";
        // A task the session was launched for that its handoff doc lists
        // (again) is not news to the next lead; one it was not launched
        // for is (AB-4867).
        let from = if listing && e.was_launched_for(&r.task) {
            e.at_ms
        } else {
            e.filter_from()
        };
        if r.since >= second(from) {
            if listing && r.since < second(e.at_ms) {
                out.listed.push(r);
            } else {
                out.fresh.push(r);
            }
        } else if now_ms < expires {
            out.held.push(r);
        } else {
            out.expired.push(r);
        }
    }
    out
}

/// Whether the day's reserve (AB-4263, AB-4867) binds: reasons count, but
/// none is fresh, and the day has `launches_today` of `cap` launches with
/// one left. A cap of 1 keeps no reserve. [`decide`] checks it past its
/// other gates; the loop keeps the reserve record and its log counter while
/// it binds, across the verdicts of those gates (AB-4676).
pub fn reserve_binds(sorted: &Sorted<'_>, launches_today: u32, cap: u32) -> bool {
    cap > 1
        && launches_today + 1 == cap
        && sorted.fresh.is_empty()
        && !sorted.effective().is_empty()
}

/// The reasons that count at `now_ms`: [`Sorted::effective`].
pub fn effective_reasons<'a>(
    d: &'a Demand,
    last: Option<&LastEnd>,
    now_ms: i64,
    stale_ms: i64,
) -> Vec<&'a Reason> {
    sort_reasons(d, last, now_ms, stale_ms).effective()
}

/// The debounce counter after a pass that saw `d`.
pub fn next_count(
    prev: u32,
    d: &Demand,
    last: Option<&LastEnd>,
    now_ms: i64,
    stale_ms: i64,
) -> u32 {
    if effective_reasons(d, last, now_ms, stale_ms).is_empty() {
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
    /// `[leads] stale_demand_minutes` (AB-4263).
    pub stale_demand: Duration,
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
    /// The day's last launch is kept for new demand, and every reason is
    /// one whose suppression expired (AB-4263) or the ended lead's own
    /// listing of a task (AB-4867). Apart from `Wait`, so the loop logs it
    /// as seldom as the filtered line and `leads` shows it.
    Reserved(String),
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
    let sorted = sort_reasons(i.demand, i.last_end, i.now_ms, ms(i.stale_demand));
    let reasons = sorted.effective();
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
            "backing off after {} until {}",
            i.deaths.backed_off_for(),
            super::rfc3339(next)
        ));
    }
    let cap = i.project.max_sessions_per_day();
    if i.launches.today(i.now_ms) >= cap {
        return wait("max_sessions_per_day reached".into());
    }
    // A launch for expired reasons and the ended lead's own listings
    // alone leaves the day's last launch to new demand (AB-4263, AB-4867):
    // a task that waits all day and is listed again by each lead, or a
    // list that changes each session, would otherwise spend the cap, and
    // an owner's answer later that day would wait for the next. A cap of 1
    // keeps no reserve.
    if reserve_binds(&sorted, i.launches.today(i.now_ms), cap) {
        let why = match (sorted.expired.is_empty(), sorted.listed.is_empty()) {
            (false, true) => format!(
                "every reason is one whose suppression expired at {}",
                super::rfc3339(sorted.expires_ms.unwrap_or(i.now_ms))
            ),
            (true, _) => "every reason is a task the last lead's handoff lists".to_string(),
            (false, false) => format!(
                "every reason is a task the last lead's handoff lists or one whose \
                 suppression expired at {}",
                super::rfc3339(sorted.expires_ms.unwrap_or(i.now_ms))
            ),
        };
        return Verdict::Reserved(format!(
            "max_sessions_per_day less one reached: the last launch of the day is kept for \
             new demand, and {why}"
        ));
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
    const HOUR: i64 = 60 * MIN;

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

    /// AB-4676: the reserve is the one launch left under a cap over 1. With
    /// the cap reached (lowered during the day, say) none is left to keep.
    #[test]
    fn the_reserve_binds_only_with_one_launch_left() {
        let reason = Reason {
            kind: "review".into(),
            task: "AB-1".into(),
            since: 0,
        };
        let sorted = Sorted {
            expired: vec![&reason],
            ..Default::default()
        };
        for cap in 0..=6 {
            for today in 0..=8 {
                assert_eq!(
                    reserve_binds(&sorted, today, cap),
                    cap > 1 && today == cap - 1,
                    "{today} of {cap}"
                );
            }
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
        stale: Duration,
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
                stale: Duration::from_secs(3600),
                now: NOW,
            }
        }
        fn run(&self) -> Verdict {
            decide(&Input {
                now_ms: self.now,
                minute_ms: MIN,
                stale_demand: self.stale,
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
                Verdict::Wait(w) | Verdict::Reserved(w) => {
                    assert!(w.contains(what), "{w} lacks {what}")
                }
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

    /// A server before `allow_release` (AB-5490) sends settings without it,
    /// and one before lead settings sends none: both read as false.
    #[test]
    fn a_demand_without_allow_release_reads_it_as_false() {
        let d: Demand = serde_json::from_str(r#"{"needed": true}"#).unwrap();
        assert!(!d.settings.allow_release);
        let d: Demand = serde_json::from_str(
            r#"{"settings": {"enabled": true, "requires": [], "allow_merge": true}}"#,
        )
        .unwrap();
        assert!(d.settings.allow_merge);
        assert!(!d.settings.allow_release);
    }

    #[test]
    fn debounce_needs_two_consecutive_passes() {
        let d = demand(&[NOW - 20 * MIN]);
        assert_eq!(next_count(0, &d, None, NOW, HOUR), 1);
        assert_eq!(next_count(1, &d, None, NOW, HOUR), 2);
        assert_eq!(next_count(2, &demand(&[]), None, NOW, HOUR), 0);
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
            launched_for: None,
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
            launched_for: None,
        });
        // The reason the last lead was launched for.
        c.demand = demand(&[NOW - 60 * MIN]);
        assert_eq!(
            next_count(1, &c.demand, c.last_end.as_ref(), c.now, HOUR),
            0
        );
        c.waits("no demand");
        // One that arose while it ran (launched -50, ended -40) counts:
        // the suspending lead may never have seen it (AB-3981).
        c.demand = demand(&[NOW - 60 * MIN, NOW - 45 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
        // A record from before AB-3981 has no launch time and filters
        // against the end.
        c.last_end.as_mut().unwrap().started_ms = None;
        assert_eq!(
            next_count(1, &c.demand, c.last_end.as_ref(), c.now, HOUR),
            0
        );
        c.waits("no demand");
        // A new reason after the end, old enough.
        c.demand = demand(&[NOW - 60 * MIN, NOW - 15 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
        // After a death, the old reason counts again.
        c.last_end.as_mut().unwrap().clean = false;
        c.demand = demand(&[NOW - 60 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
    }

    /// AB-4263: a reason the filter holds back holds a launch back for
    /// `stale_demand` after the clean end, and no longer: one older than
    /// the session's launch, and a `ready_dispatch` dated just before its
    /// end (a suspending lead's own handoff doc).
    #[test]
    fn a_held_back_reason_suppresses_a_launch_inside_the_window_and_not_after() {
        let end = NOW - 30 * MIN;
        let last = LastEnd {
            at_ms: end,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(end - 40 * MIN),
            launched_for: None,
        };
        let older_than_launch = demand(&[end - 50 * MIN]);
        let mut listed = demand(&[end - 5_000]);
        listed.reasons[0].kind = "ready_dispatch".into();
        for d in [older_than_launch, listed] {
            let mut c = Case::new();
            c.last_end = Some(last.clone());
            c.demand = d;
            // Inside the default 60 minutes of the end: held.
            for at in [end, end + 59 * MIN, end + 60 * MIN - 1] {
                c.now = at;
                let s = sort_reasons(&c.demand, c.last_end.as_ref(), at, HOUR);
                assert_eq!((s.held.len(), s.expired.len()), (1, 0), "at {at}");
                assert_eq!(s.expires_ms, Some(end + HOUR));
                assert_eq!(next_count(1, &c.demand, c.last_end.as_ref(), at, HOUR), 0);
                c.waits("no demand");
            }
            // From the window's end on, it counts again.
            c.now = end + 60 * MIN;
            let s = sort_reasons(&c.demand, c.last_end.as_ref(), c.now, HOUR);
            assert_eq!((s.held.len(), s.expired.len()), (0, 1));
            assert_eq!(c.run(), Verdict::Launch);
            // The window is configurable.
            c.stale = Duration::from_secs(90 * 60);
            c.waits("no demand");
            c.now = end + 90 * MIN;
            assert_eq!(c.run(), Verdict::Launch);
        }
        // `[leads] stale_demand_minutes` defaults to 60.
        let cfg: crate::config::LeadsConfig = toml::from_str("").unwrap();
        assert_eq!(cfg.stale_demand(), Duration::from_secs(3600));
        let cfg: crate::config::LeadsConfig = toml::from_str("stale_demand_minutes = 15").unwrap();
        assert_eq!(cfg.stale_demand(), Duration::from_secs(900));
    }

    /// A clean end at `end` of a session launched 40 minutes before it,
    /// with `launched_for` the tasks its launch's demand named.
    fn clean_end(end: i64, launched_for: Option<&[&str]>) -> LastEnd {
        LastEnd {
            at_ms: end,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(end - 40 * MIN),
            launched_for: launched_for.map(|l| l.iter().map(|t| t.to_string()).collect()),
        }
    }

    fn listing(task: &str, since: i64) -> Demand {
        let mut d = demand(&[since]);
        d.reasons[0].kind = "ready_dispatch".into();
        d.reasons[0].task = task.into();
        d
    }

    /// AB-4867, the lead-suspend shape: the suspend writes its handoff doc
    /// and releases 4 seconds later, so the server dates the doc's Next
    /// dispatches before the end. A task the session was not launched
    /// for is news to the next lead: it launches once `min_gap_minutes`
    /// has passed, with no doc amendment.
    #[test]
    fn a_suspends_own_next_dispatches_launch_the_next_lead() {
        let end = NOW - 30 * MIN;
        let mut c = Case::new();
        c.demand = listing("AB-2", end - 4_000);
        for launched_with in [&[][..], &["AB-1"], &["AB-3", "AB-5"]] {
            c.last_end = Some(clean_end(end, Some(launched_with)));
            let s = sort_reasons(&c.demand, c.last_end.as_ref(), c.now, HOUR);
            assert_eq!(
                (s.fresh.len(), s.listed.len(), s.held.len()),
                (0, 1, 0),
                "{launched_with:?}"
            );
            assert_eq!(c.run(), Verdict::Launch, "{launched_with:?}");
            // Not inside the cooldown, as for any reason.
            c.now = end + 29 * MIN;
            c.waits("min_gap");
            c.now = NOW;
        }
        // A listing older than the session's launch is not the session's
        // own: held as before, though the task is new to that list.
        c.demand = listing("AB-2", end - 41 * MIN);
        c.waits("no demand");
    }

    /// AB-4867: a task a reason named when the session was launched (a
    /// listing, a review, an aged task) that its handoff lists (it still
    /// waits) is held for the window from the end, as before (AB-4263),
    /// and so is any listing after a record from before AB-4867, which
    /// does not say what the launch was for. Only a doc version after the
    /// end counts at once.
    #[test]
    fn a_task_the_session_was_launched_for_and_lists_is_held_as_before() {
        let end = NOW - 30 * MIN;
        for last in [
            clean_end(end, Some(&["AB-1", "AB-2"])),
            clean_end(end, None),
        ] {
            let mut c = Case::new();
            c.last_end = Some(last.clone());
            c.demand = listing("AB-2", end - 4_000);
            let s = sort_reasons(&c.demand, c.last_end.as_ref(), c.now, HOUR);
            assert_eq!((s.fresh.len(), s.held.len()), (0, 1), "{last:?}");
            c.waits("no demand");
            c.now = end + 60 * MIN;
            assert_eq!(c.run(), Verdict::Launch, "past the window: {last:?}");
            // A doc amended after the end dates it after the end.
            c.now = NOW;
            c.demand = listing("AB-2", end);
            assert_eq!(c.run(), Verdict::Launch, "{last:?}");
            // After a death every listing counts.
            c.demand = listing("AB-2", end - 4_000);
            c.last_end.as_mut().unwrap().clean = false;
            assert_eq!(c.run(), Verdict::Launch, "{last:?}");
        }
    }

    /// AB-4867 case 1, a task left in review that waits on CI: the lead
    /// launched for it reviewed and accepted the attempt, released the
    /// task to wait on rack-ci, and ended clean. `decide` sees only the
    /// `review` reason (the accepted attempt and the open pull request are
    /// not in the demand). The reason predates the launch, so it is held
    /// for `stale_demand_minutes` after the end and then launches a lead,
    /// with no option to set: the window is the aging window. A reason
    /// dated from the release while the session ran counts at once.
    #[test]
    fn a_review_that_waits_on_ci_after_a_clean_end_launches_after_the_window() {
        let end = NOW - 30 * MIN;
        let mut c = Case::new();
        c.last_end = Some(clean_end(end, Some(&[])));
        // In review since before the launch, unleased.
        c.demand = demand(&[end - 50 * MIN]);
        for at in [end + 30 * MIN, end + 59 * MIN, end + 60 * MIN - 1] {
            c.now = at;
            c.waits("no demand");
        }
        c.now = end + 60 * MIN;
        assert_eq!(c.run(), Verdict::Launch);
        // Not before the window ends, however long the default window.
        c.stale = Duration::from_secs(120 * 60);
        c.waits("no demand");
        c.now = end + 120 * MIN;
        assert_eq!(c.run(), Verdict::Launch);
        // Released into review while the session ran (21:04 in a session
        // that ended at 21:36): the next lead's, after the cooldown.
        c.stale = Duration::from_secs(3600);
        c.demand = demand(&[end - 32 * MIN]);
        c.now = end + 30 * MIN;
        assert_eq!(c.run(), Verdict::Launch);
    }

    /// AB-4263: a huge `stale_demand_minutes`, meant as "never expire",
    /// saturates instead of wrapping to a window that has already ended.
    #[test]
    fn a_huge_stale_demand_window_never_expires() {
        assert_eq!(scaled(Duration::MAX, MIN), i64::MAX);
        assert_eq!(
            scaled(Duration::from_secs(u64::MAX), 1),
            (u64::MAX / 60) as i64
        );
        assert_eq!(scaled(Duration::from_secs(3600), MIN), HOUR);
        let cfg: crate::config::LeadsConfig =
            toml::from_str(&format!("stale_demand_minutes = {}", u64::MAX)).unwrap();
        let mut c = Case::new();
        c.stale = cfg.stale_demand();
        c.last_end = Some(LastEnd {
            at_ms: NOW - 30 * MIN,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(NOW - 70 * MIN),
            launched_for: None,
        });
        c.demand = demand(&[NOW - 80 * MIN]);
        for at in [NOW, NOW + 365 * 24 * HOUR] {
            c.now = at;
            let s = sort_reasons(&c.demand, c.last_end.as_ref(), at, scaled(c.stale, MIN));
            assert_eq!((s.held.len(), s.expired.len()), (1, 0), "at {at}");
            assert_eq!(s.expires_ms, Some(i64::MAX));
            c.waits("no demand");
        }
    }

    /// AB-4263: expired reasons alone do not take the day's last launch;
    /// a fresh reason does.
    #[test]
    fn expired_reasons_alone_leave_the_last_launch_of_the_day_to_new_demand() {
        let mut c = Case::new();
        c.last_end = Some(LastEnd {
            at_ms: NOW - 61 * MIN,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(NOW - 70 * MIN),
            launched_for: None,
        });
        c.demand = demand(&[NOW - 80 * MIN]);
        for i in 0..4 {
            c.launches.push(NOW - (100 + i) * MIN);
        }
        assert_eq!(c.run(), Verdict::Launch, "4 of 6");
        c.launches.push(NOW - 99 * MIN);
        assert!(matches!(c.run(), Verdict::Reserved(_)));
        c.waits("the last launch of the day is kept for new demand");
        // A reason newer than the session's launch takes it.
        c.demand = demand(&[NOW - 80 * MIN, NOW - 65 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
        c.launches.push(NOW - 98 * MIN);
        c.waits("max_sessions_per_day reached");
        // A cap of 1 keeps no reserve.
        let mut c = Case::new();
        c.project = toml::from_str("repo = \"/r\"\nmax_sessions_per_day = 1").unwrap();
        c.last_end = Some(LastEnd {
            at_ms: NOW - 61 * MIN,
            clean: true,
            session: "s".into(),
            reason: None,
            started_ms: Some(NOW - 70 * MIN),
            launched_for: None,
        });
        c.demand = demand(&[NOW - 80 * MIN]);
        assert_eq!(c.run(), Verdict::Launch);
    }

    /// AB-4867: the ended lead's own listing of a task it was not
    /// launched for launches a lead, but not the day's last one, with or
    /// without an expired reason beside it. A listing dated after the end
    /// (an amended doc) is new demand and takes it.
    #[test]
    fn a_suspends_own_listing_leaves_the_last_launch_of_the_day_to_new_demand() {
        let end = NOW - 30 * MIN;
        let mut c = Case::new();
        c.last_end = Some(clean_end(end, Some(&["AB-1"])));
        c.demand = listing("AB-2", end - 4_000);
        for i in 0..5 {
            c.launches.push(NOW - (100 + i) * MIN);
        }
        let Verdict::Reserved(why) = c.run() else {
            panic!("{:?}", c.run())
        };
        assert!(
            why.contains("a task the last lead's handoff lists"),
            "{why}"
        );
        assert!(!why.contains("expired"), "{why}");
        // With an expired reason too.
        c.demand.reasons.push(Reason {
            kind: "review".into(),
            task: "AB-1".into(),
            since: end - 2 * HOUR,
        });
        c.now = end + HOUR;
        let Verdict::Reserved(why) = c.run() else {
            panic!("{:?}", c.run())
        };
        assert!(
            why.contains("lists or one whose suppression expired"),
            "{why}"
        );
        // An amended doc, dated after the end, takes it.
        c.demand = listing("AB-2", end);
        assert_eq!(c.run(), Verdict::Launch);
        // So does an owner's answer beside the listing.
        c.demand = listing("AB-2", end - 4_000);
        c.demand.reasons.push(Reason {
            kind: "owner_answered".into(),
            task: "AB-9".into(),
            since: end + MIN,
        });
        assert_eq!(c.run(), Verdict::Launch);
        // Below the cap less one, the listing launches.
        c.demand = listing("AB-2", end - 4_000);
        c.launches = Launches::default();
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
        // AB-4996: a session stopped at its usage limit backs off too, with
        // no death counted, and the wait says so.
        c.deaths = Deaths {
            limit_count: 1,
            next_ms: Some(NOW + MIN),
            ..Default::default()
        };
        c.waits("backing off after 1 session(s) in a row stopped at the usage limit until");
        c.deaths = Deaths::default();
        c.deaths.count = 3;
        c.waits("3 deaths in a row");
    }

    /// AB-4996: the backoffs after the uncounted limit deaths outlast a
    /// 5-hour window, and one fewer would not.
    #[test]
    fn the_uncounted_limit_deaths_outlast_a_five_hour_window() {
        let waited = |n: u32| (1..=n).map(|c| backoff(c).as_secs() / 60).sum::<u64>();
        assert_eq!(waited(LIMIT_DEATHS_UNCOUNTED), 450);
        assert!(waited(LIMIT_DEATHS_UNCOUNTED - 1) < 300);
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
