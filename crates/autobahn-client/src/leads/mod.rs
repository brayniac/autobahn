//! Lead sessions the client service launches and manages in tmux (design
//! `design/lead-sessions-in-tmux`; docs/design.md, "Lead sessions in
//! tmux").
//!
//! A loop of the service ([`run_every`]) does one [`Loop::round`] per pass.
//! A round reads the current client.toml (so a change applies without a
//! restart), registers the client's capabilities, asks `lead_demand` for
//! each project in `[leads.projects]`, watches the sessions it launched
//! (wind-down, idle, exit, classification) and launches where the demand,
//! the hysteresis and the caps allow ([`decide`]).
//!
//! Sessions run on a tmux server of their own, `<state_dir>/leads/tmux.sock`,
//! that outlives the service. What a round needs to carry on after a
//! restart is on disk ([`state`]), so a new service adopts the sessions its
//! predecessor launched, and after a reboot classifies the ones that are
//! gone.

pub mod accounts;
pub mod cli;
pub mod decide;
pub mod preflight;
pub mod registry;
pub mod server;
pub mod state;
pub mod tmux;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{Config, LeadProject};
use decide::{
    Input, LIMIT_DEATHS_UNCOUNTED, LIMIT_READS_UNSPENT, MAX_DEATHS, Verdict, backoff, next_count,
    scaled,
};
use server::{Demand, DemandAsk, LeadServer, OwnerQuestion, Registration};
use state::{Current, Deaths, Ended, LastEnd, ProjectDir, WindDown};
use tmux::{Mux, Pane};

/// What the client types to wind a lead down.
pub const SUSPEND_INSTRUCTION: &str = "Suspend now with the lead-suspend skill.";
/// What the client types into a session that released its lease and sits
/// at its prompt. The agent cannot run a built-in slash command itself.
pub const EXIT_COMMAND: &str = "/exit";
/// How often the registration is sent with nothing changed.
pub const REGISTER_EVERY: Duration = Duration::from_secs(6 * 3600);
/// Largest scrollback log kept; a longer one keeps its end.
pub const LOG_LIMIT: usize = 16 << 20;
/// Lines of the last log put in the owner question.
const EXCERPT_LINES: usize = 40;
/// Passes between repeats of the line saying server demand is fully
/// filtered client-side (AB-3981): about hourly at the service's 60 s
/// pass. Without the line, such a project stalls in silence (the verdict
/// is "no demand", logged only while the debounce counter is nonzero).
pub const FILTERED_DEMAND_LOG_EVERY: u32 = 60;

/// The resume prompt, compiled in (design section 3).
pub fn prompt(key: &str, session: &str, died_at_ms: Option<i64>) -> String {
    let mut p = format!(
        "Resume as lead on project {key} with the lead-resume skill. You are unattended \
         (AUTOBAHN_LEAD_UNATTENDED=1): follow the skill's \"Unattended\" rules. Lead session \
         id: {session}."
    );
    if let Some(at) = died_at_ms {
        p.push_str(&format!(
            " The previous lead session died without a handoff at {}. Resume from the newest \
             handoff and check every job and task in review against the tracker.",
            rfc3339(at)
        ));
    }
    p
}

/// The tasks `d`'s reasons name, of any kind, sorted and deduplicated: what
/// a launch records in [`Current::launched_for`] (AB-4867).
fn launched_for(d: &Demand) -> Vec<String> {
    let mut t: Vec<String> = d
        .reasons
        .iter()
        .filter(|r| !r.task.is_empty())
        .map(|r| r.task.clone())
        .collect();
    t.sort();
    t.dedup();
    t
}

/// The argv of a launch: the configured command, Claude Code's
/// `--session-id` so the lead's session id is `AUTOBAHN_LEAD_SESSION`
/// (then `record_lead_usage` renews the lease), and the prompt.
pub fn launch_argv(command: &[String], session: &str, prompt: String) -> Vec<String> {
    let mut argv = command.to_vec();
    let is_claude = argv
        .first()
        .and_then(|p| Path::new(p).file_name())
        .is_some_and(|n| n == "claude");
    let picks_session = argv.iter().any(|a| {
        matches!(
            a.as_str(),
            "--session-id" | "--resume" | "-r" | "--continue" | "-c"
        ) || a.starts_with("--session-id=")
            || a.starts_with("--resume=")
            || a.starts_with("--continue=")
    });
    if is_claude && !picks_session {
        argv.push("--session-id".into());
        argv.push(session.into());
    }
    argv.push(prompt);
    argv
}

pub(crate) fn rfc3339(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_else(|| ms.to_string())
}

/// The lengths the loop works with. Tests shorten them.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// A minute of config (`*_minutes`, backoff), in ms.
    pub minute_ms: i64,
    /// Two screens this far apart with no change: the pane is idle.
    pub idle_check_ms: i64,
    /// A launched session must claim the lease within this.
    pub convert_ms: i64,
}

impl Default for Timing {
    fn default() -> Self {
        Self::with_minute(60_000)
    }
}

impl Timing {
    pub fn with_minute(minute_ms: i64) -> Self {
        Timing {
            minute_ms,
            idle_check_ms: minute_ms / 2,
            convert_ms: 3 * minute_ms,
        }
    }
}

pub trait Clock {
    fn now_ms(&self) -> i64;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now_ms(&self) -> i64 {
        chrono::Utc::now().timestamp_millis()
    }
}

/// A notice the loop raises, kept in `<state_dir>/leads/notices/` while the
/// condition holds; `autobahn-client notices` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeadNotice {
    /// The project, or empty for the whole client.
    pub project: String,
    pub kind: String,
    pub message: String,
    pub since_ms: i64,
    /// When the notice stops being true on its own (a budget notice is
    /// about one window, which ends at its reset): `current_notices` drops
    /// and removes it then. `None` holds until cleared.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_ms: Option<i64>,
}

fn notices_dir(state_dir: &Path) -> PathBuf {
    state::root(state_dir).join("notices")
}

/// The per-project notices about a project's next launch, which only the
/// launch pass of a round sets and clears.
const LAUNCH_NOTICES: [&str; 5] = [
    "unsandboxed",
    "lead-tools",
    "lead-route",
    "preflight",
    "launch",
];

/// The kind of the per-project notice that lead after lead stops at its
/// subscription's usage limit (AB-4996), raised from the second in a row
/// by [`limit_notice`].
pub(crate) const LIMIT_NOTICE: &str = "usage-limit";

/// Whether [`LIMIT_NOTICE`] holds with these deaths: two or more in a row
/// at the limit, and launches not stopped by the keeps-dying halt, which
/// has a notice of its own.
fn limit_notice_holds(d: &Deaths) -> bool {
    d.limit_count >= 2 && d.count < MAX_DEATHS
}

/// Set or clear project `key`'s [`LIMIT_NOTICE`] after an end that left
/// `deaths`. `who`: the login whose limit the last session showed.
fn limit_notice(state_dir: &Path, key: &str, who: &str, deaths: &Deaths, now: i64) {
    let message = limit_notice_holds(deaths).then(|| {
        format!(
            "{} automatic leads in a row for {key} stopped at {who} usage limit and were killed \
             unclaimed; the next launch is not before {}. If the account is not at its limit, \
             read the newest log: the pane may only quote the limit's text",
            deaths.limit_count,
            rfc3339(deaths.next_ms.unwrap_or(now))
        )
    });
    // The count and the time move while the condition holds.
    set_notice_inner(
        state_dir,
        key,
        LIMIT_NOTICE,
        message.as_deref(),
        now,
        true,
        None,
    );
}

/// Whose usage limit a session ran under, for a reason or a notice.
fn limit_owner(subscription: Option<&str>) -> String {
    match subscription {
        Some(s) => format!("subscription {s}'s"),
        None => "the lead login's".into(),
    }
}

/// Clear the launch notices of every project that is not in `enabled`
/// (removed from the config, `enabled = false`, or `[leads]` off): no
/// launch pass evaluates it again, so its notice would otherwise stay for
/// good (AB-3983). Its [`LIMIT_NOTICE`] goes too: it names a next launch.
/// A project's other notices are left: `keeps-dying` is left out here and is
/// AB-4263's subject, and the credentials notices are about a login, not a
/// project. With `[leads]` off and nothing on record no round runs at all,
/// and [`clear_idle_notices`] clears them instead.
fn clear_unlisted_launch_notices(state_dir: &Path, enabled: &[(String, &LeadProject)], now: i64) {
    for n in read_notices(state_dir) {
        if !n.project.is_empty()
            && (LAUNCH_NOTICES.contains(&n.kind.as_str()) || n.kind == LIMIT_NOTICE)
            && !enabled.iter().any(|(k, _)| *k == n.project)
        {
            set_notice(state_dir, &n.project, &n.kind, None, now);
        }
    }
}

/// The current lead notices.
pub fn read_notices(state_dir: &Path) -> Vec<LeadNotice> {
    let Ok(rd) = std::fs::read_dir(notices_dir(state_dir)) else {
        return Vec::new();
    };
    let mut out: Vec<LeadNotice> = rd
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(|n| n.ends_with(".json")))
        .filter_map(|e| std::fs::read_to_string(e.path()).ok())
        .filter_map(|t| serde_json::from_str(&t).ok())
        .collect();
    out.sort_by(|a, b| (&a.project, &a.kind).cmp(&(&b.project, &b.kind)));
    out
}

/// The notices that still hold at `now_ms`: `read_notices` less any whose
/// `expires_ms` passed, whose files are removed. A budget notice written by
/// `dispatch` for a subscription no leads loop re-evaluates would otherwise
/// outlive its window (a burn notice saying work may use 100% after the
/// reset it named).
///
/// A project's keeps-dying notice is left out too once its gate no longer
/// binds (AB-4263): its file is removed when the death count is under
/// [`MAX_DEATHS`] (`leads reset`, or a reset written by an older client),
/// and it is hidden while a session of the project's own runs, so a death
/// of that session still finds it. Otherwise it stays until the owner's
/// answer is applied. The [`LIMIT_NOTICE`] is treated the same way, but is
/// hidden only by a session that claimed its lease, which one at its limit
/// cannot do.
pub(crate) fn current_notices(state_dir: &Path, now_ms: i64) -> Vec<LeadNotice> {
    let (expired, current): (Vec<_>, Vec<_>) = read_notices(state_dir).into_iter().partition(|n| {
        n.expires_ms.is_some_and(|t| now_ms >= t)
            || (n.kind == "keeps-dying"
                && ProjectDir::new(state_dir, &n.project).deaths().count < MAX_DEATHS)
            || (n.kind == LIMIT_NOTICE
                && !limit_notice_holds(&ProjectDir::new(state_dir, &n.project).deaths()))
    });
    for n in expired {
        set_notice(state_dir, &n.project, &n.kind, None, now_ms);
    }
    current
        .into_iter()
        .filter(|n| {
            let current = || ProjectDir::new(state_dir, &n.project).current();
            match n.kind.as_str() {
                "keeps-dying" => current().is_none(),
                LIMIT_NOTICE => current().is_none_or(|c| !c.converted),
                _ => true,
            }
        })
        .collect()
}

/// Clear the notices that only a round sets and clears, for a pass of
/// [`run_every`] that runs no round (`[leads]` off, no registration held
/// and no session on record): every project's launch notices, the
/// client-wide host gate notices, and the tmux, socket and lead-login
/// notices. Without this, the notices of a service started with `[leads]`
/// off would stay for good (AB-3983). The budget notices are left: dispatch
/// writes them too, and each expires at its window's reset.
fn clear_idle_notices(state_dir: &Path, now: i64) {
    clear_unlisted_launch_notices(state_dir, &[], now);
    host_notices(state_dir, None, now);
    for kind in ["tmux", "socket", "credentials", "credentials-expiring"] {
        set_notice(state_dir, "", kind, None, now);
    }
}

/// The client-wide host gate notices (AB-4231): one kind per gate, so a
/// change of gate tells the sessions again, while a moving reading under the
/// same gate updates the text in place (`keep_since`, as the budget notices
/// do) rather than telling every session at each new reading. The settle
/// time is passing, not a state to tell anyone, and has no notice.
fn host_notices(state_dir: &Path, hold: Option<&crate::host::Hold>, now: i64) {
    use crate::host::Gate;
    for g in [Gate::Cap, Gate::Floor] {
        let message = hold
            .filter(|h| h.gate == g)
            .map(|h| format!("the host gate holds launches and dispatches: {}", h.why));
        set_notice_inner(
            state_dir,
            "",
            &format!("host-{}", g.key()),
            message.as_deref(),
            now,
            true,
            None,
        );
    }
}

fn set_notice(state_dir: &Path, project: &str, kind: &str, message: Option<&str>, now: i64) {
    set_notice_inner(state_dir, project, kind, message, now, false, None);
}

