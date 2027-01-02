//! A client's automatic-work budget summary (AB-5349): what
//! autobahn-client sends in `register_client` as `budget`, and what
//! `list_clients` returns to the client's owner and to an admin.
//!
//! It carries config keys, shares and percentages only: never a token, a
//! credentials path, a profile directory, an account email or the text of
//! an error. Why a usage could not be read is a fixed [`Unread`] reason.
//!
//! Every enum has an `other` variant that any unknown value reads as, so a
//! server that is older than a new value still accepts the registration.
//! Fields a later client adds are ignored by an older server (no
//! `deny_unknown_fields`).

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Most subscriptions one summary may list.
pub const MAX_SUBSCRIPTIONS: usize = 32;
/// Most workers or lead projects one subscription may list.
pub const MAX_ROUTES: usize = 64;
/// Longest subscription, vendor, worker or project name.
pub const MAX_NAME: usize = 64;
/// Largest summary, as compact JSON.
pub const MAX_BYTES: usize = 32 * 1024;

/// The summary: every `[subscriptions]` entry of client.toml, as the last
/// leads round saw it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct BudgetReport {
    /// When the client built it (RFC 3339): its leads round.
    pub at: String,
    /// One per `[subscriptions.<name>]`, by name.
    #[serde(default)]
    pub subscriptions: Vec<SubscriptionBudget>,
    /// What the client left out to keep within the bounds, when it left
    /// anything out. A later field: an older client never sends it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<LeftOut>,
}

/// What a summary leaves out to keep within the bounds the server accepts.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
pub struct LeftOut {
    /// `[subscriptions]` entries past [`MAX_SUBSCRIPTIONS`], or with a name
    /// or vendor out of bounds.
    #[serde(default)]
    pub subscriptions: u32,
    /// Worker and lead project names left out of an entry's routes: past
    /// [`MAX_ROUTES`], or longer than [`MAX_NAME`].
    #[serde(default)]
    pub routes: u32,
}

/// One subscription's thresholds, routing and standing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
pub struct SubscriptionBudget {
    /// The `[subscriptions.<name>]` key.
    pub name: String,
    /// The vendor whose CLI it signs in, e.g. "claude".
    pub vendor: String,
    /// `automatic_share`, 0 to 1.
    pub automatic_share: f64,
    /// `pacing`.
    pub pacing: Pacing,
    /// `burn_window_hours`; 0 disables the burn window.
    pub burn_window_hours: f64,
    /// `burn_share`, 0 to 1.
    pub burn_share: f64,
    /// What the budget says now.
    pub state: State,
    /// How the allowance is set now, when a reading is in.
    #[serde(default)]
    pub phase: Option<Phase>,
    /// Percent of the account's weekly limit used, at `read_at`.
    #[serde(default)]
    pub used_percent: Option<f64>,
    /// Percent of the weekly limit automatic work may use now.
    #[serde(default)]
    pub allowed_percent: Option<f64>,
    /// When the weekly window resets (RFC 3339), when the provider says.
    #[serde(default)]
    pub resets_at: Option<String>,
    /// When the reading was taken (RFC 3339).
    #[serde(default)]
    pub read_at: Option<String>,
    /// Why the usage is not read, when it is not; with a reading, why the
    /// last read of it failed, while the older reading still serves.
    #[serde(default)]
    pub unread: Option<Unread>,
    /// The `[workers]` whose jobs bill it.
    #[serde(default)]
    pub workers: Vec<String>,
    /// Whether lead launches may run under it (`[leads] subscription` or
    /// `subscriptions`).
    #[serde(default)]
    pub leads: bool,
    /// The enabled `[leads.projects]` whose lead command it may serve.
    #[serde(default)]
    pub lead_projects: Vec<String>,
}

/// `pacing`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Pacing {
    Linear,
    None,
    #[serde(other)]
    Other,
}

/// What the budget says about automatic work on a subscription.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Under the allowance: automatic work may start.
    Under,
    /// Paused: ahead of the paced allowance.
    OverPaced,
    /// Paused: the automatic share is spent (or is 0).
    OverSpent,
    /// Paused: the burn window is open and its allowance is spent too.
    OverBurn,
    /// Paused: the account's own weekly limit is used up, at a share of 1.
    OverLimit,
    /// A share of 1: not paused while the limit is not used up.
    Unlimited,
    /// A share of 1 on a vendor with no usage reader: never paused.
    Ungated,
    /// The usage is not read (`unread` says why): no lead is launched.
    Unknown,
    #[serde(other)]
    Other,
}

/// How the allowance is set now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    /// The whole share from the window's start.
    Flat,
    /// The share times the window's elapsed fraction.
    Paced,
    /// The burn window is open.
    Burn,
    #[serde(other)]
    Other,
}

/// Why a subscription's usage is not read. Never the error's own text,
/// which can hold a path, a command or the provider's answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Unread {
    /// No login: no credentials file and no keychain item.
    NotSignedIn,
    /// The login's token expired or was refused.
    Expired,
    /// The login could not be read or parsed.
    Unreadable,
    /// The provider did not answer, or not usably.
    NoAnswer,
    /// The vendor has no usage reader.
    NoReader,
    /// Nothing in the client's service has read it yet, or not since its
    /// window reset, and no read of it has failed: a subscription that only
    /// workers use is read by the process that dispatches them, which is
    /// often not the service.
    NotRead,
    #[serde(other)]
    Other,
}

/// Whether `s` is a name the server accepts: 1 to [`MAX_NAME`] characters
/// with no control character.
pub fn name_ok(what: &str, s: &str) -> Result<(), String> {
    if s.is_empty() || s.chars().count() > MAX_NAME || s.chars().any(char::is_control) {
        return Err(format!(
            "budget: {what} must be 1-{MAX_NAME} characters with no control characters"
        ));
    }
    Ok(())
}

