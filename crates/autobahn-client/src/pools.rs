//! Which pool automatic work should burn now (AB-3041; docs/design.md,
//! "Routing automatic work across subscriptions").
//!
//! A pool is one use-it-or-lose-it budget: a subscription's weekly quota
//! (AB-2514, paced with a burn window by AB-3628) or an Anthropic account's
//! monthly API credit (AB-3275). The preference is the same for both kinds:
//! a pool whose burn window is open comes first (its remainder is lost at
//! the reset), then the pool whose window resets soonest, and a pool with
//! no budget left (or whose state is unknown) falls through. The choice is
//! a pure function of the pools passed in, so it is deterministic and the
//! reason it returns can be logged with the launch.
//!
//! The leads loop chooses among the `[leads] subscriptions` that apply to
//! the lead command: those of its own explicit vendor, and those with no
//! explicit vendor — so another vendor's spent quota never pauses a lead.
//! A lead is never launched on API billing (see the journal entry's
//! decisions), so a credit pool never enters a launch's choice; its
//! standing gates `billing = "api"` dispatches instead (the credit guard
//! in [`crate::dispatch`]). Nothing prefers it (AB-3908).

use crate::budget::{Phase, Standing};
use crate::credit::CreditStanding;

/// One pool as the routing sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct Pool {
    /// For the log: "subscription a", "the API credit of subscription a".
    pub label: String,
    /// It has budget to burn now: under its allowance.
    pub usable: bool,
    /// Why it is not usable (the standing's message), for the fall-through
    /// log.
    pub why_not: Option<String>,
    /// Its burn window is open.
    pub burn_open: bool,
    /// When its remainder is lost: the weekly reset, or the credit cycle's
    /// end.
    pub resets_at_ms: Option<i64>,
}

impl Pool {
    /// A weekly subscription pool, from its budget standing.
    pub fn of_standing(name: &str, standing: &Standing) -> Pool {
        let label = format!("subscription {name}");
        match standing {
            Standing::Ungated | Standing::Unlimited { .. } => Pool {
                label,
                usable: true,
                why_not: None,
                burn_open: false,
                resets_at_ms: None,
            },
            Standing::Under { allowance, .. } => Pool {
                label,
                usable: true,
                why_not: None,
                burn_open: allowance.phase == Phase::Burn,
                resets_at_ms: allowance.resets_at_ms,
            },
            Standing::Over {
                message,
                resets_at_ms,
                ..
            } => Pool {
                label,
                usable: false,
                why_not: Some(message.clone()),
                burn_open: false,
                resets_at_ms: *resets_at_ms,
            },
            Standing::Unknown { message } => Pool {
                label,
                usable: false,
                why_not: Some(message.clone()),
                burn_open: false,
                resets_at_ms: None,
            },
        }
    }

    /// An API-credit pool, from its credit standing. Unknown is unusable:
    /// the credit guard fails closed (AB-3275). No launch or dispatch uses
    /// it: choosing a credit pool means an unattended lead dispatching
    /// API-billed workers, which the owner declined (AB-3126, AB-3908).
    pub fn of_credit(name: &str, standing: &CreditStanding) -> Pool {
        let label = format!("the API credit of subscription {name}");
        match standing {
            CreditStanding::Under {
                burn_open,
                expires_at_ms,
                ..
            } => Pool {
                label,
                usable: true,
                why_not: None,
                burn_open: *burn_open,
                resets_at_ms: Some(*expires_at_ms),
            },
            CreditStanding::Exhausted {
                message,
                expires_at_ms,
            } => Pool {
                label,
                usable: false,
                why_not: Some(message.clone()),
                burn_open: false,
                resets_at_ms: Some(*expires_at_ms),
            },
            CreditStanding::Unknown { message } => Pool {
                label,
                usable: false,
                why_not: Some(message.clone()),
                burn_open: false,
                resets_at_ms: None,
            },
        }
    }
}

/// A choice among pools: the index into the slice passed to [`choose`] and
/// the reason, for the launch log.
#[derive(Debug, Clone, PartialEq)]
pub struct Choice {
    pub index: usize,
    pub reason: String,
}