/// `keep_since` is for a notice whose message moves while its condition
/// holds (a budget notice carries the live usage percentage): a changed
/// message then updates the text in place and keeps `since_ms`, which
/// sessions' seen-markers key on, so the change does not tell every
/// session again. Every other notice keeps the old behaviour: a new
/// message is a new notice, with a fresh `since_ms` and a log line.
fn set_notice_inner(
    state_dir: &Path,
    project: &str,
    kind: &str,
    message: Option<&str>,
    now: i64,
    keep_since: bool,
    expires_ms: Option<i64>,
) {
    let name = if project.is_empty() {
        format!("{kind}.json")
    } else {
        format!("{project}-{kind}.json")
    };
    let path = notices_dir(state_dir).join(name);
    match message {
        None => {
            let _ = std::fs::remove_file(&path);
        }
        Some(m) => {
            let old: Option<LeadNotice> = std::fs::read_to_string(&path)
                .ok()
                .and_then(|t| serde_json::from_str(&t).ok())
                // An expired notice is absent: its window ended, so the next
                // notice of this kind is a new condition with a key (and log
                // line) of its own, even with the same text.
                .filter(|o: &LeadNotice| !o.expires_ms.is_some_and(|t| now >= t));
            if old.as_ref().is_some_and(|o| o.message == m) {
                return;
            }
            let since_ms = match &old {
                Some(o) if keep_since => o.since_ms,
                _ => now,
            };
            if old.is_none() || !keep_since {
                tracing::warn!(
                    "leads{}: {m}",
                    if project.is_empty() {
                        String::new()
                    } else {
                        format!(" {project}")
                    }
                );
            }
            let n = LeadNotice {
                project: project.into(),
                kind: kind.into(),
                message: m.into(),
                since_ms,
                expires_ms,
            };
            if let Ok(t) = serde_json::to_string(&n) {
                let _ = state::write_text(&path, &t);
            }
        }
    }
}

/// A budget notice's state. Each is a different notice (a different kind,
/// so a different seen-marker key), because a session told one state must
/// be told the next: "unreadable, not paused" and then "spent", "ahead of
/// pace" and then "burn window open". Within a state the message moves
/// (the live percentage) and the notice does not.
#[derive(Clone, Copy, PartialEq, Debug)]
pub(crate) enum BudgetState {
    /// Ahead of pace: the paced limit is used, the share is not (AB-3628).
    Paced,
    /// The automatic share is spent, or the account's own weekly limit
    /// is (AB-4996).
    Spent,
    /// The burn window is open and automatic work is under its allowance: not a
    /// pause, but it explains a late-week burst (AB-3628).
    Burn,
    /// The burn window is open and its allowance is used too.
    BurnSpent,
    /// The usage is unreadable or stale. With `automatic_share` 1 that
    /// pauses nothing, and the message says so (AB-4996).
    Unknown,
}

impl BudgetState {
    const ALL: [BudgetState; 5] = [
        BudgetState::Paced,
        BudgetState::Spent,
        BudgetState::Burn,
        BudgetState::BurnSpent,
        BudgetState::Unknown,
    ];

    fn suffix(self) -> &'static str {
        match self {
            BudgetState::Paced => "paced",
            BudgetState::Spent => "spent",
            BudgetState::Burn => "burn",
            BudgetState::BurnSpent => "burn-spent",
            BudgetState::Unknown => "unknown",
        }
    }
}

/// What an unknown budget does (AB-3693), as the notice and the leads
/// loop's refusal state it.
pub(crate) const UNKNOWN_RULE: &str = "no unattended lead is launched on it while its usage \
    is unknown, and a dispatch on it warns and proceeds (AB-3693)";

/// What an unreadable usage does with `automatic_share` 1 (AB-4996), as
/// the notice and the budget line state it: a spent account is not seen.
pub(crate) const UNREAD_WHOLE_SHARE_RULE: &str =
    "its automatic_share is 1, so automatic work is not paused";

/// The notice a budget standing raises, if any.
pub(crate) fn budget_notice_of(
    standing: &crate::budget::Standing,
) -> Option<(BudgetState, String, Option<i64>)> {
    use crate::budget::{Over, Phase, Standing};
    match standing {
        Standing::Ungated | Standing::Unlimited { unread: None } => None,
        Standing::Unlimited {
            unread: Some(message),
        } => Some((
            BudgetState::Unknown,
            format!("{message}; {UNREAD_WHOLE_SHARE_RULE}"),
            None,
        )),
        Standing::Over {
            case,
            message,
            resets_at_ms,
            ..
        } => Some((
            match case {
                Over::Paced => BudgetState::Paced,
                Over::Spent | Over::Limit => BudgetState::Spent,
                Over::Burn => BudgetState::BurnSpent,
            },
            message.clone(),
            *resets_at_ms,
        )),
        Standing::Unknown { message } => Some((
            BudgetState::Unknown,
            format!("{message}; {UNKNOWN_RULE}"),
            None,
        )),
        Standing::Under {
            used_percent,
            allowance,
            ..
        } if allowance.phase == Phase::Burn => Some((
            BudgetState::Burn,
            format!(
                "the burn window is open{}: automatic work may use up to {:.0}% of the weekly \
                 quota, since what is unused at the reset is lost ({used_percent:.1}% used)",
                allowance
                    .resets_at_ms
                    .map(|t| format!(" until the reset at {}", rfc3339(t)))
                    .unwrap_or_default(),
                allowance.allowed * 100.0
            ),
            allowance.resets_at_ms,
        )),
        Standing::Under { .. } => None,
    }
}

/// Set (or clear) subscription `name`'s budget notice from `standing`.
pub(crate) fn record_budget(
    state_dir: &Path,
    name: &str,
    standing: &crate::budget::Standing,
    now: i64,
) {
    let n = budget_notice_of(standing);
    set_budget_notice(
        state_dir,
        name,
        n.as_ref().map(|(s, m, e)| (*s, m.as_str(), *e)),
        now,
    );
}

/// The automatic-work budget notice for subscription `name` (AB-2514,
/// AB-3628), written by the leads loop and by `dispatch`: set while one of
/// the [`BudgetState`]s holds, cleared by any evaluation that finds none,
/// and expired at the reading's window reset by `current_notices`, since
/// the state it names is about that window only. Within one state the
/// message may move (the live percentage); the notice's `since_ms` holds,
/// so sessions are not told again. Entering a state clears every other
/// state's notice.
pub(crate) fn set_budget_notice(
    state_dir: &Path,
    name: &str,
    state: Option<(BudgetState, &str, Option<i64>)>,
    now: i64,
) {
    let kind = |s: BudgetState| format!("budget-{name}-{}", s.suffix());
    for s in BudgetState::ALL {
        if state.is_none_or(|(cur, _, _)| cur != s) {
            set_notice(state_dir, "", &kind(s), None, now);
        }
    }
    if let Some((s, message, expires_ms)) = state {
        set_notice_inner(
            state_dir,
            "",
            &kind(s),
            Some(message),
            now,
            true,
            expires_ms,
        );
    }
}

/// The launch routing's choice for one vendor (AB-3041).
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Route {
    /// No `[leads]` subscription is configured (neither `subscription` nor
    /// `subscriptions`): the lead is launched under none, as before
    /// AB-2514.
    None,
    /// Launch under this subscription.
    Chosen(Chosen),
    /// Every candidate is spent, unknown or lacks the lead's tools: no
    /// launch, with this message.
    Over(String),
    /// `[leads]` subscriptions are configured but none applies to the
    /// command's vendor: no launch, with this message, which is also a
    /// notice, since no budget notice names it.
    Unserved(String),
}

/// The subscription a launch runs under and why it was chosen.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Chosen {
    pub(crate) name: String,
    /// The subscription's `profile`, as configured (`~/` unexpanded).
    profile: Option<PathBuf>,
    /// The variable the launch sets to the profile.
    profile_env: Option<String>,
    /// The routing's reason, logged with the launch and recorded on the
    /// session.
    pub(crate) reason: String,
}

/// The vendor of a lead command, as subscriptions name it: `"claude"` for
/// the claude CLI, the program's name otherwise (`"agy"`, `"pi"`).
pub(crate) fn vendor_of(command: &[String]) -> String {
    match preflight::Cli::of(command) {
        preflight::Cli::Claude => crate::config::DEFAULT_VENDOR.to_string(),
        preflight::Cli::Other(name) => name,
    }
}

/// One `[leads]` subscription's standing this round, for [`route_for`].
pub(crate) struct LeadPool<'a> {
    name: String,
    sub: &'a crate::config::SubscriptionConfig,
    standing: crate::budget::Standing,
    /// It applies to every lead command, whatever its vendor: the singular
    /// `[leads] subscription` (as before AB-3041), or an entry of the list
    /// with no explicit `vendor`.
    any_vendor: bool,
}

/// Which of the `[leads]` subscriptions a launch of a `vendor` command runs
/// under now (AB-3041): [`crate::pools::choose`] over the standings of
/// those whose explicit `vendor` is the command's, and those that apply to
/// every command ([`LeadPool::any_vendor`]) — an open burn window first,
/// then the soonest reset; a spent or unknown one falls through. A
/// subscription of another explicit vendor never enters, so its spent
/// quota never pauses this lead. A subscription named in `unfit` (its
/// login lacks the lead's tools, AB-4113) falls through like a spent one,
/// with that reason.
pub(crate) fn route_for(
    standings: &[LeadPool<'_>],
    vendor: &str,
    unfit: &BTreeMap<String, String>,
) -> Route {
    let candidates: Vec<&LeadPool<'_>> = standings
        .iter()
        .filter(|p| p.any_vendor || p.sub.vendor.as_deref() == Some(vendor))
        .collect();
    if candidates.is_empty() {
        // With `[leads]` subscriptions configured, a command none of them
        // applies to is not ungated: it would launch with no budget and no
        // message. Only a config with neither key launches under none.
        if standings.is_empty() {
            return Route::None;
        }
        let names: Vec<String> = standings
            .iter()
            .map(|p| match p.sub.vendor.as_deref() {
                Some(v) => format!("{} (vendor {v})", p.name),
                None => p.name.clone(),
            })
            .collect();
        return Route::Unserved(format!(
            "no [leads] subscription applies to a lead command of vendor {vendor:?} ({}); set \
             a subscription's vendor to {vendor:?} or leave its vendor out",
            names.join(", ")
        ));
    }
    let pools: Vec<crate::pools::Pool> = candidates
        .iter()
        .map(|p| {
            let mut pool = crate::pools::Pool::of_standing(&p.name, &p.standing);
            if let Some(why) = unfit.get(&p.name) {
                pool.usable = false;
                pool.why_not = Some(format!("its login lacks the lead's tools: {why}"));
            }
            pool
        })
        .collect();
    match crate::pools::choose(&pools) {
        Ok(c) => {
            let LeadPool { name, sub, .. } = candidates[c.index];
            Route::Chosen(Chosen {
                name: name.clone(),
                profile: sub.profile.clone(),
                profile_env: sub.profile_env().map(String::from),
                reason: c.reason,
            })
        }
        Err(why) => Route::Over(why),
    }
}

/// The `[leads]` subscriptions' standings at `now`, in the owner's order,
/// for [`route_for`].
pub(crate) async fn lead_pools<'a>(
    cfg: &'a Config,
    budget: &crate::budget::Budget,
    now: i64,
) -> Vec<LeadPool<'a>> {
    let singular = cfg.leads.subscriptions.is_empty();
    let mut out = Vec::new();
    for (name, sub) in cfg.lead_subscriptions() {
        out.push(LeadPool {
            name: name.to_string(),
            sub,
            standing: budget.standing(name, sub, now).await,
            any_vendor: singular || sub.vendor.is_none(),
        });
    }
    out
}

/// The subscriptions among `logins` whose profile lacks the lead's tools
/// for `p` ([`preflight::tools`], AB-4113), each with why. Only claude
/// leads are checked, and only a subscription's own login: the service's
/// own login (no claude subscription listed) is the preflight's to block.
pub(crate) fn unfit_logins(p: &LeadProject, logins: &[Login]) -> BTreeMap<String, String> {
    if preflight::Cli::of(&p.command) != preflight::Cli::Claude {
        return BTreeMap::new();
    }
    logins
        .iter()
        .filter_map(|l| {
            let name = l.sub.as_ref()?;
            let c = preflight::tools(p, &l.env);
            (c.state == preflight::State::Fail).then(|| (name.clone(), c.detail))
        })
        .collect()
}

/// The login a launch under `chosen` runs: that subscription's own, else
/// the primary's (`logins` is never empty).
pub(crate) fn login_for<'a>(logins: &'a [Login], chosen: Option<&Chosen>) -> &'a Login {
    chosen
        .and_then(|c| logins.iter().find(|l| l.sub.as_deref() == Some(&c.name)))
        .unwrap_or(&logins[0])
}

/// One lead login the launch preflight checks (AB-3041).
#[derive(Debug, Clone)]
pub(crate) struct Login {
    /// The `[leads]` subscription whose login it is; `None` for the
    /// service's own login when no claude subscription is listed.
    pub(crate) sub: Option<String>,
    /// The service's environment with the subscription's profile as its
    /// `CLAUDE_CONFIG_DIR`, when it sets one.
    pub(crate) env: preflight::LeadEnv,
    pub(crate) check: preflight::Check,
}

