//! The budget summary the client registers (AB-5349): each
//! `[subscriptions]` entry's thresholds, which workers and leads route to
//! it, and its standing as this round's budget read left it, for the web
//! UI's Accounts page and `list_clients`.
//!
//! It reads nothing itself. A `[leads]` subscription's standing is the
//! one the round computed ([`super::lead_pools`]); any other entry's comes
//! from the budget's cache ([`crate::budget::Budget::standing_cached`]),
//! which the dispatcher shares. It carries config keys, shares and
//! percentages only: never a token, a credentials or profile path, an
//! account email or an error's text, only a fixed [`Unread`] reason.

use autobahn_types::budget::{
    self as wire, BudgetReport, MAX_ROUTES, MAX_SUBSCRIPTIONS, State, SubscriptionBudget, Unread,
};

use super::{LeadPool, rfc3339, vendor_of};
use crate::budget::{Budget, Over, Phase, Standing, allowance};
use crate::config::{Config, Pacing, SubscriptionConfig};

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

/// The summary of every `[subscriptions]` entry of `cfg` at `now`, or
/// `None` when it has none. `pools` are this round's `[leads]` standings.
/// An entry that is out of the server's bounds is left out, with a line
/// in the log.
pub(crate) async fn report(
    cfg: &Config,
    budget: &Budget,
    pools: &[LeadPool<'_>],
    now: i64,
) -> Option<BudgetReport> {
    if cfg.subscriptions.is_empty() {
        return None;
    }
    let leads: Vec<&str> = cfg
        .lead_subscriptions()
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    let singular = cfg.leads.subscriptions.is_empty();
    let projects = cfg.leads.enabled_projects();
    let mut subscriptions = Vec::new();
    for (name, sub) in &cfg.subscriptions {
        let standing = match pools.iter().find(|p| p.name == *name) {
            Some(p) => p.standing.clone(),
            None => budget.standing_cached(name, sub, now).await,
        };
        let mut s = entry(name, sub, &standing, budget, now);
        s.workers = cfg
            .workers
            .iter()
            .filter(|(_, w)| cfg.subscription_of(w).is_some_and(|(n, _)| n == name))
            .map(|(w, _)| w.clone())
            .take(MAX_ROUTES)
            .collect();
        s.leads = leads.contains(&name.as_str());
        if s.leads {
            let any_vendor = singular || sub.vendor.is_none();
            s.lead_projects = projects
                .iter()
                .filter(|(_, p)| {
                    any_vendor || sub.vendor.as_deref() == Some(&vendor_of(&p.command))
                })
                .map(|(k, _)| k.clone())
                .take(MAX_ROUTES)
                .collect();
        }
        match s.validate() {
            Ok(()) if subscriptions.len() < MAX_SUBSCRIPTIONS => subscriptions.push(s),
            Ok(()) => {
                tracing::warn!(
                    "leads: the budget summary lists the first {MAX_SUBSCRIPTIONS} \
                     subscriptions only"
                );
                break;
            }
            Err(e) => {
                tracing::warn!("leads: subscription {name} left out of the budget summary: {e}")
            }
        }
    }
    let r = BudgetReport {
        at: rfc3339(now),
        subscriptions,
    };
    match r.validate() {
        Ok(()) => Some(r),
        Err(e) => {
            tracing::warn!("leads: no budget summary is registered: {e}");
            None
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
    let unread_why = || {
        if sub.vendor() != crate::config::DEFAULT_VENDOR {
            return Unread::NoReader;
        }
        if cached.is_some() && current.is_none() {
            // The last reading is of a window that has reset.
            return Unread::NoAnswer;
        }
        budget.last_failure(name).unwrap_or(Unread::NoAnswer)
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
            }
        }
        Standing::Under {
            used_percent,
            allowance: a,
            ..
        } => {
            s.state = State::Under;
            reading(&mut s);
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
        let r = report(&cfg, &b, &pools, NOW).await.unwrap();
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
        let r = report(&cfg, &b, &[], NOW).await.unwrap();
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
        let r = report(&cfg, &b, &pools, NOW).await.unwrap();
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
        let r = report(&cfg, &b, &pools, NOW).await.unwrap();
        let spare = r.subscriptions.iter().find(|s| s.name == "spare").unwrap();
        assert_eq!(spare.state, State::OverLimit);
        assert_eq!(spare.used_percent, Some(100.0));
        assert_eq!(spare.allowed_percent, Some(100.0));

        // The burn window is open: the reset is 6 hours away.
        let (b, _) = fake(70.0, 6 * HOUR);
        let pools = super::super::lead_pools(&cfg, &b, NOW).await;
        let r = report(&cfg, &b, &pools, NOW).await.unwrap();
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
        let r = report(&cfg, &b, &pools, NOW).await.unwrap();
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
        assert!(report(&cfg, &b, &[], NOW).await.is_none());
    }
}
