//! Which workers a lead session may dispatch (AB-3126; docs/design.md, "A
//! lead's dispatch is confined to its own subscription").
//!
//! The rule is "self, or local": a lead dispatches only workers that name
//! the `[subscriptions]` entry it was launched under, so the whole session
//! tree bills one subscription, or workers that bill no subscription
//! (`billing = "local"`). Strictly the same entry, not the same vendor. An
//! unattended lead (`AUTOBAHN_LEAD_UNATTENDED=1` in the dispatching
//! process's environment) is refused any other worker; any other caller
//! gets a warning on the job when the worker is on none of the `[leads]`
//! subscriptions (any of which a lead may be launched under, AB-3041), and
//! the job runs, the shape of the budget's warning (AB-2514).

use crate::config::{Billing, Config, WorkerConfig};

/// Set to `1` in an unattended lead session's environment by the leads
/// loop that launched it.
pub const LEAD_UNATTENDED_ENV: &str = "AUTOBAHN_LEAD_UNATTENDED";
/// Set in an unattended lead session's environment to the `[subscriptions]`
/// entry it was launched under, empty for none. The launch records the same
/// name in the session's `current.json`.
pub const LEAD_SUBSCRIPTION_ENV: &str = "AUTOBAHN_LEAD_SUBSCRIPTION";

/// What a dispatch of one worker may do under the rule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Scope {
    /// The worker is on the caller's subscription, local, or the caller's
    /// subscription is not known and it is not an unattended lead.
    Allowed,
    /// Not on the caller's subscription; the job runs with this warning.
    Warn(String),
    /// An unattended lead's dispatch of a worker off its subscription; the
    /// dispatch is refused with this message, before the claim.
    Refuse(String),
}

/// The rule for a dispatch of `worker` (`w`) by a process whose
/// environment is `env`. An unattended lead's subscription is the one its
/// launch put in [`LEAD_SUBSCRIPTION_ENV`]. Any other caller's are the
/// `[leads]` subscriptions — `subscriptions`, else `subscription` — since
/// the launch may route a lead to any of them (AB-3041): it is warned when
/// the worker is on none of them, and with none set it gets no warning,
/// because there is no subscription to call its own.
pub fn check(cfg: &Config, env: &[(String, String)], worker: &str, w: &WorkerConfig) -> Scope {
    let get = |k: &str| {
        env.iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty())
    };
    let unattended = get(LEAD_UNATTENDED_ENV) == Some("1");
    let lead_subs: Vec<&str> = if unattended {
        get(LEAD_SUBSCRIPTION_ENV).into_iter().collect()
    } else {
        let subs: Vec<&str> = if cfg.leads.subscriptions.is_empty() {
            cfg.leads.subscription.as_deref().into_iter().collect()
        } else {
            cfg.leads.subscriptions.iter().map(String::as_str).collect()
        };
        if subs.is_empty() {
            return Scope::Allowed;
        }
        subs
    };
    let Some(why) = off_subscription(worker, w, &lead_subs) else {
        return Scope::Allowed;
    };
    if unattended {
        Scope::Refuse(format!(
            "refused: an unattended lead may dispatch only workers on the subscription it \
             was launched under or local ones (AB-3126), and {why}; nothing was dispatched"
        ))
    } else {
        Scope::Warn(format!(
            "{why}; a lead dispatches only workers on its own subscription or local ones \
             (AB-3126), and an unattended lead would be refused this worker; this job runs \
             anyway"
        ))
    }
}