/// The logins lead launches may run (AB-3041), each checked in its own
/// profile with its own credentials file: every claude subscription of
/// [`Config::lead_subscriptions`] in order, else the service's own login.
/// The first is the primary's.
pub(crate) fn lead_logins(cfg: &Config, env: &preflight::LeadEnv, now: i64) -> Vec<Login> {
    let warn_ms = cfg.leads.credentials_warn().as_millis() as i64;
    let login = |sub: Option<(&str, &crate::config::SubscriptionConfig)>| {
        let mut e = env.clone();
        if let Some(p) = sub.and_then(|(_, s)| s.profile.as_deref()) {
            // The default directory is the default login, with no
            // CLAUDE_CONFIG_DIR (AB-4113): set to it, the CLI would read
            // another global config.
            let dir = expand_home(p, env.home.as_deref());
            e.config_dir =
                (!preflight::is_default_profile(&dir, env.home.as_deref())).then_some(dir);
        }
        let configured = sub.and_then(|(_, s)| s.credentials_file());
        let path = e.credentials(configured.as_deref());
        let check = preflight::credentials(&e, path.as_deref(), now, warn_ms);
        Login {
            sub: sub.map(|(n, _)| n.to_string()),
            env: e,
            check,
        }
    };
    let mut out: Vec<Login> = cfg
        .lead_subscriptions()
        .into_iter()
        .filter(|(_, s)| s.vendor() == crate::config::DEFAULT_VENDOR)
        .map(|s| login(Some(s)))
        .collect();
    if out.is_empty() {
        out.push(login(None));
    }
    out
}

/// The profile variable a launch sets, and the variables it removes from
/// the session's environment (AB-4113): the chosen subscription's profile,
/// else the preflight's `CLAUDE_CONFIG_DIR`. A claude lead in the default
/// profile has `CLAUDE_CONFIG_DIR` removed, not set to `~/.claude` (which
/// is another global config to the CLI) nor left to whatever the tmux
/// server's environment holds. Without a preflight, nothing is removed.
fn launch_profile(
    chosen: Option<&Chosen>,
    env: Option<&preflight::LeadEnv>,
    cli: &preflight::Cli,
) -> (Option<(String, String)>, Vec<String>) {
    let home = env.and_then(|e| e.home.as_deref());
    let claude = crate::config::CLAUDE_PROFILE_ENV;
    match chosen.and_then(|c| Some((c.profile.as_deref()?, c.profile_env.as_deref()?))) {
        Some((p, var)) => {
            let dir = expand_home(p, home);
            if var == claude && preflight::is_default_profile(&dir, home) {
                (None, vec![var.to_string()])
            } else {
                (
                    Some((var.to_string(), dir.display().to_string())),
                    Vec::new(),
                )
            }
        }
        None => match env {
            Some(preflight::LeadEnv {
                config_dir: Some(d),
                ..
            }) => (
                Some((claude.to_string(), d.display().to_string())),
                Vec::new(),
            ),
            Some(_) if *cli == preflight::Cli::Claude => (None, vec![claude.to_string()]),
            _ => (None, Vec::new()),
        },
    }
}

/// `p` with a leading `~/` expanded against `home`.
fn expand_home(p: &Path, home: Option<&Path>) -> PathBuf {
    match (p.strip_prefix("~"), home) {
        (Ok(rest), Some(h)) => h.join(rest),
        _ => p.to_path_buf(),
    }
}

/// Remove the scrollback logs older than `retention` (the job-directory
/// sweep's retention). Returns how many were removed.
pub fn sweep_logs(state_dir: &Path, retention: Duration) -> usize {
    let mut n = 0;
    for key in state::project_keys(state_dir) {
        let dir = ProjectDir::new(state_dir, &key).dir;
        let Ok(rd) = std::fs::read_dir(&dir) else {
            continue;
        };
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().is_none_or(|x| x != "log") {
                continue;
            }
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > retention);
            if old && std::fs::remove_file(&p).is_ok() {
                n += 1;
            }
        }
    }
    n
}

/// The newest scrollback log of a project, if any.
fn newest_log(dir: &Path) -> Option<PathBuf> {
    let rd = std::fs::read_dir(dir).ok()?;
    rd.flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "log"))
        .max()
}

fn excerpt(text: &str, lines: usize) -> String {
    let all: Vec<&str> = text.lines().map(str::trim_end).collect();
    let end = all
        .iter()
        .rposition(|l| !l.is_empty())
        .map(|i| i + 1)
        .unwrap_or(0);
    all[end.saturating_sub(lines)..end].join("\n")
}

/// Whether an excerpt looks like a transient failure (network, rate
/// limit, overload), for the owner question's recommendation.
fn looks_transient(text: &str) -> bool {
    let t = text.to_ascii_lowercase();
    [
        "rate limit",
        "rate_limit",
        "overloaded",
        "timed out",
        "timeout",
        "network",
        "econn",
        "503",
        "529",
        "connection",
    ]
    .iter()
    .any(|w| t.contains(w))
}

/// A screen seen on the last pass.
struct Seen {
    hash: u64,
    /// When the screen last changed.
    since_ms: i64,
}

/// The leads loop's state between rounds. Everything else is on disk.
pub struct Loop<S, M, C> {
    pub server: S,
    pub mux: M,
    pub clock: C,
    /// The automatic-work budget (AB-2514); the service passes the
    /// dispatcher's, so the two share usage readings.
    pub budget: crate::budget::Budget,
    /// This round's `[subscriptions]`, for the account reading of a session
    /// that ends at its usage limit (AB-4996).
    subscriptions: BTreeMap<String, crate::config::SubscriptionConfig>,
    pub state_dir: PathBuf,
    /// The client's registry id.
    pub client: String,
    /// The machine's name, registered as `display`.
    pub display: String,
    pub timing: Timing,
    debounce: HashMap<String, u32>,
    /// Consecutive passes per project on which the server reported demand
    /// but every reason was filtered (AB-3981), for the periodic log line.
    filtered: HashMap<String, u32>,
    /// Passes per project held back by the day's reserve since it began to
    /// bind (AB-4263), for the same periodic log line. Another gate's wait
    /// neither counts nor resets it (AB-4676).
    reserved: HashMap<String, u32>,
    screens: HashMap<String, Seen>,
    registered: Option<(Vec<String>, Vec<String>, i64)>,
    /// The budget summary last registered (AB-5349), its `at` aside: a
    /// summary that differs from it registers again.
    registered_budget: Option<autobahn_types::budget::BudgetReport>,
    /// What the last budget summary left out, as logged: logged again
    /// only when it changes.
    budget_notes: Vec<String>,
    tmux_ok: Option<bool>,
    was_enabled: bool,
    warned_unknown: HashSet<String>,
    /// Sessions whose fallback line was logged.
    fell_back: HashSet<String>,
    /// Where the lead CLI's login is, for the launch preflight (AB-3647).
    /// `None` runs no preflight: the service sets it from its environment,
    /// and a test that is not about the preflight leaves it unset so the
    /// loop does not touch the machine's own CLI config.
    pub preflight: Option<preflight::LeadEnv>,
    /// Where the host gate reads MemAvailable (AB-4231):
    /// [`crate::host::MEMINFO`]; a test points it at a file of its own.
    pub meminfo: PathBuf,
    /// Whether the round has said that the floor is set but the OS gives no
    /// MemAvailable reading, once per service run.
    warned_meminfo: bool,
    /// Whether the round has warned that the agent cap is not above
    /// `max_concurrent`, once per service run.
    warned_cap: bool,
}

fn hash(s: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    s.hash(&mut h);
    h.finish()
}

fn defaults() -> LeadProject {
    LeadProject {
        repo: PathBuf::new(),
        command: vec!["claude".into()],
        enabled: None,
        research_inbox: false,
        ready_aged: false,
        ready_aged_minutes: None,
        start_after_minutes: None,
        min_gap_minutes: None,
        max_sessions_per_day: None,
        suspend_grace_minutes: None,
        idle_minutes: None,
    }
}

impl<S: LeadServer, M: Mux, C: Clock> Loop<S, M, C> {
    pub fn new(
        server: S,
        mux: M,
        clock: C,
        state_dir: PathBuf,
        client: String,
        display: String,
        timing: Timing,
    ) -> Self {
        Loop {
            server,
            mux,
            clock,
            budget: crate::budget::Budget::new(),
            subscriptions: BTreeMap::new(),
            state_dir,
            client,
            display,
            timing,
            debounce: HashMap::new(),
            filtered: HashMap::new(),
            reserved: HashMap::new(),
            screens: HashMap::new(),
            registered: None,
            registered_budget: None,
            budget_notes: Vec::new(),
            tmux_ok: None,
            was_enabled: false,
            warned_unknown: HashSet::new(),
            fell_back: HashSet::new(),
            preflight: None,
            meminfo: PathBuf::from(crate::host::MEMINFO),
            warned_meminfo: false,
            warned_cap: false,
        }
    }

    fn mins(&self, d: Duration) -> i64 {
        scaled(d, self.timing.minute_ms)
    }

    fn pd(&self, key: &str) -> ProjectDir {
        ProjectDir::new(&self.state_dir, key)
    }

