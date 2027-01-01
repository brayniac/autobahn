//! `autobahn-client leads [list | stop KEY | reset KEY | check [KEY]]`.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use super::server::{DemandAsk, LeadServer};
use super::state::{self, ProjectDir};
use super::tmux::{self, Mux, Tmux};
use super::{current_notices, registry, rfc3339};
use crate::config::Config;

/// The lead sessions the client service launches in tmux (`[leads]` in
/// client.toml). `list`, `stop` and `reset` read and write only this
/// machine's state directory; `check` also asks the server when it has a
/// token.
#[derive(Parser, Debug)]
#[command(name = "autobahn-client leads")]
pub struct Args {
    /// Client config. Default: $AUTOBAHN_CONFIG, else
    /// ~/.config/autobahn/client.toml.
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,
    /// The state directory. Default: $AUTOBAHN_STATE_DIR, else
    /// ~/.local/state/autobahn.
    #[arg(long, global = true, env = "AUTOBAHN_STATE_DIR")]
    pub state_dir: Option<PathBuf>,
    /// autobahn-server base URL, for `check`. Default: the config file's
    /// `server`, else http://127.0.0.1:7400.
    #[arg(long, global = true, env = "AUTOBAHN_URL")]
    pub server: Option<String>,
    /// Bearer token, for `check`.
    #[arg(long, global = true, env = "AUTOBAHN_TOKEN", hide_env_values = true)]
    pub token: Option<String>,
    #[command(subcommand)]
    pub command: Option<Cmd>,
}

#[derive(Subcommand, Debug)]
pub enum Cmd {
    /// The socket, each project's session and state, and the attach command
    /// (the default).
    List,
    /// Wind KEY's running lead down: the service types the suspend
    /// instruction when the lead is idle at its prompt, and kills it after
    /// suspend_grace_minutes.
    Stop { key: String },
    /// Clear KEY's death count, its keeps-dying question and an owner's
    /// "disable" answer, so the service launches it again. Today's launches
    /// still count toward max_sessions_per_day.
    Reset { key: String },
    /// Say whether the service can launch leads, and why not: tmux, the
    /// socket path, unsandboxed workers, and with a token the server's
    /// demand and capability for each project (or KEY).
    Check { key: Option<String> },
}

pub fn main(args: &[String]) -> i32 {
    let argv = std::iter::once("leads".to_string()).chain(args.iter().cloned());
    let a = match Args::try_parse_from(argv) {
        Ok(a) => a,
        Err(e) => {
            let _ = e.print();
            return if e.use_stderr() { 2 } else { 0 };
        }
    };
    match run(a) {
        Ok((text, code)) => {
            print!("{text}");
            code
        }
        Err(e) => {
            eprintln!("leads: {e:#}");
            1
        }
    }
}

fn state_dir(a: &Args) -> Result<PathBuf> {
    match &a.state_dir {
        Some(d) => Ok(d.clone()),
        None => Ok(
            PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?)
                .join(".local/state/autobahn"),
        ),
    }
}

fn load_config(a: &Args) -> Result<Config> {
    match a.config.clone().or_else(Config::default_path) {
        Some(p) => Config::load(&p),
        None => Ok(Config::default()),
    }
}

