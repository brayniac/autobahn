//! The budget summary the client registers (AB-5349): each
//! `[subscriptions]` entry's thresholds, which workers and leads route to
//! it, and its standing as this round's budget read left it, for the web
//! UI's Accounts page and `list_clients`.
//!
//! It reads nothing itself. A `[leads]` subscription's standing is the
//! one the round computed ([`super::lead_pools`]); any other entry's comes
//! from the service's budget cache
//! ([`crate::budget::Budget::standing_cached`]). That cache is shared only
//! with the service's own dispatcher: a `dispatch` from an agent session
//! runs in another process (the stdio MCP client) with its own `Budget`,
//! so a subscription that only such workers use often reads
//! [`Unread::NotRead`] (AB-6305 is to share the readings). It carries
//! config keys, shares and percentages only: never a token, a credentials
//! or profile path, an account email or an error's text, only a fixed
//! [`Unread`] reason.

use autobahn_types::budget::{
    self as wire, BudgetReport, LeftOut, MAX_NAME, MAX_ROUTES, MAX_SUBSCRIPTIONS, State,
    SubscriptionBudget, Unread,
};

use super::{LeadPool, rfc3339, vendor_of};
use crate::budget::{Budget, Over, Phase, Standing, allowance};
use crate::config::{Config, LeadProject, Pacing, SubscriptionConfig};