    /// The lead projects the client registers: enabled in client.toml and
    /// not turned off on the machine. The budget summary's routes use the
    /// same list (AB-5349).
    fn registered_projects<'c>(&self, cfg: &'c Config) -> Vec<(String, &'c LeadProject)> {
        cfg.leads
            .enabled_projects()
            .into_iter()
            .filter(|(k, _)| self.pd(k).disabled().is_none())
            .collect()
    }

    /// One pass over `cfg`, the client.toml now in force (the last good one
    /// when the file does not load). Returns what it did, one line each.
    pub async fn round(&mut self, cfg: &Config) -> Vec<String> {
        let mut did = Vec::new();
        let now = self.clock.now_ms();
        let leads = &cfg.leads;
        self.subscriptions.clone_from(&cfg.subscriptions);

        // tmux and the socket path, checked at start and when [leads] turns
        // on.
        if leads.enabled && (self.tmux_ok.is_none() || !self.was_enabled) {
            self.tmux_ok = Some(self.mux.version().is_ok());
        }
        self.was_enabled = leads.enabled;
        let socket = state::socket(&self.state_dir);
        let mut refusal = None;
        let tmux_msg = (leads.enabled && self.tmux_ok == Some(false)).then(|| {
            format!(
                "[leads] enabled but tmux not found ({}); no lead is launched",
                leads.tmux.as_deref().unwrap_or(Path::new("tmux")).display()
            )
        });
        set_notice(&self.state_dir, "", "tmux", tmux_msg.as_deref(), now);
        refusal = refusal.or(tmux_msg);
        let sock_msg = leads
            .enabled
            .then(|| tmux::socket_problem(&socket))
            .flatten();
        set_notice(&self.state_dir, "", "socket", sock_msg.as_deref(), now);
        refusal = refusal.or(sock_msg);

        // The automatic-work budget (AB-2514): at or past the allowance of
        // every `[leads]` subscription that applies to the lead command
        // (those of its vendor and those with no vendor), or with none
        // that applies, no launch. A running lead is never wound down for
        // it; the idle rule ends it. An unknown budget launches nothing
        // either (AB-3693): a lead launched here is unattended, and failing
        // open would leave the share unenforced for as long as the usage
        // cannot be read. A share of 1 has nothing to enforce below the
        // account's own limit, so it launches with a notice (AB-4996).
        // With several subscriptions, the launch runs under the one whose
        // window resets soonest, preferring an open burn window; a spent
        // one falls through (AB-3041, [`route_for`]).
        let standings = lead_pools(cfg, &self.budget, now).await;
        for p in &standings {
            record_budget(&self.state_dir, &p.name, &p.standing, now);
        }
        // Registered after the budget is read, so the summary it carries
        // is this round's readings and reads nothing more (AB-5349).
        let projects = self.registered_projects(cfg);
        let (report, notes) = accounts::report(cfg, &self.budget, &standings, &projects, now).await;
        if notes != self.budget_notes {
            // Once per change, not every round.
            for n in &notes {
                tracing::warn!("leads: {n}");
            }
            self.budget_notes = notes;
        }
        self.register(cfg, report, now).await;
        let mut routes: HashMap<String, Route> = HashMap::new();

        // Demand: each enabled project, and each project with a session on
        // record (to classify its end), listed or not.
        let enabled = leads.enabled_projects();
        clear_unlisted_launch_notices(&self.state_dir, &enabled, now);
        let mut want: Vec<(String, DemandAsk)> = enabled
            .iter()
            .filter(|(k, _)| self.pd(k).disabled().is_none())
            .map(|(k, p)| (k.clone(), DemandAsk::of(p)))
            .collect();
        let keys = state::project_keys(&self.state_dir);
        for k in &keys {
            if self.pd(k).current().is_some() && !want.iter().any(|(w, _)| w == k) {
                want.push((k.clone(), DemandAsk::default()));
            }
        }
        let mut demands: HashMap<String, Demand> = HashMap::new();
        for (k, ask) in &want {
            match self.server.demand(k, &self.client, *ask).await {
                Ok(d) => {
                    demands.insert(k.clone(), d);
                }
                Err(e) => {
                    tracing::warn!("leads {k}: lead_demand failed: {e:#}");
                    self.debounce.insert(k.clone(), 0);
                }
            }
        }

        for (k, d) in &demands {
            self.apply_answers(k, d, &mut did).await;
            self.apply_credentials_answer(k, d, &mut did).await;
        }

        // Watch every session on record.
        for k in &keys {
            if let Some(cur) = self.pd(k).current() {
                self.watch(k, cur, cfg, demands.get(k), &mut did).await;
            }
        }

        // max_concurrent lowered: wind the newest sessions down.
        let mut live: Vec<(i64, String)> = state::project_keys(&self.state_dir)
            .into_iter()
            .filter_map(|k| {
                let c = self.pd(&k).current()?;
                (c.ended.is_none() && c.wind_down.is_none()).then_some((c.started_ms, k))
            })
            .collect();
        live.sort();
        let cap = leads.max_concurrent() as usize;
        if leads.enabled && live.len() > cap {
            for (_, k) in live.split_off(cap) {
                self.start_wind_down(&k, "max_concurrent lowered", now, &mut did);
            }
        }

        // Launches.
        let sessions = self.mux.sessions();
        let recorded: HashSet<String> = state::project_keys(&self.state_dir)
            .into_iter()
            .filter(|k| self.pd(k).current().is_some())
            .collect();
        let unknown: Vec<&String> = sessions
            .iter()
            .filter(|s| {
                s.strip_prefix("lead-")
                    .is_some_and(|k| !recorded.contains(k))
            })
            .collect();
        for s in &unknown {
            if self.warned_unknown.insert((*s).clone()) {
                tracing::warn!(
                    "leads: tmux session {s} on {} has no record; it counts toward \
                     max_concurrent and is left alone",
                    socket.display()
                );
            }
        }
        let mut running = (recorded.len() + unknown.len()) as u32;
        // The host gate (AB-4231): the notice names the gate that holds
        // now, so `leads list` shows it; each launch below decides on a
        // fresh reading under `locks/host.lock`. Without `[host]` gates,
        // nothing is read, and a notice left from before is cleared.
        let hold = if cfg.host.gates() {
            let host_avail = crate::host::available_mib(&self.meminfo);
            if cfg.host.min_available_mib.is_some() && host_avail.is_none() && !self.warned_meminfo
            {
                self.warned_meminfo = true;
                tracing::warn!(
                    "leads: [host] min_available_mib is set but {} has no MemAvailable \
                     reading on this OS; only max_agent_jobs gates",
                    self.meminfo.display()
                );
            }
            if let Some(w) = cfg.host.cap_warning(leads)
                && !self.warned_cap
            {
                self.warned_cap = true;
                tracing::warn!("leads: {w}");
            }
            crate::host::blocked(
                &cfg.host,
                &crate::host::Reading {
                    available_mib: host_avail,
                    agents: self.host_agents(cfg, running),
                    since_admission_ms: None,
                },
            )
        } else {
            None
        };
        host_notices(&self.state_dir, hold.as_ref(), now);
        let logins = self
            .credentials_preflight(cfg, &enabled, now, &mut did)
            .await;
        for (k, p) in &enabled {
            let pd = self.pd(k);
            if pd.deaths().count >= MAX_DEATHS && pd.asked().is_none() && pd.disabled().is_none() {
                self.ask_keeps_dying(k, now, &mut did).await;
            }
            // A subscription whose login lacks the lead's MCP servers or
            // its skills plugin for this project drops out of the routing
            // (AB-4113): a lead launched there could not claim its lease.
            // Refresh the notice even while a lead runs or there is no
            // demand, so fixing a profile clears it at once (AB-4148). A
            // project the owner disabled launches nothing, so it has no
            // such notice (AB-5290).
            let unfit = logins
                .as_deref()
                .filter(|_| pd.disabled().is_none())
                .map(|l| unfit_logins(p, l))
                .unwrap_or_default();
            set_notice(
                &self.state_dir,
                k,
                "lead-tools",
                (!unfit.is_empty())
                    .then(|| {
                        let named: Vec<String> = unfit
                            .iter()
                            .map(|(n, why)| format!("subscription {n}'s login: {why}"))
                            .collect();
                        format!(
                            "no lead is launched under a login without the lead's tools: {}",
                            named.join("; ")
                        )
                    })
                    .as_deref(),
                now,
            );
            if pd.current().is_some() {
                continue;
            }
            let has_session = sessions.contains(&state::session_name(k));
            let Some(d) = demands.get(k) else {
                continue;
            };
            let last = pd.last_end();
            let stale_ms = scaled(leads.stale_demand(), self.timing.minute_ms);
            let passes = next_count(
                self.debounce.get(k).copied().unwrap_or(0),
                d,
                last.as_ref(),
                now,
                stale_ms,
            );
            self.debounce.insert(k.clone(), passes);
            let sorted = decide::sort_reasons(d, last.as_ref(), now, stale_ms);
            // Server demand with every reason filtered waits as "no
            // demand" and the verdict is never logged (passes stays 0), so
            // a stall of this shape says so itself, about once an hour
            // (AB-3981), with the time the suppression expires (AB-4263).
            if passes == 0 && !d.reasons.is_empty() {
                let c = self.filtered.entry(k.clone()).or_insert(0);
                if c.is_multiple_of(FILTERED_DEMAND_LOG_EVERY) {
                    let boundary = match last.as_ref() {
                        Some(LastEnd {
                            started_ms: Some(s),
                            at_ms,
                            ..
                        }) => format!(
                            "launch at {} (ready_dispatch for a task it was launched for: \
                             its end at {})",
                            rfc3339(*s),
                            rfc3339(*at_ms)
                        ),
                        Some(e) => format!("end at {}", rfc3339(e.at_ms)),
                        None => format!("end at {}", rfc3339(now)),
                    };
                    // A window past chrono's range (a huge stale_demand
                    // saturates to i64::MAX) does not end (AB-4676).
                    let expires = sorted
                        .expires_ms
                        .map(|t| match chrono::DateTime::from_timestamp_millis(t) {
                            Some(_) => format!("; suppressed, expires at {}", rfc3339(t)),
                            None => "; suppressed, does not expire".to_string(),
                        })
                        .unwrap_or_default();
                    did.push(format!(
                        "{k}: no launch: all {} server demand reason(s) predate the last \
                         clean-ended session's {boundary}{expires}",
                        d.reasons.len()
                    ));
                }
                *c = c.saturating_add(1);
            } else {
                self.filtered.remove(k);
            }
            // What the launch line says of reasons whose suppression
            // expired (AB-4263).
            let expired_note = match (&sorted.expires_ms, sorted.expired.is_empty()) {
                (Some(t), false) => Some(format!(
                    "; the suppression of {} demand reason(s) the clean-ended session {} was \
                     presumed to have handled expired at {}{}",
                    sorted.expired.len(),
                    last.as_ref().map(|e| e.session.as_str()).unwrap_or("?"),
                    rfc3339(*t),
                    if sorted.fresh.is_empty() && sorted.listed.is_empty() {
                        ""
                    } else {
                        ", beside newer ones"
                    }
                )),
                _ => None,
            };
            let unsandboxed = registry::unsandboxed_refusal(cfg, k);
            set_notice(
                &self.state_dir,
                k,
                "unsandboxed",
                unsandboxed.as_deref(),
                now,
            );
            let refused = refusal.clone().or(unsandboxed);
            // The launch routing (AB-3041): which subscription the launch
            // would run under, among those of this project's vendor and
            // those with no vendor. Per vendor, so one vendor's spent quota
            // never pauses another's leads.
            let vendor = vendor_of(&p.command);
            let route = if unfit.is_empty() {
                routes
                    .entry(vendor.clone())
                    .or_insert_with(|| route_for(&standings, &vendor, &unfit))
                    .clone()
            } else {
                route_for(&standings, &vendor, &unfit)
            };
            let (chosen, over_budget) = match &route {
                Route::None => (None, None),
                Route::Chosen(c) => (Some(c.clone()), None),
                Route::Over(why) | Route::Unserved(why) => (None, Some(why.clone())),
            };
            let unserved = match &route {
                Route::Unserved(why) => Some(why.as_str()),
                _ => None,
            };
            set_notice(&self.state_dir, k, "lead-route", unserved, now);
            // The launch preflight (AB-3647, AB-3709): seeds the repo's trust
            // record and the first-run answers, and finds what would stop
            // the lead at a prompt. A failure is
            // a wait, never a launch, so never a death. A launch routed to
            // a subscription with its own profile (AB-3041) is checked and
            // seeded in that profile, since that is the login it runs.
            let blocked = match &logins {
                Some(logins) => {
                    // The chosen subscription's own login, checked in its
                    // own profile with its own credentials file, whatever
                    // the service's environment is; else the primary's.
                    let login = login_for(logins, chosen.as_ref());
                    let o = preflight::evaluate(p, &login.env, &login.check, true);
                    for c in [&o.trust, &o.first_run] {
                        if c.state == preflight::State::Seeded {
                            did.push(format!("{k}: {}", c.detail));
                        }
                    }
                    o.blocking()
                }
                _ => None,
            };
            set_notice(
                &self.state_dir,
                k,
                "preflight",
                blocked
                    .as_ref()
                    .map(|b| format!("the launch preflight failed, no launch: {b}"))
                    .as_deref(),
                now,
            );
            // The host gate (AB-4231), read fresh for each launch under
            // `locks/host.lock`, held through the launch: a queued job
            // cannot leave the queue between this reading and the launch,
            // and the next launch sees this one in the count and the
            // settle time. `running` has this round's launches.
            let (host_lock, host_gate) = self.host_admission(cfg, running);
            let launches = pd.launches();
            let deaths = pd.deaths();
            let disabled = pd.disabled();
            let v = decide::decide(&Input {
                now_ms: now,
                minute_ms: self.timing.minute_ms,
                stale_demand: leads.stale_demand(),
                project: p,
                launches: &launches,
                deaths: &deaths,
                last_end: last.as_ref(),
                demand: d,
                passes,
                running,
                max_concurrent: leads.max_concurrent(),
                has_session,
                disabled: disabled.as_deref(),
                refusal: refused.as_deref(),
                over_budget: over_budget.as_deref(),
                host_gate: host_gate.as_deref(),
                preflight: blocked.as_deref(),
            });
            // The reserve is said on its first pass and then once per 60
            // passes it holds back, about an hour when no other gate's wait
            // comes between, as the filtered line is (AB-4263): it can bind
            // from the morning to midnight.
            if let Verdict::Reserved(why) = &v {
                let c = self.reserved.entry(k.clone()).or_insert(0);
                if c.is_multiple_of(FILTERED_DEMAND_LOG_EVERY) {
                    did.push(format!("{k}: demand, no launch: {why}"));
                }
                *c = c.saturating_add(1);
                if pd.reserve(now).is_none() {
                    let until = (now.div_euclid(state::DAY_MS) + 1) * state::DAY_MS;
                    let r = state::Reserve {
                        since_ms: now,
                        until_ms: until,
                    };
                    if let Err(e) = pd.set_reserve(Some(&r)) {
                        tracing::warn!("leads {k}: recording the reserve: {e:#}");
                    }
                }
            } else if !d.settings.enabled
                || !decide::reserve_binds(&sorted, launches.today(now), p.max_sessions_per_day())
            {
                // Another gate's wait (the debounce after a restart, the
                // budget, the host gate) leaves the record, its `since` and
                // the log counter as they are while the reserve still binds
                // (AB-4676). With leads off in the project's settings on the
                // server no demand launches, new or not, so they go.
                self.reserved.remove(k);
                let _ = pd.set_reserve(None);
            }
            match v {
                Verdict::Reserved(_) => {}
                Verdict::Launch => {
                    if self
                        .launch(
                            k,
                            p,
                            chosen.as_ref(),
                            last.as_ref(),
                            cfg.host.lead_properties(),
                            expired_note.as_deref(),
                            launched_for(d),
                            now,
                            &mut did,
                        )
                        .await
                    {
                        if host_lock.is_some() {
                            crate::host::record_admission(&self.state_dir);
                        }
                        running += 1;
                    }
                }
                Verdict::Wait(why) => {
                    if passes > 0 {
                        tracing::info!("leads {k}: demand, no launch: {why}");
                    }
                }
            }
        }
        did
    }

    /// The lead login's credentials check, one per round for every lead
    /// (one login per client), when the preflight is on. Keeps the owner
    /// task in step: one task while the login has expired or is missing,
    /// another (once) while it nears its expiry, each closed when a check
    /// passes. A non-claude CLI's check is "not checked", whatever this
    /// finds.
    async fn credentials_preflight(
        &mut self,
        cfg: &Config,
        enabled: &[(String, &LeadProject)],
        now: i64,
        did: &mut Vec<String>,
    ) -> Option<Vec<Login>> {
        let env = self.preflight.clone()?;
        let logins = lead_logins(cfg, &env, now);
        // The task goes in the first project led with claude.
        let Some(project) = enabled
            .iter()
            .find(|(_, p)| preflight::Cli::of(&p.command) == preflight::Cli::Claude)
            .map(|(k, _)| k.clone())
        else {
            // No login is checked, so no notice of one stays: a service
            // that registered keeps running rounds after `[leads]` goes
            // off, and `clear_idle_notices` does not run then (AB-4676).
            // The credentials task and its question are left as they are.
            for kind in ["credentials", "credentials-expiring"] {
                set_notice(&self.state_dir, "", kind, None, now);
            }
            return Some(logins);
        };
        // Each login is named in the text (AB-3041): the subscription,
        // and the check's own detail names its profile.
        let detail_of = |state: preflight::State| -> Vec<String> {
            logins
                .iter()
                .filter(|l| l.check.state == state)
                .map(|l| match &l.sub {
                    Some(n) => format!("subscription {n}'s login: {}", l.check.detail),
                    None => l.check.detail.clone(),
                })
                .collect()
        };
        let expired = detail_of(preflight::State::Fail);
        let expiring = detail_of(preflight::State::Warn);
        let kind = if !expired.is_empty() {
            Some("expired")
        } else if !expiring.is_empty() {
            Some("expiring")
        } else {
            None
        };
        let named = |state: preflight::State| -> String {
            let names: Vec<&str> = logins
                .iter()
                .filter(|l| l.check.state == state)
                .filter_map(|l| l.sub.as_deref())
                .collect();
            match names.as_slice() {
                [] => "the lead login".into(),
                [n] => format!("the lead login of subscription {n}"),
                ns => format!("the lead logins of subscriptions {}", ns.join(", ")),
            }
        };
        let expired_text = expired.join("; ");
        let expiring_text = expiring.join("; ");
        // An expired login stops only the launches routed to it; with every
        // login expired, none launches.
        let all_expired = expired.len() == logins.len();
        set_notice(
            &self.state_dir,
            "",
            "credentials",
            (kind == Some("expired"))
                .then(|| {
                    if all_expired {
                        format!("no lead is launched: {expired_text}")
                    } else {
                        format!("no lead is launched under an expired login: {expired_text}")
                    }
                })
                .as_deref(),
            now,
        );
        set_notice(
            &self.state_dir,
            "",
            "credentials-expiring",
            (!expiring.is_empty()).then_some(expiring_text.as_str()),
            now,
        );
        let c = preflight::Check {
            state: if kind == Some("expired") {
                preflight::State::Fail
            } else {
                preflight::State::Warn
            },
            detail: if kind == Some("expired") {
                expired_text.clone()
            } else {
                expiring_text.clone()
            },
        };
        let held = state::credentials_task(&self.state_dir);
        if let Some(t) = &held
            && Some(t.kind.as_str()) != kind
        {
            // The action asked on the task (AB-3986) no longer applies:
            // withdraw it so it leaves the inbox with the task. One already
            // answered and applied refuses, and the task closes. A call
            // with no answer keeps the task open until a later round's
            // withdrawal is answered, so that the action does not stay
            // open on a done task (AB-4449).
            if let Some(q) = &t.question
                && let Err(e) = self
                    .server
                    .withdraw_question(q, "the login check no longer reports this")
                    .await
            {
                if !crate::tracker::is_refusal(&e) {
                    tracing::warn!("leads: withdrawing {q} failed: {e:#}");
                    return Some(logins);
                }
                tracing::debug!("leads: withdrawing {q} refused: {e:#}");
            }
            match self.server.close_owner_task(&t.task).await {
                Ok(()) => {
                    let _ = state::set_credentials_task(&self.state_dir, None);
                    did.push(format!("closed the credentials task {}", t.task));
                }
                Err(e) => {
                    tracing::warn!(
                        "leads: closing the credentials task {} failed: {e:#}",
                        t.task
                    );
                    return Some(logins);
                }
            }
        }
        let Some(kind) = kind else {
            return Some(logins);
        };
        // A task held with no question (the ask failed, the owner answered
        // `done` while the login still fails, or the state file is from a
        // client before actions) is asked on again, once per round until
        // an ask succeeds (AB-3986 review).
        let held = state::credentials_task(&self.state_dir);
        if held.as_ref().is_some_and(|t| t.question.is_some()) {
            return Some(logins);
        }
        let title = if kind == "expired" {
            let who = named(preflight::State::Fail);
            let verb = if who.starts_with("the lead logins") {
                "need"
            } else {
                "needs"
            };
            format!(
                "automatic leads on {}: {who} {verb} signing in",
                self.display
            )
        } else {
            let who = named(preflight::State::Warn);
            let verb = if who.starts_with("the lead logins") {
                "expire"
            } else {
                "expires"
            };
            format!("automatic leads on {}: {who} {verb} soon", self.display)
        };
        let body = format!(
            "The autobahn-client service on {} (client {}) checked the lead login before a \
             launch: {}\n\n{}The client moves this task to done when a later check finds the \
             login valid.",
            self.display,
            self.client,
            c.detail,
            if kind == "expired" {
                "No automatic lead is launched until then; this is not counted as a death. "
            } else {
                "Automatic leads still launch until the login expires. "
            }
        );
        // The owner's own step is asked as an `ask_owner` action (AB-3986):
        // one line, the default done/wont answers, applied by this client,
        // so the task is a "Waiting on you" to-do in the web inbox instead
        // of a bare label. The options are passed explicitly: a server
        // older than the kind ignores the field and files a decision with
        // the same answers.
        let action_line = if kind == "expired" {
            format!(
                "Sign in {} on {}.",
                named(preflight::State::Fail),
                self.display
            )
        } else {
            format!(
                "Sign in {} on {} before it expires.",
                named(preflight::State::Warn),
                self.display
            )
        };
        let action = OwnerQuestion {
            kind: Some("action".into()),
            question: action_line,
            context: body.clone(),
            options: vec![
                serde_json::json!({"id": "done", "label": "Done"}),
                serde_json::json!({"id": "wont", "label": "Not doing this"}),
            ],
            recommendation: "done".into(),
        };
        let (project, task) = match held {
            Some(t) => (t.project, t.task),
            None => match self.server.owner_task(&project, &title, &body).await {
                Ok(task) => {
                    // Saved before the ask, so a failed ask is retried on
                    // this task next round rather than opening another.
                    let _ = state::set_credentials_task(
                        &self.state_dir,
                        Some(&state::CredentialsTask {
                            kind: kind.into(),
                            project: project.clone(),
                            task: task.clone(),
                            question: None,
                        }),
                    );
                    did.push(format!("{project}: owner task {task}: {title}"));
                    (project, task)
                }
                Err(e) => {
                    tracing::warn!("leads: opening the credentials task failed: {e:#}");
                    return Some(logins);
                }
            },
        };
        match self.server.ask_owner(&task, &action, &self.client).await {
            Ok(id) => {
                let _ = state::set_credentials_task(
                    &self.state_dir,
                    Some(&state::CredentialsTask {
                        kind: kind.into(),
                        project: project.clone(),
                        task: task.clone(),
                        question: Some(id.clone()),
                    }),
                );
                did.push(format!("{project}: asked {id} on {task}"));
            }
            Err(e) => {
                tracing::warn!("leads: asking the credentials action on {task} failed: {e:#}");
                // A task someone closed by hand (a conflict, the only one
                // `ask_owner` has) or one that is gone is dropped, so the
                // next round opens another. Any other failure keeps it: it
                // is asked on again, and closed when the login passes. To
                // drop an open task would leave it open for good (AB-4449).
                if crate::tracker::is_conflict(&e) || crate::tracker::is_not_found(&e) {
                    let _ = state::set_credentials_task(&self.state_dir, None);
                }
            }
        }
        Some(logins)
    }

    /// `register_client` when the tags, the lead projects or the budget
    /// summary changed, or [`REGISTER_EVERY`] passed.
    async fn register(
        &mut self,
        cfg: &Config,
        budget: Option<autobahn_types::budget::BudgetReport>,
        now: i64,
    ) {
        let tags = registry::tags(cfg);
        let projects: Vec<String> = self
            .registered_projects(cfg)
            .into_iter()
            .map(|(k, _)| k)
            .collect();
        let wanted = cfg.leads.enabled
            || self
                .registered
                .as_ref()
                .is_some_and(|(_, p, _)| !p.is_empty());
        let same_budget = |a: Option<&autobahn_types::budget::BudgetReport>| {
            a.map(|r| &r.subscriptions) == budget.as_ref().map(|r| &r.subscriptions)
        };
        let due = match &self.registered {
            None => true,
            Some((t, p, at)) => {
                *t != tags
                    || *p != projects
                    || !same_budget(self.registered_budget.as_ref())
                    || now - at >= REGISTER_EVERY.as_millis() as i64
            }
        };
        if !wanted || !due {
            return;
        }
        let r = Registration {
            client: self.client.clone(),
            display: self.display.clone(),
            version: env!("CARGO_PKG_VERSION").into(),
            tags: tags.clone(),
            facts: registry::facts(),
            lead_projects: projects.clone(),
            budget: budget.clone(),
        };
        match self.server.register(&r).await {
            Ok(()) => {
                self.registered = Some((tags, projects, now));
                self.registered_budget = budget;
            }
            Err(e) => tracing::warn!("leads: register_client failed: {e:#}"),
        }
    }

    async fn apply_answers(&mut self, key: &str, d: &Demand, did: &mut Vec<String>) {
        let pd = self.pd(key);
        let Some(asked) = pd.asked() else {
            return;
        };
        let Some(q) = d.client_questions.iter().find(|q| q.id == asked.question) else {
            // Applied or withdrawn elsewhere.
            let _ = pd.set_asked(None);
            return;
        };
        if q.state != "answered" {
            return;
        }
        let note = match q.answer.as_deref() {
            Some("reset") => {
                let _ = pd.set_deaths(&Deaths::default());
                format!("the client reset the death count; automatic leads for {key} resume")
            }
            Some("disable") => {
                let _ = pd.set_disabled(Some(&format!(
                    "the owner answered disable on {}; `autobahn-client leads reset {key}` \
                     undoes it\n",
                    q.id
                )));
                format!(
                    "the client disabled automatic leads for {key} on {}; `autobahn-client \
                     leads reset {key}` undoes it",
                    self.display
                )
            }
            other => format!(
                "the client took no action on the answer {}{}: run `autobahn-client leads reset \
                 {key}` on {} or change client.toml",
                other.unwrap_or("?"),
                q.answer_note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default(),
                self.display
            ),
        };
        match self.server.apply_answer(&q.id, &note, &self.client).await {
            Ok(()) => {
                let _ = pd.set_asked(None);
                set_notice(&self.state_dir, key, "keeps-dying", None, 0);
                did.push(format!("{key}: applied the answer to {}: {note}", q.id));
            }
            Err(e) => tracing::warn!("leads {key}: apply_answer {} failed: {e:#}", q.id),
        }
    }

    /// The answer to the credentials task's action (AB-3986): the owner
    /// ticked it off (`done`) or declined it (`wont`). Either way the
    /// client keeps checking the login before each launch and closes the
    /// task when a check passes; the apply note says so, and the task's
    /// state file keeps the question so the close withdraws an unanswered
    /// one.
    async fn apply_credentials_answer(&mut self, key: &str, d: &Demand, did: &mut Vec<String>) {
        let Some(t) = state::credentials_task(&self.state_dir) else {
            return;
        };
        if t.project != key {
            return;
        }
        let Some(id) = &t.question else {
            return;
        };
        let Some(q) = d.client_questions.iter().find(|q| &q.id == id) else {
            return;
        };
        if q.state != "answered" {
            return;
        }
        let note = match q.answer.as_deref() {
            Some("done") => format!(
                "the client checks the login before each launch and closes {} when a \
                 check passes",
                t.task
            ),
            Some("wont") => format!(
                "recorded; no automatic lead launches under an expired login, and {} \
                 stays open until a check passes",
                t.task
            ),
            other => format!(
                "the client took no action on the answer {}{}",
                other.unwrap_or("?"),
                q.answer_note
                    .as_deref()
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default(),
            ),
        };
        match self.server.apply_answer(&q.id, &note, &self.client).await {
            Ok(()) => {
                // `done` while the task is still held means the login still
                // failed its last check: forget the question so the next
                // failing check asks again. `wont` keeps it, so the owner
                // is not asked again (AB-3986 review).
                if q.answer.as_deref() == Some("done") {
                    let _ = state::set_credentials_task(
                        &self.state_dir,
                        Some(&state::CredentialsTask {
                            question: None,
                            ..t.clone()
                        }),
                    );
                }
                did.push(format!("{key}: applied the answer to {}: {note}", q.id))
            }
            Err(e) => tracing::warn!("leads {key}: apply_answer {} failed: {e:#}", q.id),
        }
    }

    async fn ask_keeps_dying(&mut self, key: &str, now: i64, did: &mut Vec<String>) {
        let pd = self.pd(key);
        let log = newest_log(&pd.dir)
            .and_then(|p| std::fs::read_to_string(p).ok())
            .map(|t| excerpt(&t, EXCERPT_LINES))
            .unwrap_or_default();
        let transient = looks_transient(&log);
        let context = format!(
            "The last session's screen, its last {EXCERPT_LINES} lines:\n\n```\n{log}\n```"
        );
        let reset = serde_json::json!({"id": "reset", "label": "Reset and retry",
            "detail": "The client clears the death count and launches again when there is demand."});
        let disable = serde_json::json!({"id": "disable",
            "label": format!("Disable automatic leads for {key} on this client"),
            "detail": format!("`autobahn-client leads reset {key}` on the machine undoes it.")});
        // AB-3709: a lead stopped at a dialog the preflight does not know is
        // asked about at once, not after three deaths.
        // The login the dead session ran (AB-3041): its recorded profile,
        // else whatever the service's own environment gives the CLI.
        let login = match &pd.deaths().profile {
            Some(p) => format!("the lead's login (CLAUDE_CONFIG_DIR={})", p.display()),
            None => {
                "the lead's login (the default login, ~/.claude with no CLAUDE_CONFIG_DIR)".into()
            }
        };
        let (title, body, q) = if pd.deaths().at_prompt {
            let title =
                format!("automatic lead for {key} stopped at a prompt the preflight does not know");
            let body = format!(
                "The autobahn-client service on {} (client {}) launched an automatic lead for \
                 {key} that sat at an interactive prompt of its CLI until the launch timeout \
                 killed it. A relaunch would stop at it again, so the client stopped launching. \
                 Answer the prompt once by hand, in {login}, and add its config key to the \
                 launch preflight (docs/design.md, \"First-run prompts\"). The scrollback logs \
                 are in {} on that machine.",
                self.display,
                self.client,
                pd.dir.display()
            );
            let q = OwnerQuestion {
                kind: None,
                question: format!(
                    "The automatic lead for {key} on {} stopped at an interactive prompt the \
                     launch preflight does not know (the screen is below), so the client stopped \
                     launching it. Once the prompt is answered by hand in {login}, reset and \
                     retry, or disable automatic leads for {key} on this client?",
                    self.display
                ),
                context,
                options: vec![reset, disable],
                recommendation: "reset".into(),
            };
            (title, body, q)
        } else {
            let title = format!("automatic lead for {key} keeps dying");
            let body = format!(
                "The autobahn-client service on {} (client {}) stopped launching automatic leads \
                 for {key} after {MAX_DEATHS} sessions in a row ended without a clean suspend. The \
                 scrollback logs are in {} on that machine. A session that did not claim the \
                 lead lease, and whose log ends at no usage-limit banner, most likely started \
                 without the autobahn MCP tools: `autobahn-client leads check {key}` checks the \
                 lead's login for them. The owner question on this task says what the client \
                 does next.",
                self.display,
                self.client,
                pd.dir.display()
            );
            let q = OwnerQuestion {
                kind: None,
                question: format!(
                    "The automatic lead for {key} on {} died {MAX_DEATHS} times in a row, so the \
                     client stopped launching it. Reset and retry, or disable automatic leads for \
                     {key} on this client?",
                    self.display
                ),
                context,
                options: vec![reset, disable],
                recommendation: if transient { "reset" } else { "disable" }.into(),
            };
            (title, body, q)
        };
        let what = if pd.deaths().at_prompt {
            "stopped at a prompt the launch preflight does not know".to_string()
        } else {
            format!("died {MAX_DEATHS} times in a row")
        };
        let asked = async {
            let task = self.server.owner_task(key, &title, &body).await?;
            let id = self.server.ask_owner(&task, &q, &self.client).await?;
            anyhow::Ok((task, id))
        };
        match asked.await {
            Ok((task, question)) => {
                let _ = pd.set_asked(Some(&state::Asked {
                    task: task.clone(),
                    question: question.clone(),
                }));
                set_notice(
                    &self.state_dir,
                    key,
                    "keeps-dying",
                    Some(&format!(
                        "the automatic lead for {key} {what}; no more launches until the owner \
                         answers {question} on {task} or `leads reset {key}`"
                    )),
                    now,
                );
                did.push(format!("{key}: asked the owner {question} on {task}"));
            }
            Err(e) => tracing::warn!("leads {key}: asking the owner failed: {e:#}"),
        }
    }

    fn start_wind_down(&self, key: &str, reason: &str, now: i64, did: &mut Vec<String>) {
        let pd = self.pd(key);
        let Some(mut cur) = pd.current() else {
            return;
        };
        if cur.wind_down.is_some() || cur.ended.is_some() {
            return;
        }
        cur.wind_down = Some(WindDown {
            reason: reason.into(),
            since_ms: now,
            sent_ms: None,
        });
        let _ = pd.set_current(Some(&cur));
        tracing::info!("leads {key}: winding the lead down: {reason}");
        did.push(format!("{key}: wind-down: {reason}"));
    }

    /// Why `key`'s running lead must be wound down under `cfg`, if it must.
    fn wind_down_reason(&self, key: &str, cfg: &Config) -> Option<String> {
        let pd = self.pd(key);
        if !cfg.leads.enabled {
            return Some("[leads] enabled is off".into());
        }
        match cfg.leads.project(key) {
            None => return Some(format!("{key} is not in [leads.projects]")),
            Some(p) if !p.enabled() => {
                return Some(format!("[leads.projects.{key}] enabled is false"));
            }
            _ => {}
        }
        if pd.stop_requested() {
            return Some("autobahn-client leads stop".into());
        }
        pd.disabled()
            .map(|_| "disabled by the owner's answer".into())
    }

    async fn watch(
        &mut self,
        key: &str,
        mut cur: Current,
        cfg: &Config,
        demand: Option<&Demand>,
        did: &mut Vec<String>,
    ) {
        let pd = self.pd(key);
        let now = self.clock.now_ms();
        let name = state::session_name(key);
        let proj = cfg.leads.project(key).cloned().unwrap_or_else(defaults);
        if let Some(e) = &cur.ended {
            // The service may have stopped between saving the end and
            // reading the journal (AB-4114), so read it again.
            if e.killed.is_none()
                && e.oom.is_none()
                && let Some(oom) = self.oom(key, &cur).await
            {
                cur.ended.as_mut().unwrap().oom = Some(oom);
                let _ = pd.set_current(Some(&cur));
            }
            self.finish(key, cur, demand, did).await;
            return;
        }
        match self.mux.pane(&name) {
            Pane::Missing => {
                cur.ended = Some(Ended {
                    at_ms: now,
                    status: None,
                    killed: None,
                    log: None,
                    prompt: false,
                    signal: None,
                    oom: None,
                    limit: false,
                    limit_reset_ms: None,
                });
                let _ = pd.set_current(Some(&cur));
                if let Some(oom) = self.oom(key, &cur).await {
                    cur.ended.as_mut().unwrap().oom = Some(oom);
                    let _ = pd.set_current(Some(&cur));
                }
                self.screens.remove(key);
                self.finish(key, cur, demand, did).await;
                return;
            }
            Pane::Dead { status, signal } => {
                let log = self.save_log(&pd, &cur, &name);
                let _ = self.mux.kill(&name);
                // Save the end before the journal read so a stop during the
                // wait does not lose the exit status (AB-4114).
                cur.ended = Some(Ended {
                    at_ms: now,
                    status,
                    killed: None,
                    log,
                    prompt: false,
                    signal,
                    oom: None,
                    limit: false,
                    limit_reset_ms: None,
                });
                let _ = pd.set_current(Some(&cur));
                if let Some(oom) = self.oom(key, &cur).await {
                    cur.ended.as_mut().unwrap().oom = Some(oom);
                    let _ = pd.set_current(Some(&cur));
                }
                self.screens.remove(key);
                self.finish(key, cur, demand, did).await;
                return;
            }
            Pane::Alive => self.read_unit(key, &mut cur, did),
        }

        let released = demand.is_some_and(|d| released_by(d, &cur));
        // The launch reservation must become the lease.
        if !cur.converted
            && let Some(d) = demand
        {
            let holds = d
                .lead_lease
                .as_ref()
                .is_some_and(|l| l.session == cur.session && !l.reserved);
            if holds || released {
                cur.converted = true;
                let _ = pd.set_current(Some(&cur));
            } else {
                let screen = self.mux.screen(&name).unwrap_or_default();
                let cli = preflight::Cli::of(&cur.argv);
                // AB-4996, AB-6546: check the usage-limit banner and menu on
                // every poll so a spent subscription is killed promptly
                // instead of holding a tmux slot for the full convert
                // timeout.
                if let Some(banner) = preflight::usage_limit_banner(&cli, &screen) {
                    let reset_ms = preflight::usage_limit_reset_ms(&banner, now);
                    let why = format!(
                        "{} usage limit was hit: the session's pane shows {banner:?}, and it \
                         could not claim the lead lease",
                        limit_owner(cur.subscription.as_deref())
                    );
                    self.kill_and_end_at(key, cur, &why, KilledAt::Limit(reset_ms), demand, did)
                        .await;
                    return;
                }
                if now - cur.started_ms >= self.timing.convert_ms {
                    let mins = self.timing.convert_ms / self.timing.minute_ms.max(1);
                    // A dialog the preflight did not settle (AB-3709) would
                    // stop every relaunch the same way, so it is not retried.
                    let prompt = preflight::stopped_at_prompt(&cli, &screen);
                    let why = if prompt {
                        format!(
                            "the session stopped at an interactive prompt the launch preflight \
                             does not know and did not claim the lead lease within {mins} minutes \
                             of its launch"
                        )
                    } else {
                        // AB-4113: the usual cause is a lead started without
                        // its MCP tools, which the preflight now checks.
                        format!(
                            "the session did not claim the lead lease within {mins} minutes of \
                             its launch; a likely cause is a lead started without the autobahn \
                             MCP tools (`autobahn-client leads check` checks its login for them)"
                        )
                    };
                    let at = if prompt {
                        KilledAt::Prompt
                    } else {
                        KilledAt::Other
                    };
                    self.kill_and_end_at(key, cur, &why, at, demand, did).await;
                    return;
                }
            }
        }

        let screen = self.mux.screen(&name).unwrap_or_default();
        let h = hash(&screen);
        let seen = self.screens.entry(key.to_string()).or_insert(Seen {
            hash: h,
            since_ms: now,
        });
        if seen.hash != h {
            *seen = Seen {
                hash: h,
                since_ms: now,
            };
        }
        let idle_ms = now - seen.since_ms;
        let idle = idle_ms >= self.timing.idle_check_ms && tmux::at_prompt(&screen);
        let grace = self.mins(proj.suspend_grace());

        // A lead that wrote its suspend doc after its lease expired: its
        // `release_lead` was refused as not held, so `released` never turns
        // true, and it would otherwise hold the slot until the idle
        // wind-down and the grace after it (AB-4334). Once it sits at its
        // prompt with a `handoffs/lead-*` doc written at or after the
        // expiry, the client exits it as it exits a released one. A doc
        // alone says nothing of a session that holds its lease (a lead
        // waiting on a background subagent sits at its prompt too), of one
        // taken over (the other session writes lead docs too), or from
        // before the expiry (a lead that wrote the day's doc early and
        // worked on).
        if !released
            && idle
            && cur.converted
            && cur.exit_sent_ms.is_none()
            && let Some(lapsed) = demand.and_then(|d| lease_expired_at(d, &cur))
        {
            match self.handoff_written(key, &cur).await {
                Ok(Some(h)) if h.written_ms < floor_s(lapsed) => {}
                Ok(Some(_)) => {
                    if self.mux.type_line(&name, EXIT_COMMAND).is_ok() {
                        cur.exit_sent_ms = Some(now);
                        cur.lost_lease_exit_ms = Some(now);
                        let _ = pd.set_current(Some(&cur));
                        did.push(format!(
                            "{key}: typed {EXIT_COMMAND} after the lead wrote its suspend \
                             handoff with its lease already expired"
                        ));
                    }
                    return;
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!("leads {key}: checking the suspend handoff: {e:#}");
                }
            }
        }

        // A lead exited after its lease expired that claims it again did
        // not end: the `/exit` did not take, and it is watched as a lead
        // again rather than killed at the grace.
        if cur.lost_lease_exit_ms.is_some()
            && demand.is_some_and(|d| {
                d.lead_lease
                    .as_ref()
                    .is_some_and(|l| l.session == cur.session && !l.reserved)
            })
        {
            cur.lost_lease_exit_ms = None;
            cur.exit_sent_ms = None;
            let _ = pd.set_current(Some(&cur));
            did.push(format!(
                "{key}: the lead claimed its lease again after {EXIT_COMMAND}; watching it \
                 as a lead"
            ));
        }

        // A lead that suspended (released its lease) and sits at its prompt:
        // the client exits it, since the agent cannot. One that releases and
        // never goes idle is killed after twice the grace, like a wind-down,
        // so it cannot hold the project forever. One exited after its
        // lease expired is followed the same way.
        if released || cur.lost_lease_exit_ms.is_some() {
            let rel_at = demand.and_then(|d| released_at(d, &cur)).unwrap_or(now);
            // After a suspend nudge, the deadlines count from the nudge: a
            // lead nudged late and now writing its doc is not killed a
            // minute later.
            let rel_at = cur.suspend_nudge_ms.map_or(rel_at, |n| rel_at.max(n));
            // A release that named no suspend handoff doc is not exited
            // (AB-3818): the state only the doc carries (jobs in flight,
            // held task leases, review guidance) would die with the CLI.
            // Unless a `handoffs/lead-*` doc version was written during
            // the session anyway, the client types the suspend
            // instruction instead of `/exit`, and kills the session a
            // grace after the nudge if the doc never appears.
            if cur.exit_sent_ms.is_none()
                && demand.is_some_and(|d| !handed_off(d, &cur))
                && (idle || cur.suspend_nudge_ms.is_some())
            {
                match self.handoff_written(key, &cur).await {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        match cur.suspend_nudge_ms {
                            None => {
                                if self.mux.type_line(&name, SUSPEND_INSTRUCTION).is_ok() {
                                    cur.suspend_nudge_ms = Some(now);
                                    let _ = pd.set_current(Some(&cur));
                                    self.screens.remove(key);
                                    did.push(format!(
                                        "{key}: released its lease with no suspend handoff \
                                         written; typed the suspend instruction instead of \
                                         {EXIT_COMMAND}"
                                    ));
                                }
                            }
                            Some(at) if now - at >= grace => {
                                self.kill_and_end(
                                    key,
                                    cur,
                                    "released its lease with no suspend handoff (no \
                                     handoffs/lead-* doc written this session) and did not \
                                     suspend within the grace",
                                    demand,
                                    did,
                                )
                                .await;
                            }
                            Some(_) => {}
                        }
                        return;
                    }
                    Err(e) => {
                        tracing::warn!("leads {key}: checking the suspend handoff: {e:#}");
                        // A lasting failure must not let a released
                        // session hold the project forever.
                        if now - rel_at >= 2 * grace {
                            self.kill_and_end(
                                key,
                                cur,
                                &format!(
                                    "released its lease, and the check for a suspend handoff \
                                     (list_docs) failed for twice the grace: {e:#}"
                                ),
                                demand,
                                did,
                            )
                            .await;
                        }
                        return;
                    }
                }
            }
            match cur.exit_sent_ms {
                None if idle => {
                    if self.mux.type_line(&name, EXIT_COMMAND).is_ok() {
                        cur.exit_sent_ms = Some(now);
                        let _ = pd.set_current(Some(&cur));
                        did.push(format!(
                            "{key}: typed {EXIT_COMMAND} after the lead released its lease"
                        ));
                    }
                }
                None if now - rel_at >= 2 * grace => {
                    self.kill_and_end(
                        key,
                        cur,
                        "never idle at its prompt after releasing its lease",
                        demand,
                        did,
                    )
                    .await;
                    return;
                }
                Some(at) if now - at >= grace => {
                    self.kill_and_end(key, cur, "still running after /exit", demand, did)
                        .await;
                    return;
                }
                _ => {}
            }
            return;
        }

        if cur.wind_down.is_none() {
            if let Some(reason) = self.wind_down_reason(key, cfg) {
                self.start_wind_down(key, &reason, now, did);
                cur = pd.current().unwrap_or(cur);
            } else if idle && idle_ms >= self.mins(proj.idle()) {
                let m = proj.idle().as_secs() / 60;
                self.start_wind_down(
                    key,
                    &format!("idle at its prompt for {m} minutes"),
                    now,
                    did,
                );
                cur = pd.current().unwrap_or(cur);
            }
        }
        if let Some(w) = cur.wind_down.clone() {
            match w.sent_ms {
                None if idle => {
                    if self.mux.type_line(&name, SUSPEND_INSTRUCTION).is_ok() {
                        cur.wind_down = Some(WindDown {
                            sent_ms: Some(now),
                            ..w
                        });
                        let _ = pd.set_current(Some(&cur));
                        self.screens.remove(key);
                        did.push(format!("{key}: typed the suspend instruction"));
                    }
                }
                None if now - w.since_ms >= 2 * grace => {
                    self.kill_and_end(
                        key,
                        cur,
                        &format!(
                            "never idle at its prompt during the wind-down ({})",
                            w.reason
                        ),
                        demand,
                        did,
                    )
                    .await;
                }
                Some(at) if now - at >= grace => {
                    self.kill_and_end(
                        key,
                        cur,
                        &format!(
                            "still running suspend_grace_minutes after the suspend instruction ({})",
                            w.reason
                        ),
                        demand,
                        did,
                    )
                    .await;
                }
                _ => {}
            }
        }
    }

    /// While a live session is not known to run in its own scope, the
    /// pane's unit, read once a round and stored (AB-3891). The launch
    /// does not wait for the wrapper, which can take 20 s under load. A
    /// pane first seen settled in another unit gets the fallback line.
    fn read_unit(&mut self, key: &str, cur: &mut Current, did: &mut Vec<String>) {
        let own = tmux::scope_unit(key, &cur.session);
        if cur.unit.as_deref() == Some(own.as_str()) {
            return;
        }
        let tmux::PaneUnit::Settled(unit) = self.mux.pane_unit(&state::session_name(key)) else {
            return;
        };
        if unit.as_deref() != Some(own.as_str()) && self.fell_back.insert(cur.session.clone()) {
            did.push(format!(
                "{key}: {}",
                tmux::fallback_line(&cur.session, unit.as_deref())
            ));
        }
        if unit != cur.unit {
            cur.unit = unit;
            let _ = self.pd(key).set_current(Some(cur));
        }
    }

    /// What systemd logged of an OOM kill since the session's start in its
    /// own scope, whose name is always known, and in the unit last read
    /// for it, if that is another.
    async fn oom(&self, key: &str, cur: &Current) -> Option<tmux::Oom> {
        let mut units = vec![tmux::scope_unit(key, &cur.session)];
        units.extend(cur.unit.clone().filter(|u| *u != units[0]));
        self.mux.oom(&units, cur.started_ms).await
    }

    fn save_log(&self, pd: &ProjectDir, cur: &Current, name: &str) -> Option<PathBuf> {
        let text = self.mux.scrollback(name).ok()?;
        let path = pd.log_path(cur.started_ms, &cur.session);
        let start = text.len().saturating_sub(LOG_LIMIT);
        let start = (start..text.len())
            .find(|i| text.is_char_boundary(*i))
            .unwrap_or(text.len());
        match state::write_text(&path, &text[start..]) {
            Ok(()) => Some(path),
            Err(e) => {
                tracing::warn!("leads {}: saving the scrollback: {e:#}", pd.key);
                None
            }
        }
    }

    async fn kill_and_end(
        &mut self,
        key: &str,
        cur: Current,
        why: &str,
        demand: Option<&Demand>,
        did: &mut Vec<String>,
    ) {
        self.kill_and_end_at(key, cur, why, KilledAt::Other, demand, did)
            .await;
    }

    /// Kill a session and classify its end; `at`: what its pane showed.
    async fn kill_and_end_at(
        &mut self,
        key: &str,
        mut cur: Current,
        why: &str,
        at: KilledAt,
        demand: Option<&Demand>,
        did: &mut Vec<String>,
    ) {
        let pd = self.pd(key);
        let name = state::session_name(key);
        let log = self.save_log(&pd, &cur, &name);
        let _ = self.mux.kill(&name);
        self.screens.remove(key);
        did.push(format!("{key}: killed the session: {why}"));
        let (limit, limit_reset_ms) = match at {
            KilledAt::Limit(reset_ms) => (true, reset_ms),
            KilledAt::Prompt | KilledAt::Other => (false, None),
        };
        cur.ended = Some(Ended {
            at_ms: self.clock.now_ms(),
            status: None,
            killed: Some(why.into()),
            log,
            prompt: at == KilledAt::Prompt,
            signal: None,
            oom: None,
            limit,
            limit_reset_ms,
        });
        let _ = pd.set_current(Some(&cur));
        self.finish(key, cur, demand, did).await;
    }

    /// The newest lead handoff doc (`handoffs/lead-*`) whose current
    /// version was written during the session, at or after its start: the
    /// suspend doc the session's release should have named (AB-3818).
    /// Read from `list_docs`, so it works against a server whose
    /// `release_lead` stores only what the lead passed.
    async fn handoff_written(
        &self,
        key: &str,
        cur: &Current,
    ) -> anyhow::Result<Option<server::HandoffDoc>> {
        let after = floor_s(cur.started_ms);
        Ok(self
            .server
            .lead_handoffs(key)
            .await?
            .into_iter()
            .filter(|h| h.written_ms >= after)
            .max_by_key(|h| h.written_ms))
    }

    /// Classify an ended session (design section 4) and apply the respawn
    /// rules. Without the server's answer the record stays for the next
    /// round.
    async fn finish(
        &mut self,
        key: &str,
        cur: Current,
        demand: Option<&Demand>,
        did: &mut Vec<String>,
    ) {
        let pd = self.pd(key);
        let Some(d) = demand else {
            return;
        };
        let ended = cur.ended.clone().unwrap_or(Ended {
            at_ms: self.clock.now_ms(),
            status: None,
            killed: None,
            log: None,
            prompt: false,
            signal: None,
            oom: None,
            limit: false,
            limit_reset_ms: None,
        });
        let exit_ok = ended.status.unwrap_or(0) == 0;
        let mut handed_off = handed_off(d, &cur);
        // When the doc was written, if it was found by `list_docs` rather
        // than named by the release.
        let mut doc_ms = None;
        let released = released_by(d, &cur);
        // A suspend whose release the server refused because the lease had
        // expired (AB-4334): exited on its doc, or ended before a poll saw
        // it idle. Only a doc written at or after the expiry counts.
        let lapsed = if released || cur.lost_lease_exit_ms.is_some() {
            None
        } else {
            lease_expired_at(d, &cur).filter(|_| cur.converted)
        };
        let suspended = released || cur.lost_lease_exit_ms.is_some() || lapsed.is_some();
        if exit_ok && !handed_off && suspended {
            // The release named no doc, but a lead nudged after releasing
            // (AB-3818), or one that forgot only the `handoff_path`
            // argument, did write it: the doc is the ground truth.
            match self.handoff_written(key, &cur).await {
                Ok(found) => {
                    let found = found.filter(|h| lapsed.is_none_or(|l| h.written_ms >= floor_s(l)));
                    doc_ms = found.as_ref().map(|h| h.written_ms);
                    handed_off = found.is_some();
                }
                Err(e) => {
                    tracing::warn!("leads {key}: checking the suspend handoff: {e:#}");
                    return;
                }
            }
        }
        let clean = if exit_ok && handed_off && suspended {
            match self.server.usage_recorded(key, &cur.session).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::warn!("leads {key}: lead_usage_mark failed: {e:#}");
                    return;
                }
            }
        } else {
            false
        };
        let who = limit_owner(cur.subscription.as_deref());
        if clean {
            let _ = pd.set_deaths(&Deaths::default());
            limit_notice(&self.state_dir, key, &who, &Deaths::default(), ended.at_ms);
            // The end is the release's own time, or the second after a
            // handoff doc written later (a lead that suspended when
            // nudged): min_gap_minutes counts from the session's last act.
            // Demand is filtered against `started_ms`, not this (AB-3981),
            // except a `ready_dispatch` for a task the session was launched
            // for (`launched_for`, AB-4867), which is filtered against this: the
            // server dates it from the newest handoff doc, which each lead
            // rewrites. A record without `started_ms` (written before
            // AB-3981) falls back to this for every reason. Either filter
            // ends `[leads] stale_demand_minutes` after this (AB-4263).
            // A session exited after its lease was lost has no release of
            // its own; its doc, read above, is its last act.
            let mut at = if released {
                d.last_release.as_ref().map_or(ended.at_ms, |r| r.at)
            } else {
                doc_ms.map_or(ended.at_ms, |w| floor_s(w) + 1000)
            };
            if let Some(w) = doc_ms {
                at = at.max(floor_s(w) + 1000);
            }
            let _ = pd.set_last_end(&LastEnd {
                at_ms: at,
                clean: true,
                session: cur.session.clone(),
                reason: None,
                started_ms: Some(cur.started_ms),
                launched_for: cur.launched_for.clone(),
            });
            did.push(format!("{key}: session {} ended clean", cur.session));
        } else {
            // The usage the dead session did not record (in the profile it
            // ran under, AB-3041), and its lease.
            // A session with no recorded profile ran in the default one
            // (AB-4113: its launch unset CLAUDE_CONFIG_DIR), whatever the
            // service's own environment says.
            let profile = cur.profile.clone().or_else(|| {
                self.preflight
                    .as_ref()
                    .and_then(|e| e.home.as_ref())
                    .map(|h| h.join(".claude"))
            });
            if let Err(e) = self
                .server
                .record_usage(key, &cur.session, profile.as_deref())
                .await
            {
                tracing::info!("leads {key}: recording the dead session's usage: {e:#}");
            }
            if d.lead_lease
                .as_ref()
                .is_some_and(|l| l.session == cur.session)
                && let Err(e) = self.server.release(key, &cur.session).await
            {
                tracing::warn!("leads {key}: releasing the dead session's lease: {e:#}");
            }
            let mut deaths = pd.deaths();
            let mut why = death_reason(&ended, handed_off);
            if ended.limit {
                // AB-4996: a session stopped at its subscription's usage
                // limit is not counted toward the keeps-dying halt, but it
                // backs off on a count of its own, so a subscription the
                // budget cannot read is not relaunched into the same wall
                // at once. The banner can be false (text the lead printed),
                // so past the uncounted ones, which outlast a 5-hour
                // window, it is counted if the account reads as unspent.
                deaths.limit_count = deaths.limit_count.saturating_add(1);
                let wait = backoff(deaths.limit_count);
                let backoff_next = ended.at_ms + scaled(wait, self.timing.minute_ms);
                let unspent = if deaths.limit_count > LIMIT_DEATHS_UNCOUNTED
                    || ended.limit_reset_ms.is_some()
                {
                    self.unspent(&cur, ended.at_ms).await
                } else {
                    None
                };
                // AB-6546: when a dated reset was parsed and the account is
                // not known to be unspent, sleep until the reset instead of
                // retrying every 4 hours.
                let next = ended
                    .limit_reset_ms
                    .filter(|&r| {
                        unspent.is_none()
                            && r > ended.at_ms
                            && r - ended.at_ms <= preflight::MAX_LIMIT_RESET_MS
                    })
                    .map_or(backoff_next, |r| backoff_next.max(r));
                deaths.next_ms = Some(deaths.next_ms.map_or(next, |n| n.max(next)));
                if deaths.limit_count > LIMIT_DEATHS_UNCOUNTED
                    && let Some(used) = unspent
                {
                    deaths.count += 1;
                    deaths.at_prompt = false;
                    deaths.profile = cur.profile.clone();
                    why = format!(
                        "{why}; counted, since {} sessions in a row did so, for longer than a \
                         5-hour window, and the account reads {used:.1}% of its weekly limit",
                        deaths.limit_count
                    );
                }
            } else {
                deaths.limit_count = 0;
                deaths.count += 1;
                // A prompt the preflight does not know goes to the owner
                // now: a relaunch would stop at it again.
                deaths.at_prompt = ended.prompt;
                deaths.profile = cur.profile.clone();
                if ended.prompt {
                    deaths.count = deaths.count.max(MAX_DEATHS);
                }
                deaths.next_ms =
                    Some(ended.at_ms + scaled(backoff(deaths.count), self.timing.minute_ms));
            }
            let counted = deaths.count > pd.deaths().count;
            let _ = pd.set_deaths(&deaths);
            limit_notice(&self.state_dir, key, &who, &deaths, ended.at_ms);
            let _ = pd.set_last_end(&LastEnd {
                at_ms: ended.at_ms,
                clean: false,
                session: cur.session.clone(),
                reason: Some(why.clone()),
                started_ms: Some(cur.started_ms),
                launched_for: cur.launched_for.clone(),
            });
            if !counted {
                did.push(format!(
                    "{key}: session {} died ({why}); not counted toward the keeps-dying halt, \
                     {} death(s) in a row",
                    cur.session, deaths.count
                ));
            } else {
                did.push(format!(
                    "{key}: session {} died ({why}); death {} in a row",
                    cur.session, deaths.count
                ));
            }
        }
        let _ = pd.set_current(None);
        let _ = pd.set_stop(false);
        self.debounce.insert(key.to_string(), 0);
    }

    /// The used percentage of the weekly limit of the account `cur` ran
    /// under, when it reads as plainly not spent
    /// ([`LIMIT_READS_UNSPENT`]). `None` when it reads as spent or nearly,
    /// cannot be read, or the session ran under no subscription.
    async fn unspent(&self, cur: &Current, now: i64) -> Option<f64> {
        let name = cur.subscription.as_deref()?;
        let sub = self.subscriptions.get(name)?;
        match self.budget.used_percent(name, sub, now).await {
            Ok(used) => (used < LIMIT_READS_UNSPENT).then_some(used),
            Err(e) => {
                tracing::info!("leads {}: reading subscription {name}: {e:#}", cur.session);
                None
            }
        }
    }

    /// The host gate for one launch (AB-4231): `locks/host.lock`, to hold
    /// through the launch, and why the gate holds, from a fresh reading with
    /// `leads` lead sessions running. Without `[host]` gates, neither.
    fn host_admission(&self, cfg: &Config, leads: u32) -> (Option<std::fs::File>, Option<String>) {
        if !cfg.host.gates() {
            return (None, None);
        }
        let lock = match crate::host::try_lock(&self.state_dir) {
            Ok(Some(l)) => l,
            Ok(None) => {
                return (
                    None,
                    Some("another admission (a queued job or a launch) is at the gate".into()),
                );
            }
            Err(e) => return (None, Some(format!("taking locks/host.lock: {e}"))),
        };
        let r = crate::host::Reading {
            available_mib: crate::host::available_mib(&self.meminfo),
            agents: self.host_agents(cfg, leads),
            since_admission_ms: crate::host::since_admission_ms(&self.state_dir),
        };
        let why = crate::host::blocked(&cfg.host, &r).map(|h| h.why);
        (Some(lock), why)
    }

    /// The agents the cap counts with `leads` lead sessions running: those
    /// and the running jobs. Without `max_agent_jobs`, 0, read from nothing.
    fn host_agents(&self, cfg: &Config, leads: u32) -> u32 {
        if cfg.host.max_agent_jobs.is_none() {
            return 0;
        }
        leads + crate::host::running_jobs(&self.state_dir, None)
    }

    #[allow(clippy::too_many_arguments)]
    async fn launch(
        &mut self,
        key: &str,
        p: &LeadProject,
        chosen: Option<&Chosen>,
        last: Option<&LastEnd>,
        props: Vec<String>,
        expired: Option<&str>,
        launched_for: Vec<String>,
        now: i64,
        did: &mut Vec<String>,
    ) -> bool {
        let pd = self.pd(key);
        let session = registry::new_uuid();
        let died_at = last.filter(|e| !e.clean).map(|e| e.at_ms);
        let argv = launch_argv(&p.command, &session, prompt(key, &session, died_at));
        if let Err(e) = self.server.reserve(key, &session, &self.client).await {
            tracing::warn!("leads {key}: the launch reservation was refused: {e:#}");
            return false;
        }
        // The login the launch runs: the chosen subscription's profile
        // (AB-3041), else the one the preflight checked, whatever the tmux
        // server's own environment says.
        let (profile, unset) = launch_profile(
            chosen,
            self.preflight.as_ref(),
            &preflight::Cli::of(&p.command),
        );
        let cur = Current {
            session: session.clone(),
            started_ms: now,
            argv: argv.clone(),
            client: self.client.clone(),
            subscription: chosen.map(|c| c.name.clone()),
            subscription_reason: chosen.map(|c| c.reason.clone()),
            profile: profile
                .as_ref()
                .filter(|(var, _)| var == crate::config::CLAUDE_PROFILE_ENV)
                .map(|(_, dir)| PathBuf::from(dir)),
            converted: false,
            launched_for: Some(launched_for),
            wind_down: None,
            exit_sent_ms: None,
            suspend_nudge_ms: None,
            lost_lease_exit_ms: None,
            unit: None,
            ended: None,
        };
        if let Err(e) = pd.set_current(Some(&cur)) {
            tracing::warn!("leads {key}: {e:#}");
            let _ = self.server.release(key, &session).await;
            return false;
        }
        let mut launches = pd.launches();
        launches.push(now);
        let _ = pd.set_launches(&launches);
        let l = tmux::Launch {
            session: state::session_name(key),
            dir: p.repo.clone(),
            env: vec![
                ("AUTOBAHN_LEAD_UNATTENDED".into(), "1".into()),
                ("AUTOBAHN_LEAD_SESSION".into(), session.clone()),
                ("AUTOBAHN_LEAD_CLIENT".into(), self.client.clone()),
                // Empty when launched under no subscription.
                (
                    crate::dispatch::scope::LEAD_SUBSCRIPTION_ENV.into(),
                    chosen.map(|c| c.name.clone()).unwrap_or_default(),
                ),
            ]
            .into_iter()
            // No update prompt at launch (AB-3647).
            .chain(preflight::launch_env(&preflight::Cli::of(&p.command)))
            .chain(profile)
            .collect(),
            unset,
            argv,
            unit: tmux::scope_unit(key, &session),
            // The lead scope's memory bounds ([host], AB-4231).
            props,
        };
        self.debounce.insert(key.to_string(), 0);
        match self.mux.launch(&l) {
            Ok(()) => {
                set_notice(&self.state_dir, key, "launch", None, now);
                let expired = expired.unwrap_or_default();
                did.push(match chosen {
                    Some(c) => format!(
                        "{key}: launched session {session} under subscription {} ({}){expired}",
                        c.name, c.reason
                    ),
                    None => format!("{key}: launched session {session}{expired}"),
                });
                true
            }
            Err(e) => {
                let _ = pd.set_current(None);
                let _ = self.server.release(key, &session).await;
                set_notice(
                    &self.state_dir,
                    key,
                    "launch",
                    Some(&format!("launching the lead failed: {e:#}")),
                    now,
                );
                false
            }
        }
    }
}