fn time_ok(what: &str, s: &str) -> Result<(), String> {
    if s.len() > 40 || chrono::DateTime::parse_from_rfc3339(s).is_err() {
        return Err(format!("budget: {what} must be an RFC 3339 time"));
    }
    Ok(())
}

fn number_ok(what: &str, x: f64, max: f64) -> Result<(), String> {
    if !x.is_finite() || !(0.0..=max).contains(&x) {
        return Err(format!("budget: {what} must be a number from 0 to {max}"));
    }
    Ok(())
}

impl SubscriptionBudget {
    /// Whether it is within the bounds the server accepts.
    pub fn validate(&self) -> Result<(), String> {
        name_ok("a subscription name", &self.name)?;
        name_ok("a vendor", &self.vendor)?;
        number_ok("automatic_share", self.automatic_share, 1.0)?;
        number_ok("burn_share", self.burn_share, 1.0)?;
        number_ok("burn_window_hours", self.burn_window_hours, 10_000.0)?;
        if let Some(p) = self.used_percent {
            // The provider can report past 100 on paid extra usage.
            number_ok("used_percent", p, 10_000.0)?;
        }
        if let Some(p) = self.allowed_percent {
            number_ok("allowed_percent", p, 100.0)?;
        }
        if let Some(t) = &self.resets_at {
            time_ok("resets_at", t)?;
        }
        if let Some(t) = &self.read_at {
            time_ok("read_at", t)?;
        }
        for (what, list) in [
            ("workers", &self.workers),
            ("lead_projects", &self.lead_projects),
        ] {
            if list.len() > MAX_ROUTES {
                return Err(format!("budget: at most {MAX_ROUTES} {what}"));
            }
            for n in list {
                name_ok(what, n)?;
            }
        }
        Ok(())
    }
}

impl BudgetReport {
    /// Whether it is within the bounds the server accepts: at most
    /// [`MAX_SUBSCRIPTIONS`] entries with unique names, each
    /// [`SubscriptionBudget::validate`], and at most [`MAX_BYTES`] as JSON.
    pub fn validate(&self) -> Result<(), String> {
        time_ok("at", &self.at)?;
        if self.subscriptions.len() > MAX_SUBSCRIPTIONS {
            return Err(format!(
                "budget: at most {MAX_SUBSCRIPTIONS} subscriptions, got {}",
                self.subscriptions.len()
            ));
        }
        let mut names = std::collections::HashSet::new();
        for s in &self.subscriptions {
            s.validate()?;
            if !names.insert(s.name.as_str()) {
                return Err(format!("budget: subscription {:?} is listed twice", s.name));
            }
        }
        let n = serde_json::to_string(self)
            .map(|s| s.len())
            .unwrap_or(usize::MAX);
        if n > MAX_BYTES {
            return Err(format!(
                "budget: at most {MAX_BYTES} bytes as JSON, got {n}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sub() -> SubscriptionBudget {
        SubscriptionBudget {
            name: "team-max".into(),
            vendor: "claude".into(),
            automatic_share: 0.5,
            pacing: Pacing::Linear,
            burn_window_hours: 12.0,
            burn_share: 1.0,
            state: State::Under,
            phase: Some(Phase::Paced),
            used_percent: Some(20.0),
            allowed_percent: Some(25.0),
            resets_at: Some("2027-01-05T00:00:00Z".into()),
            read_at: Some("2027-01-01T00:00:00Z".into()),
            unread: None,
            workers: vec!["claude".into()],
            leads: true,
            lead_projects: vec!["WEB".into()],
        }
    }

    #[test]
    fn unknown_values_and_fields_are_read() {
        let mut v = serde_json::to_value(sub()).unwrap();
        v["state"] = "over_something_new".into();
        v["phase"] = "tidal".into();
        v["unread"] = "moon_phase".into();
        v["pacing"] = "cubic".into();
        v["a_later_field"] = 7.into();
        let s: SubscriptionBudget = serde_json::from_value(v).unwrap();
        assert_eq!(s.state, State::Other);
        assert_eq!(s.phase, Some(Phase::Other));
        assert_eq!(s.unread, Some(Unread::Other));
        assert_eq!(s.pacing, Pacing::Other);
    }

    #[test]
    fn bounds_are_checked() {
        let ok = BudgetReport {
            at: "2027-01-01T00:00:00Z".into(),
            subscriptions: vec![sub()],
            left_out: None,
        };
        ok.validate().unwrap();
        let bad = |f: &dyn Fn(&mut BudgetReport)| {
            let mut r = ok.clone();
            f(&mut r);
            r.validate().unwrap_err()
        };
        bad(&|r| r.at = "yesterday".into());
        bad(&|r| r.subscriptions[0].name = String::new());
        bad(&|r| r.subscriptions[0].name = "x".repeat(MAX_NAME + 1));
        bad(&|r| r.subscriptions[0].vendor = "a\nb".into());
        bad(&|r| r.subscriptions[0].automatic_share = 1.5);
        bad(&|r| r.subscriptions[0].used_percent = Some(f64::NAN));
        bad(&|r| r.subscriptions[0].allowed_percent = Some(-1.0));
        bad(&|r| r.subscriptions[0].resets_at = Some("soon".into()));
        bad(&|r| r.subscriptions[0].workers = vec!["w".into(); MAX_ROUTES + 1]);
        bad(&|r| r.subscriptions.push(sub()));
        bad(&|r| {
            r.subscriptions = (0..=MAX_SUBSCRIPTIONS)
                .map(|i| SubscriptionBudget {
                    name: format!("s{i}"),
                    ..sub()
                })
                .collect()
        });
    }
}