/// The text to print and the exit status.
pub fn run(a: Args) -> Result<(String, i32)> {
    let sd = state_dir(&a)?;
    match &a.command {
        None | Some(Cmd::List) => {
            let cfg = load_config(&a)?;
            let mut s = list(&cfg, &sd, chrono::Utc::now().timestamp_millis());
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            if let Some(line) = rt.block_on(budget_line(&cfg)) {
                s.push_str(&line);
            }
            if let Some(line) = unbudgeted_line(&cfg) {
                s.push_str(&line);
            }
            Ok((s, 0))
        }
        Some(Cmd::Stop { key }) => {
            let pd = ProjectDir::new(&sd, key);
            if pd.current().is_none() {
                return Ok((format!("{}: no lead session on record\n", pd.key), 0));
            }
            pd.set_stop(true)?;
            Ok((
                format!(
                    "{}: the service winds the lead down at its next pass (the suspend \
                     instruction once the lead is idle, a kill after suspend_grace_minutes)\n",
                    pd.key
                ),
                0,
            ))
        }
        Some(Cmd::Reset { key }) => {
            let pd = ProjectDir::new(&sd, key);
            let asked = pd.asked();
            pd.reset()?;
            // The gate no longer binds, so neither does its notice
            // (AB-4263).
            super::set_notice(&sd, &pd.key, "keeps-dying", None, 0);
            super::set_notice(&sd, &pd.key, super::LIMIT_NOTICE, None, 0);
            let mut s = format!(
                "{}: death count, keeps-dying question and disable answer cleared\n",
                pd.key
            );
            if let Some(q) = asked {
                let _ = writeln!(
                    s,
                    "the owner question {} on {} stays open on the server; withdraw it with \
                     withdraw_question if it no longer matters",
                    q.question, q.task
                );
            }
            Ok((s, 0))
        }
        Some(Cmd::Check { key }) => {
            let cfg = load_config(&a)?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(check(&a, &cfg, &sd, key.as_deref()))
        }
    }
}

/// `leads list`.
pub fn list(cfg: &Config, sd: &Path, now_ms: i64) -> String {
    let mut s = String::new();
    let socket = state::socket(sd);
    let tmux_bin = cfg.leads.tmux.clone().unwrap_or_else(|| "tmux".into());
    let _ = writeln!(
        s,
        "[leads] {}; max_concurrent {}; socket {}",
        if cfg.leads.enabled { "enabled" } else { "off" },
        cfg.leads.max_concurrent(),
        socket.display()
    );
    let mut keys: Vec<String> = cfg
        .leads
        .projects
        .keys()
        .map(|k| k.to_ascii_uppercase())
        .chain(state::project_keys(sd))
        .collect();
    keys.sort();
    keys.dedup();
    let now = chrono::Utc::now().timestamp_millis();
    for k in keys {
        let pd = ProjectDir::new(sd, &k);
        let listed = match cfg.leads.project(&k) {
            None => "not listed".to_string(),
            Some(p) if !p.enabled() => "listed, enabled = false".to_string(),
            Some(p) => format!(
                "listed, {} of {} launches today",
                pd.launches().today(now),
                p.max_sessions_per_day()
            ),
        };
        let _ = writeln!(s, "\n{k}: {listed}");
        match pd.current() {
            Some(c) => {
                let _ = writeln!(
                    s,
                    "  session {} since {}{}{}{}",
                    c.session,
                    rfc3339(c.started_ms),
                    c.wind_down
                        .as_ref()
                        .map(|w| format!(", winding down ({})", w.reason))
                        .unwrap_or_default(),
                    c.suspend_nudge_ms
                        .map(|t| format!(
                            ", released its lease with no handoffs/lead-* doc written, nudged to suspend at {}",
                            rfc3339(t)
                        ))
                        .unwrap_or_default(),
                    if c.ended.is_some() {
                        ", ended, not yet classified"
                    } else {
                        ""
                    }
                );
                // The launch routing's choice (AB-3041), so the listing
                // says which pool the session burns and why.
                if let Some(sub) = &c.subscription {
                    let _ = writeln!(
                        s,
                        "  under subscription {sub}{}",
                        c.subscription_reason
                            .as_deref()
                            .map(|r| format!(" ({r})"))
                            .unwrap_or_default()
                    );
                }
                let _ = writeln!(
                    s,
                    "  attach: {} -S {} attach -t {}",
                    tmux_bin.display(),
                    socket.display(),
                    state::session_name(&k)
                );
            }
            None => {
                let _ = writeln!(s, "  no session");
            }
        }
        // A session stopped at its usage limit backs off with no death
        // counted (AB-4996).
        let d = pd.deaths();
        if d.count > 0 {
            let _ = writeln!(s, "  {} death(s) in a row", d.count);
        }
        if let Some(t) = d.next_ms.filter(|t| now_ms < *t) {
            let _ = writeln!(
                s,
                "  backing off after {}, next launch not before {}",
                d.backed_off_for(),
                rfc3339(t)
            );
        }
        if let Some(e) = pd.last_end() {
            let _ = writeln!(
                s,
                "  last session {} ended {} at {}",
                e.session,
                match (&e.clean, &e.reason) {
                    (true, _) => "clean".to_string(),
                    (false, Some(why)) => format!("died ({why})"),
                    (false, None) => "died".to_string(),
                },
                rfc3339(e.at_ms)
            );
        }
        // The day's reserve (AB-4263, AB-4867), while it binds and no session
        // runs. Only the launch pass removes the record, and it skips a
        // project with `[leads]` off, one not listed or enabled, and one the
        // owner disabled, so the row is not shown for those (AB-4676).
        let launchable = cfg.leads.enabled
            && cfg.leads.project(&k).is_some_and(|p| p.enabled())
            && pd.disabled().is_none();
        if launchable
            && pd.current().is_none()
            && let Some(r) = pd.reserve(now_ms)
        {
            let _ = writeln!(
                s,
                "  the day's last launch is kept for new demand until {}: every reason is one \
                 whose suppression expired or a task the last lead's handoff lists (since {})",
                rfc3339(r.until_ms),
                rfc3339(r.since_ms)
            );
        }
        if let Some(why) = pd.disabled() {
            let _ = writeln!(s, "  disabled: {}", why.trim());
        }
        if let Some(q) = pd.asked() {
            let _ = writeln!(s, "  waiting on the owner: {} on {}", q.question, q.task);
        }
    }
    let notices = current_notices(sd, now_ms);
    if !notices.is_empty() {
        let _ = writeln!(s, "\nnotices:");
        for n in notices {
            let _ = writeln!(
                s,
                "- {}{}",
                if n.project.is_empty() {
                    String::new()
                } else {
                    format!("{}: ", n.project)
                },
                n.message
            );
        }
    }
    s
}