/// What the pane of a session the client kills showed, for its [`Ended`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KilledAt {
    /// An interactive prompt the launch preflight does not know (AB-3709).
    Prompt,
    /// The subscription's usage-limit banner or menu (AB-4996, AB-6546),
    /// with its parsed dated reset timestamp if present.
    Limit(Option<i64>),
    /// Neither.
    Other,
}

/// Why a session that is not clean died, for the death's log line and
/// `leads list` (AB-3891). An OOM kill is named only where it ended the
/// lead: the kernel's victim was the lead itself (SIGKILL, in its own scope
/// with `OOMPolicy=continue`), or systemd stopped the whole scope for it
/// (`OOMPolicy=stop`, tmux's own scope), which a pane reads as SIGTERM. An
/// OOM kill of a child the lead survived is mentioned after the real
/// reason.
fn death_reason(ended: &Ended, handed_off: bool) -> String {
    if let Some(k) = &ended.killed {
        return k.clone();
    }
    let how = match (ended.status, ended.signal) {
        (Some(s), _) => Some(format!("exit status {s}")),
        (None, Some(n)) => Some(format!("signal {n}")),
        (None, None) => None,
    };
    let lead_killed = ended.signal == Some(9) || ended.status == Some(137);
    match ended.oom {
        Some(tmux::Oom::Stopped) => {
            return match how {
                Some(h) => format!("systemd stopped its scope after an OOM kill in it, {h}"),
                None => "systemd stopped its scope after an OOM kill in it".into(),
            };
        }
        Some(tmux::Oom::Killed) if lead_killed => {
            return format!("killed by the OOM killer, {}", how.unwrap_or_default());
        }
        _ => {}
    }
    let why = match (ended.status, ended.signal) {
        (Some(s), _) if s != 0 => format!("exit status {s}"),
        (_, Some(n)) if !handed_off => {
            format!("signal {n}, with no lead handoff released by this session")
        }
        (_, Some(n)) => format!("signal {n}, and its usage was not recorded"),
        _ if !handed_off => "no lead handoff released by this session".into(),
        _ => "its usage was not recorded".into(),
    };
    match ended.oom {
        Some(_) => format!("{why} (an earlier OOM kill in its scope)"),
        None => why,
    }
}