/// The pool to burn now, or `Err(why)` when none is usable. Among the
/// usable pools: one whose burn window is open beats every one whose is
/// not (its remainder is lost at its reset, so it is spent first even when
/// another resets sooner); within each group the soonest reset wins, a pool
/// with no known reset last; a tie keeps the callers' order (the owner's
/// `[leads] subscriptions` order), so the choice is deterministic. The
/// reason names what won and what fell through.
pub fn choose(pools: &[Pool]) -> Result<Choice, String> {
    let skipped = || -> Vec<String> {
        pools
            .iter()
            .filter(|p| !p.usable)
            .map(|p| {
                format!(
                    "{}: {}",
                    p.label,
                    p.why_not.as_deref().unwrap_or("no budget")
                )
            })
            .collect()
    };
    let best = pools
        .iter()
        .enumerate()
        .filter(|(_, p)| p.usable)
        // A reset of i64::MAX sorts an unknown reset after every known one;
        // the index keeps ties in the callers' order.
        .min_by_key(|(i, p)| (!p.burn_open, p.resets_at_ms.unwrap_or(i64::MAX), *i));
    let Some((index, p)) = best else {
        let s = skipped();
        return Err(if s.is_empty() {
            "no pool is configured".into()
        } else {
            format!("every pool is spent, unknown or unfit: {}", s.join("; "))
        });
    };
    let usable = pools.iter().filter(|p| p.usable).count();
    let mut reason = if p.burn_open {
        format!(
            "its burn window is open{} and its remainder is lost at the reset",
            p.resets_at_ms
                .map(|t| format!(" (resets {})", crate::leads::rfc3339(t)))
                .unwrap_or_default()
        )
    } else if usable == 1 && pools.len() == 1 {
        "the only pool".to_string()
    } else {
        match p.resets_at_ms {
            Some(t) => format!(
                "the soonest reset ({}) of the {usable} pool(s) with budget",
                crate::leads::rfc3339(t)
            ),
            None => format!("no pool of the {usable} with budget has a sooner reset"),
        }
    };
    let s = skipped();
    if !s.is_empty() {
        reason.push_str(&format!("; skipped {}", s.join("; skipped ")));
    }
    Ok(Choice { index, reason })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pool(label: &str, usable: bool, burn_open: bool, resets_at_ms: Option<i64>) -> Pool {
        Pool {
            label: label.into(),
            usable,
            why_not: (!usable).then(|| format!("{label} is spent")),
            burn_open,
            resets_at_ms,
        }
    }

    #[test]
    fn the_soonest_reset_wins_and_a_spent_pool_falls_through() {
        let a = pool("subscription a", true, false, Some(5_000));
        let b = pool("subscription b", true, false, Some(2_000));
        let c = choose(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(c.index, 1);
        assert!(c.reason.contains("soonest reset"), "{}", c.reason);
        // b spent: a wins, and the reason names what fell through.
        let spent_b = pool("subscription b", false, false, Some(2_000));
        let c = choose(&[a.clone(), spent_b]).unwrap();
        assert_eq!(c.index, 0);
        assert!(
            c.reason
                .contains("skipped subscription b: subscription b is spent"),
            "{}",
            c.reason
        );
        // A pool with no known reset comes after every known one.
        let flat = pool("subscription f", true, false, None);
        let c = choose(&[flat.clone(), a.clone()]).unwrap();
        assert_eq!(c.index, 1);
        // Alone, it is chosen.
        assert_eq!(choose(&[flat]).unwrap().index, 0);
    }

    #[test]
    fn an_open_burn_window_beats_a_sooner_reset() {
        // a resets sooner, but b's burn window is open: b's remainder is
        // lost at its reset, so b is burned first.
        let a = pool("subscription a", true, false, Some(1_000));
        let b = pool("subscription b", true, true, Some(9_000));
        let c = choose(&[a.clone(), b.clone()]).unwrap();
        assert_eq!(c.index, 1);
        assert!(c.reason.contains("burn window is open"), "{}", c.reason);
        // Both open: the soonest reset among them.
        let a_burn = pool("subscription a", true, true, Some(1_000));
        assert_eq!(choose(&[b, a_burn]).unwrap().index, 1);
    }

    /// The choice for the credit arm: a credit pool expiring before every
    /// weekly reset, with its burn window open, is preferred. Only the pure
    /// choice; nothing uses it (AB-3908).
    #[test]
    fn a_credit_pool_expiring_soonest_is_preferred_in_its_burn_window() {
        let week_a = pool("subscription a", true, false, Some(50_000));
        let week_b = pool("subscription b", true, true, Some(60_000));
        let credit = Pool::of_credit(
            "a",
            &CreditStanding::Under {
                remaining_usd: 12.0,
                grant_usd: 100.0,
                expires_at_ms: 10_000,
                burn_open: true,
            },
        );
        let c = choose(&[week_a, week_b, credit]).unwrap();
        assert_eq!(c.index, 2);
        assert!(c.reason.contains("burn window is open"), "{}", c.reason);
        // An exhausted credit is never chosen, and the reason says so.
        let gone = Pool::of_credit(
            "a",
            &CreditStanding::Exhausted {
                message: "the credit is exhausted".into(),
                expires_at_ms: 10_000,
            },
        );
        assert!(!gone.usable);
        let only = choose(&[gone]).unwrap_err();
        assert!(only.contains("the credit is exhausted"), "{only}");
    }

    #[test]
    fn no_usable_pool_is_an_error_naming_each() {
        let a = pool("subscription a", false, false, Some(1_000));
        let unknown = Pool::of_standing(
            "b",
            &Standing::Unknown {
                message: "b's weekly usage could not be read".into(),
            },
        );
        let e = choose(&[a, unknown]).unwrap_err();
        assert!(e.contains("subscription a is spent"), "{e}");
        assert!(e.contains("could not be read"), "{e}");
        assert!(choose(&[]).unwrap_err().contains("no pool"), "{e}");
    }

    #[test]
    fn a_tie_keeps_the_owners_order() {
        let a = pool("subscription a", true, false, Some(1_000));
        let b = pool("subscription b", true, false, Some(1_000));
        assert_eq!(choose(&[a.clone(), b.clone()]).unwrap().index, 0);
        assert_eq!(choose(&[b, a]).unwrap().index, 0);
    }
}