/// What `leads check` says about project `p`'s next launch: the
/// subscription the routing would run it under and why (AB-3041), or why
/// none, and the launch preflight in that subscription's login, writing
/// nothing. Returns the text and whether the preflight blocks the launch.
pub(crate) fn launch_lines(
    p: &crate::config::LeadProject,
    pools: &[super::LeadPool<'_>],
    logins: &[super::Login],
) -> (String, bool) {
    let mut s = String::new();
    let mut bad = false;
    let unfit = super::unfit_logins(p, logins);
    let route = super::route_for(pools, &super::vendor_of(&p.command), &unfit);
    let chosen = match &route {
        super::Route::None => {
            let _ = writeln!(
                s,
                "  route: under no subscription (no [leads] subscription is configured, so no \
                 budget gates the launch)"
            );
            None
        }
        super::Route::Chosen(c) => {
            let _ = writeln!(s, "  route: under subscription {} ({})", c.name, c.reason);
            Some(c)
        }
        // Over budget is a state, not a fault of the setup: not `bad`.
        super::Route::Over(why) => {
            let _ = writeln!(s, "  route: no launch: {why}");
            None
        }
        // A setup no subscription serves is a fault of the setup.
        super::Route::Unserved(why) => {
            bad = true;
            let _ = writeln!(s, "  route: no launch: {why}");
            None
        }
    };
    let login = super::login_for(logins, chosen);
    let o = super::preflight::evaluate(p, &login.env, &login.check, false);
    let _ = writeln!(
        s,
        "  preflight{}: {}",
        login
            .sub
            .as_deref()
            .map(|n| format!(" (subscription {n}'s login)"))
            .unwrap_or_default(),
        match o.blocking() {
            Some(_) => "FAILED, no launch",
            None => "ok",
        }
    );
    if o.blocking().is_some() {
        bad = true;
    }
    for line in o.lines() {
        let _ = writeln!(s, "    {line}");
    }
    (s, bad)
}

/// Each `[subscriptions]` entry's weekly usage against the automatic-work
/// allowance (AB-2514, AB-3628) and where its token was read from
/// (AB-3693), the `[leads]` subscription first, or `None` when there is no
/// entry.
async fn budget_line(cfg: &Config) -> Option<String> {
    budget_lines(cfg, &crate::budget::Budget::new()).await
}

pub(crate) async fn budget_lines(cfg: &Config, budget: &crate::budget::Budget) -> Option<String> {
    let lead = cfg.lead_subscription().map(|(n, _)| n);
    let mut subs: Vec<(&String, &crate::config::SubscriptionConfig)> =
        cfg.subscriptions.iter().collect();
    subs.sort_by_key(|(n, _)| Some(n.as_str()) != lead);
    if subs.is_empty() {
        return None;
    }
    let now = chrono::Utc::now().timestamp_millis();
    let mut s = String::new();
    for (name, sub) in subs {
        let standing = budget.standing(name, sub, now).await;
        s.push_str(&budget_text(name, &standing));
    }
    Some(s)
}

/// The budget line for a standing: the used percentage, the allowance and
/// how it was set (the taper, or the burn window), so a late-week burst of
/// automatic work is explicable.
pub(crate) fn budget_text(name: &str, standing: &crate::budget::Standing) -> String {
    use crate::budget::{Phase, Standing};
    match standing {
        Standing::Ungated => format!(
            "budget: subscription {name}: automatic_share is 1 and its vendor has no usage \
             reader; automatic work is never paused\n"
        ),
        Standing::Unlimited { unread: None } => format!(
            "budget: subscription {name}: automatic_share is 1; automatic work pauses only when \
             the account's weekly limit is used up\n"
        ),
        Standing::Unlimited {
            unread: Some(message),
        } => format!("budget: {message}; {}\n", super::UNREAD_WHOLE_SHARE_RULE),
        Standing::Under {
            used_percent,
            allowance: a,
            source,
        } => {
            let share = a.share * 100.0;
            let how = match a.phase {
                Phase::Flat => format!("the automatic share ({share:.0}%), not paced"),
                Phase::Paced { elapsed } => format!(
                    "the paced limit ({:.1}%: {:.0}% of the week elapsed, of an automatic share \
                     of {share:.0}%)",
                    a.allowed * 100.0,
                    elapsed * 100.0
                ),
                Phase::Burn => format!(
                    "the burn window's allowance ({:.0}%); the burn window is open",
                    a.allowed * 100.0
                ),
            };
            let burn = match a.burn_opens_ms {
                Some(t) => format!("; the burn window opens {}", rfc3339(t)),
                None if a.phase != Phase::Burn && a.resets_at_ms.is_some() => {
                    "; no burn window (burn_window_hours = 0)".into()
                }
                None => String::new(),
            };
            format!(
                "budget: subscription {name}: {used_percent:.1}% of the weekly quota used, under \
                 {how}{}{burn}{}\n",
                a.resets_at_ms
                    .map(|t| format!("; resets {}", rfc3339(t)))
                    .unwrap_or_default(),
                read_from(source)
            )
        }
        Standing::Over {
            message, source, ..
        } => format!(
            "budget: {message}; no automatic launches{}\n",
            read_from(source)
        ),
        Standing::Unknown { message } => {
            format!("budget: {message}; {}\n", super::UNKNOWN_RULE)
        }
    }
}

/// "; read with the token from <source>", or nothing for a fake's reading.
fn read_from(source: &Option<crate::budget::Source>) -> String {
    source
        .as_ref()
        .map(|s| format!("; read with the token from {s}"))
        .unwrap_or_default()
}

/// The headless subscription-billed workers that name no `[subscriptions]`
/// entry and are therefore outside every budget (AB-2514): the key is
/// explicit by design (other vendors' workers are subscription-billed
/// too), so the gap is shown rather than guessed closed. Nothing is shown
/// while no `[subscriptions]` entry exists: the owner has not adopted the
/// budget, so there is no budget to be outside of.
pub(crate) fn unbudgeted_line(cfg: &Config) -> Option<String> {
    if cfg.subscriptions.is_empty() {
        return None;
    }
    let mut names: Vec<&str> = cfg
        .workers
        .iter()
        .filter(|(_, w)| {
            w.headless
                && w.billing == crate::config::Billing::Subscription
                && w.subscription.is_none()
        })
        .map(|(n, _)| n.as_str())
        .collect();
    if names.is_empty() {
        return None;
    }
    names.sort_unstable();
    Some(format!(
        "budget: subscription-billed workers with no subscription key (not budgeted): {}\n",
        names.join(", ")
    ))
}

async fn check(a: &Args, cfg: &Config, sd: &Path, key: Option<&str>) -> Result<(String, i32)> {
    check_with(
        a,
        cfg,
        sd,
        key,
        &crate::budget::Budget::new(),
        &super::preflight::LeadEnv::from_process(),
        Path::new(crate::host::MEMINFO),
    )
    .await
}

/// [`check`] with the budget that reads the usage, the environment the
/// preflight checks and the meminfo file the host gate reads, which a test
/// fakes.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn check_with(
    a: &Args,
    cfg: &Config,
    sd: &Path,
    key: Option<&str>,
    budget: &crate::budget::Budget,
    env: &super::preflight::LeadEnv,
    meminfo: &Path,
) -> Result<(String, i32)> {
    let mut s = String::new();
    let mut bad = false;
    let socket = state::socket(sd);
    let mux = Tmux::new(
        cfg.leads.tmux.clone().unwrap_or_else(|| "tmux".into()),
        socket.clone(),
    );
    if !cfg.leads.enabled {
        let _ = writeln!(s, "[leads] enabled is off: the service launches no lead");
    }
    match mux.version() {
        Ok(v) => {
            let _ = writeln!(s, "tmux: {v}");
        }
        Err(e) => {
            bad = true;
            let _ = writeln!(s, "tmux: not found ({e:#}); no lead is launched");
        }
    }
    match tmux::socket_problem(&socket) {
        Some(p) => {
            bad = true;
            let _ = writeln!(s, "socket: {p}");
        }
        None => {
            let _ = writeln!(s, "socket: {}", socket.display());
        }
    }
    if cfg!(target_os = "linux") {
        // Not a failure: the launch falls back to the bare command. The
        // launch decides in the pane, in the tmux server's environment;
        // this probe runs in this process's.
        let _ = writeln!(
            s,
            "oom: a launch runs the lead in a systemd scope of its own with OOMPolicy=continue \
             when systemd-run works from the tmux server's environment, else the bare command \
             with a log line"
        );
        match tmux::probe_scope(&mux.systemd_run) {
            Ok(()) => {
                let _ = writeln!(s, "oom: systemd-run works from this environment");
            }
            Err(why) => {
                let _ = writeln!(s, "oom: systemd-run fails from this environment: {why}");
            }
        }
    }
    let client = registry::client_id(sd)?;
    let _ = writeln!(s, "client id: {client}");
    let _ = writeln!(s, "tags: {}", registry::tags(cfg).join(", "));
    if let Some(line) = budget_lines(cfg, budget).await {
        s.push_str(&line);
    }
    if let Some(line) = unbudgeted_line(cfg) {
        s.push_str(&line);
    }
    // The host gate and the scope bounds (`[host]`, AB-4231). Over the
    // floor or the cap is a state, not a fault of the setup: not `bad`.
    if cfg.host.gates() {
        let (reading, fallback) = crate::host::Reading::now(
            &cfg.host,
            sd,
            meminfo,
            cfg.leads.tmux.as_deref().unwrap_or(Path::new("tmux")),
            None,
        );
        let _ = writeln!(s, "host: {}", crate::host::check_line(&cfg.host, &reading));
        if let Some(why) = fallback {
            let _ = writeln!(s, "host: warning: {why}");
        }
    }
    if let Some(w) = cfg.host.cap_warning(&cfg.leads) {
        let _ = writeln!(s, "host: warning: {w}");
    }
    for (what, props) in [
        ("lead", cfg.host.lead_properties()),
        ("job", cfg.host.job_properties()),
    ] {
        if !props.is_empty() {
            let _ = writeln!(s, "host: {what} scopes get {}", props.join(" "));
        }
    }
    let projects: Vec<String> = match key {
        Some(k) => vec![k.to_ascii_uppercase()],
        None => cfg
            .leads
            .projects
            .keys()
            .map(|k| k.to_ascii_uppercase())
            .collect(),
    };
    let server = a
        .server
        .clone()
        .or_else(|| cfg.server.clone())
        .unwrap_or_else(|| "http://127.0.0.1:7400".into());
    let tracker_server = a.token.as_ref().filter(|t| !t.is_empty()).map(|t| {
        super::server::TrackerServer::new(
            crate::tracker::Tracker::new(&server, t),
            None,
            sd.to_path_buf(),
        )
    });
    // The launch preflight (AB-3647), as the service's loop would find it
    // now, but writing nothing: with this command's environment, which is
    // the service's when run as the same user with the same profile.
    // Each login is checked in its own profile with its own credentials
    // file, and a project's preflight in the login its launch would be
    // routed to (AB-3041).
    let now = chrono::Utc::now().timestamp_millis();
    let pools = super::lead_pools(cfg, budget, now).await;
    let logins = super::lead_logins(cfg, env, now);
    for k in projects {
        let _ = writeln!(s, "\n{k}:");
        let Some(p) = cfg.leads.project(&k) else {
            bad = true;
            let _ = writeln!(s, "  not in [leads.projects]");
            continue;
        };
        if !p.enabled() {
            let _ = writeln!(s, "  enabled = false");
        }
        if !p.repo.is_dir() {
            bad = true;
            let _ = writeln!(s, "  repo {} is not a directory", p.repo.display());
        }
        match registry::unsandboxed_refusal(cfg, &k) {
            Some(r) => {
                bad = true;
                let _ = writeln!(s, "  refused: {r}");
            }
            None if !registry::unsandboxed_workers(cfg, &k).is_empty() => {
                let _ = writeln!(
                    s,
                    "  allow_unsandboxed_workers: workers {} run without [isolation] and could \
                     reach the socket",
                    registry::unsandboxed_workers(cfg, &k).join(", ")
                );
            }
            None => {}
        }
        if let Some(why) = ProjectDir::new(sd, &k).disabled() {
            bad = true;
            let _ = writeln!(s, "  disabled: {}", why.trim());
        }
        let (lines, blocked) = launch_lines(p, &pools, &logins);
        s.push_str(&lines);
        bad |= blocked;
        let Some(ts) = &tracker_server else {
            let _ = writeln!(s, "  (no token: the server's demand is not checked)");
            continue;
        };
        match ts.demand(&k, &client, DemandAsk::of(p)).await {
            Ok(d) => {
                let _ = writeln!(
                    s,
                    "  demand: {}; capable: {}{}",
                    if !d.settings.enabled {
                        format!(
                            "off, lead.enabled = false on the server ({} reason(s) waiting)",
                            d.reasons.len()
                        )
                    } else if d.needed {
                        format!("{} reason(s)", d.reasons.len())
                    } else {
                        "none".into()
                    },
                    d.capable,
                    if d.capable {
                        String::new()
                    } else {
                        format!(
                            " ({})",
                            d.capable_note
                                .clone()
                                .unwrap_or_else(|| format!("missing {}", d.missing.join(", ")))
                        )
                    }
                );
                if let Some(l) = d.lead_lease {
                    let _ = writeln!(
                        s,
                        "  lead lease {} by {} (session {})",
                        if l.reserved { "reserved" } else { "held" },
                        l.holder,
                        l.session
                    );
                }
            }
            Err(e) => {
                bad = true;
                let _ = writeln!(s, "  lead_demand failed: {e:#}");
            }
        }
    }
    Ok((s, i32::from(bad)))
}