/// `ms` rounded down to the second: the server's timestamps are whole
/// seconds.
fn floor_s(ms: i64) -> i64 {
    ms.div_euclid(1000) * 1000
}

/// Whether the session gave its lease up with `release_lead` after it
/// started.
fn released_by(d: &Demand, cur: &Current) -> bool {
    released_at(d, cur).is_some()
}

/// The server time the session's lead lease expired, when the last end of
/// the lease is that expiry and nobody holds the lease now (AB-4334). A
/// lease taken over is held by another session. One past its expiry that
/// the sweep has not cleared yet (`expired_lease`) is not held, but
/// `last_end` still names the end before it, perhaps an older expiry of
/// this session, so nothing is concluded until the sweep has run.
fn lease_expired_at(d: &Demand, cur: &Current) -> Option<i64> {
    if d.lead_lease.is_some() || d.expired_lease.is_some() {
        return None;
    }
    d.last_end
        .as_ref()
        .filter(|e| e.kind == "expired" && e.session == cur.session)
        .map(|e| e.at)
}

/// Whether the session's release named its suspend handoff doc
/// (`release_lead`'s `handoff_path`). A release without it skipped
/// `lead-suspend` — or skipped only the path: the doc is the ground
/// truth, so [`Loop::handoff_written`] is asked before anything is
/// concluded (AB-3818).
fn handed_off(d: &Demand, cur: &Current) -> bool {
    d.last_release.as_ref().is_some_and(|r| {
        r.session == cur.session && r.at >= floor_s(cur.started_ms) && r.handoff_path.is_some()
    })
}