/// Rounds a percentage to 0.1, so a paced allowance that grows every
/// minute does not make every round's summary a new one.
fn pct(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn phase(p: Phase) -> wire::Phase {
    match p {
        Phase::Flat => wire::Phase::Flat,
        Phase::Paced { .. } => wire::Phase::Paced,
        Phase::Burn => wire::Phase::Burn,
    }
}

/// Names of `names` within [`MAX_NAME`], at most [`MAX_ROUTES`] of them,
/// and how many were left out.
fn routes(names: impl Iterator<Item = String>) -> (Vec<String>, u32) {
    let mut kept = Vec::new();
    let mut dropped = 0;
    for n in names {
        if kept.len() < MAX_ROUTES && wire::name_ok("a route", &n).is_ok() {
            kept.push(n);
        } else {
            dropped += 1;
        }
    }
    (kept, dropped)
}

/// The summary of every `[subscriptions]` entry of `cfg` at `now`, or
/// `None` when it has none, and what it left out, in words for the log.
/// `pools` are this round's `[leads]` standings, `projects` the lead
/// projects the client registers (enabled, and not turned off on the
/// machine). A route name out of the server's bounds is left out of its
/// entry; an entry whose own name is, or past [`MAX_SUBSCRIPTIONS`], is
/// left out whole; [`BudgetReport::left_out`] counts both.
pub(crate) async fn report(
    cfg: &Config,
    budget: &Budget,
    pools: &[LeadPool<'_>],
    projects: &[(String, &LeadProject)],
    now: i64,
) -> (Option<BudgetReport>, Vec<String>) {
    let mut notes = Vec::new();
    if cfg.subscriptions.is_empty() {
        return (None, notes);
    }
    let leads: Vec<&str> = cfg
        .lead_subscriptions()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let singular = cfg.leads.subscriptions.is_empty();
    let mut left_out = LeftOut::default();
    let mut subscriptions = Vec::new();
    for (name, sub) in &cfg.subscriptions {
        if subscriptions.len() >= MAX_SUBSCRIPTIONS {
            left_out.subscriptions += 1;
            continue;
        }
        let standing = match pools.iter().find(|p| p.name == *name) {
            Some(p) => p.standing.clone(),
            None => budget.standing_cached(name, sub, now).await,
        };
        let mut s = entry(name, sub, &standing, budget, now);
        let (workers, dropped) = routes(
            cfg.workers
                .iter()
                .filter(|(_, w)| cfg.subscription_of(w).is_some_and(|(n, _)| n == name))
                .map(|(w, _)| w.clone()),
        );
        s.workers = workers;
        left_out.routes += dropped;
        s.leads = leads.contains(&name.as_str());
        if s.leads {
            let any_vendor = singular || sub.vendor.is_none();
            let (lead_projects, dropped) = routes(
                projects
                    .iter()
                    .filter(|(_, p)| {
                        any_vendor || sub.vendor.as_deref() == Some(&vendor_of(&p.command))
                    })
                    .map(|(k, _)| k.clone()),
            );
            s.lead_projects = lead_projects;
            left_out.routes += dropped;
        }
        match s.validate() {
            Ok(()) => subscriptions.push(s),
            Err(e) => {
                left_out.subscriptions += 1;
                notes.push(format!(
                    "subscription {name} is left out of the budget summary: {e}"
                ));
            }
        }
    }
    if subscriptions.len() >= MAX_SUBSCRIPTIONS && left_out.subscriptions > 0 {
        notes.push(format!(
            "the budget summary lists the first {MAX_SUBSCRIPTIONS} subscriptions only"
        ));
    }
    if left_out.routes > 0 {
        notes.push(format!(
            "{} worker or lead project names are left out of the budget summary \
             (at most {MAX_ROUTES} per subscription, of at most {MAX_NAME} characters)",
            left_out.routes
        ));
    }
    let r = BudgetReport {
        at: rfc3339(now),
        subscriptions,
        left_out: (left_out != LeftOut::default()).then_some(left_out),
    };
    match r.validate() {
        Ok(()) => (Some(r), notes),
        Err(e) => {
            notes.push(format!("no budget summary is registered: {e}"));
            (None, notes)
        }
    }
}

/// One subscription's entry, without its routing.
fn entry(
    name: &str,
    sub: &SubscriptionConfig,
    standing: &Standing,
    budget: &Budget,
    now: i64,
) -> SubscriptionBudget {
    let share = sub.automatic_share();
    // The reading the standing came from, when one did: the cached one of
    // the current window (the cache is what served the round).
    let cached = budget.cached(name);
    let current = cached
        .as_ref()
        .filter(|(r, _)| r.resets_at_ms.is_none_or(|t| now < t));
    let mut s = SubscriptionBudget {
        name: name.to_string(),
        vendor: sub.vendor().to_string(),
        automatic_share: share,
        pacing: match sub.pacing() {
            Pacing::Linear => wire::Pacing::Linear,
            Pacing::None => wire::Pacing::None,
        },
        burn_window_hours: sub.burn_window_hours(),
        burn_share: sub.burn_share(),
        state: State::Unknown,
        phase: None,
        used_percent: None,
        allowed_percent: None,
        resets_at: None,
        read_at: None,
        unread: None,
        workers: Vec::new(),
        leads: false,
        lead_projects: Vec::new(),
    };
    let reading = |s: &mut SubscriptionBudget| {
        if let Some((r, at)) = current {
            s.used_percent = Some(pct(r.used_percent));
            s.resets_at = r.resets_at_ms.map(rfc3339);
            s.read_at = Some(rfc3339(*at));
        }
    };
    // Why no reading serves: the last read's failure when it failed, else
    // nothing has read it (since its window reset, when a reading of an
    // earlier window is cached).
    let unread_why = || {
        if sub.vendor() != crate::config::DEFAULT_VENDOR {
            return Unread::NoReader;
        }
        budget.failure(name).unwrap_or(Unread::NotRead)
    };
    match standing {
        Standing::Ungated => {
            s.state = State::Ungated;
            s.allowed_percent = Some(100.0);
            s.unread = Some(Unread::NoReader);
        }
        Standing::Unlimited { unread } => {
            s.state = State::Unlimited;
            s.allowed_percent = Some(100.0);
            if unread.is_some() {
                s.unread = Some(unread_why());
            } else {
                reading(&mut s);
                s.unread = budget.failure(name);
            }
        }
        Standing::Under {
            used_percent,
            allowance: a,
            ..
        } => {
            s.state = State::Under;
            reading(&mut s);
            s.unread = budget.failure(name);
            s.used_percent = Some(pct(*used_percent));
            s.allowed_percent = Some(pct(a.allowed * 100.0));
            s.phase = Some(phase(a.phase));
            s.resets_at = a.resets_at_ms.map(rfc3339);
        }
        Standing::Over { case, .. } => {
            s.state = match case {
                Over::Paced => State::OverPaced,
                Over::Spent => State::OverSpent,
                Over::Burn => State::OverBurn,
                Over::Limit => State::OverLimit,
            };
            reading(&mut s);
            s.unread = budget.failure(name);
            if *case == Over::Limit {
                s.allowed_percent = Some(100.0);
            } else if share <= 0.0 {
                s.allowed_percent = Some(0.0);
            } else if let Some((r, _)) = current
                && let Ok(a) = allowance(sub, r.resets_at_ms, now)
            {
                s.allowed_percent = Some(pct(a.allowed * 100.0));
                s.phase = Some(phase(a.phase));
            }
        }
        Standing::Unknown { .. } => {
            s.state = State::Unknown;
            s.unread = Some(unread_why());
        }
    }
    s
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::budget::{FakeUsage, Reading};

    const MIN: i64 = 60_000;
    const HOUR: i64 = 60 * MIN;
    /// 2027-01-01T00:00:00Z.
    const NOW: i64 = 1_798_761_600_000;

    fn config(toml: &str) -> Config {
        toml::from_str(toml).unwrap()
    }

    const TOML: &str = r#"
[subscriptions.team-max]
automatic_share = 0.5
profile = "/home/someone/.claude-team"
credentials = "/home/someone/.claude-team/.credentials.json"

[subscriptions.spare]
automatic_share = 1
pacing = "none"
burn_window_hours = 0

[subscriptions.other-cli]
vendor = "othercli"
automatic_share = 1

[workers.claude]
agent = "claude-code"
model = "m"
command = ["claude"]
billing = "subscription"
subscription = "team-max"

[workers.local]
agent = "pi"
model = "m"
command = ["pi"]
billing = "local"

[leads]
enabled = true
subscriptions = ["team-max", "spare"]

[leads.projects.WEB]
repo = "/tmp/web"

[leads.projects.API]
repo = "/tmp/api"
"#;

    /// The report of `cfg`'s enabled lead projects, with no notes.
    async fn run(cfg: &Config, b: &Budget, pools: &[LeadPool<'_>], now: i64) -> BudgetReport {
        let projects = cfg.leads.enabled_projects();
        let (r, notes) = report(cfg, b, pools, &projects, now).await;
        assert!(notes.is_empty(), "{notes:?}");
        r.unwrap()
    }

    fn team(r: &BudgetReport) -> &SubscriptionBudget {
        r.subscriptions
            .iter()
            .find(|s| s.name == "team-max")
            .unwrap()
    }

    /// A budget whose provider answers 10% used, resetting an hour from
    /// `NOW`, while `fail` is unset, and an expired login once it is set.
    fn switch() -> (Budget, Arc<std::sync::atomic::AtomicBool>) {
        use std::sync::atomic::AtomicBool;
        let fail = Arc::new(AtomicBool::new(false));
        let f = fail.clone();
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            if f.load(Ordering::SeqCst) {
                return Err(crate::budget::tag(
                    Unread::Expired,
                    anyhow::anyhow!("token expired"),
                ));
            }
            Ok(Reading {
                used_percent: 10.0,
                resets_at_ms: Some(NOW + HOUR),
                source: None,
            })
        }))));
        (b, fail)
    }

    #[tokio::test]
    async fn a_failure_after_the_reset_says_why_the_read_failed() {
        let cfg = config(TOML);
        let (b, fail) = switch();
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        assert_eq!(team(&run(&cfg, &b, &pools, NOW).await).state, State::Under);
        fail.store(true, Ordering::SeqCst);
        let later = NOW + 2 * HOUR;
        let pools = super::super::lead_pools(&cfg, &b, later).await;
        let t = team(&run(&cfg, &b, &pools, later).await).clone();
        assert_eq!(t.state, State::Unknown);
        assert_eq!(t.unread, Some(Unread::Expired));
    }

    #[tokio::test]
    async fn a_reset_with_no_read_since_is_not_read() {
        let cfg = config(TOML);
        let (b, _) = switch();
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        run(&cfg, &b, &pools, NOW).await;
        // Past the reset, and no round read it since.
        let t = team(&run(&cfg, &b, &[], NOW + 2 * HOUR).await).clone();
        assert_eq!(t.state, State::Unknown);
        assert_eq!(t.unread, Some(Unread::NotRead));
    }

    #[tokio::test]
    async fn a_failing_read_is_named_while_the_old_reading_serves() {
        let cfg = config(TOML);
        let (b, fail) = switch();
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = run(&cfg, &b, &pools, NOW).await;
        assert_eq!(team(&r).unread, None);
        let spare = r.subscriptions.iter().find(|s| s.name == "spare").unwrap();
        assert_eq!((spare.state, spare.unread), (State::Unlimited, None));
        fail.store(true, Ordering::SeqCst);
        // Past the cache's lifetime, before the reset: the read fails and
        // the old reading serves.
        let later = NOW + 10 * MIN;
        let pools = super::super::lead_pools(&cfg, &b, later).await;
        let r = run(&cfg, &b, &pools, later).await;
        let t = team(&r);
        assert_eq!(t.state, State::Under);
        assert_eq!(t.used_percent, Some(10.0));
        assert_eq!(t.read_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert_eq!(t.unread, Some(Unread::Expired));
        let spare = r.subscriptions.iter().find(|s| s.name == "spare").unwrap();
        assert_eq!(spare.state, State::Unlimited);
        assert_eq!(spare.unread, Some(Unread::Expired));
    }

    #[tokio::test]
    async fn a_long_name_leaves_out_the_route_or_the_entry_and_counts_it() {
        let long = "w".repeat(MAX_NAME + 1);
        let cfg = config(&format!(
            "{TOML}\n[workers.{long}]\nagent = \"claude-code\"\nmodel = \"m\"\n\
             command = [\"claude\"]\nbilling = \"subscription\"\n\
             subscription = \"team-max\"\n\n[subscriptions.{long}]\n"
        ));
        let (b, _) = fake(10.0, 3 * 24 * HOUR);
        let projects = cfg.leads.enabled_projects();
        let (r, notes) = report(&cfg, &b, &[], &projects, NOW).await;
        let r = r.unwrap();
        r.validate().unwrap();
        assert_eq!(team(&r).workers, ["claude"]);
        assert!(!r.subscriptions.iter().any(|s| s.name == long));
        assert_eq!(
            r.left_out,
            Some(LeftOut {
                subscriptions: 1,
                routes: 1
            })
        );
        assert_eq!(notes.len(), 2, "{notes:?}");
        let json = serde_json::to_value(&r).unwrap();
        assert_eq!(
            json["left_out"],
            serde_json::json!({"subscriptions": 1, "routes": 1})
        );
    }

    /// A budget whose provider answers `used` percent, resetting `left`
    /// from now, and counts its reads.
    fn fake(used: f64, left: i64) -> (Budget, Arc<AtomicUsize>) {
        let n = Arc::new(AtomicUsize::new(0));
        let n2 = n.clone();
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(move |_, _| {
            n2.fetch_add(1, Ordering::SeqCst);
            Ok(Reading {
                used_percent: used,
                resets_at_ms: Some(NOW + left),
                source: None,
            })
        }))));
        (b, n)
    }

    #[tokio::test]
    async fn the_report_reuses_the_rounds_readings_and_reads_nothing_itself() {
        let cfg = config(TOML);
        let (b, reads) = fake(10.0, 3 * 24 * HOUR);
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let after_round = reads.load(Ordering::SeqCst);
        assert_eq!(after_round, 2, "the round read team-max and spare");
        let r = run(&cfg, &b, &pools, NOW).await;
        assert_eq!(reads.load(Ordering::SeqCst), after_round);
        assert_eq!(r.at, "2027-01-01T00:00:00Z");
        let names: Vec<&str> = r.subscriptions.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["other-cli", "spare", "team-max"]);

        let team = &r.subscriptions[2];
        assert_eq!(team.state, State::Under);
        assert_eq!(team.phase, Some(wire::Phase::Paced));
        assert_eq!(team.used_percent, Some(10.0));
        // Four of seven days elapsed, of a share of 50%.
        assert_eq!(team.allowed_percent, Some(28.6));
        assert_eq!(team.resets_at.as_deref(), Some("2027-01-04T00:00:00Z"));
        assert_eq!(team.read_at.as_deref(), Some("2027-01-01T00:00:00Z"));
        assert_eq!(team.workers, ["claude"]);
        assert!(team.leads);
        assert_eq!(team.lead_projects, ["API", "WEB"]);

        let spare = &r.subscriptions[1];
        assert_eq!(spare.state, State::Unlimited);
        assert_eq!(spare.allowed_percent, Some(100.0));
        assert_eq!(spare.used_percent, Some(10.0));
        assert_eq!(spare.pacing, wire::Pacing::None);
        assert!(spare.workers.is_empty());

        let other = &r.subscriptions[0];
        assert_eq!(other.state, State::Ungated);
        assert_eq!(other.unread, Some(Unread::NoReader));
        assert!(!other.leads);
        assert!(other.lead_projects.is_empty());
    }

    #[tokio::test]
    async fn a_worker_subscription_nothing_read_is_not_read_and_not_fetched() {
        let cfg = config(TOML);
        let (b, reads) = fake(10.0, 3 * 24 * HOUR);
        let r = run(&cfg, &b, &[], NOW).await;
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        let team = r
            .subscriptions
            .iter()
            .find(|s| s.name == "team-max")
            .unwrap();
        assert_eq!(team.state, State::Unknown);
        assert_eq!(team.unread, Some(Unread::NotRead));
        assert_eq!(team.used_percent, None);
    }

    #[tokio::test]
    async fn over_states_carry_the_usage_and_the_allowance() {
        let cfg = config(TOML);
        // Ahead of pace: 40% used, 28.6% allowed.
        let (b, _) = fake(40.0, 3 * 24 * HOUR);
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = run(&cfg, &b, &pools, NOW).await;
        let team = r
            .subscriptions
            .iter()
            .find(|s| s.name == "team-max")
            .unwrap();
        assert_eq!(team.state, State::OverPaced);
        assert_eq!(team.used_percent, Some(40.0));
        assert_eq!(team.allowed_percent, Some(28.6));
        assert_eq!(team.phase, Some(wire::Phase::Paced));

        // The account itself spent, at a share of 1.
        let (b, _) = fake(100.0, 3 * 24 * HOUR);
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = run(&cfg, &b, &pools, NOW).await;
        let spare = r.subscriptions.iter().find(|s| s.name == "spare").unwrap();
        assert_eq!(spare.state, State::OverLimit);
        assert_eq!(spare.used_percent, Some(100.0));
        assert_eq!(spare.allowed_percent, Some(100.0));

        // The burn window is open: the reset is 6 hours away.
        let (b, _) = fake(70.0, 6 * HOUR);
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = run(&cfg, &b, &pools, NOW).await;
        let team = r
            .subscriptions
            .iter()
            .find(|s| s.name == "team-max")
            .unwrap();
        assert_eq!(team.state, State::Under);
        assert_eq!(team.phase, Some(wire::Phase::Burn));
        assert_eq!(team.allowed_percent, Some(100.0));
    }

    #[tokio::test]
    async fn an_unread_usage_sends_a_fixed_reason_and_the_summary_has_no_secrets() {
        let cfg = config(TOML);
        let b = Budget::with_fake(Some(FakeUsage(Arc::new(|_, _| {
            anyhow::bail!(
                "reading /home/someone/.claude-team/.credentials.json: someone@example.test \
                 token sk-ant-oat01-SECRET refused"
            )
        }))));
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = run(&cfg, &b, &pools, NOW).await;
        let team = r
            .subscriptions
            .iter()
            .find(|s| s.name == "team-max")
            .unwrap();
        assert_eq!(team.state, State::Unknown);
        assert_eq!(team.unread, Some(Unread::NoAnswer));
        let spare = r.subscriptions.iter().find(|s| s.name == "spare").unwrap();
        assert_eq!(spare.state, State::Unlimited);
        assert_eq!(spare.unread, Some(Unread::NoAnswer));

        let json = serde_json::to_string(&r).unwrap();
        for secret in [
            "/home/someone",
            ".credentials.json",
            "claude-team",
            "someone@example.test",
            "sk-ant",
            "SECRET",
            "refused",
        ] {
            assert!(!json.contains(secret), "{secret} in {json}");
        }
        // The serialized form, whole: config keys, shares and percentages.
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(
            v["subscriptions"][2],
            serde_json::json!({
                "name": "team-max",
                "vendor": "claude",
                "automatic_share": 0.5,
                "pacing": "linear",
                "burn_window_hours": 12.0,
                "burn_share": 1.0,
                "state": "unknown",
                "phase": null,
                "used_percent": null,
                "allowed_percent": null,
                "resets_at": null,
                "read_at": null,
                "unread": "no_answer",
                "workers": ["claude"],
                "leads": true,
                "lead_projects": ["API", "WEB"],
            })
        );
    }

    #[tokio::test]
    async fn no_subscriptions_no_report() {
        let cfg = config("[leads]\nenabled = true\n");
        let (b, _) = fake(1.0, HOUR);
        assert!(report(&cfg, &b, &[], &[], NOW).await.0.is_none());
    }
}