/// Why `w` is neither on one of `lead_subs` nor local, or `None` when it
/// is.
fn off_subscription(worker: &str, w: &WorkerConfig, lead_subs: &[&str]) -> Option<String> {
    let lead = match lead_subs {
        [] => "the lead was launched under no subscription ([leads] subscription unset)".into(),
        [s] => format!("the lead's subscription is {s:?}"),
        subs => format!("the lead's subscription is one of {subs:?}"),
    };
    match w.billing {
        Billing::Local => None,
        Billing::Api => Some(format!(
            "worker {worker} bills per token (API), not a subscription, and is not local; {lead}"
        )),
        Billing::Subscription => match w.subscription.as_deref() {
            Some(ws) if lead_subs.contains(&ws) => None,
            Some(ws) => Some(format!(
                "worker {worker} bills subscription {ws:?}, and {lead}"
            )),
            None => Some(format!(
                "worker {worker} is subscription-billed but names no [subscriptions] entry, so \
                 it is not known to bill the lead's; {lead}"
            )),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(billing: Billing, sub: Option<&str>) -> WorkerConfig {
        let mut w: WorkerConfig =
            toml::from_str("agent = \"claude-code\"\nbilling = \"local\"\ncommand = [\"true\"]\n")
                .unwrap();
        w.billing = billing;
        w.subscription = sub.map(String::from);
        w
    }

    fn env(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn an_unattended_lead_gets_self_or_local_and_is_refused_the_rest() {
        let cfg = Config::default();
        let lead = env(&[
            ("AUTOBAHN_LEAD_UNATTENDED", "1"),
            (LEAD_SUBSCRIPTION_ENV, "a"),
        ]);
        let a = worker(Billing::Subscription, Some("a"));
        let b = worker(Billing::Subscription, Some("b"));
        let unnamed = worker(Billing::Subscription, None);
        let local = worker(Billing::Local, None);
        let api = worker(Billing::Api, None);
        assert_eq!(check(&cfg, &lead, "a", &a), Scope::Allowed);
        assert_eq!(check(&cfg, &lead, "pi", &local), Scope::Allowed);
        let Scope::Refuse(m) = check(&cfg, &lead, "b", &b) else {
            panic!()
        };
        assert!(m.contains("\"b\"") && m.contains("\"a\""), "{m}");
        assert!(matches!(
            check(&cfg, &lead, "u", &unnamed),
            Scope::Refuse(_)
        ));
        assert!(matches!(check(&cfg, &lead, "api", &api), Scope::Refuse(_)));
        // Launched under none: only local workers.
        let none = env(&[
            ("AUTOBAHN_LEAD_UNATTENDED", "1"),
            (LEAD_SUBSCRIPTION_ENV, ""),
        ]);
        let Scope::Refuse(m) = check(&cfg, &none, "a", &a) else {
            panic!()
        };
        assert!(m.contains("no subscription"), "{m}");
        assert_eq!(check(&cfg, &none, "pi", &local), Scope::Allowed);
    }

    #[test]
    fn another_caller_is_warned_against_leads_subscription_or_not_at_all() {
        let b = worker(Billing::Subscription, Some("b"));
        // No [leads] subscription: nothing to call its own, no warning.
        let mut cfg = Config::default();
        assert_eq!(check(&cfg, &[], "b", &b), Scope::Allowed);
        cfg.leads.subscription = Some("a".into());
        let Scope::Warn(m) = check(&cfg, &[], "b", &b) else {
            panic!()
        };
        assert!(m.contains("\"b\"") && m.contains("\"a\"") && m.contains("runs anyway"));
        let a = worker(Billing::Subscription, Some("a"));
        assert_eq!(check(&cfg, &[], "a", &a), Scope::Allowed);
        // An unattended value other than 1 is not an unattended lead.
        let e = env(&[("AUTOBAHN_LEAD_UNATTENDED", "0")]);
        assert!(matches!(check(&cfg, &e, "b", &b), Scope::Warn(_)));
    }

    /// AB-3041: under `[leads] subscriptions` a lead may be launched under
    /// any of them, so another caller is warned only for a worker on none.
    #[test]
    fn another_caller_is_warned_against_every_listed_subscription() {
        let mut cfg = Config::default();
        cfg.leads.subscriptions = vec!["a".into(), "b".into()];
        let a = worker(Billing::Subscription, Some("a"));
        let b = worker(Billing::Subscription, Some("b"));
        let c = worker(Billing::Subscription, Some("c"));
        assert_eq!(check(&cfg, &[], "a", &a), Scope::Allowed);
        assert_eq!(check(&cfg, &[], "b", &b), Scope::Allowed);
        let Scope::Warn(m) = check(&cfg, &[], "c", &c) else {
            panic!()
        };
        assert!(
            m.contains("\"c\"") && m.contains("one of [\"a\", \"b\"]") && m.contains("runs anyway"),
            "{m}"
        );
        let api = worker(Billing::Api, None);
        assert!(matches!(check(&cfg, &[], "api", &api), Scope::Warn(_)));
        // An unattended lead is still held to the one it was launched
        // under.
        let lead = env(&[
            ("AUTOBAHN_LEAD_UNATTENDED", "1"),
            (LEAD_SUBSCRIPTION_ENV, "a"),
        ]);
        assert!(matches!(check(&cfg, &lead, "b", &b), Scope::Refuse(_)));
    }
}