/// The server time of the session's `release_lead`, when it released its
/// lease after it started.
fn released_at(d: &Demand, cur: &Current) -> Option<i64> {
    let after = floor_s(cur.started_ms);
    if let Some(e) = d.last_end.as_ref() {
        (e.kind == "released" && e.session == cur.session && e.at >= after).then_some(e.at)
    } else {
        d.last_release
            .as_ref()
            .and_then(|r| (r.session == cur.session && r.at >= after).then_some(r.at))
    }
}

/// The service's leads loop: a round now, then one every `every`, each
/// with the client.toml `d` has now. Never returns.
pub async fn run_every(
    d: Arc<crate::dispatch::Dispatcher>,
    token: String,
    state_dir: PathBuf,
    every: Duration,
    timing: Timing,
) {
    let client = loop {
        match registry::client_id(&state_dir) {
            Ok(c) => break c,
            Err(e) => {
                tracing::error!("leads: {e:#}");
                tokio::time::sleep(every).await;
            }
        }
    };
    let display = d.machine().unwrap_or_else(|| "unknown".into());
    let profile = d.profile().map(PathBuf::from);
    let policy = d.running_resume_policy();
    let mut server_url = d.server();
    let make = |url: &str| {
        server::TrackerServer::new(
            crate::tracker::Tracker::with_policy(url, &token, policy),
            profile.clone(),
            state_dir.clone(),
        )
    };
    let cfg = d.current_config();
    let mux = tmux::Tmux::new(
        cfg.leads.tmux.clone().unwrap_or_else(|| "tmux".into()),
        state::socket(&state_dir),
    );
    let mut lp = Loop::new(
        make(&server_url),
        mux,
        SystemClock,
        state_dir.clone(),
        client,
        display,
        timing,
    );
    // The dispatcher's budget, so the loop and dispatch share readings.
    lp.budget = d.budget();
    lp.preflight = Some(preflight::LeadEnv::from_process());
    loop {
        let cfg = d.current_config();
        let url = d.server_of(&cfg);
        if url != server_url {
            server_url = url;
            lp.server = make(&server_url);
        }
        let bin = cfg.leads.tmux.clone().unwrap_or_else(|| "tmux".into());
        if bin != lp.mux.bin {
            lp.mux.bin = bin;
            lp.tmux_ok = None;
        }
        // A config with no [leads] and nothing on record runs no round; it
        // only clears the notices a round left.
        if cfg.leads.enabled
            || lp.registered.is_some()
            || state::project_keys(&state_dir)
                .iter()
                .any(|k| ProjectDir::new(&state_dir, k).current().is_some())
        {
            for line in lp.round(&cfg).await {
                tracing::info!("leads {line}");
            }
        } else {
            clear_idle_notices(&state_dir, SystemClock.now_ms());
        }
        tokio::time::sleep(every).await;
    }
}

#[cfg(test)]
mod tests;
