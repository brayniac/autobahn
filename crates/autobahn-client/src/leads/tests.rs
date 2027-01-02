//! The leads loop against a fake server, a fake tmux and a fake clock.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicI64, Ordering};

use anyhow::{Result, bail};

use super::server::{End, HandoffDoc, Lease, Question, Reason, Release};
use super::tmux::Launch;
use super::*;

const MIN: i64 = 60_000;
const T0: i64 = 1_000_000 * MIN;

#[derive(Default)]
struct FakeServer {
    demand: Mutex<HashMap<String, Demand>>,
    down: Mutex<bool>,
    usage: Mutex<bool>,
    calls: Mutex<Vec<String>>,
    /// Each lead_demand call's project and ask, in order.
    asks: Mutex<Vec<(String, DemandAsk)>>,
    /// The project's lead handoff docs, as `list_docs` would list them.
    docs: Mutex<Vec<HandoffDoc>>,
    /// `list_docs` fails while `lead_demand` answers.
    docs_down: Mutex<bool>,
    /// `lead_demand` fails while `list_docs` answers.
    demand_down: Mutex<bool>,
    /// The next this many `ask_owner` calls fail.
    ask_fails: Mutex<u32>,
    /// Every `ask_owner` call is refused, whatever the task's state.
    ask_refused: Mutex<bool>,
    /// Every `ask_owner` call is refused with a 401.
    ask_unauthorized: Mutex<bool>,
    /// The owner tasks, as `owner_task` opens them: reference, title and
    /// whether the task is open.
    tasks: Mutex<Vec<(String, String, bool)>>,
    /// The next this many `withdraw_question` calls get no answer.
    withdraw_fails: Mutex<u32>,
    /// Every `withdraw_question` call is refused (the question is applied).
    withdraw_refused: Mutex<bool>,
    /// Every `register_client` call, in order.
    registrations: Mutex<Vec<Registration>>,
}

impl FakeServer {
    fn set(&self, key: &str, f: impl FnOnce(&mut Demand)) {
        let mut m = self.demand.lock().unwrap();
        let d = m.entry(key.to_string()).or_insert_with(|| Demand {
            capable: true,
            ..Default::default()
        });
        f(d);
    }
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
    fn called(&self, prefix: &str) -> bool {
        self.calls().iter().any(|c| c.starts_with(prefix))
    }
    fn log(&self, s: String) {
        self.calls.lock().unwrap().push(s);
    }
    /// Someone moves `task` to done by hand.
    fn close_by_hand(&self, task: &str) {
        for t in self.tasks.lock().unwrap().iter_mut() {
            if t.0 == task {
                t.2 = false;
            }
        }
    }
    /// How many owner tasks were opened.
    fn opened_tasks(&self) -> usize {
        self.tasks.lock().unwrap().len()
    }
}

impl LeadServer for &FakeServer {
    async fn demand(&self, project: &str, _client: &str, ask: DemandAsk) -> Result<Demand> {
        self.asks.lock().unwrap().push((project.to_string(), ask));
        if *self.down.lock().unwrap() || *self.demand_down.lock().unwrap() {
            bail!("unreachable");
        }
        Ok(self
            .demand
            .lock()
            .unwrap()
            .get(project)
            .cloned()
            .unwrap_or(Demand {
                capable: true,
                ..Default::default()
            }))
    }
    async fn reserve(&self, project: &str, session: &str, client: &str) -> Result<()> {
        self.log(format!("reserve {project} {session} {client}"));
        Ok(())
    }
    async fn release(&self, project: &str, session: &str) -> Result<()> {
        self.log(format!("release {project} {session}"));
        Ok(())
    }
    async fn usage_recorded(&self, _p: &str, _s: &str) -> Result<bool> {
        Ok(*self.usage.lock().unwrap())
    }
    async fn record_usage(
        &self,
        project: &str,
        session: &str,
        profile: Option<&std::path::Path>,
    ) -> Result<()> {
        self.log(format!("record_usage {project} {session}"));
        if let Some(p) = profile {
            self.log(format!("record_usage_profile {session} {}", p.display()));
        }
        Ok(())
    }
    async fn lead_handoffs(&self, project: &str) -> Result<Vec<HandoffDoc>> {
        if *self.down.lock().unwrap() || *self.docs_down.lock().unwrap() {
            bail!("unreachable");
        }
        self.log(format!("lead_handoffs {project}"));
        Ok(self.docs.lock().unwrap().clone())
    }
    async fn register(&self, r: &Registration) -> Result<()> {
        self.log(format!("register {}", r.lead_projects.join(",")));
        self.registrations.lock().unwrap().push(r.clone());
        Ok(())
    }
    async fn owner_task(&self, project: &str, title: &str, _b: &str) -> Result<String> {
        self.log(format!("owner_task {project} {title}"));
        // The open task of the same title, else a new one, as the server's
        // `search_tasks` with `open_only` and then `create_task` give it.
        let mut tasks = self.tasks.lock().unwrap();
        if let Some(t) = tasks.iter().find(|t| t.1 == title && t.2) {
            return Ok(t.0.clone());
        }
        let r = format!("{project}-{}", 99 + tasks.len());
        tasks.push((r.clone(), title.to_string(), true));
        Ok(r)
    }
    async fn close_owner_task(&self, task: &str) -> Result<()> {
        self.log(format!("close_owner_task {task}"));
        self.close_by_hand(task);
        Ok(())
    }
    async fn ask_owner(&self, task: &str, q: &OwnerQuestion, _c: &str) -> Result<String> {
        self.log(format!(
            "ask_owner {task} {} {}",
            q.kind.as_deref().unwrap_or("decision"),
            q.recommendation
        ));
        self.log(format!("question_text {task} {}", q.question));
        {
            let mut f = self.ask_fails.lock().unwrap();
            if *f > 0 {
                *f -= 1;
                bail!("ask_owner refused");
            }
        }
        if *self.ask_unauthorized.lock().unwrap() {
            return Err(crate::tracker::PostRejected::for_test(401).into());
        }
        if *self.ask_refused.lock().unwrap() {
            return Err(
                crate::tracker::ToolError("autobahn ask_owner: invalid: too long".into()).into(),
            );
        }
        let closed = self
            .tasks
            .lock()
            .unwrap()
            .iter()
            .any(|t| t.0 == task && !t.2);
        if closed {
            return Err(crate::tracker::ToolError(format!(
                "autobahn ask_owner: conflict: {task} is done; ask on an open task"
            ))
            .into());
        }
        // The n-th question asked on a task is `<task>#q<n>`.
        let n = self
            .calls()
            .iter()
            .filter(|c| c.starts_with(&format!("asked {task}#")))
            .count();
        self.log(format!("asked {task}#q{}", n + 1));
        Ok(format!("{task}#q{}", n + 1))
    }
    async fn apply_answer(&self, id: &str, note: &str, _c: &str) -> Result<()> {
        self.log(format!("apply_answer {id} {note}"));
        Ok(())
    }
    async fn withdraw_question(&self, id: &str, reason: &str) -> Result<()> {
        self.log(format!("withdraw_question {id} {reason}"));
        {
            let mut f = self.withdraw_fails.lock().unwrap();
            if *f > 0 {
                *f -= 1;
                bail!("unreachable");
            }
        }
        if *self.withdraw_refused.lock().unwrap() {
            return Err(crate::tracker::ToolError(format!(
                "autobahn withdraw_question: conflict: question {id} is applied"
            ))
            .into());
        }
        Ok(())
    }
}

struct FakePane {
    dead: Option<Option<i32>>,
    /// What [`Mux::pane_unit`] reads: the launch's own scope at first.
    unit: tmux::PaneUnit,
    /// The signal of a dead pane.
    signal: Option<i32>,
    screen: String,
    typed: Vec<String>,
}

#[derive(Default)]
struct FakeMux {
    panes: Mutex<HashMap<String, FakePane>>,
    launched: Mutex<Vec<Launch>>,
    no_tmux: bool,
    /// Units whose journal records an OOM kill.
    oom: Mutex<Vec<(String, tmux::Oom)>>,
    /// When true, `oom` never returns (AB-4114).
    oom_hangs: Mutex<bool>,
    /// The units each journal read asked for.
    journal_reads: Mutex<Vec<Vec<String>>>,
    /// A state directory whose `locks/host.lock` each launch tries, and
    /// whether the lock was free then, one entry per launch.
    host_lock_probe: Mutex<Option<PathBuf>>,
    host_lock_free_at_launch: Mutex<Vec<bool>>,
}

impl FakeMux {
    fn with<R>(&self, key: &str, f: impl FnOnce(&mut FakePane) -> R) -> R {
        let mut p = self.panes.lock().unwrap();
        f(p.get_mut(&state::session_name(key)).expect("a pane"))
    }
    fn exists(&self, key: &str) -> bool {
        self.panes
            .lock()
            .unwrap()
            .contains_key(&state::session_name(key))
    }
    fn typed(&self, key: &str) -> Vec<String> {
        self.with(key, |p| p.typed.clone())
    }
    fn launches(&self) -> Vec<Launch> {
        self.launched.lock().unwrap().clone()
    }
}

impl Mux for &FakeMux {
    fn version(&self) -> Result<String> {
        if self.no_tmux {
            bail!("no tmux");
        }
        Ok("tmux 3.5".into())
    }
    fn pane(&self, session: &str) -> Pane {
        match self.panes.lock().unwrap().get(session) {
            None => Pane::Missing,
            Some(p) => match p.dead {
                Some(status) => Pane::Dead {
                    status,
                    signal: p.signal,
                },
                None => Pane::Alive,
            },
        }
    }
    fn sessions(&self) -> Vec<String> {
        self.panes.lock().unwrap().keys().cloned().collect()
    }
    fn launch(&self, l: &Launch) -> Result<()> {
        if let Some(sd) = self.host_lock_probe.lock().unwrap().as_ref() {
            let free = crate::host::try_lock(sd).unwrap().is_some();
            self.host_lock_free_at_launch.lock().unwrap().push(free);
        }
        self.launched.lock().unwrap().push(l.clone());
        self.panes.lock().unwrap().insert(
            l.session.clone(),
            FakePane {
                dead: None,
                unit: tmux::PaneUnit::Settled(Some(l.unit.clone())),
                signal: None,
                screen: "starting".into(),
                typed: vec![],
            },
        );
        Ok(())
    }
    fn pane_unit(&self, session: &str) -> tmux::PaneUnit {
        match self.panes.lock().unwrap().get(session) {
            Some(p) if p.dead.is_none() => p.unit.clone(),
            _ => tmux::PaneUnit::Unknown,
        }
    }
    fn oom(
        &self,
        units: &[String],
        _since_ms: i64,
    ) -> impl std::future::Future<Output = Option<tmux::Oom>> + Send {
        self.journal_reads.lock().unwrap().push(units.to_vec());
        let hangs = *self.oom_hangs.lock().unwrap();
        let found = {
            let oom = self.oom.lock().unwrap();
            oom.iter()
                .filter(|(u, _)| units.contains(u))
                .map(|(_, o)| *o)
                .max_by_key(|o| matches!(o, tmux::Oom::Stopped))
        };
        async move {
            if hangs {
                std::future::pending::<()>().await;
            }
            found
        }
    }
    fn screen(&self, session: &str) -> Result<String> {
        Ok(self.panes.lock().unwrap()[session].screen.clone())
    }
    fn scrollback(&self, session: &str) -> Result<String> {
        let screen = self.panes.lock().unwrap()[session].screen.clone();
        Ok(format!("scrollback of {session}\n{screen}\n"))
    }
    fn type_line(&self, session: &str, text: &str) -> Result<()> {
        if let Some(p) = self.panes.lock().unwrap().get_mut(session) {
            p.typed.push(text.into());
            p.screen = format!("{}\n{text}", p.screen);
        }
        Ok(())
    }
    fn kill(&self, session: &str) -> Result<()> {
        self.panes.lock().unwrap().remove(session);
        Ok(())
    }
}

struct FakeClock(AtomicI64);

impl Clock for &FakeClock {
    fn now_ms(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

impl FakeClock {
    fn advance(&self, ms: i64) {
        self.0.fetch_add(ms, Ordering::SeqCst);
    }
    fn now(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
    fn set(&self, ms: i64) {
        self.0.store(ms, Ordering::SeqCst);
    }
}

struct World {
    server: FakeServer,
    mux: FakeMux,
    clock: FakeClock,
    tmp: tempfile::TempDir,
}

type L<'a> = Loop<&'a FakeServer, &'a FakeMux, &'a FakeClock>;

impl World {
    fn new() -> Self {
        Self::with_mux(FakeMux::default())
    }
    fn with_mux(mux: FakeMux) -> Self {
        World {
            server: FakeServer::default(),
            mux,
            clock: FakeClock(AtomicI64::new(T0)),
            tmp: tempfile::tempdir().unwrap(),
        }
    }
    fn lp(&self) -> L<'_> {
        Loop::new(
            &self.server,
            &self.mux,
            &self.clock,
            self.tmp.path().to_path_buf(),
            "client-1".into(),
            "box".into(),
            Timing::default(),
        )
    }
    fn pd(&self, key: &str) -> ProjectDir {
        ProjectDir::new(self.tmp.path(), key)
    }
    /// Demand on `key` with one reason `age` old.
    fn demand(&self, key: &str, age: i64) {
        let since = self.clock.now() - age;
        self.server.set(key, |d| {
            d.needed = true;
            d.reasons = vec![Reason {
                kind: "review".into(),
                task: format!("{key}-1"),
                since,
            }];
        });
    }
    /// The lead converted its reservation into the lease.
    fn lead_claims(&self, key: &str) {
        let s = self.pd(key).current().unwrap().session;
        self.server.set(key, |d| {
            d.lead_lease = Some(Lease {
                session: s,
                holder: "me/claude-code".into(),
                client: Some("client-1".into()),
                reserved: false,
            })
        });
    }
    /// The lead released its lease without running lead-suspend: no
    /// handoff doc, and no `handoff_path` on the release (AB-3818).
    fn lead_releases_without_doc(&self, key: &str) {
        let s = self.pd(key).current().unwrap().session;
        let at = self.clock.now();
        self.server.set(key, |d| {
            d.lead_lease = None;
            d.last_release = Some(Release {
                session: s.clone(),
                at,
                handoff_path: None,
            });
            d.last_end = Some(End {
                kind: "released".into(),
                session: s,
                at,
            });
        });
    }
    /// The lead's lease expired while it worked: nothing renewed it for
    /// the lease's length (AB-4334).
    fn lease_expires(&self, key: &str) {
        let s = self.pd(key).current().unwrap().session;
        let at = self.clock.now();
        self.server.set(key, |d| {
            d.lead_lease = None;
            d.last_end = Some(End {
                kind: "expired".into(),
                session: s,
                at,
            });
        });
    }
    /// A task goes to review now, while the lead runs: demand the next
    /// lead acts on.
    fn review_arrives(&self, key: &str, task: &str) {
        let since = self.clock.now();
        self.server.set(key, |d| {
            d.needed = true;
            d.reasons.push(Reason {
                kind: "review".into(),
                task: task.into(),
                since,
            });
        });
    }
    /// A lead handoff doc version written now.
    fn doc_written(&self, path: &str) {
        self.server.docs.lock().unwrap().push(HandoffDoc {
            path: path.into(),
            written_ms: self.clock.now(),
        });
    }
    /// The lead suspended: handoff, usage, release.
    fn lead_suspends(&self, key: &str) {
        let s = self.pd(key).current().unwrap().session;
        let at = self.clock.now();
        *self.server.usage.lock().unwrap() = true;
        self.server.set(key, |d| {
            d.lead_lease = None;
            d.last_release = Some(Release {
                session: s.clone(),
                at,
                handoff_path: Some("handoffs/lead-2026-12-27".into()),
            });
            d.last_end = Some(End {
                kind: "released".into(),
                session: s,
                at,
            });
        });
    }
}

fn cfg(text: &str) -> Config {
    toml::from_str(text).unwrap()
}

const AB: &str = "[leads]\nenabled = true\n[leads.projects.AB]\nrepo = \"/src/ab\"\n";

/// Launch AB: demand 20 minutes old, two rounds.
async fn launched(w: &World, lp: &mut L<'_>, c: &Config) {
    w.demand("AB", 20 * MIN);
    lp.round(c).await;
    assert!(!w.mux.exists("AB"), "one pass of demand launches nothing");
    w.clock.advance(MIN);
    let did = lp.round(c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
}

/// Launch AB as [`launched`] does, with `tasks` also listed as
/// `ready_dispatch` by an older handoff doc, so the launch is for them too.
async fn launched_listing(w: &World, lp: &mut L<'_>, c: &Config, tasks: &[&str]) {
    w.demand("AB", 20 * MIN);
    let since = w.clock.now() - 20 * MIN;
    w.server.set("AB", |d| {
        d.reasons.extend(tasks.iter().map(|t| Reason {
            kind: "ready_dispatch".into(),
            task: t.to_string(),
            since,
        }))
    });
    lp.round(c).await;
    w.clock.advance(MIN);
    let did = lp.round(c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
}

#[tokio::test]
async fn a_launch_reserves_then_starts_the_session_with_its_env_and_prompt() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    let cur = w.pd("AB").current().unwrap();
    let l = &w.mux.launches()[0];
    assert_eq!(l.session, "lead-AB");
    assert_eq!(l.dir, PathBuf::from("/src/ab"));
    let env: HashMap<_, _> = l.env.iter().cloned().collect();
    assert_eq!(env["AUTOBAHN_LEAD_UNATTENDED"], "1");
    assert_eq!(env["AUTOBAHN_LEAD_SESSION"], cur.session);
    assert_eq!(env["AUTOBAHN_LEAD_CLIENT"], "client-1");
    // Launched under no subscription (AB-3126): empty, and none recorded.
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "");
    assert_eq!(cur.subscription, None);
    // No update prompt at launch (AB-3647), preflight or not.
    assert_eq!(env["DISABLE_AUTOUPDATER"], "1");
    assert!(!env.contains_key("CLAUDE_CONFIG_DIR"));
    assert_eq!(
        &l.argv[..3],
        ["claude", "--session-id", cur.session.as_str()]
    );
    assert!(l.argv[3].contains("lead-resume skill") && l.argv[3].contains(&cur.session));
    assert!(!l.argv[3].contains("died"));
    assert_eq!(cur.argv, l.argv);
    let calls = w.server.calls();
    assert!(calls.contains(&format!("reserve AB {} client-1", cur.session)));
    assert!(calls.contains(&"register AB".to_string()));
    assert_eq!(w.pd("AB").launches().today(w.clock.now()), 1);
    // The next round with the same demand does not launch a second.
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.launches().len(), 1);
}

#[tokio::test]
async fn lead_enabled_false_launches_nothing_until_it_is_flipped_back() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    // The server still lists the reasons (an older server says needed too)
    // but its settings say lead.enabled = false.
    w.demand("AB", 20 * MIN);
    w.server.set("AB", |d| d.settings.enabled = false);
    for _ in 0..4 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    assert!(!w.server.called("reserve"), "{:?}", w.server.calls());
    // Flipped back on the server: the next passes launch, with the same
    // config and the same loop (no restart).
    w.server.set("AB", |d| d.settings.enabled = true);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
    assert!(w.server.called("reserve AB"));
}

#[tokio::test]
async fn a_failed_demand_call_resets_the_debounce_and_launches_nothing() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    *w.server.down.lock().unwrap() = true;
    lp.round(&c).await;
    *w.server.down.lock().unwrap() = false;
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"));
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
}

#[tokio::test]
async fn a_clean_suspend_respawns_only_for_newer_reasons() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").current().unwrap().converted);
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert!(w.pd("AB").current().is_none());
    assert_eq!(w.pd("AB").deaths().count, 0);
    assert!(w.pd("AB").last_end().unwrap().clean);
    let log = w
        .pd("AB")
        .log_path(T0 + MIN, &w.pd("AB").last_end().unwrap().session);
    assert!(std::fs::read_to_string(log).unwrap().contains("scrollback"));
    // The reason the lead left behind does not relaunch, past the cooldown
    // and inside stale_demand_minutes (AB-4263).
    w.clock.advance(57 * MIN);
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"));
    // A new one does, once it is older than start_after.
    w.demand("AB", 10 * MIN);
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
    assert!(!w.mux.launches()[1].argv.last().unwrap().contains("died"));
}

/// How a lead's pane ends, in [`oom_end`].
enum PaneEnd {
    Dead(Option<i32>, Option<i32>),
    Vanished,
}

/// A converted session that ends as `end`, with `oom` in its unit's
/// journal: the round's log lines and the recorded death reason.
async fn oom_end(oom: Option<tmux::Oom>, end: PaneEnd) -> (Vec<String>, Option<String>) {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    lp.round(&c).await;
    let cur = w.pd("AB").current().unwrap();
    let unit = tmux::scope_unit("AB", &cur.session);
    assert_eq!(w.mux.launches()[0].unit, unit);
    assert_eq!(cur.unit.as_deref(), Some(unit.as_str()));
    if let Some(o) = oom {
        w.mux.oom.lock().unwrap().push((unit, o));
    }
    match end {
        PaneEnd::Dead(status, signal) => w.mux.with("AB", |p| {
            p.dead = Some(status);
            p.signal = signal;
        }),
        PaneEnd::Vanished => {
            w.mux
                .panes
                .lock()
                .unwrap()
                .remove(&state::session_name("AB"));
        }
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert_eq!(w.pd("AB").deaths().count, 1, "{did:?}");
    let end = w.pd("AB").last_end().unwrap();
    assert!(!end.clean);
    (did, end.reason)
}

#[tokio::test]
async fn a_tmux_scope_stopped_for_an_oom_kill_is_an_oom_death() {
    use tmux::Oom;
    // systemd's stop of tmux's scope (OOMPolicy=stop): SIGTERM.
    let (did, why) = oom_end(Some(Oom::Stopped), PaneEnd::Dead(None, Some(15))).await;
    let want = "systemd stopped its scope after an OOM kill in it, signal 15";
    assert_eq!(why.as_deref(), Some(want));
    assert!(
        did.iter().any(|l| l.contains(&format!("died ({want})"))),
        "{did:?}"
    );
}

#[tokio::test]
async fn a_lead_that_is_the_oom_killers_victim_is_an_oom_death() {
    use tmux::Oom;
    let (_, why) = oom_end(Some(Oom::Killed), PaneEnd::Dead(None, Some(9))).await;
    assert_eq!(why.as_deref(), Some("killed by the OOM killer, signal 9"));
}

#[tokio::test]
async fn an_oom_kill_the_lead_survived_is_not_the_reason_it_died() {
    use tmux::Oom;
    let (_, why) = oom_end(Some(Oom::Killed), PaneEnd::Dead(Some(1), None)).await;
    assert_eq!(
        why.as_deref(),
        Some("exit status 1 (an earlier OOM kill in its scope)")
    );
    let (_, why) = oom_end(Some(Oom::Killed), PaneEnd::Dead(Some(0), None)).await;
    assert_eq!(
        why.as_deref(),
        Some("no lead handoff released by this session (an earlier OOM kill in its scope)")
    );
    // SIGTERM in the client's scope is not systemd's OOM stop.
    let (_, why) = oom_end(Some(Oom::Killed), PaneEnd::Dead(None, Some(15))).await;
    assert_eq!(
        why.as_deref(),
        Some(
            "signal 15, with no lead handoff released by this session (an earlier OOM kill \
             in its scope)"
        )
    );
    let (_, why) = oom_end(Some(Oom::Killed), PaneEnd::Vanished).await;
    assert_eq!(
        why.as_deref(),
        Some("no lead handoff released by this session (an earlier OOM kill in its scope)")
    );
    let (_, why) = oom_end(None, PaneEnd::Dead(None, Some(15))).await;
    assert_eq!(
        why.as_deref(),
        Some("signal 15, with no lead handoff released by this session")
    );
}

/// A pane that settles in tmux's own scope, not the client's (no
/// `systemd-run` from the tmux server's environment): one log line, and
/// the unit is kept for the journal read at the end (AB-3891).
#[tokio::test]
async fn a_lead_in_tmuxs_own_scope_is_logged_once_and_its_oom_stop_found() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    let s = w.pd("AB").current().unwrap().session;
    let own = tmux::scope_unit("AB", &s);
    // The wrapper still runs: no line, no unit.
    w.mux.with("AB", |p| p.unit = tmux::PaneUnit::Starting);
    let did = lp.round(&c).await;
    assert!(!did.iter().any(|l| l.contains("lead session")), "{did:?}");
    assert_eq!(w.pd("AB").current().unwrap().unit, None);
    let spawn = "tmux-spawn-6e.scope".to_string();
    w.mux.with("AB", |p| {
        p.unit = tmux::PaneUnit::Settled(Some(spawn.clone()))
    });
    let mut lines = vec![];
    for _ in 0..3 {
        w.clock.advance(MIN);
        lines.extend(lp.round(&c).await);
    }
    let fell: Vec<&String> = lines
        .iter()
        .filter(|l| l.contains("lead session"))
        .collect();
    assert_eq!(fell.len(), 1, "{lines:?}");
    assert!(
        fell[0].contains(&format!(
            "AB: lead session {s} runs in {spawn}, not in a scope of its own with \
             OOMPolicy=continue"
        )),
        "{fell:?}"
    );
    assert_eq!(w.pd("AB").current().unwrap().unit.as_ref(), Some(&spawn));
    w.mux
        .oom
        .lock()
        .unwrap()
        .push((spawn.clone(), tmux::Oom::Stopped));
    w.mux.with("AB", |p| {
        p.dead = Some(None);
        p.signal = Some(15);
    });
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(
        w.mux.journal_reads.lock().unwrap().last(),
        Some(&vec![own, spawn])
    );
    assert_eq!(
        w.pd("AB").last_end().unwrap().reason.as_deref(),
        Some("systemd stopped its scope after an OOM kill in it, signal 15")
    );
}

/// A lead that dies before any round read its unit, as after a slow launch
/// or a client restart during one, is still looked for in its own scope's
/// journal, whose name is always known.
#[tokio::test]
async fn a_lead_that_dies_before_its_unit_is_read_has_its_own_scope_read() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    let s = w.pd("AB").current().unwrap().session;
    let own = tmux::scope_unit("AB", &s);
    assert_eq!(w.pd("AB").current().unwrap().unit, None);
    w.mux
        .oom
        .lock()
        .unwrap()
        .push((own.clone(), tmux::Oom::Killed));
    w.mux.with("AB", |p| {
        p.dead = Some(None);
        p.signal = Some(9);
    });
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!did.iter().any(|l| l.contains("lead session")), "{did:?}");
    assert_eq!(w.mux.journal_reads.lock().unwrap().last(), Some(&vec![own]));
    assert_eq!(
        w.pd("AB").last_end().unwrap().reason.as_deref(),
        Some("killed by the OOM killer, signal 9")
    );
}

/// A pane ended by a signal is classified by its status alone, as before
/// the signal was read (AB-3891): a lead that suspended properly and was
/// then killed ended clean.
#[tokio::test]
async fn a_lead_killed_by_a_signal_after_a_clean_suspend_ended_clean() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_suspends("AB");
    w.mux.with("AB", |p| {
        p.dead = Some(None);
        p.signal = Some(15);
    });
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert_eq!(w.pd("AB").deaths().count, 0);
    assert!(w.pd("AB").last_end().unwrap().clean);
}

#[tokio::test]
async fn a_reason_arising_while_the_lead_ran_relaunches_after_its_clean_end() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    // A new reason (an owner answers) while the lead is suspending; the
    // suspend ends clean a minute later without seeing it (AB-3981).
    w.demand("AB", 0);
    w.clock.advance(MIN);
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert_eq!(
        w.pd("AB").last_end().unwrap().started_ms,
        Some(T0 + MIN),
        "the clean end records the session's launch"
    );
    // Past min_gap_minutes, the unseen reason launches the next lead.
    w.clock.advance(31 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
}

/// The project's demand is `ready_aged` for AB-5 since `aged_at`, plus a
/// `ready_dispatch` for it since `listed_at` when the lead's handoff names
/// it.
fn aged_demand(w: &World, aged_at: i64, listed_at: Option<i64>) {
    w.server.set("AB", |d| {
        d.needed = true;
        d.reasons = listed_at
            .map(|since| Reason {
                kind: "ready_dispatch".into(),
                task: "AB-5".into(),
                since,
            })
            .into_iter()
            .chain([Reason {
                kind: "ready_aged".into(),
                task: "AB-5".into(),
                since: aged_at,
            }])
            .collect();
    });
}

/// The running lead lists AB-5 in a new handoff doc version and suspends
/// clean; returns the doc's time.
async fn lists_aged_and_suspends(w: &World, lp: &mut L<'_>, c: &Config, aged_at: i64) -> i64 {
    w.doc_written("handoffs/lead-2026-12-29");
    let doc_at = w.clock.now();
    aged_demand(w, aged_at, Some(doc_at));
    w.clock.advance(MIN);
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    doc_at
}

#[tokio::test]
async fn a_task_aging_past_the_threshold_while_a_lead_runs_starts_one_more_lead() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    // AB-5 crosses the ready_aged threshold while the lead runs; the lead
    // leaves it ready and lists it in its handoff.
    let aged_at = w.clock.now();
    aged_demand(&w, aged_at, None);
    w.clock.advance(MIN);
    lists_aged_and_suspends(&w, &mut lp, &c, aged_at).await;
    // Past min_gap_minutes it starts the next lead (AB-3981's filter dates
    // ready_aged from the ended lead's launch).
    w.clock.advance(31 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert_eq!(w.mux.launches().len(), 2, "{did:?}");
    // That lead leaves it ready and lists it again: the task does not start
    // a third inside stale_demand_minutes, since neither reason is newer
    // than the second lead; past it, it does (AB-4263).
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    lists_aged_and_suspends(&w, &mut lp, &c, aged_at).await;
    held_then_relaunched(&w, &mut lp, &c, 2).await;
}

/// The project's last lead ended clean on the previous round, leaving
/// reasons it is presumed to have handled: no launch until
/// stale_demand_minutes (60) after the end, then one (AB-4263).
async fn held_then_relaunched(w: &World, lp: &mut L<'_>, c: &Config, before: usize) {
    let end = w.pd("AB").last_end().unwrap().at_ms;
    while w.clock.now() < end + 59 * MIN {
        w.clock.advance(MIN);
        lp.round(c).await;
        assert_eq!(
            w.mux.launches().len(),
            before,
            "relaunched inside the window"
        );
    }
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(c).await;
    }
    assert_eq!(
        w.mux.launches().len(),
        before + 1,
        "the suppression did not expire"
    );
}

#[tokio::test]
async fn a_task_aged_before_the_launch_starts_no_lead_inside_the_window_after_its_clean_end() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    // AB-5 crossed the threshold 20 minutes ago; it launches the lead.
    let aged_at = w.clock.now() - 20 * MIN;
    aged_demand(&w, aged_at, None);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert_eq!(w.mux.launches().len(), 1, "{did:?}");
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    lists_aged_and_suspends(&w, &mut lp, &c, aged_at).await;
    held_then_relaunched(&w, &mut lp, &c, 1).await;
}

/// The running lead writes its handoff doc, which lists AB-2 as still
/// waiting, and releases its lease 5 seconds later, a clean suspend; the
/// round classifies the end. The project's demand is then that listing
/// alone.
async fn lists_waiting_task_and_suspends(w: &World, lp: &mut L<'_>, c: &Config) {
    lists_and_suspends(w, lp, c, &["AB-2".to_string()]).await;
}

/// As [`lists_waiting_task_and_suspends`], with the handoff listing
/// `tasks`.
async fn lists_and_suspends(w: &World, lp: &mut L<'_>, c: &Config, tasks: &[String]) {
    w.doc_written("handoffs/lead-2026-12-29");
    let doc_at = w.clock.now();
    w.clock.advance(5_000);
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    lp.round(c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    w.server.set("AB", |d| {
        d.needed = true;
        d.reasons = tasks
            .iter()
            .map(|t| Reason {
                kind: "ready_dispatch".into(),
                task: t.clone(),
                since: doc_at,
            })
            .collect();
    });
}

/// A simulated UTC day with the default limits (AB-4867): the day's first
/// lead is launched for a review at 00:10, and each lead runs 20 minutes,
/// lists `list(n)` (the `n`th lead of the day, from 0) and suspends clean.
/// An owner answers at 20:00; the lead launched after it applies the
/// answer. Returns the launch times, the end times and the answer's time.
async fn a_day_of_lists(list: impl Fn(usize) -> Vec<String>) -> (Vec<i64>, Vec<i64>, i64) {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    let day = (T0.div_euclid(state::DAY_MS) + 1) * state::DAY_MS;
    w.clock.set(day + 10 * MIN);
    launched(&w, &mut lp, &c).await;
    let mut starts = vec![w.clock.now()];
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lp.round(&c).await;
    lists_and_suspends(&w, &mut lp, &c, &list(0)).await;
    let mut ends = vec![w.pd("AB").last_end().unwrap().at_ms];
    let answer_at = day + 20 * 60 * MIN;
    let mut answered = false;
    let mut row_seen = false;
    while w.clock.now() < day + state::DAY_MS - MIN {
        w.clock.advance(MIN);
        if !answered && w.clock.now() >= answer_at {
            answered = true;
            w.server.set("AB", |d| {
                d.reasons.push(Reason {
                    kind: "owner_answered".into(),
                    task: "AB-3".into(),
                    since: answer_at,
                })
            });
        }
        let n = w.mux.launches().len();
        lp.round(&c).await;
        if (answer_at - MIN..answer_at).contains(&w.clock.now()) {
            row_seen = true;
            // Every reason is the last lead's own listing, and the row of
            // `leads` does not blame an expired suppression alone.
            let row = super::cli::list(&c, w.tmp.path(), w.clock.now());
            assert!(row.contains("the day's last launch is kept"), "{row}");
            assert!(
                row.contains("or a task the last lead's handoff lists"),
                "{row}"
            );
        }
        if w.mux.launches().len() > n {
            starts.push(w.clock.now());
            w.lead_claims("AB");
            w.clock.advance(20 * MIN);
            lp.round(&c).await;
            if answered {
                w.server
                    .set("AB", |d| d.reasons.retain(|r| r.kind != "owner_answered"));
            }
            lists_and_suspends(&w, &mut lp, &c, &list(starts.len() - 1)).await;
            ends.push(w.pd("AB").last_end().unwrap().at_ms);
        }
    }
    assert!(
        row_seen,
        "a session ran across the minute before the answer"
    );
    let hm = |t: i64| crate::leads::rfc3339(t)[11..16].to_string();
    eprintln!(
        "launches {:?}, ends {:?}",
        starts.iter().map(|t| hm(*t)).collect::<Vec<_>>(),
        ends.iter().map(|t| hm(*t)).collect::<Vec<_>>()
    );
    (starts, ends, answer_at)
}

/// The day's launches of [`a_day_of_lists`]: the cap is reached only by
/// the answer's launch, on its first passes.
fn the_answer_takes_the_last_launch(starts: &[i64], answer_at: i64) {
    assert_eq!(starts.len(), 6, "the cap, the last for the answer");
    assert!(starts[..5].iter().all(|s| *s < answer_at));
    assert!(starts[5] >= answer_at && starts[5] <= answer_at + 2 * MIN);
}

/// AB-4867: two tasks, each left waiting and listed by every other lead.
/// Each listing is a task the lead was not launched for, so it starts the
/// next lead after the cooldown, but it does not take the day's last
/// launch: the cap less one is spent by about 03:00 and the 20:00 answer
/// still launches, as on main.
#[tokio::test]
async fn two_tasks_listed_alternately_leave_the_last_launch_to_an_answer() {
    let (starts, ends, answer_at) =
        a_day_of_lists(|n| vec![if n % 2 == 0 { "AB-2" } else { "AB-4" }.to_string()]).await;
    // Each listing is news: the cooldown, not the window.
    for i in 1..5 {
        assert!(
            starts[i] <= ends[i - 1] + 32 * MIN,
            "launch {i} waited the window"
        );
    }
    the_answer_takes_the_last_launch(&starts, answer_at);
}

/// AB-4867: each lead promotes and lists a task never listed before. The
/// same as [`two_tasks_listed_alternately_leave_the_last_launch_to_an_answer`].
#[tokio::test]
async fn a_new_task_listed_each_session_leaves_the_last_launch_to_an_answer() {
    let (starts, ends, answer_at) = a_day_of_lists(|n| vec![format!("AB-{}", 10 + n)]).await;
    for i in 1..5 {
        assert!(
            starts[i] <= ends[i - 1] + 32 * MIN,
            "launch {i} waited the window"
        );
    }
    the_answer_takes_the_last_launch(&starts, answer_at);
}

/// AB-4867: a launch records every task the demand names, held reasons
/// included, not only those that launched it. Here an owner's answer
/// launches the lead while the last lead's listing of a task it was
/// launched for is held: the new lead is launched for both, so its own
/// listing of AB-2 is held too.
#[tokio::test]
async fn a_launch_records_the_tasks_of_held_reasons_too() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched_listing(&w, &mut lp, &c, &["AB-2"]).await;
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lp.round(&c).await;
    lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
    let end = w.pd("AB").last_end().unwrap().at_ms;
    w.clock.advance(30 * MIN);
    w.server.set("AB", |d| {
        d.reasons.push(Reason {
            kind: "owner_answered".into(),
            task: "AB-3".into(),
            since: end + MIN,
        })
    });
    let n = w.mux.launches().len();
    for _ in 0..2 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert_eq!(w.mux.launches().len(), n + 1);
    assert!(w.clock.now() < end + 60 * MIN, "inside the window");
    assert_eq!(
        w.pd("AB").current().unwrap().launched_for,
        Some(vec!["AB-2".to_string(), "AB-3".to_string()])
    );
}

/// AB-4263's cost, simulated over a UTC day at the service's 60 s pass
/// with the default limits: one task stays waiting all day, and each lead
/// lists it again in its handoff and suspends clean after 20 minutes. The
/// listing launches a lead once per window (60 minutes after each end,
/// plus the two debounce passes), at most `max_sessions_per_day` less one
/// (5) times a day, and an owner's answer late that day still launches the
/// sixth.
#[tokio::test]
async fn a_task_listed_all_day_launches_once_per_window_and_an_answer_still_launches() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    let day = (T0.div_euclid(state::DAY_MS) + 1) * state::DAY_MS;
    // Yesterday's last lead ran for a review and for AB-2, listed by the
    // lead before it, and left AB-2 listed (AB-4867: a listing the lead
    // was launched for is held).
    w.clock.set(day - 60 * MIN);
    launched_listing(&w, &mut lp, &c, &["AB-2"]).await;
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
    let mut ends = vec![w.pd("AB").last_end().unwrap().at_ms];
    let mut starts = vec![];
    let answer_at = day + 20 * 60 * MIN;
    let mut answered = false;
    let reserve_line = "demand, no launch: max_sessions_per_day less one reached: the last \
                        launch of the day is kept for new demand";
    let reserve_row = "the day's last launch is kept for new demand until";
    let mut reserve_said = vec![];
    let mut reserve_rows = vec![];
    while w.clock.now() < day + state::DAY_MS - MIN {
        w.clock.advance(MIN);
        if !answered && w.clock.now() >= answer_at {
            answered = true;
            w.server.set("AB", |d| {
                d.reasons.push(Reason {
                    kind: "owner_answered".into(),
                    task: "AB-3".into(),
                    since: answer_at,
                })
            });
        }
        let n = w.mux.launches().len();
        let did = lp.round(&c).await;
        let said = did.iter().any(|l| l.contains(reserve_line));
        if said {
            reserve_said.push(w.clock.now());
        }
        let row = super::cli::list(&c, w.tmp.path(), w.clock.now());
        if row.contains(reserve_row) {
            reserve_rows.push(w.clock.now());
        }
        if w.mux.launches().len() > n {
            // The launch line says the listing's suppression expired, and
            // for the answer's launch that a newer reason stands beside it.
            let l = did.iter().find(|l| l.contains("launched session")).unwrap();
            assert!(l.contains("presumed to have handled expired at"), "{l}");
            assert_eq!(l.contains(", beside newer ones"), answered, "{l}");
            starts.push(w.clock.now());
            w.lead_claims("AB");
            w.clock.advance(20 * MIN);
            lp.round(&c).await;
            if answered {
                // This lead applies the answer.
                w.server
                    .set("AB", |d| d.reasons.retain(|r| r.kind != "owner_answered"));
            }
            lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
            ends.push(w.pd("AB").last_end().unwrap().at_ms);
        }
    }
    let hm = |t: i64| crate::leads::rfc3339(t)[11..16].to_string();
    eprintln!(
        "launches {:?}, ends {:?}",
        starts.iter().map(|t| hm(*t)).collect::<Vec<_>>(),
        ends.iter().map(|t| hm(*t)).collect::<Vec<_>>()
    );
    assert_eq!(starts.len(), 6, "5 for the listing and 1 for the answer");
    for (i, s) in starts[..5].iter().enumerate() {
        // Each listing launch comes past the window after the last end,
        // within the two debounce passes: once per window, no more.
        assert!(*s >= ends[i] + 60 * MIN, "launch {i} inside the window");
        assert!(*s <= ends[i] + 62 * MIN, "launch {i} late");
        assert!(*s < answer_at);
    }
    // The answer takes the day's sixth launch on its first pass: the
    // expired listing beside it is already past start_after_minutes and
    // the debounce.
    assert!(starts[5] >= answer_at && starts[5] <= answer_at + 2 * MIN);
    assert_eq!(w.pd("AB").launches().today(starts[5]), 6);
    // The reserve binds from the sixth listing pass past the window to the
    // answer, about 13 hours, and is said on its first pass and then once
    // in FILTERED_DEMAND_LOG_EVERY, not on each (AB-4263).
    let first = reserve_rows[0];
    let passes = reserve_rows.len() as u32;
    assert!(
        first > ends[5] + 60 * MIN && first < answer_at,
        "{}",
        hm(first)
    );
    assert!(passes > 10 * FILTERED_DEMAND_LOG_EVERY, "{passes}");
    assert_eq!(reserve_said[0], first);
    assert_eq!(
        reserve_said.len() as u32,
        passes.div_ceil(FILTERED_DEMAND_LOG_EVERY)
    );
    // `leads` says so in the project's row, until the answer's launch.
    assert!(reserve_rows.iter().all(|t| *t < starts[5]));
    assert_eq!(*reserve_rows.last().unwrap(), starts[5] - MIN);
}

const RESERVE_ROW: &str = "the day's last launch is kept for new demand until";
const RESERVE_LINE: &str = "AB: demand, no launch: max_sessions_per_day less one reached";

/// AB at the day's reserve without a day of passes (AB-4676): 5 of its 6
/// launches today, a clean end 90 minutes ago, and one reason from before
/// that lead's launch, whose suppression has expired. Runs the two passes
/// of the debounce; the second holds the launch back and says so.
async fn at_the_reserve(w: &World, lp: &mut L<'_>, c: &Config) {
    let now = w.clock.now();
    let pd = w.pd("AB");
    pd.set_launches(&state::Launches {
        times_ms: (1..=5).map(|i| now - (100 + i) * MIN).collect(),
    })
    .unwrap();
    pd.set_last_end(&LastEnd {
        at_ms: now - 90 * MIN,
        clean: true,
        session: "s".into(),
        reason: None,
        started_ms: Some(now - 110 * MIN),
        launched_for: None,
    })
    .unwrap();
    w.demand("AB", 120 * MIN);
    lp.round(c).await;
    assert!(pd.reserve(w.clock.now()).is_none());
    w.clock.advance(MIN);
    let did = lp.round(c).await;
    assert!(did.iter().any(|l| l.contains(RESERVE_LINE)), "{did:?}");
    assert!(w.mux.launches().is_empty());
}

/// AB-4676: the reserve row of `leads` is not shown for a project the
/// launch pass skips: with `[leads]` off, for a project that is not listed
/// or is listed with `enabled = false`, and for one the owner disabled; nor
/// while a session runs. The record ends at the next UTC midnight, and is
/// not shown from then on.
#[tokio::test]
async fn the_reserve_row_is_not_shown_for_a_project_the_launch_pass_skips() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    at_the_reserve(&w, &mut lp, &c).await;
    let sd = w.tmp.path();
    let now = w.clock.now();
    let r = w.pd("AB").reserve(now).unwrap();
    let midnight = (now.div_euclid(state::DAY_MS) + 1) * state::DAY_MS;
    assert_eq!(r.until_ms, midnight);
    assert!(midnight - now < state::DAY_MS);
    assert!(super::cli::list(&c, sd, now).contains(RESERVE_ROW));

    let off = cfg(&AB.replace("enabled = true", "enabled = false"));
    let unlisted = cfg("[leads]\nenabled = true\n[leads.projects.CD]\nrepo = \"/src/cd\"\n");
    let listed_off = cfg(&format!("{AB}enabled = false\n"));
    assert!(listed_off.leads.project("AB").is_some_and(|p| !p.enabled()));
    for (what, c) in [
        ("off", &off),
        ("unlisted", &unlisted),
        ("listed off", &listed_off),
    ] {
        let s = super::cli::list(c, sd, now);
        assert!(!s.contains(RESERVE_ROW), "{what}: {s}");
    }
    w.pd("AB").set_disabled(Some("the owner said so")).unwrap();
    assert!(!super::cli::list(&c, sd, now).contains(RESERVE_ROW));
    w.pd("AB").set_disabled(None).unwrap();
    assert!(super::cli::list(&c, sd, now).contains(RESERVE_ROW));

    w.pd("AB")
        .set_current(Some(&Current {
            session: "s2".into(),
            started_ms: now,
            argv: vec![],
            client: "client-1".into(),
            subscription: None,
            subscription_reason: None,
            profile: None,
            converted: true,
            launched_for: None,
            wind_down: None,
            exit_sent_ms: None,
            suspend_nudge_ms: None,
            lost_lease_exit_ms: None,
            unit: None,
            ended: None,
        }))
        .unwrap();
    assert!(!super::cli::list(&c, sd, now).contains(RESERVE_ROW));
    w.pd("AB").set_current(None).unwrap();

    assert!(super::cli::list(&c, sd, midnight - 1).contains(RESERVE_ROW));
    assert!(!super::cli::list(&c, sd, midnight).contains(RESERVE_ROW));
}

/// AB-4676: with leads turned off in the project's settings on the server,
/// which still lists its reasons, the next round removes the record, so the
/// row does not promise a launch to new demand.
#[tokio::test]
async fn the_reserve_goes_when_the_server_turns_leads_off() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    at_the_reserve(&w, &mut lp, &c).await;
    w.server.set("AB", |d| d.settings.enabled = false);
    w.clock.advance(MIN);
    lp.round(&c).await;
    let now = w.clock.now();
    assert!(w.pd("AB").reserve(now).is_none());
    assert!(!super::cli::list(&c, w.tmp.path(), now).contains(RESERVE_ROW));
}

/// AB-4676: a restart keeps the reserve's `since`: the new loop's first
/// pass waits on the debounce while the reserve still binds, and leaves the
/// record as it is.
#[tokio::test]
async fn a_restart_keeps_the_reserve_since() {
    let w = World::new();
    let c = cfg(AB);
    {
        let mut lp = w.lp();
        at_the_reserve(&w, &mut lp, &c).await;
    }
    let r = w.pd("AB").reserve(w.clock.now()).unwrap();
    let mut lp = w.lp();
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert_eq!(w.pd("AB").reserve(w.clock.now()), Some(r.clone()));
    }
    assert!(w.mux.launches().is_empty());
}

/// AB-4676: the reserve's line is said once per 60 passes that it holds
/// back, though another gate's wait comes between them; once
/// the reserve stops binding (the demand went), its record goes, and the
/// next reserve is said on its first pass.
#[tokio::test]
async fn the_reserve_line_keeps_its_hourly_count_across_other_waits() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    at_the_reserve(&w, &mut lp, &c).await;
    let r = w.pd("AB").reserve(w.clock.now()).unwrap();
    let mut said = 0;
    for i in 0..60 {
        w.server.set("AB", |d| d.capable = i % 2 == 1);
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        said += did.iter().filter(|l| l.contains(RESERVE_LINE)).count();
        assert_eq!(
            w.pd("AB").reserve(w.clock.now()),
            Some(r.clone()),
            "pass {i}"
        );
    }
    assert_eq!(said, 0, "said on the first pass only");

    // The demand goes: the reserve no longer binds.
    let mut reasons = vec![];
    w.server
        .set("AB", |d| reasons = std::mem::take(&mut d.reasons));
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").reserve(w.clock.now()).is_none());
    w.server.set("AB", |d| d.reasons = reasons.clone());
    let mut first = None;
    for i in 0..3 {
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        if first.is_none() && did.iter().any(|l| l.contains(RESERVE_LINE)) {
            first = Some(i);
        }
    }
    assert_eq!(first, Some(1), "said again once the debounce passed");
    let r2 = w.pd("AB").reserve(w.clock.now()).unwrap();
    assert!(r2.since_ms > r.since_ms);
}

/// AB-4867's cost beside AB-4263's, over the same simulated UTC day: the
/// day's first lead, launched for a review, lists AB-2 for the first time,
/// so AB-2 starts the next lead after the 30-minute cooldown rather than
/// the 60-minute window. That lead is launched for AB-2 and every lead
/// after it lists it again, so from then on AB-2 launches once per window,
/// as in
/// [`a_task_listed_all_day_launches_once_per_window_and_an_answer_still_launches`],
/// and the reserve still keeps the day's sixth launch for the answer: 6
/// launches, the same as there.
#[tokio::test]
async fn a_task_listed_first_today_costs_no_more_launches_than_one_listed_all_day() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    let day = (T0.div_euclid(state::DAY_MS) + 1) * state::DAY_MS;
    w.clock.set(day + 10 * MIN);
    launched(&w, &mut lp, &c).await;
    let mut starts = vec![w.clock.now()];
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lp.round(&c).await;
    lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
    let mut ends = vec![w.pd("AB").last_end().unwrap().at_ms];
    let answer_at = day + 20 * 60 * MIN;
    let mut answered = false;
    while w.clock.now() < day + state::DAY_MS - MIN {
        w.clock.advance(MIN);
        if !answered && w.clock.now() >= answer_at {
            answered = true;
            w.server.set("AB", |d| {
                d.reasons.push(Reason {
                    kind: "owner_answered".into(),
                    task: "AB-3".into(),
                    since: answer_at,
                })
            });
        }
        let n = w.mux.launches().len();
        lp.round(&c).await;
        if w.mux.launches().len() > n {
            starts.push(w.clock.now());
            w.lead_claims("AB");
            w.clock.advance(20 * MIN);
            lp.round(&c).await;
            if answered {
                w.server
                    .set("AB", |d| d.reasons.retain(|r| r.kind != "owner_answered"));
            }
            lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
            ends.push(w.pd("AB").last_end().unwrap().at_ms);
        }
    }
    let hm = |t: i64| crate::leads::rfc3339(t)[11..16].to_string();
    eprintln!(
        "launches {:?}, ends {:?}",
        starts.iter().map(|t| hm(*t)).collect::<Vec<_>>(),
        ends.iter().map(|t| hm(*t)).collect::<Vec<_>>()
    );
    assert_eq!(
        starts.len(),
        6,
        "1 for the review, 4 for AB-2, 1 for the answer"
    );
    // The first listing is news: the cooldown, not the window.
    assert!(starts[1] >= ends[0] + 30 * MIN && starts[1] <= ends[0] + 32 * MIN);
    // Each relisting after it waits the window.
    for i in 2..5 {
        assert!(
            starts[i] >= ends[i - 1] + 60 * MIN,
            "launch {i} inside the window"
        );
        assert!(starts[i] < answer_at);
    }
    assert!(starts[5] >= answer_at && starts[5] <= answer_at + 2 * MIN);
    assert_eq!(w.pd("AB").launches().today(starts[5]), 6);
}

/// AB-4263: the suppression's log line names its expiry; the launch at
/// expiry says the suppression expired. The shape of a suspend whose own
/// handoff doc dates every listed task a few seconds before its release.
#[tokio::test]
async fn the_suppression_line_names_its_expiry_and_the_launch_says_it_expired() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    // Launched for the 7 listed tasks too (AB-4867).
    let tasks: Vec<String> = (2..9).map(|n| format!("AB-{n}")).collect();
    let tasks: Vec<&str> = tasks.iter().map(String::as_str).collect();
    launched_listing(&w, &mut lp, &c, &tasks).await;
    let session = w.pd("AB").current().unwrap().session;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.doc_written("handoffs/lead-2026-12-30");
    let doc_at = w.clock.now();
    w.server.set("AB", |d| {
        d.reasons = (2..10)
            .map(|n| Reason {
                kind: if n == 9 { "review" } else { "ready_dispatch" }.into(),
                task: format!("AB-{n}"),
                since: if n == 9 {
                    T0 - 30 * MIN
                } else {
                    doc_at - 5_000
                },
            })
            .collect()
    });
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    // The round that classifies the end says it.
    let did = lp.round(&c).await;
    let end = w.pd("AB").last_end().unwrap().at_ms;
    let want = format!(
        "all 8 server demand reason(s) predate the last clean-ended session's launch at {} \
         (ready_dispatch for a task it was launched for: its end at {}); suppressed, \
         expires at {}",
        crate::leads::rfc3339(T0 + MIN),
        crate::leads::rfc3339(end),
        crate::leads::rfc3339(end + 60 * MIN)
    );
    assert!(did.iter().any(|l| l.contains(&want)), "{want}\n{did:?}");
    let mut launched_line = None;
    while launched_line.is_none() && w.clock.now() < end + 63 * MIN {
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        launched_line = did.into_iter().find(|l| l.contains("launched session"));
    }
    let l = launched_line.expect("no launch past the window");
    assert!(w.clock.now() >= end + 60 * MIN, "{l}");
    let want = format!(
        "; the suppression of 8 demand reason(s) the clean-ended session {session} was \
         presumed to have handled expired at {}",
        crate::leads::rfc3339(end + 60 * MIN)
    );
    assert!(l.contains(&want), "{want}\n{l}");
}

/// AB-4263: the loop reads `[leads] stale_demand_minutes`: with 15, a
/// reason held back after a clean end launches a lead 15 minutes after it,
/// not 60.
#[tokio::test]
async fn the_loop_expires_the_suppression_after_the_configured_window() {
    let w = World::new();
    let mut lp = w.lp();
    // A short min_gap_minutes, so that the window is the bound.
    let c = cfg(&format!(
        "{}min_gap_minutes = 5\n",
        AB.replace(
            "enabled = true\n",
            "enabled = true\nstale_demand_minutes = 15\n"
        )
    ));
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    let end = w.pd("AB").last_end().unwrap().at_ms;
    let want = format!(
        "suppressed, expires at {}",
        crate::leads::rfc3339(end + 15 * MIN)
    );
    assert!(did.iter().any(|l| l.contains(&want)), "{want}\n{did:?}");
    let n = w.mux.launches().len();
    while w.mux.launches().len() == n && w.clock.now() < end + 63 * MIN {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert!(w.mux.launches().len() > n, "no launch past the window");
    let after = (w.clock.now() - end) / MIN;
    assert!(
        (15..=17).contains(&after),
        "launched {after} minutes after the end"
    );
}

/// AB-4676: with a window past the clock's range (a huge
/// `stale_demand_minutes`), the filtered line says the suppression does not
/// expire rather than print `i64::MAX` as a time.
#[tokio::test]
async fn a_huge_window_is_logged_as_not_expiring() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(&AB.replace(
        "enabled = true\n",
        &format!("enabled = true\nstale_demand_minutes = {}\n", i64::MAX),
    ));
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(
        did.iter()
            .any(|l| l.ends_with("; suppressed, does not expire")),
        "{did:?}"
    );
    assert!(!did.iter().any(|l| l.contains("expires at")), "{did:?}");
}

/// AB-4263: the keeps-dying notice leaves the listing of `leads` once the
/// gate no longer binds: after `leads reset`, and while a session of the
/// project's own runs.
#[tokio::test]
async fn reset_or_a_running_session_clears_the_keeps_dying_notice_from_the_listing() {
    let w = World::new();
    let c = cfg(AB);
    let sd = w.tmp.path();
    let notice = "the automatic lead for AB died 3 times in a row; no more launches until";
    let dying = || {
        w.pd("AB")
            .set_deaths(&Deaths {
                count: 3,
                ..Default::default()
            })
            .unwrap();
        set_notice(
            sd,
            "AB",
            "keeps-dying",
            Some(&format!("{notice} the owner answers")),
            0,
        );
    };
    dying();
    assert!(super::cli::list(&c, sd, w.clock.now()).contains(notice));
    // `leads reset` clears it, through the CLI.
    let a = <super::cli::Args as clap::Parser>::parse_from([
        "leads",
        "--state-dir",
        sd.to_str().unwrap(),
        "reset",
        "AB",
    ]);
    super::cli::run(a).unwrap();
    // The reset itself removes it, before any listing could.
    assert!(read_notices(sd).is_empty());
    assert!(!super::cli::list(&c, sd, w.clock.now()).contains(notice));
    assert!(read_notices(sd).is_empty());
    // A reset that cleared only the death count (an older client's) too.
    dying();
    w.pd("AB").set_deaths(&Deaths::default()).unwrap();
    assert!(!super::cli::list(&c, sd, w.clock.now()).contains(notice));
    assert!(read_notices(sd).is_empty());
    // A running session hides it; once the session is gone, it shows
    // again while the count still stops launches.
    dying();
    w.pd("AB")
        .set_current(Some(&Current {
            session: "s".into(),
            started_ms: w.clock.now(),
            argv: vec![],
            client: "client-1".into(),
            subscription: None,
            subscription_reason: None,
            profile: None,
            converted: true,
            launched_for: None,
            wind_down: None,
            exit_sent_ms: None,
            suspend_nudge_ms: None,
            lost_lease_exit_ms: None,
            unit: None,
            ended: None,
        }))
        .unwrap();
    assert!(!super::cli::list(&c, sd, w.clock.now()).contains(notice));
    assert!(
        !crate::leads::current_notices(sd, w.clock.now())
            .iter()
            .any(|n| n.kind == "keeps-dying")
    );
    w.pd("AB").set_current(None).unwrap();
    assert!(super::cli::list(&c, sd, w.clock.now()).contains(notice));
}

#[tokio::test]
async fn fully_filtered_demand_is_said_once_in_sixty_passes_not_on_each() {
    let w = World::new();
    let mut lp = w.lp();
    // A window longer than the passes below, so the reason stays held.
    let c = cfg(&AB.replace(
        "enabled = true\n",
        "enabled = true\nstale_demand_minutes = 600\n",
    ));
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    // The classification pass already filters the reason the lead was
    // launched for, which the server still reports, and says so once.
    let did = lp.round(&c).await;
    // It names both boundaries: a `ready_dispatch` for a task the session
    // was launched for is filtered by the end.
    let e = w.pd("AB").last_end().unwrap();
    let want = format!(
        "all 1 server demand reason(s) predate the last clean-ended \
         session's launch at {} (ready_dispatch for a task it was launched for: its end \
         at {})",
        crate::leads::rfc3339(e.started_ms.unwrap()),
        crate::leads::rfc3339(e.at_ms)
    );
    assert!(did.iter().any(|l| l.contains(&want)), "{did:?}");
    // The next 2 * FILTERED_DEMAND_LOG_EVERY passes repeat it twice.
    let mut said = 0;
    for _ in 0..2 * FILTERED_DEMAND_LOG_EVERY {
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        said += did.iter().filter(|l| l.contains("predate")).count();
    }
    assert_eq!(said, 2);
    assert!(!w.mux.exists("AB"), "a filtered reason never launches");
    // A reason newer than the launch ends the silence.
    w.demand("AB", 15 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
}

#[tokio::test]
async fn a_death_backs_off_records_usage_releases_and_says_so_in_the_next_prompt() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    lp.round(&c).await;
    let s = w.pd("AB").current().unwrap().session;
    w.mux.with("AB", |p| p.dead = Some(Some(1)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("exit status 1")), "{did:?}");
    assert!(!did.iter().any(|l| l.contains("OOM")), "{did:?}");
    assert_eq!(
        w.pd("AB").last_end().unwrap().reason.as_deref(),
        Some("exit status 1")
    );
    assert!(w.server.called(&format!("record_usage AB {s}")));
    assert!(w.server.called(&format!("release AB {s}")));
    let d = w.pd("AB").deaths();
    assert_eq!(d.count, 1);
    assert_eq!(d.next_ms, Some(w.clock.now() + 30 * MIN));
    w.server.set("AB", |d| d.lead_lease = None);
    w.clock.advance(29 * MIN);
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "within the backoff");
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
    assert!(
        w.mux.launches()[1]
            .argv
            .last()
            .unwrap()
            .contains("died without a handoff")
    );
}

#[tokio::test]
async fn three_deaths_stop_launches_and_ask_the_owner_whose_answer_is_applied() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    w.pd("AB")
        .set_deaths(&Deaths {
            count: 2,
            next_ms: None,
            ..Default::default()
        })
        .unwrap();
    launched(&w, &mut lp, &c).await;
    w.mux.with("AB", |p| p.dead = Some(Some(1)));
    let did = lp.round(&c).await;
    assert_eq!(w.pd("AB").deaths().count, 3, "{did:?}");
    assert!(
        w.server
            .called("owner_task AB automatic lead for AB keeps dying")
    );
    assert!(w.server.called("ask_owner AB-99 decision disable"));
    assert_eq!(w.pd("AB").asked().unwrap().question, "AB-99#q1");
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind == "keeps-dying")
    );
    // No launch, at any time, and the question is asked once.
    w.clock.advance(600 * MIN);
    w.server.set("AB", |d| {
        d.client_questions = vec![Question {
            id: "AB-99#q1".into(),
            state: "open".into(),
            answer: None,
            answer_note: None,
        }]
    });
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"));
    assert_eq!(
        w.server
            .calls()
            .iter()
            .filter(|c| c.starts_with("ask_owner"))
            .count(),
        1
    );
    // The owner answers reset.
    w.server.set("AB", |d| {
        d.client_questions[0].state = "answered".into();
        d.client_questions[0].answer = Some("reset".into());
    });
    lp.round(&c).await;
    assert!(w.server.called("apply_answer AB-99#q1 the client reset"));
    assert_eq!(w.pd("AB").deaths().count, 0);
    assert!(w.pd("AB").asked().is_none());
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
}

#[tokio::test]
async fn a_disable_answer_disables_the_project_on_this_client() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    let pd = w.pd("AB");
    pd.set_deaths(&Deaths {
        count: 3,
        next_ms: None,
        ..Default::default()
    })
    .unwrap();
    pd.set_asked(Some(&state::Asked {
        task: "AB-99".into(),
        question: "AB-99#q1".into(),
    }))
    .unwrap();
    w.demand("AB", 20 * MIN);
    w.server.set("AB", |d| {
        d.client_questions = vec![Question {
            id: "AB-99#q1".into(),
            state: "answered".into(),
            answer: Some("disable".into()),
            answer_note: None,
        }]
    });
    lp.round(&c).await;
    assert!(pd.disabled().is_some());
    assert!(w.server.called("apply_answer AB-99#q1 the client disabled"));
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"));
    assert!(!w.server.called("ask_owner"), "disabled: not asked again");
    pd.reset().unwrap();
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
}

#[tokio::test]
async fn a_session_that_never_claims_the_lease_is_killed_as_died_after_3_minutes() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.server.set("AB", |d| {
        d.lead_lease = Some(Lease {
            session: "x".into(),
            holder: "h".into(),
            client: Some("client-1".into()),
            reserved: true,
        })
    });
    w.clock.advance(2 * MIN);
    lp.round(&c).await;
    assert!(w.mux.exists("AB"));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(
        did.iter()
            .any(|l| l.contains("did not claim the lead lease"))
    );
    assert_eq!(w.pd("AB").deaths().count, 1);
}

/// The bottom of the screen of a Claude Code 2.1.358 session at the Chrome
/// dialog, as `tmux capture-pane` showed it in a fresh profile.
const CHROME_DIALOG: &str = "\
  Claude in Chrome extension detected
  Claude will use your Chrome browser by default — navigating sites, filling forms, and capturing
  ❯ No, keep browser tools off
    Yes, use my browser
  enter to confirm · esc to keep browser tools off
";

#[tokio::test]
async fn a_lead_stopped_at_an_unknown_prompt_asks_the_owner_after_one_death() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.mux.with("AB", |p| p.screen = CHROME_DIALOG.into());
    w.clock.advance(3 * MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(
        did.iter().any(|l| l.contains("interactive prompt")),
        "{did:?}"
    );
    let d = w.pd("AB").deaths();
    assert!(d.at_prompt, "{d:?}");
    assert_eq!(d.count, MAX_DEATHS, "a relaunch would meet the same prompt");

    // The owner is asked at once, with the screen, under its own title.
    lp.round(&c).await;
    assert!(
        w.server.called(
            "owner_task AB automatic lead for AB stopped at a prompt the preflight does not know"
        ),
        "{:?}",
        w.server.calls()
    );
    assert!(w.server.called("ask_owner AB-99 decision reset"));
    assert!(
        !w.server
            .called("owner_task AB automatic lead for AB keeps dying")
    );
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter()
            .any(|n| n.kind == "keeps-dying" && n.message.contains("prompt")),
        "{n:?}"
    );
    w.clock.advance(600 * MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.launches().len(), 1, "no relaunch before the answer");
}

/// The bottom of the screen of a Claude Code session on a spent
/// subscription: the CLI's limit lines as the incident of AB-4996 showed
/// them. The prompt line and the rules around the input are made up.
const LIMIT_BANNER: &str = "\
> Read the lead handoff and carry on.
  \u{23bf}  You've hit your weekly limit \u{b7} resets 8am (UTC)
\u{2237} Usage limit reached \u{b7} set to continue automatically at 8am
\u{2500}\u{2500}\u{2500}\u{2500}
>
\u{2500}\u{2500}\u{2500}\u{2500}
  \u{26a0} Usage limit reached \u{b7} limit resets 8am
    Continuing automatically at 8am \u{b7} esc to cancel \u{b7} /usage-credits to continue now
";

/// [`AB_BUDGET`] with `automatic_share` 1.
fn whole_share() -> Config {
    cfg(&AB_BUDGET.replace(
        "[subscriptions.anthropic]\n",
        "[subscriptions.anthropic]\nautomatic_share = 1.0\n",
    ))
}

/// Keep demand on AB and run rounds until its next lead is launched.
async fn relaunched(w: &World, lp: &mut L<'_>, c: &Config) {
    for _ in 0..24 * 12 {
        w.demand("AB", 20 * MIN);
        lp.round(c).await;
        if w.mux.exists("AB") {
            return;
        }
        w.clock.advance(5 * MIN);
    }
    panic!("no relaunch within a day: {:?}", w.pd("AB").deaths());
}

/// The running lead sits at `screen` until the claim deadline kills it.
/// Returns the death's line.
async fn killed_showing(w: &World, lp: &mut L<'_>, c: &Config, screen: &str) -> String {
    w.mux.with("AB", |p| p.screen = screen.into());
    w.clock.advance(3 * MIN);
    let did = lp.round(c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    did.iter()
        .find(|l| l.contains("died ("))
        .unwrap_or_else(|| panic!("{did:?}"))
        .clone()
}

fn limit_notices(w: &World) -> Vec<String> {
    current_notices(w.tmp.path(), w.clock.now())
        .into_iter()
        .filter(|n| n.kind == LIMIT_NOTICE)
        .map(|n| n.message)
        .collect()
}

fn asked_keeps_dying(w: &World) -> bool {
    w.server
        .called("owner_task AB automatic lead for AB keeps dying")
}

/// AB-4996: a lead killed at the claim deadline with its subscription's
/// usage-limit banner on its pane records a death that names the limit,
/// not the MCP tools, and that does not count toward the keeps-dying halt:
/// the cause is the subscription's state, not the lead's. `leads` says why
/// the next launch waits, and until when.
#[tokio::test]
async fn a_lead_killed_at_its_usage_limit_names_it_and_is_not_counted() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, None);
    let c = whole_share();
    launched(&w, &mut lp, &c).await;
    let died = killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
    assert!(
        died.contains("subscription anthropic's usage limit was hit")
            && died.contains("\"You've hit your weekly limit \u{b7} resets 8am (UTC)\"")
            && died.contains("not counted toward the keeps-dying halt"),
        "{died}"
    );
    assert!(
        !died.contains("MCP tools") && !died.contains("model call"),
        "{died}"
    );
    let reason = w.pd("AB").last_end().unwrap().reason.unwrap();
    assert!(
        reason.contains("subscription anthropic's usage limit was hit"),
        "{reason}"
    );
    let d = w.pd("AB").deaths();
    assert_eq!((d.count, d.limit_count), (0, 1), "{d:?}");
    assert!(!d.at_prompt, "{d:?}");
    let next = w.clock.now() + 30 * MIN;
    assert_eq!(d.next_ms, Some(next));
    assert_eq!(limit_notices(&w), Vec::<String>::new(), "one is no series");

    let wait = format!(
        "  backing off after 1 session(s) in a row stopped at the usage limit, next launch \
         not before {}\n",
        rfc3339(next)
    );
    let list = |at| super::cli::list(&c, w.tmp.path(), at);
    assert!(list(next - 1).contains(&wait), "{wait}: {}", list(next - 1));
    assert!(!list(next).contains("next launch not before"));
}

/// AB-4996: a broken lead whose pane only looks like the banner still
/// reaches the halt and the owner, after 7 launches: 4 uncounted, which
/// outlast a 5-hour window, and 3 counted, since the account reads as
/// unspent. From the second a notice names the subscription.
#[tokio::test]
async fn a_lead_with_a_false_limit_banner_reaches_the_halt() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, None);
    let c = whole_share();
    let first = w.clock.now();
    for (n, count) in [(1, 0), (2, 0), (3, 0), (4, 0), (5, 1), (6, 2), (7, 3)] {
        relaunched(&w, &mut lp, &c).await;
        let died = killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
        let d = w.pd("AB").deaths();
        assert_eq!((d.count, d.limit_count), (count, n), "{died}");
        assert_eq!(died.contains("not counted"), count == 0, "{died}");
        if count > 0 {
            assert!(
                died.contains("the account reads 10.0% of its weekly limit")
                    && died.contains(&format!("death {count} in a row")),
                "{died}"
            );
            assert!(w.clock.now() - first > 5 * 60 * MIN);
        }
        let notices = limit_notices(&w);
        assert_eq!(notices.len(), usize::from((2..7).contains(&n)), "{n}");
        for m in notices {
            assert!(
                m.contains(&format!("{n} automatic leads in a row for AB"))
                    && m.contains("subscription anthropic's usage limit"),
                "{m}"
            );
        }
        // The round that kills the lead also asks.
        assert_eq!(asked_keeps_dying(&w), n == 7, "{n}");
    }
    assert_eq!(w.mux.launches().len(), 7);
    w.clock.advance(600 * MIN);
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
    }
    assert_eq!(w.mux.launches().len(), 7, "halted");
}

/// AB-4996: a spent 5-hour window, which the weekly reading does not
/// show, costs 4 launches and no counted death; the first lead after the
/// window's reset works, and its clean end clears the series.
#[tokio::test]
async fn a_spent_five_hour_window_never_reaches_the_halt() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 60.0, None);
    let c = whole_share();
    relaunched(&w, &mut lp, &c).await;
    let resets = w.clock.now() + 5 * 60 * MIN;
    let screen = LIMIT_BANNER.replace("weekly", "session");
    while w.clock.now() < resets {
        let died = killed_showing(&w, &mut lp, &c, &screen).await;
        assert!(died.contains("You've hit your session limit"), "{died}");
        assert_eq!(w.pd("AB").deaths().count, 0);
        relaunched(&w, &mut lp, &c).await;
    }
    assert_eq!(w.pd("AB").deaths().limit_count, 4);
    assert_eq!(w.mux.launches().len(), 5, "4 stopped, and the one running");
    assert_eq!(limit_notices(&w).len(), 1);
    w.lead_claims("AB");
    lp.round(&c).await;
    assert!(limit_notices(&w).is_empty(), "a lead claimed its lease");
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert_eq!(w.pd("AB").deaths(), Deaths::default());
    assert!(read_notices(w.tmp.path()).is_empty());
    assert!(!asked_keeps_dying(&w));
}

/// AB-4996: with the account unreadable, or read as spent, the limit
/// deaths are never counted; the notice stays. An old reading that serves
/// failed reads is not evidence that the account is unspent now.
#[tokio::test]
async fn limit_deaths_on_a_spent_or_unreadable_account_are_never_counted() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, Some(w.clock.now() + 6 * 24 * 60 * MIN));
    let c = whole_share();
    for n in 1..=9 {
        relaunched(&w, &mut lp, &c).await;
        *reading.lock().unwrap() = None; // Every later read fails.
        killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
        let d = w.pd("AB").deaths();
        assert_eq!((d.count, d.limit_count), (0, n));
        assert_eq!(limit_notices(&w).len(), usize::from(n >= 2));
    }
    // The account reads as spent from the next launch on.
    relaunched(&w, &mut lp, &c).await;
    set_usage(&reading, 100.0, Some(w.clock.now() + 60 * MIN));
    killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
    let d = w.pd("AB").deaths();
    assert_eq!((d.count, d.limit_count), (0, 10));
    // 90% is not plainly unspent; just under it is, and counts.
    for (used, count) in [(90.0, 0), (89.9, 1)] {
        set_usage(&reading, used, Some(w.clock.now() + 6 * 24 * 60 * MIN));
        relaunched(&w, &mut lp, &c).await;
        killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
        assert_eq!(w.pd("AB").deaths().count, count, "{used}%");
    }
    assert!(!asked_keeps_dying(&w));
}

/// AB-4996: a death at the limit leaves the deaths counted before it and
/// an earlier, longer backoff; a death of another kind counts and ends the
/// series and its notice.
#[tokio::test]
async fn a_limit_death_keeps_the_count_and_a_longer_backoff() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, None);
    let c = whole_share();
    launched(&w, &mut lp, &c).await;
    let later = w.clock.now() + 300 * MIN;
    w.pd("AB")
        .set_deaths(&Deaths {
            count: 1,
            limit_count: 1,
            next_ms: Some(later),
            ..Default::default()
        })
        .unwrap();
    killed_showing(&w, &mut lp, &c, LIMIT_BANNER).await;
    let d = w.pd("AB").deaths();
    assert_eq!((d.count, d.limit_count), (1, 2));
    assert_eq!(d.next_ms, Some(later));
    assert_eq!(limit_notices(&w).len(), 1);
    let list = super::cli::list(&c, w.tmp.path(), w.clock.now());
    assert!(
        list.contains(
            "backing off after 1 death(s), 2 session(s) in a row stopped at the usage limit, \
             next launch not before"
        ),
        "{list}"
    );

    relaunched(&w, &mut lp, &c).await;
    killed_showing(&w, &mut lp, &c, "no banner").await;
    let d = w.pd("AB").deaths();
    assert_eq!((d.count, d.limit_count), (2, 0));
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .all(|n| n.kind != LIMIT_NOTICE)
    );
}

/// AB-4996: the banner is looked for before a dialog, which would stop the
/// launches at once.
#[tokio::test]
async fn a_limit_banner_beside_a_dialog_is_a_limit_death() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    let screen = format!("{LIMIT_BANNER}{CHROME_DIALOG}");
    let died = killed_showing(&w, &mut lp, &c, &screen).await;
    assert!(
        died.contains("the lead login's usage limit was hit"),
        "{died}"
    );
    let d = w.pd("AB").deaths();
    assert_eq!((d.count, d.limit_count, d.at_prompt), (0, 1, false));
}

/// AB-4996: the banner is one of Claude Code's own lines: its mark, at the
/// CLI's indent, and then the limit's text.
#[test]
fn the_usage_limit_banner_is_read_from_the_clis_own_lines() {
    use super::preflight::{Cli, usage_limit_banner};
    let read = |s: &str| usage_limit_banner(&Cli::Claude, s);
    let weekly = "You've hit your weekly limit \u{b7} resets 8am (UTC)";
    // The reply line is preferred to the footer below it.
    assert_eq!(read(LIMIT_BANNER).as_deref(), Some(weekly));
    for (screen, want) in [
        (format!("  \u{23bf}  {weekly}"), weekly),
        // The mark followed by a no-break space, and a curly apostrophe.
        (
            "  \u{23bf}\u{a0} You\u{2019}ve hit your session limit \u{b7} resets 3pm".into(),
            "You\u{2019}ve hit your session limit \u{b7} resets 3pm",
        ),
        (
            "  \u{23bf}  You've hit your monthly spend limit \u{b7} /usage-credits to raise it"
                .into(),
            "You've hit your monthly spend limit \u{b7} /usage-credits to raise it",
        ),
        // No reset part, but the CLI's own footer.
        (
            "  \u{23bf}  You've hit your limit\n  \u{26a0} Usage limit reached \u{b7} limit \
             resets 8am"
                .into(),
            "You've hit your limit",
        ),
        (
            "\u{2237} Usage limit reached \u{b7} set to continue automatically at 8am".into(),
            "Usage limit reached \u{b7} set to continue automatically at 8am",
        ),
        (
            "  \u{26a0} Usage limit reached \u{b7} limit resets 8am".into(),
            "Usage limit reached \u{b7} limit resets 8am",
        ),
    ] {
        assert_eq!(read(&screen).as_deref(), Some(want), "{screen}");
    }
    for other in [
        CHROME_DIALOG.to_string(),
        "done\n\u{2502} > \n".into(),
        // The lead's own sentence.
        format!("\u{25cf} The pane said \"{weekly}\", so I stopped."),
        format!("  {weekly}"),
        // A tool's own rate limit.
        "  \u{23bf}  API rate limit reached, resets at 14:00".into(),
        "  \u{23bf}  Error: usage limit reached. Your limit will reset at 3pm".into(),
        // A diff, a numbered source line and a doc's line.
        format!("     1755 +  \u{23bf}  {weekly}"),
        format!("  + \u{23bf}  {weekly}"),
        format!("- `\u{23bf} {weekly}`: the banner"),
        // A later line of a tool result that prints the banner.
        format!("  \u{23bf}  const LIMIT_BANNER\n     \u{23bf}  {weekly}"),
        "     \u{26a0} Usage limit reached \u{b7} limit resets 8am".into(),
        // A tool result that quotes the sentence, and no more.
        "  \u{23bf}  You've hit your weekly limit, says the pane".into(),
        "  \u{23bf}  You've hit your weekly limit".into(),
        // A warning before the limit, and a limit that stops no session.
        "  \u{23bf}  You've used 90% of your weekly limit \u{b7} resets 8am (UTC)".into(),
        "  \u{26a0} You've used 90% of your weekly limit \u{b7} resets 8am (UTC)".into(),
        "  \u{23bf}  You've hit your fast limit \u{b7} resets 3pm".into(),
    ] {
        assert_eq!(read(&other), None, "{other}");
    }
    assert_eq!(
        usage_limit_banner(&Cli::Other("codex".into()), LIMIT_BANNER),
        None
    );
}

/// AB-6546: the exact AB-6332 screen (with `\u{00a0}` after `⎿`), the
/// FERALLM-2475 menu-only screen (where the `⎿` line scrolled off), and
/// reset-time parsing.
#[test]
fn the_usage_limit_menu_and_reset_time_are_parsed() {
    use super::preflight::{Cli, usage_limit_banner, usage_limit_reset_ms};
    use chrono::{TimeZone, Utc};

    let ab_6332 = "\
  \u{23bf} \u{00a0}You've hit your weekly limit \u{b7} resets Jan 7, 8am (UTC)\n\
\n\
\u{2594}\u{2594}\u{2594}\u{2594}\n\
  What do you want to do?\n\
\n\
  \u{276f} 1. Stop and wait for limit to reset\n\
    2. Wait here, then continue automatically at Jan 7, 8am\n\
    3. Switch to usage credits\n\
\n\
  enter to confirm \u{b7} esc to cancel\n";
    assert_eq!(
        usage_limit_banner(&Cli::Claude, ab_6332).as_deref(),
        Some("You've hit your weekly limit \u{b7} resets Jan 7, 8am (UTC)")
    );

    let ferallm_2475 = "\
\u{2594}\u{2594}\u{2594}\u{2594}\n\
  What do you want to do?\n\
\n\
  \u{276f} 1. Stop and wait for limit to reset\n\
    2. Wait here, then continue automatically at Jan 7 at 12am\n\
    3. Switch to usage credits\n\
\n\
  enter to confirm \u{b7} esc to cancel\n";
    assert_eq!(
        usage_limit_banner(&Cli::Claude, ferallm_2475).as_deref(),
        Some("Wait here, then continue automatically at Jan 7 at 12am")
    );

    // Without the "Wait here" line, falls back to "Stop and wait".
    let stop_and_credits = "\
  What do you want to do?\n\
  \u{276f} 1. Stop and wait for limit to reset\n\
    2. Switch to usage credits\n";
    assert_eq!(
        usage_limit_banner(&Cli::Claude, stop_and_credits).as_deref(),
        Some("Stop and wait for limit to reset")
    );

    // A single quoted choice does not match.
    for other in [
        "  \u{276f} 1. Stop and wait for limit to reset\n",
        "    3. Switch to usage credits\n",
        "  Stop and wait for limit to reset\n  Switch to usage credits\n",
    ] {
        assert_eq!(usage_limit_banner(&Cli::Claude, other), None, "{other}");
    }
    assert_eq!(
        usage_limit_banner(&Cli::Other("codex".into()), ferallm_2475),
        None
    );

    let now = Utc
        .with_ymd_and_hms(2027, 1, 2, 17, 0, 0)
        .unwrap()
        .timestamp_millis();
    let want_jan7_8am = Utc
        .with_ymd_and_hms(2027, 1, 7, 8, 0, 0)
        .unwrap()
        .timestamp_millis();
    assert_eq!(
        usage_limit_reset_ms(
            "You've hit your weekly limit \u{b7} resets Jan 7, 8am (UTC)",
            now
        ),
        Some(want_jan7_8am)
    );
    assert_eq!(
        usage_limit_reset_ms(
            "You've hit your weekly limit \u{b7} resets Jan 7, 2027, 8:30pm (UTC)",
            now
        ),
        Some(
            Utc.with_ymd_and_hms(2027, 1, 7, 20, 30, 0)
                .unwrap()
                .timestamp_millis()
        )
    );
    // Time-only resets stay on normal limit_count backoff.
    assert_eq!(
        usage_limit_reset_ms("You've hit your weekly limit \u{b7} resets 8am (UTC)", now),
        None
    );
    // Too far in the future (> 8 days) is ignored.
    assert_eq!(
        usage_limit_reset_ms(
            "You've hit your weekly limit \u{b7} resets Feb 1, 8am (UTC)",
            now
        ),
        None
    );
    // Year rollover from late December to early January.
    let dec30 = Utc
        .with_ymd_and_hms(2026, 12, 30, 12, 0, 0)
        .unwrap()
        .timestamp_millis();
    assert_eq!(
        usage_limit_reset_ms(
            "You've hit your weekly limit \u{b7} resets Jan 3, 8am (UTC)",
            dec30
        ),
        Some(
            Utc.with_ymd_and_hms(2027, 1, 3, 8, 0, 0)
                .unwrap()
                .timestamp_millis()
        )
    );
    // Local-time menu format parses to Some future timestamp.
    assert!(
        usage_limit_reset_ms(
            "Wait here, then continue automatically at Jan 7 at 12am",
            now
        )
        .is_some()
    );
}

/// AB-6546: the menu-only usage-limit dialog is killed immediately on the
/// poll before the convert timeout, does not set `at_prompt`, and sleeps
/// until the parsed dated reset when the account is spent.
#[tokio::test]
async fn a_usage_limit_menu_is_killed_early_and_backs_off_to_reset() {
    use chrono::TimeZone;

    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 99.5, None);
    let c = whole_share();
    launched(&w, &mut lp, &c).await;

    let now = w.clock.now();
    let reset_dt = chrono::Utc
        .timestamp_millis_opt(now + 3 * 24 * 60 * MIN)
        .unwrap();
    let label = reset_dt.format("%b %-d, %-I:%M%P (UTC)").to_string();
    let screen = format!(
        "  \u{23bf} \u{00a0}You've hit your weekly limit \u{b7} resets {label}\n\
         \n\
         \u{2594}\u{2594}\n\
           What do you want to do?\n\
         \n\
           \u{276f} 1. Stop and wait for limit to reset\n\
             2. Wait here, then continue automatically at {label}\n\
             3. Switch to usage credits\n\
         \n\
           enter to confirm \u{b7} esc to cancel\n"
    );
    w.mux.with("AB", |p| p.screen = screen);
    // Advance only 1 minute — well before convert_ms.
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(
        did.iter().any(|s| s.contains("usage limit was hit")),
        "{did:?}"
    );
    let d = w.pd("AB").deaths();
    assert_eq!(
        (d.count, d.limit_count, d.at_prompt),
        (0, 1, false),
        "{d:?}"
    );
    let want_reset =
        super::preflight::usage_limit_reset_ms(&format!("resets {label}"), now).unwrap();
    assert_eq!(d.next_ms, Some(want_reset), "{d:?}");
}

#[tokio::test]
async fn an_idle_lead_is_wound_down_and_a_released_one_is_exited() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    for _ in 0..30 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert!(w.mux.typed("AB").is_empty(), "not idle for 30 minutes yet");
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").current().unwrap().wind_down.is_some());
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    // It suspends and ends its turn; the client exits it.
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.screen = "suspended\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION, EXIT_COMMAND]);
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
}

#[tokio::test]
async fn a_released_lead_that_never_goes_idle_is_killed_after_twice_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.lead_suspends("AB");
    for i in 0..29 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.typed("AB").is_empty());
        assert!(w.mux.exists("AB"), "not past twice the grace yet");
    }
    w.clock.advance(2 * MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    // Released with a handoff and recorded usage: the kill is still a
    // clean end, and the deaths count stays clear.
    assert!(w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
}

#[tokio::test]
async fn a_release_with_no_suspend_handoff_is_nudged_not_exited_and_exits_once_the_doc_exists() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    // The lead releases its lease without lead-suspend: no doc written.
    w.lead_releases_without_doc("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION], "{did:?}");
    assert!(
        did.iter().any(|l| l.contains("no suspend handoff")),
        "{did:?}"
    );
    assert!(w.pd("AB").current().unwrap().suspend_nudge_ms.is_some());
    // The nudged lead suspends: doc, usage; the repeated release does not
    // change the stored one, so the doc is what the client sees.
    *w.server.usage.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux.with("AB", |p| p.screen = "suspended\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION, EXIT_COMMAND]);
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
}

#[tokio::test]
async fn a_nudged_lead_that_never_writes_the_doc_is_killed_after_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_releases_without_doc("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    // The doc never appears: the grace ends the session, and the journal
    // line names the missing doc.
    for _ in 0..14 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.exists("AB"), "not past the grace yet");
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(did.iter().any(|l| l.contains("handoffs/lead-*")), "{did:?}");
    assert!(!w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 1);
}

#[tokio::test]
async fn a_release_that_names_no_doc_but_wrote_one_is_exited_and_clean() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    // The lead wrote the doc but called release_lead without handoff_path.
    *w.server.usage.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    w.lead_releases_without_doc("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(
        w.mux.typed("AB"),
        [EXIT_COMMAND],
        "no nudge: the doc exists"
    );
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
}

/// Launch AB, claim, release with no doc, sit idle: two rounds later the
/// client has typed the suspend nudge.
async fn nudged(w: &World, lp: &mut L<'_>, c: &Config) {
    launched(w, lp, c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(c).await;
    w.lead_releases_without_doc("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(c).await;
    w.clock.advance(MIN);
    lp.round(c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
}

#[tokio::test]
async fn a_lead_handoff_from_before_the_session_does_not_count_as_its_suspend_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    // The last session's doc, written before this one started.
    w.doc_written("handoffs/lead-2026-12-28");
    w.clock.advance(MIN);
    nudged(&w, &mut lp, &c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
}

#[tokio::test]
async fn a_lead_nudged_late_is_not_killed_while_it_writes_the_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_releases_without_doc("AB");
    // Busy for 28 minutes after the release.
    for i in 0..28 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert!(w.mux.typed("AB").is_empty());
    // Idle: nudged at about 29 minutes after the release.
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    // It writes the doc and is still busy a few minutes later.
    w.doc_written("handoffs/lead-2026-12-29");
    for i in 0..3 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ writing {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        assert!(w.mux.exists("AB"), "killed while writing the doc: {did:?}");
    }
}

#[tokio::test]
async fn a_busy_nudged_lead_that_never_writes_the_doc_is_killed_after_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    nudged(&w, &mut lp, &c).await;
    for i in 0..14 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.exists("AB"), "not past the grace yet");
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(did.iter().any(|l| l.contains("handoffs/lead-*")), "{did:?}");
    assert_eq!(w.pd("AB").deaths().count, 1);
}

#[tokio::test]
async fn a_released_lead_whose_doc_check_keeps_failing_is_killed_after_twice_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lead_releases_without_doc("AB");
    w.mux.with("AB", |p| p.screen = "done\n│ > \n".into());
    // `list_docs` fails; `lead_demand` still answers.
    *w.server.docs_down.lock().unwrap() = true;
    for _ in 0..29 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.exists("AB"), "not past twice the grace yet");
        assert!(w.mux.typed("AB").is_empty(), "neither nudged nor exited");
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(
        did.iter()
            .any(|l| l.contains("check for a suspend handoff")),
        "{did:?}"
    );
}

/// AB-4867: a nudged lead's Next dispatches for a task it was not
/// launched for start the next lead once `min_gap_minutes` has passed; the
/// doc is dated before the end the nudge's doc sets.
#[tokio::test]
async fn a_nudged_leads_own_dispatches_launch_the_next_lead_after_the_cooldown() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    nudged(&w, &mut lp, &c).await;
    w.clock.advance(MIN);
    *w.server.usage.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    let doc_at = w.clock.now();
    w.mux.with("AB", |p| p.screen = "suspended\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION, EXIT_COMMAND]);
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    // The server dates the doc's "Next dispatches" from its version,
    // which is after the session's launch and before its end.
    w.server.set("AB", |d| {
        d.needed = true;
        d.reasons = vec![Reason {
            kind: "ready_dispatch".into(),
            task: "AB-2".into(),
            since: doc_at,
        }];
    });
    assert!(w.pd("AB").last_end().unwrap().at_ms > doc_at);
    relaunched_after_the_cooldown(&w, &mut lp, &c, 1).await;
}

/// The project's last lead ended clean on the previous round, leaving a
/// reason that is news to the next lead: no launch inside
/// `min_gap_minutes` (30) of the end, then one, well inside
/// `stale_demand_minutes` (AB-4867).
async fn relaunched_after_the_cooldown(w: &World, lp: &mut L<'_>, c: &Config, before: usize) {
    let end = w.pd("AB").last_end().unwrap().at_ms;
    while w.clock.now() < end + 29 * MIN {
        w.clock.advance(MIN);
        lp.round(c).await;
        assert_eq!(w.mux.launches().len(), before, "inside the cooldown");
    }
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(c).await;
    }
    assert_eq!(w.mux.launches().len(), before + 1, "not launched");
    assert!(w.clock.now() < end + 60 * MIN);
}

/// AB-4867, the lead-suspend shape: the lead launched for a review writes
/// its handoff doc, whose Next dispatches name AB-2, and releases 4
/// seconds later. AB-2 starts the next lead after the cooldown, with no
/// doc amendment. That lead is launched for AB-2; when it leaves AB-2
/// waiting and lists it again, the listing is held for the window as
/// before (AB-4263), and the lead after it is launched for AB-2 too.
#[tokio::test]
async fn a_suspends_own_next_dispatches_start_the_next_lead_and_a_relisting_is_held() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    assert_eq!(
        w.pd("AB").current().unwrap().launched_for,
        Some(vec!["AB-1".to_string()])
    );
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lp.round(&c).await;
    w.doc_written("handoffs/lead-2026-12-30");
    let doc_at = w.clock.now();
    w.clock.advance(4_000);
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.server.set("AB", |d| {
        d.needed = true;
        d.reasons = vec![Reason {
            kind: "ready_dispatch".into(),
            task: "AB-2".into(),
            since: doc_at,
        }];
    });
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    let e = w.pd("AB").last_end().unwrap();
    assert!(e.clean && e.at_ms == doc_at + 4_000, "{did:?}");
    assert_eq!(e.launched_for, Some(vec!["AB-1".to_string()]));
    assert!(
        !did.iter().any(|l| l.contains("predate")),
        "the listing is not filtered: {did:?}"
    );
    relaunched_after_the_cooldown(&w, &mut lp, &c, 1).await;
    assert_eq!(
        w.pd("AB").current().unwrap().launched_for,
        Some(vec!["AB-2".to_string()])
    );
    // The second lead leaves AB-2 waiting and lists it again.
    w.lead_claims("AB");
    w.clock.advance(20 * MIN);
    lp.round(&c).await;
    lists_waiting_task_and_suspends(&w, &mut lp, &c).await;
    held_then_relaunched(&w, &mut lp, &c, 2).await;
    assert_eq!(
        w.pd("AB").current().unwrap().launched_for,
        Some(vec!["AB-2".to_string()])
    );
}

#[tokio::test]
async fn the_leads_listing_shows_a_nudged_session() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    nudged(&w, &mut lp, &c).await;
    let s = super::cli::list(&c, w.tmp.path(), w.clock.now());
    assert!(
        s.contains("released its lease with no handoffs/lead-* doc written, nudged to suspend at"),
        "{s}"
    );
}

#[tokio::test]
async fn a_busy_pane_is_not_typed_into_and_is_killed_after_twice_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.pd("AB").set_stop(true).unwrap();
    for i in 0..30 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.typed("AB").is_empty());
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(w.pd("AB").deaths().count == 1 && !w.pd("AB").stop_requested());
}

/// The lead writes its suspend doc, records its usage and ends its turn;
/// its `release_lead` either succeeded (`released`) or was refused because
/// its lease had expired. The pane sits at its prompt.
async fn suspends_and_sits_idle(w: &World, released: bool) {
    *w.server.usage.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    if released {
        w.lead_suspends("AB");
    }
    w.mux.with("AB", |p| p.screen = "suspended\n│ > \n".into());
}

/// A lead that ends clean (`released`, or its suspend doc written after its
/// lease expired) is exited on the next poll that sees it idle, reaped on
/// the poll after, classified clean, and the demand that arrived while it
/// ran launches its successor once `min_gap_minutes` has passed; no
/// idle wind-down, no suspend grace.
async fn a_clean_end_is_reaped_on_the_next_poll(released: bool) {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").current().unwrap().converted);
    // A long review: busy, no tracker call.
    for i in 0..40 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ reviewing {i} (esc to interrupt)")
        });
        if i == 30 && !released {
            w.lease_expires("AB");
        }
        if i == 35 {
            w.review_arrives("AB", "AB-262");
        }
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.typed("AB").is_empty(), "a busy lead is left alone");
    }
    suspends_and_sits_idle(&w, released).await;
    let doc_at = w.clock.now();
    // The first poll sees the screen change; the next sees it idle.
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND], "{did:?}");
    let cur = w.pd("AB").current().unwrap();
    assert!(cur.wind_down.is_none());
    assert_eq!(cur.lost_lease_exit_ms.is_some(), !released);
    // /exit ends the CLI; the next poll reaps and classifies it.
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(did.iter().any(|l| l.contains("ended clean")), "{did:?}");
    assert!(w.pd("AB").current().is_none());
    assert!(!w.mux.exists("AB"));
    let end = w.pd("AB").last_end().unwrap();
    assert!(end.clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
    // The end is the session's last act: its release, or the second after
    // its doc when the release was refused.
    if !released {
        assert_eq!(end.at_ms, floor_s(doc_at) + 1000);
    }
    assert!(
        !w.server.called("release "),
        "no lease of its own to release"
    );
    relaunched_after_the_cooldown(&w, &mut lp, &c, 1).await;
}

#[tokio::test]
async fn a_released_lead_is_reaped_on_the_next_poll_and_succeeded() {
    a_clean_end_is_reaped_on_the_next_poll(true).await;
}

/// AB-4334: the lease expired during a long review, so the lead's own
/// release was refused; its suspend doc is its clean end.
#[tokio::test]
async fn a_lead_whose_lease_expired_is_reaped_on_its_suspend_doc_and_succeeded() {
    a_clean_end_is_reaped_on_the_next_poll(false).await;
}

/// A lead whose lease expired and that sits at its prompt without a
/// suspend doc has not ended: it is wound down after `idle_minutes` and
/// killed `suspend_grace_minutes` after the suspend instruction, a death.
#[tokio::test]
async fn an_idle_lead_with_a_lost_lease_and_no_doc_keeps_the_idle_rule_and_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lease_expires("AB");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    for _ in 0..30 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.typed("AB").is_empty(), "not idle for 30 minutes yet");
    }
    for _ in 0..2 {
        if w.mux.typed("AB").is_empty() {
            w.clock.advance(MIN);
            lp.round(&c).await;
        }
    }
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    // It never suspends: killed the grace after the instruction.
    for _ in 0..14 {
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        assert!(w.mux.exists("AB"), "not past the grace yet: {did:?}");
    }
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(!w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 1);
}

/// The same lead, told to suspend, writes its doc: its release is refused
/// (the lease is gone), and the doc alone exits it on the next idle poll,
/// a clean end rather than a kill at the end of the grace.
#[tokio::test]
async fn a_wound_down_lead_with_a_lost_lease_is_exited_on_its_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lease_expires("AB");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    for _ in 0..32 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    suspends_and_sits_idle(&w, false).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION, EXIT_COMMAND]);
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
}

/// A lead that holds its lease and sits at its prompt is not exited on a
/// lead handoff doc written this session: a lead waiting on a background
/// subagent sits at its prompt too. The idle rule still winds it down.
#[tokio::test]
async fn a_lead_holding_its_lease_is_not_exited_on_a_doc_alone() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    suspends_and_sits_idle(&w, false).await;
    for _ in 0..30 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.typed("AB").is_empty());
    }
    assert!(w.pd("AB").current().unwrap().lost_lease_exit_ms.is_none());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
}

/// A lead exited on its doc after its lease was lost that does not end is
/// killed `suspend_grace_minutes` after the `/exit`, still clean.
#[tokio::test]
async fn a_lost_lease_lead_still_running_after_exit_is_killed_after_the_grace() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.lease_expires("AB");
    suspends_and_sits_idle(&w, false).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND]);
    for _ in 0..14 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        assert!(w.mux.exists("AB"), "not past the grace yet");
    }
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND], "typed once");
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(did.iter().any(|l| l.contains("still running after /exit")));
    assert!(w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 0);
}

/// A launched lead that holds its lease after one round.
async fn claimed(w: &World, lp: &mut L<'_>, c: &Config) {
    launched(w, lp, c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(c).await;
    assert!(w.pd("AB").current().unwrap().converted);
    *w.server.usage.lock().unwrap() = true;
}

/// `n` rounds a minute apart; nothing is typed into the pane.
async fn nothing_typed(w: &World, lp: &mut L<'_>, c: &Config, n: usize) {
    for _ in 0..n {
        w.clock.advance(MIN);
        let did = lp.round(c).await;
        assert!(w.mux.typed("AB").is_empty(), "{did:?}");
    }
}

/// A lead that wrote the day's doc early and worked on, then waits at its
/// prompt on a background agent when its lease lapses: the doc is from
/// before the expiry, so it says nothing about a suspend.
#[tokio::test]
async fn a_doc_written_before_the_expiry_does_not_exit_the_lead() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.doc_written("handoffs/lead-2026-12-29");
    for i in 0..60 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    w.lease_expires("AB");
    w.mux
        .with("AB", |p| p.screen = "1 background agent\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 3).await;
    assert!(w.pd("AB").current().unwrap().lost_lease_exit_ms.is_none());
}

/// Another session forced the lease over and writes its own lead doc: the
/// doc says nothing about this session, which is not exited, and whose
/// later exit with status 0 is a death, not a clean end.
#[tokio::test]
async fn a_lead_taken_over_is_not_exited_on_the_other_sessions_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    w.server.set("AB", |d| {
        d.lead_lease = Some(Lease {
            session: "attended".into(),
            holder: "me/claude-code".into(),
            client: None,
            reserved: false,
        })
    });
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 3).await;
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.pd("AB").current().is_none(), "{did:?}");
    assert!(!w.pd("AB").last_end().unwrap().clean);
    assert_eq!(w.pd("AB").deaths().count, 1);
}

/// Without the server's demand, the lease cannot be known to have expired:
/// nothing is typed, though `list_docs` lists a doc.
#[tokio::test]
async fn a_failed_demand_read_does_not_exit_a_lead_with_a_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    *w.server.demand_down.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 10).await;
}

/// A lease expired, but `list_docs` fails: no doc is known, so nothing is
/// typed.
#[tokio::test]
async fn a_failed_doc_list_does_not_exit_a_lead_whose_lease_expired() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    *w.server.docs_down.lock().unwrap() = true;
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 3).await;
}

/// A session that never converted its reservation is not exited on a doc
/// after the reservation expired, and its kill is a death.
#[tokio::test]
async fn an_unconverted_session_is_not_exited_on_a_doc() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    launched(&w, &mut lp, &c).await;
    *w.server.usage.lock().unwrap() = true;
    w.lease_expires("AB");
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux.with("AB", |p| p.screen = "waiting\n│ > \n".into());
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.mux.typed("AB").is_empty());
    for _ in 0..5 {
        w.clock.advance(MIN);
        lp.round(&c).await;
        if w.mux.exists("AB") {
            assert!(!w.mux.typed("AB").contains(&EXIT_COMMAND.to_string()));
        }
    }
    assert!(!w.mux.exists("AB"));
    assert!(!w.pd("AB").last_end().unwrap().clean);
}

/// A lead exited after its lease expired that claims the lease again is
/// watched as a lead, not killed at the grace after the `/exit`.
#[tokio::test]
async fn a_lead_that_reclaims_after_exit_is_watched_again() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    suspends_and_sits_idle(&w, false).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND]);
    w.lead_claims("AB");
    for i in 0..20 {
        w.mux.with("AB", |p| {
            p.screen = format!("✻ working {i} (esc to interrupt)")
        });
        w.clock.advance(MIN);
        let did = lp.round(&c).await;
        assert!(w.mux.exists("AB"), "{did:?}");
    }
    let cur = w.pd("AB").current().unwrap();
    assert!(cur.lost_lease_exit_ms.is_none() && cur.exit_sent_ms.is_none());
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND]);
}

/// A lead whose lease expired that ends with status 0 before a poll sees
/// it idle: clean when its doc was written after the expiry, a death when
/// the only doc is from before it.
async fn an_exit_before_the_poll(doc_after: bool) {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    if !doc_after {
        w.doc_written("handoffs/lead-2026-12-29");
        w.clock.advance(MIN);
    }
    w.lease_expires("AB");
    w.clock.advance(MIN);
    if doc_after {
        w.doc_written("handoffs/lead-2026-12-29");
    }
    assert!(w.mux.typed("AB").is_empty());
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.pd("AB").current().is_none(), "{did:?}");
    assert_eq!(w.pd("AB").last_end().unwrap().clean, doc_after, "{did:?}");
}

#[tokio::test]
async fn an_exit_before_the_poll_with_a_doc_after_the_expiry_is_clean() {
    an_exit_before_the_poll(true).await;
}

#[tokio::test]
async fn an_exit_before_the_poll_with_a_doc_before_the_expiry_is_a_death() {
    an_exit_before_the_poll(false).await;
}

/// The service restarts between the `/exit` and the reap, and the server
/// is down for the first round after: the end is still clean.
#[tokio::test]
async fn a_restart_between_exit_and_reap_still_ends_clean() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    suspends_and_sits_idle(&w, false).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [EXIT_COMMAND]);
    drop(lp);
    let mut lp = w.lp();
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    *w.server.down.lock().unwrap() = true;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").last_end().is_none());
    *w.server.down.lock().unwrap() = false;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.pd("AB").last_end().unwrap().clean, "{did:?}");
    assert_eq!(w.pd("AB").deaths().count, 0);
}

#[tokio::test]
async fn unsandboxed_workers_refuse_launches_unless_opted_in() {
    const W: &str = "[workers.claude]\nagent = \"claude-code\"\nmodel = \"m\"\n\
        billing = \"subscription\"\nheadless = true\ncommand = [\"claude\", \"-p\", \"{prompt}\"]\n";
    let w = World::new();
    let mut lp = w.lp();
    let refused = cfg(&format!("{W}{AB}"));
    w.demand("AB", 20 * MIN);
    lp.round(&refused).await;
    lp.round(&refused).await;
    assert!(!w.mux.exists("AB"));
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter()
            .any(|n| n.kind == "unsandboxed" && n.message.contains("claude")),
        "{n:?}"
    );
    let allowed = cfg(&format!(
        "{W}{}",
        AB.replace(
            "enabled = true\n",
            "enabled = true\nallow_unsandboxed_workers = true\n"
        )
    ));
    lp.round(&allowed).await;
    assert!(w.mux.exists("AB"));
    assert!(read_notices(w.tmp.path()).is_empty());
}

/// `[leads]` on subscription "anthropic", whose budget the fake serves.
const AB_BUDGET: &str = "[leads]\nenabled = true\nsubscription = \"anthropic\"\n\
    [leads.projects.AB]\nrepo = \"/src/ab\"\n[subscriptions.anthropic]\n";

/// A budget whose provider serves whatever `reading` holds (`None` fails
/// the read), on `lp`.
fn serve_usage(lp: &mut L<'_>) -> Arc<Mutex<Option<crate::budget::Reading>>> {
    use anyhow::Context as _;
    let reading: Arc<Mutex<Option<crate::budget::Reading>>> = Arc::new(Mutex::new(None));
    let r = reading.clone();
    lp.budget =
        crate::budget::Budget::with_fake(Some(crate::budget::FakeUsage(Arc::new(move |_, _| {
            r.lock().unwrap().clone().context("no reading")
        }))));
    reading
}

fn set_usage(
    reading: &Arc<Mutex<Option<crate::budget::Reading>>>,
    used_percent: f64,
    resets_at_ms: Option<i64>,
) {
    *reading.lock().unwrap() = Some(crate::budget::Reading {
        used_percent,
        resets_at_ms,
        source: None,
    });
}

#[tokio::test]
async fn a_spent_budget_stops_launches_with_a_notice_and_under_it_launches() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    // At the share (default 0.5): no launch, a notice.
    set_usage(&reading, 50.0, None);
    let c = cfg(AB_BUDGET);
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter()
            .any(|n| n.kind == "budget-anthropic-spent" && n.message.contains("spent")),
        "{n:?}"
    );
    // Under the share: the launch proceeds and the notice clears. The
    // cached reading serves for CACHE_TTL, so step past it.
    set_usage(&reading, 49.9, None);
    w.clock.advance(crate::budget::CACHE_TTL.as_millis() as i64);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert!(read_notices(w.tmp.path()).is_empty());
}

/// AB-5349: a budget summary that changes registers again at once; the
/// same one does not until REGISTER_EVERY.
#[tokio::test]
async fn a_changed_budget_summary_registers_again() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let reset = Some(w.clock.now() + 3 * 24 * 60 * MIN);
    set_usage(&reading, 10.0, reset);
    let c = cfg(AB_BUDGET);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    let regs = w.server.registrations.lock().unwrap().clone();
    assert_eq!(regs.len(), 1, "{regs:?}");
    let used = |r: &Registration| r.budget.as_ref().unwrap().subscriptions[0].used_percent;
    assert_eq!(used(&regs[0]), Some(10.0));

    set_usage(&reading, 20.0, reset);
    w.clock.advance(crate::budget::CACHE_TTL.as_millis() as i64);
    lp.round(&c).await;
    let regs = w.server.registrations.lock().unwrap().clone();
    assert_eq!(regs.len(), 2, "{regs:?}");
    assert_eq!(used(&regs[1]), Some(20.0));
}

/// AB-5349: a project turned off on the machine is not registered, and
/// the budget summary does not list it among a subscription's routes.
#[tokio::test]
async fn a_project_turned_off_here_is_not_in_the_budget_routes() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, Some(w.clock.now() + 60 * MIN));
    let c = cfg(&format!(
        "{AB_BUDGET}[leads.projects.CD]\nrepo = \"/src/cd\"\n"
    ));
    w.pd("CD").set_disabled(Some("owner")).unwrap();
    lp.round(&c).await;
    let regs = w.server.registrations.lock().unwrap().clone();
    let r = regs.last().unwrap();
    assert_eq!(r.lead_projects, ["AB"]);
    assert_eq!(
        r.budget.as_ref().unwrap().subscriptions[0].lead_projects,
        ["AB"]
    );
}

/// The budget notice's message carries the live percentage, which moves
/// between readings. Sessions' seen-markers key on since_ms, so it must
/// hold while the notice's state does; a new since_ms per reading would
/// tell every session again about every 5 minutes for the rest of the
/// week. A change of state (unreadable to spent, or back) is a different
/// notice: a session told "unreadable, not paused" must be told that
/// automatic work has now stopped.
#[tokio::test]
async fn a_budget_notices_since_holds_while_the_usage_moves() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    // No reading yet: the unknown notice, under its own kind.
    lp.round(&c).await;
    let unknown = read_notices(w.tmp.path());
    assert_eq!(unknown.len(), 1, "{unknown:?}");
    assert_eq!(unknown[0].kind, "budget-anthropic-unknown", "{unknown:?}");
    // The usage becomes readable and spent: a different notice (a session
    // told "unreadable, not paused" must be told that automatic work has
    // now stopped), so a new kind and a fresh since_ms, and the unknown
    // notice is gone.
    set_usage(&reading, 50.0, None);
    w.clock
        .advance(crate::budget::CACHE_TTL.as_millis() as i64 + MIN);
    lp.round(&c).await;
    let first = read_notices(w.tmp.path());
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].kind, "budget-anthropic-spent", "{first:?}");
    assert!(first[0].message.contains("50.0%"), "{first:?}");
    assert!(first[0].since_ms > unknown[0].since_ms, "{first:?}");
    // A new reading past the cache TTL changes the message's percentage:
    // the file updates, since_ms does not, so sessions' seen-markers (they
    // key on since_ms) do not tell every session again.
    for pct in [50.3, 77.7] {
        set_usage(&reading, pct, None);
        w.clock
            .advance(crate::budget::CACHE_TTL.as_millis() as i64 + MIN);
        lp.round(&c).await;
        let n = read_notices(w.tmp.path());
        assert_eq!(n.len(), 1, "{n:?}");
        assert!(n[0].message.contains(&format!("{pct}%")), "{n:?}");
        assert_eq!(n[0].since_ms, first[0].since_ms, "{n:?}");
    }
}

#[tokio::test]
async fn a_spent_budget_never_winds_a_running_lead_down() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 10.0, None);
    let c = cfg(AB_BUDGET);
    launched(&w, &mut lp, &c).await;
    w.lead_claims("AB");
    set_usage(&reading, 99.0, None);
    w.clock.advance(crate::budget::CACHE_TTL.as_millis() as i64);
    lp.round(&c).await;
    let cur = w.pd("AB").current().unwrap();
    assert!(cur.ended.is_none() && cur.wind_down.is_none());
    assert!(w.mux.typed("AB").is_empty());
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind == "budget-anthropic-spent")
    );
}

/// Past the window's reset, the same stale reading is unknown (AB-3628;
/// AB-2514 counted it as a fresh, unspent window): a notice, and no
/// unattended launch (AB-3693) until a reading of the new window is in.
#[tokio::test]
async fn the_budget_frees_at_the_weekly_reset() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    set_usage(&reading, 80.0, Some(w.clock.now() + 30 * MIN));
    let c = cfg(&AB_BUDGET.replace(
        "[subscriptions.anthropic]\n",
        "[subscriptions.anthropic]\nburn_window_hours = 0\n",
    ));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    // Past the reset, the stale reading is unknown: a notice, and still no
    // unattended launch (AB-3693).
    w.clock.advance(27 * MIN);
    lp.round(&c).await;
    assert!(!w.mux.exists("AB"));
    let n = read_notices(w.tmp.path());
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].kind, "budget-anthropic-unknown", "{n:?}");
    // A reading of the new window frees it (half the week left, so the
    // paced limit is 25%).
    set_usage(&reading, 1.0, Some(w.clock.now() + WEEK / 2));
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
}

const WEEK: i64 = crate::budget::WINDOW_MS;
const TTL: i64 = crate::budget::CACHE_TTL.as_millis() as i64;

/// The budget notices of `w`, as (kind, since_ms).
fn budget_notices(w: &World) -> Vec<(String, i64)> {
    read_notices(w.tmp.path())
        .into_iter()
        .filter(|n| n.kind.starts_with("budget-"))
        .map(|n| (n.kind, n.since_ms))
        .collect()
}

/// Ahead of pace is its own notice, raised once on entering the state and
/// kept (same since_ms, so sessions are not told again) while the usage
/// moves within it; back under pace clears it, and going ahead again is a
/// new notice. The loop launches nothing while ahead of pace.
#[tokio::test]
async fn the_paced_notice_comes_once_per_transition() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    // A quarter of the week elapsed: the paced limit is 12.5%.
    let resets = w.clock.now() + 3 * WEEK / 4;
    set_usage(&reading, 20.0, Some(resets));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    let first = budget_notices(&w);
    assert_eq!(first.len(), 1, "{first:?}");
    assert_eq!(first[0].0, "budget-anthropic-paced");
    let n = read_notices(w.tmp.path());
    assert!(n[0].message.contains("ahead of pace"), "{n:?}");
    // The usage moves within the state: no new notice.
    for pct in [21.0, 23.5] {
        set_usage(&reading, pct, Some(resets));
        w.clock.advance(TTL + MIN);
        lp.round(&c).await;
        assert_eq!(budget_notices(&w), first);
    }
    // Back under pace: the notice clears and the lead launches.
    set_usage(&reading, 5.0, Some(resets));
    w.clock.advance(TTL + MIN);
    let did = lp.round(&c).await;
    assert!(budget_notices(&w).is_empty());
    assert!(w.mux.exists("AB"), "{did:?}");
    // Ahead again: a new notice, with a new since_ms.
    set_usage(&reading, 30.0, Some(resets));
    w.clock.advance(TTL + MIN);
    lp.round(&c).await;
    let again = budget_notices(&w);
    assert_eq!(again.len(), 1, "{again:?}");
    assert_eq!(again[0].0, "budget-anthropic-paced");
    assert!(again[0].1 > first[0].1, "{again:?}");
}

/// The burn window: opening it raises its notice once (and lifts the
/// pause), the usage climbing within it does not re-notify, and the reset
/// closes it: into the new window's paced state, a different notice.
#[tokio::test]
async fn the_burn_window_notice_comes_once_and_the_reset_ends_it() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    let resets = w.clock.now() + 13 * 60 * MIN;
    // 13 hours before the reset, 60% is past the share.
    set_usage(&reading, 60.0, Some(resets));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    assert_eq!(budget_notices(&w)[0].0, "budget-anthropic-spent");
    // 12 hours before it the burn window opens: the spent notice clears,
    // the burn notice is raised, and the lead launches.
    w.clock.set(resets - 12 * 60 * MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    let open = budget_notices(&w);
    assert_eq!(open.len(), 1, "{open:?}");
    assert_eq!(open[0].0, "budget-anthropic-burn");
    let n = read_notices(w.tmp.path());
    assert!(n[0].message.contains("burn window is open"), "{n:?}");
    for pct in [70.0, 90.0] {
        set_usage(&reading, pct, Some(resets));
        w.clock.advance(TTL + MIN);
        lp.round(&c).await;
        assert_eq!(budget_notices(&w), open);
    }
    // The reset: the provider serves the new window, an hour in, with 3%
    // used (ahead of its 0.3% pace). The burn notice goes; the paced one
    // comes.
    set_usage(&reading, 3.0, Some(resets + WEEK));
    w.clock.set(resets + 60 * MIN);
    lp.round(&c).await;
    let after = budget_notices(&w);
    assert_eq!(after.len(), 1, "{after:?}");
    assert_eq!(after[0].0, "budget-anthropic-paced");
}

/// A budget notice expires at the window reset it is about: one written by
/// a dispatch for a subscription no leads loop re-evaluates (or by a loop
/// that then stopped) is dropped by `current_notices` without a new
/// evaluation, and its file is removed, so a burn notice never says work
/// may use 100% after the reset it named.
#[tokio::test]
async fn an_expired_budget_notice_is_dropped_without_a_new_evaluation() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    let resets = w.clock.now() + 6 * 60 * MIN;
    // Inside the burn window, under its allowance: the burn notice is raised.
    set_usage(&reading, 60.0, Some(resets));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    assert_eq!(budget_notices(&w)[0].0, "budget-anthropic-burn");
    let n = read_notices(w.tmp.path());
    assert_eq!(n[0].expires_ms, Some(resets), "{n:?}");
    // Before the reset it holds; at the reset it is gone with no round in
    // between, and the file with it.
    assert_eq!(current_notices(w.tmp.path(), resets - MIN).len(), 1);
    assert!(current_notices(w.tmp.path(), resets).is_empty());
    assert!(read_notices(w.tmp.path()).is_empty());
}

/// An expired notice does not lend its key to the next window: with no
/// reader between the reset and the next week's burn window, the old file
/// is still on disk, but the new notice is a new condition and must get a
/// `since_ms` of its own, or sessions that saw the old one are not told.
#[tokio::test]
async fn an_expired_notice_does_not_keep_its_key_into_the_next_window() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    let resets = w.clock.now() + 6 * 60 * MIN;
    set_usage(&reading, 60.0, Some(resets));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    let first = budget_notices(&w);
    assert_eq!(first[0].0, "budget-anthropic-burn");
    // The next window's burn dispatch, nothing read in between.
    let resets2 = resets + WEEK;
    set_usage(&reading, 60.0, Some(resets2));
    w.clock.set(resets2 - 6 * 60 * MIN);
    lp.round(&c).await;
    let n = read_notices(w.tmp.path());
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(n[0].kind, "budget-anthropic-burn");
    assert_ne!(n[0].since_ms, first[0].1, "{n:?}");
    assert_eq!(n[0].expires_ms, Some(resets2));
}

/// `leads list` drops an expired budget notice and removes its file (the
/// stop-hook path does the same through `notices::collect`): both read
/// `current_notices`, never the raw files.
#[tokio::test]
async fn the_leads_listing_drops_an_expired_notice() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let c = cfg(AB_BUDGET);
    let resets = w.clock.now() + 6 * 60 * MIN;
    set_usage(&reading, 60.0, Some(resets));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    let before = super::cli::list(&c, w.tmp.path(), resets - MIN);
    assert!(before.contains("burn window is open"), "{before}");
    let after = super::cli::list(&c, w.tmp.path(), resets);
    assert!(!after.contains("burn window is open"), "{after}");
    assert!(read_notices(w.tmp.path()).is_empty());
}

/// Two claude subscriptions the launch routes across (AB-3041), each with
/// its own login profile.
const TWO_SUBS: &str = "[leads]\nenabled = true\nsubscriptions = [\"a\", \"b\"]\n\
    [leads.projects.AB]\nrepo = \"/src/ab\"\n\
    [subscriptions.a]\nprofile = \"/profiles/a\"\n\
    [subscriptions.b]\nprofile = \"/profiles/b\"\n";

/// A budget whose provider serves a reading per subscription name; a name
/// with none set fails its read.
fn serve_usages(lp: &mut L<'_>) -> Arc<Mutex<HashMap<String, crate::budget::Reading>>> {
    use anyhow::Context as _;
    let map: Arc<Mutex<HashMap<String, crate::budget::Reading>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let m = map.clone();
    lp.budget = crate::budget::Budget::with_fake(Some(crate::budget::FakeUsage(Arc::new(
        move |name, _| {
            m.lock()
                .unwrap()
                .get(name)
                .cloned()
                .with_context(|| format!("no reading for {name}"))
        },
    ))));
    map
}

fn set_sub_usage(
    map: &Arc<Mutex<HashMap<String, crate::budget::Reading>>>,
    name: &str,
    used_percent: f64,
    resets_at_ms: Option<i64>,
) {
    map.lock().unwrap().insert(
        name.into(),
        crate::budget::Reading {
            used_percent,
            resets_at_ms,
            source: None,
        },
    );
}

/// The one launch's env, as a map.
fn launch_env_of(w: &World) -> HashMap<String, String> {
    let launches = w.mux.launches();
    assert_eq!(launches.len(), 1, "{launches:?}");
    launches[0].env.iter().cloned().collect()
}

/// AB-3041: with two subscriptions under budget, the launch runs under the
/// one whose window resets soonest — its env carries that subscription and
/// its profile, the record names it with the reason, and the launch log
/// line does too.
#[tokio::test]
async fn the_launch_runs_under_the_sooner_resetting_subscription() {
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    let c = cfg(TWO_SUBS);
    // Both under their paced limit; b resets sooner.
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    let env = launch_env_of(&w);
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "b");
    assert_eq!(env["CLAUDE_CONFIG_DIR"], "/profiles/b");
    let cur = w.pd("AB").current().unwrap();
    assert_eq!(cur.subscription.as_deref(), Some("b"));
    let reason = cur.subscription_reason.unwrap();
    assert!(reason.contains("soonest reset"), "{reason}");
    assert!(
        did.iter()
            .any(|l| l.contains("under subscription b") && l.contains("soonest reset")),
        "{did:?}"
    );
    // The listing names the session's pool and the reason too.
    let listing = super::cli::list(&c, w.tmp.path(), w.clock.now());
    assert!(
        listing.contains("under subscription b (") && listing.contains("soonest reset"),
        "{listing}"
    );
}

/// AB-3041: a subscription whose burn window is open is preferred over one
/// merely resetting sooner — its remainder is lost at the reset.
#[tokio::test]
async fn an_open_burn_window_wins_the_launch_over_a_sooner_reset() {
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    // a resets sooner but never burns (burn_window_hours = 0); b's default
    // 12-hour window is open.
    let c = cfg(&TWO_SUBS.replace(
        "[subscriptions.a]\n",
        "[subscriptions.a]\nburn_window_hours = 0\n",
    ));
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + 6 * 60 * MIN));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + 10 * 60 * MIN));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert_eq!(launch_env_of(&w)["AUTOBAHN_LEAD_SUBSCRIPTION"], "b");
    let reason = w.pd("AB").current().unwrap().subscription_reason.unwrap();
    assert!(reason.contains("burn window is open"), "{reason}");
}

/// AB-3041: a spent subscription falls through to the next (the reason
/// names it), and with every one spent nothing launches, each with its
/// notice.
#[tokio::test]
async fn a_spent_subscription_falls_through_and_all_spent_launches_nothing() {
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    let c = cfg(TWO_SUBS);
    // b resets sooner but is past the share; a is under.
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 60.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert_eq!(launch_env_of(&w)["AUTOBAHN_LEAD_SUBSCRIPTION"], "a");
    let reason = w.pd("AB").current().unwrap().subscription_reason.unwrap();
    assert!(reason.contains("skipped subscription b"), "{reason}");

    // Both spent: no launch, and each subscription's own notice stands.
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    set_sub_usage(&usages, "a", 60.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 60.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    let kinds: Vec<String> = budget_notices(&w).into_iter().map(|(k, _)| k).collect();
    assert_eq!(kinds, ["budget-a-spent", "budget-b-spent"], "{kinds:?}");
}

/// AB-3041: vendors are independent. A spent claude subscription pauses
/// the claude lead but not the agy one, which launches under its own
/// vendor's subscription, with that profile variable — and no
/// CLAUDE_CONFIG_DIR.
#[tokio::test]
async fn vendors_route_independently() {
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    let c = cfg("[leads]\nenabled = true\nsubscriptions = [\"a\", \"g\"]\n\
         [leads.projects.AB]\nrepo = \"/src/ab\"\n\
         [leads.projects.AG]\nrepo = \"/src/ag\"\ncommand = [\"agy\"]\n\
         [subscriptions.a]\nvendor = \"claude\"\nprofile = \"/profiles/a\"\n\
         [subscriptions.g]\nvendor = \"agy\"\nautomatic_share = 1\n\
         profile = \"/profiles/g\"\nprofile_env = \"AGY_HOME\"\n");
    set_sub_usage(&usages, "a", 60.0, Some(w.clock.now() + WEEK / 2));
    w.demand("AB", 20 * MIN);
    w.demand("AG", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(w.mux.exists("AG"), "{did:?}");
    let env = launch_env_of(&w);
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "g");
    assert_eq!(env["AGY_HOME"], "/profiles/g");
    assert!(!env.contains_key("CLAUDE_CONFIG_DIR"), "{env:?}");
}

/// AB-3041: the singular `[leads] subscription` gates every lead command,
/// as before routing, not only one named `claude`: a wrapper script's
/// lead at 100% of the weekly limit does not launch. An entry of the list
/// with no explicit vendor does the same.
#[tokio::test]
async fn a_subscription_without_a_vendor_gates_every_lead_command() {
    let wrapped = |c: &str| {
        c.replace(
            "[leads.projects.AB]\nrepo = \"/src/ab\"\n",
            "[leads.projects.AB]\nrepo = \"/src/ab\"\ncommand = [\"/opt/claude-lead\"]\n",
        )
    };
    for text in [
        wrapped(AB_BUDGET),
        wrapped(&AB_BUDGET.replace(
            "subscription = \"anthropic\"",
            "subscriptions = [\"anthropic\"]",
        )),
    ] {
        let w = World::new();
        let mut lp = w.lp();
        let reading = serve_usage(&mut lp);
        set_usage(&reading, 100.0, Some(w.clock.now() + WEEK / 2));
        let c = cfg(&text);
        w.demand("AB", 20 * MIN);
        for _ in 0..3 {
            lp.round(&c).await;
            w.clock.advance(MIN);
        }
        assert!(!w.mux.exists("AB"), "{text}");
    }
}

/// AB-3041: with `[leads]` subscriptions configured, a lead command none
/// of them applies to is not launched ungated: a vendor-`claude` entry
/// does not serve the wrapper `/opt/claude-lead` (vendor `claude-lead`),
/// at 100% usage or with `automatic_share = 0`. The launch waits, with a
/// notice naming the vendor.
#[tokio::test]
async fn a_command_no_configured_subscription_serves_is_not_launched() {
    let base = "[leads]\nenabled = true\nsubscriptions = [\"a\"]\n\
         [leads.projects.AB]\nrepo = \"/src/ab\"\ncommand = [\"/opt/claude-lead\"]\n\
         [subscriptions.a]\nvendor = \"claude\"\n";
    for text in [
        base.to_string(),
        base.replace(
            "vendor = \"claude\"\n",
            "vendor = \"claude\"\nautomatic_share = 0\n",
        ),
    ] {
        let w = World::new();
        let mut lp = w.lp();
        let reading = serve_usage(&mut lp);
        set_usage(&reading, 100.0, Some(w.clock.now() + WEEK / 2));
        let c = cfg(&text);
        w.demand("AB", 20 * MIN);
        for _ in 0..3 {
            lp.round(&c).await;
            w.clock.advance(MIN);
        }
        assert!(!w.mux.exists("AB"), "{text}");
        let n: Vec<_> = read_notices(w.tmp.path())
            .into_iter()
            .filter(|n| n.kind == "lead-route")
            .collect();
        assert!(
            n.len() == 1 && n[0].message.contains("vendor \"claude-lead\""),
            "{n:?}"
        );
    }
}

/// AB-3983: a project's launch notices (`lead-route` here, from a real
/// round, and the others written as their round would) are cleared once the
/// project is removed from the config, and once `[leads]` is turned off; its
/// `keeps-dying` notice, which waits on the owner, stays.
#[tokio::test]
async fn launch_notices_are_cleared_when_their_project_is_unlisted() {
    let base = "[leads]\nenabled = true\nsubscriptions = [\"a\"]\n\
         [leads.projects.AB]\nrepo = \"/src/ab\"\ncommand = [\"/opt/claude-lead\"]\n\
         [subscriptions.a]\nvendor = \"claude\"\n";
    let removed = base.replace(
        "[leads.projects.AB]\nrepo = \"/src/ab\"\ncommand = [\"/opt/claude-lead\"]\n",
        "",
    );
    let off = base.replace("enabled = true", "enabled = false");
    for next in [removed, off] {
        let w = World::new();
        let mut lp = w.lp();
        let reading = serve_usage(&mut lp);
        set_usage(&reading, 100.0, Some(w.clock.now() + WEEK / 2));
        w.demand("AB", 20 * MIN);
        lp.round(&cfg(base)).await;
        let now = w.clock.now();
        for kind in [
            "unsandboxed",
            "lead-tools",
            "preflight",
            "launch",
            "keeps-dying",
        ] {
            super::set_notice(w.tmp.path(), "AB", kind, Some("held"), now);
        }
        let kinds = || -> Vec<String> {
            read_notices(w.tmp.path())
                .into_iter()
                .filter(|n| n.project == "AB")
                .map(|n| n.kind)
                .collect()
        };
        assert_eq!(kinds().len(), 6, "{:?}", kinds());
        w.clock.advance(MIN);
        lp.round(&cfg(&next)).await;
        assert_eq!(kinds(), vec!["keeps-dying".to_string()], "{next}");
    }
}

/// AB-3983: a service started with `[leads]` off, no registration and no
/// session on record runs no round, yet [`run_every`] clears the notices
/// only a round clears: every project's launch notices and the host gate
/// notices, and the tmux, socket and lead-login notices. `keeps-dying`
/// (AB-4263's subject) and the budget notices stay.
#[tokio::test]
async fn run_every_with_leads_off_clears_the_round_notices() {
    let tmp = tempfile::tempdir().unwrap();
    let state_dir = tmp.path().to_path_buf();
    let now = SystemClock.now_ms();
    for kind in LAUNCH_NOTICES.iter().chain(["keeps-dying"].iter()) {
        set_notice(&state_dir, "AB", kind, Some("held"), now);
    }
    for kind in [
        "host-max_agent_jobs",
        "host-min_available_mib",
        "tmux",
        "socket",
        "credentials",
        "credentials-expiring",
        "budget-a-spent",
    ] {
        set_notice(&state_dir, "", kind, Some("held"), now);
    }
    let kinds = || -> Vec<String> {
        let mut k: Vec<String> = read_notices(&state_dir)
            .into_iter()
            .map(|n| format!("{}/{}", n.project, n.kind))
            .collect();
        k.sort();
        k
    };
    assert_eq!(kinds().len(), 13, "{:?}", kinds());
    let d = crate::dispatch::Dispatcher::new(
        Config::default(),
        "http://127.0.0.1:9".into(),
        state_dir.clone(),
        Vec::new(),
        None,
    );
    assert!(!d.current_config().leads.enabled);
    let task = tokio::spawn(run_every(
        d,
        "token".into(),
        state_dir.clone(),
        Duration::from_millis(20),
        Timing::default(),
    ));
    let want = vec!["/budget-a-spent".to_string(), "AB/keeps-dying".to_string()];
    let t0 = std::time::Instant::now();
    while kinds() != want && t0.elapsed() < Duration::from_secs(10) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    task.abort();
    assert_eq!(kinds(), want);
}

/// AB-3041: `leads check` prints the route line `launch_lines` writes: no
/// subscription configured (launched under none, said so), and a command
/// no configured subscription serves (no launch, a fault of the setup).
#[tokio::test]
async fn leads_check_prints_the_route() {
    let login = Login::new();
    let sd = tempfile::tempdir().unwrap();
    let args = super::cli::Args {
        config: None,
        state_dir: None,
        server: None,
        token: None,
        command: None,
    };
    let budget =
        crate::budget::Budget::with_fake(Some(crate::budget::FakeUsage(Arc::new(|_, _| {
            anyhow::bail!("no reading")
        }))));
    let project = format!(
        "[leads]\nenabled = true\ntmux = \"/nonexistent/tmux\"\n{{subs}}\
         [leads.projects.AB]\nrepo = {:?}\ncommand = [\"/opt/claude-lead\"]\n",
        login.repo.to_str().unwrap()
    );
    let none = cfg(&project.replace("{subs}", ""));
    let (text, _) = super::cli::check_with(
        &args,
        &none,
        sd.path(),
        Some("AB"),
        &budget,
        &login.env,
        Path::new("/nonexistent/meminfo"),
    )
    .await
    .unwrap();
    assert!(
        text.contains("route: under no subscription (no [leads] subscription is configured"),
        "{text}"
    );
    let unserved = cfg(&format!(
        "{}[subscriptions.a]\nvendor = \"claude\"\n",
        project.replace("{subs}", "subscriptions = [\"a\"]\n")
    ));
    let (text, code) = super::cli::check_with(
        &args,
        &unserved,
        sd.path(),
        Some("AB"),
        &budget,
        &login.env,
        Path::new("/nonexistent/meminfo"),
    )
    .await
    .unwrap();
    assert!(
        text.contains("route: no launch: no [leads] subscription applies")
            && text.contains("vendor \"claude-lead\""),
        "{text}"
    );
    assert_ne!(code, 0, "{text}");
}

#[tokio::test]
async fn share_zero_pauses_without_a_reading() {
    let w = World::new();
    let mut lp = w.lp();
    serve_usage(&mut lp); // The read always fails.
    let zero = cfg(&AB_BUDGET.replace(
        "[subscriptions.anthropic]\n",
        "[subscriptions.anthropic]\nautomatic_share = 0.0\n",
    ));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&zero).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
}

/// AB-4996: `automatic_share = 1` means "use all of it", not "launch into
/// a wall". The account's usage is read at a share of 1 too; at 100% no
/// automatic lead is launched, and the notice and the budget line name the
/// spent account and its reset, as for a fractional share. Under 100%, or
/// with the usage unreadable, share 1 launches as before; the unreadable
/// one says so, in a notice and in the budget line.
#[tokio::test]
async fn share_one_pauses_only_when_the_account_is_spent() {
    let one = whole_share();
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    let resets = w.clock.now() + 10 * 60 * MIN;
    set_usage(&reading, 100.0, Some(resets));
    w.demand("AB", 20 * MIN);
    let mut did = Vec::new();
    for _ in 0..3 {
        did.extend(lp.round(&one).await);
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"), "{did:?}");
    assert!(w.mux.launches().is_empty(), "{did:?}");
    let reset = super::rfc3339(resets);
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter().any(|n| n.kind == "budget-anthropic-spent"
            && n.message
                .contains("subscription anthropic's account has hit its weekly limit")
            && n.message.contains("100.0%")
            && n.message.contains(&format!("resets {reset}"))),
        "{n:?}"
    );
    let standing = lp
        .budget
        .standing("anthropic", &one.subscriptions["anthropic"], w.clock.now())
        .await;
    let line = super::cli::budget_text("anthropic", &standing);
    assert!(
        line.contains("subscription anthropic's account has hit its weekly limit")
            && line.contains(&format!("resets {reset}"))
            && line.contains("no automatic launches")
            && !line.contains("model call"),
        "{line}"
    );

    // Under the account's limit, share 1 is not paced or paused.
    set_usage(&reading, 99.0, Some(resets));
    w.clock.advance(crate::budget::CACHE_TTL.as_millis() as i64);
    let did = lp.round(&one).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert!(read_notices(w.tmp.path()).is_empty());

    // Unreadable: share 1 fails open, as it did before it read the usage.
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp);
    launched(&w, &mut lp, &one).await;
    let says = "subscription anthropic's weekly usage could not be read: no reading; its \
                automatic_share is 1, so automatic work is not paused";
    let n = read_notices(w.tmp.path());
    assert_eq!(n.len(), 1, "{n:?}");
    assert_eq!(
        (n[0].kind.as_str(), n[0].message.as_str()),
        ("budget-anthropic-unknown", says)
    );
    let sub = &one.subscriptions["anthropic"];
    let standing = lp.budget.standing("anthropic", sub, w.clock.now()).await;
    assert_eq!(
        super::cli::budget_text("anthropic", &standing),
        format!("budget: {says}\n")
    );
    // A reading clears the notice, and the line says when it would pause.
    set_usage(&reading, 99.0, None);
    lp.round(&one).await;
    assert!(read_notices(w.tmp.path()).is_empty());
    let standing = lp.budget.standing("anthropic", sub, w.clock.now()).await;
    let line = super::cli::budget_text("anthropic", &standing);
    assert!(line.contains("pauses only when"), "{line}");

    // A vendor with no usage reader is never paused, and no notice says so.
    let agy = crate::config::SubscriptionConfig {
        vendor: Some("agy".into()),
        automatic_share: Some(1.0),
        ..Default::default()
    };
    let standing = lp.budget.standing("g", &agy, w.clock.now()).await;
    assert_eq!(budget_notice_of(&standing), None);
    let line = super::cli::budget_text("g", &standing);
    assert!(line.contains("automatic work is never paused"), "{line}");
}

/// `leads list`/`leads check` name the headless subscription-billed
/// workers outside every budget — only once a `[subscriptions]` entry
/// exists, and not interactive (headless = false) workers.
#[test]
fn unbudgeted_workers_are_listed_once_a_subscription_exists() {
    const W: &str = "[workers.covered]\nagent = \"a\"\nmodel = \"m\"\nbilling = \"subscription\"\n\
        headless = true\ncommand = [\"x\"]\nsubscription = \"anthropic\"\n\
        [workers.stray]\nagent = \"a\"\nmodel = \"m\"\nbilling = \"subscription\"\n\
        headless = true\ncommand = [\"x\"]\n\
        [workers.attended]\nagent = \"a\"\nmodel = \"m\"\nbilling = \"subscription\"\n\
        headless = false\ncommand = [\"x\"]\n\
        [workers.api]\nagent = \"a\"\nmodel = \"m\"\nbilling = \"api\"\n\
        headless = true\ncommand = [\"x\"]\n";
    let line = super::cli::unbudgeted_line(&cfg(&format!("{W}{AB_BUDGET}"))).unwrap();
    assert!(line.contains(": stray\n"), "{line}");
    let none = super::cli::unbudgeted_line(&cfg(&W.replace("subscription = \"anthropic\"\n", "")));
    assert_eq!(none, None);
}

/// AB-3693: an unreadable budget is a notice, and the leads loop launches
/// no unattended lead while it lasts; failing open would leave the share
/// unenforced on a client that cannot read it (a macOS login in the
/// keychain was the case). Once a reading is in, the launch proceeds.
#[tokio::test]
async fn an_unreadable_budget_is_a_notice_and_no_unattended_launch() {
    let w = World::new();
    let mut lp = w.lp();
    let reading = serve_usage(&mut lp); // No reading: every read fails.
    let c = cfg(&AB_BUDGET.replace(
        "[subscriptions.anthropic]\n",
        "[subscriptions.anthropic]\nautomatic_share = 0.5\n",
    ));
    w.demand("AB", 20 * MIN);
    let mut did = Vec::new();
    for _ in 0..3 {
        did.extend(lp.round(&c).await);
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"), "{did:?}");
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter().any(|n| n.kind == "budget-anthropic-unknown"
            && n.message.contains("could not be read: no reading")
            && n.message.contains("no unattended lead is launched")),
        "{n:?}"
    );
    set_usage(&reading, 10.0, None);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
}

#[tokio::test]
async fn no_tmux_is_a_notice_and_no_launch() {
    let w = World::with_mux(FakeMux {
        no_tmux: true,
        ..Default::default()
    });
    let mut lp = w.lp();
    let c = cfg(AB);
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    lp.round(&c).await;
    assert!(w.mux.launches().is_empty());
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind == "tmux" && n.message.contains("tmux not found"))
    );
}

#[tokio::test]
async fn max_concurrent_counts_every_project() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg("[leads]\nenabled = true\nmax_concurrent = 1\n\
        [leads.projects.AB]\nrepo = \"/a\"\n[leads.projects.WEB]\nrepo = \"/w\"\n");
    w.demand("AB", 20 * MIN);
    w.demand("WEB", 20 * MIN);
    lp.round(&c).await;
    lp.round(&c).await;
    lp.round(&c).await;
    assert_eq!(w.mux.launches().len(), 1);
}

#[tokio::test]
async fn a_lowered_max_concurrent_winds_the_newest_down() {
    let w = World::new();
    let mut lp = w.lp();
    let two = cfg("[leads]\nenabled = true\n\
        [leads.projects.AB]\nrepo = \"/a\"\n[leads.projects.WEB]\nrepo = \"/w\"\n");
    w.demand("AB", 20 * MIN);
    lp.round(&two).await;
    lp.round(&two).await;
    w.clock.advance(MIN);
    w.demand("WEB", 20 * MIN);
    lp.round(&two).await;
    lp.round(&two).await;
    assert_eq!(w.mux.launches().len(), 2);
    let one = cfg(&toml::to_string(&two)
        .unwrap()
        .replace("[leads]\n", "[leads]\nmax_concurrent = 1\n"));
    assert_eq!(one.leads.max_concurrent(), 1);
    lp.round(&one).await;
    assert!(w.pd("AB").current().unwrap().wind_down.is_none());
    assert!(w.pd("WEB").current().unwrap().wind_down.is_some());
}

#[tokio::test]
async fn a_restarted_service_adopts_the_running_session() {
    let w = World::new();
    let c = cfg(AB);
    {
        let mut lp = w.lp();
        launched(&w, &mut lp, &c).await;
        w.lead_claims("AB");
        lp.round(&c).await;
    }
    // A new loop: the service started again.
    let mut lp = w.lp();
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert_eq!(w.mux.launches().len(), 1, "no second launch");
    assert!(w.pd("AB").current().is_some());
    // And it still watches it: a leads stop winds it down.
    w.pd("AB").set_stop(true).unwrap();
    w.mux.with("AB", |p| p.screen = "│ > ".into());
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
}

#[tokio::test]
async fn after_a_reboot_a_vanished_session_is_classified() {
    let w = World::new();
    let c = cfg(AB);
    {
        let mut lp = w.lp();
        launched(&w, &mut lp, &c).await;
        w.lead_claims("AB");
        lp.round(&c).await;
    }
    // Reboot: the tmux server is gone; the lease is still held.
    w.mux.panes.lock().unwrap().clear();
    let mut lp = w.lp();
    *w.server.down.lock().unwrap() = true;
    lp.round(&c).await;
    assert!(
        w.pd("AB").current().unwrap().ended.is_some(),
        "kept until the server can be asked"
    );
    *w.server.down.lock().unwrap() = false;
    let s = w.pd("AB").current().unwrap().session;
    lp.round(&c).await;
    assert!(w.pd("AB").current().is_none());
    assert!(w.server.called(&format!("release AB {s}")));
    assert_eq!(w.pd("AB").deaths().count, 1);
}

// Live reload: the config each round comes from the Dispatcher, which
// re-reads client.toml.

fn dispatcher(path: &Path, text: &str) -> Arc<crate::dispatch::Dispatcher> {
    std::fs::write(path, text).unwrap();
    crate::dispatch::Dispatcher::with_options(
        cfg(text),
        "http://127.0.0.1:9".into(),
        path.parent().unwrap().to_path_buf(),
        vec![],
        None,
        crate::dispatch::Options {
            config_path: Some(path.to_path_buf()),
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn unlisting_a_project_winds_its_lead_down_without_a_restart() {
    let w = World::new();
    let file = w.tmp.path().join("client.toml");
    let d = dispatcher(&file, AB);
    let mut lp = w.lp();
    launched(&w, &mut lp, &d.current_config()).await;
    w.lead_claims("AB");
    w.mux.with("AB", |p| p.screen = "│ > ".into());
    std::fs::write(&file, "[leads]\nenabled = true\n").unwrap();
    let did = lp.round(&d.current_config()).await;
    assert!(
        did.iter()
            .any(|l| l.contains("AB is not in [leads.projects]")),
        "{did:?}"
    );
    w.clock.advance(MIN);
    lp.round(&d.current_config()).await;
    assert_eq!(w.mux.typed("AB"), [SUSPEND_INSTRUCTION]);
    // It suspends and exits: classified clean though unlisted.
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&d.current_config()).await;
    assert!(w.pd("AB").last_end().unwrap().clean);
    // [leads] turned off winds every lead down.
    std::fs::write(&file, AB).unwrap();
    w.clock.advance(120 * MIN);
    w.demand("AB", 20 * MIN);
    lp.round(&d.current_config()).await;
    lp.round(&d.current_config()).await;
    assert!(w.mux.exists("AB"));
    std::fs::write(&file, AB.replace("enabled = true", "enabled = false")).unwrap();
    let did = lp.round(&d.current_config()).await;
    assert!(
        did.iter().any(|l| l.contains("[leads] enabled is off")),
        "{did:?}"
    );
}

#[tokio::test]
async fn a_changed_command_leaves_the_running_session_and_applies_at_the_next_launch() {
    let w = World::new();
    let file = w.tmp.path().join("client.toml");
    let d = dispatcher(&file, AB);
    let mut lp = w.lp();
    launched(&w, &mut lp, &d.current_config()).await;
    w.lead_claims("AB");
    let before = w.pd("AB").current().unwrap();
    std::fs::write(
        &file,
        AB.replace(
            "repo = \"/src/ab\"",
            "repo = \"/src/ab2\"\ncommand = [\"/opt/claude\", \"--model\", \"opus\"]",
        ),
    )
    .unwrap();
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&d.current_config()).await;
    }
    assert_eq!(w.pd("AB").current().unwrap(), {
        let mut b = before.clone();
        b.converted = true;
        b.unit = Some(tmux::scope_unit("AB", &b.session));
        b
    });
    assert!(w.mux.typed("AB").is_empty() && w.mux.exists("AB"));
    w.lead_suspends("AB");
    w.mux.with("AB", |p| p.dead = Some(Some(0)));
    lp.round(&d.current_config()).await;
    w.clock.advance(60 * MIN);
    w.demand("AB", 15 * MIN);
    lp.round(&d.current_config()).await;
    lp.round(&d.current_config()).await;
    let l = &w.mux.launches()[1];
    assert_eq!(l.dir, PathBuf::from("/src/ab2"));
    assert_eq!(
        &l.argv[..5],
        [
            "/opt/claude",
            "--model",
            "opus",
            "--session-id",
            &l.env[1].1
        ]
    );
}

#[tokio::test]
async fn a_broken_client_toml_winds_nothing_down() {
    let w = World::new();
    let file = w.tmp.path().join("client.toml");
    let d = dispatcher(&file, AB);
    let mut lp = w.lp();
    launched(&w, &mut lp, &d.current_config()).await;
    w.lead_claims("AB");
    w.mux.with("AB", |p| p.screen = "│ > ".into());
    std::fs::write(&file, "[leads\nthis is not toml").unwrap();
    for _ in 0..5 {
        w.clock.advance(MIN);
        let did = lp.round(&d.current_config()).await;
        assert!(did.is_empty(), "{did:?}");
    }
    assert!(w.pd("AB").current().unwrap().wind_down.is_none());
    assert!(w.mux.typed("AB").is_empty());
}

#[tokio::test]
async fn removing_and_re_adding_a_project_keeps_its_deaths_and_launches() {
    let w = World::new();
    let file = w.tmp.path().join("client.toml");
    let d = dispatcher(&file, AB);
    let mut lp = w.lp();
    launched(&w, &mut lp, &d.current_config()).await;
    w.mux.with("AB", |p| p.dead = Some(Some(1)));
    lp.round(&d.current_config()).await;
    assert_eq!(w.pd("AB").deaths().count, 1);
    std::fs::write(&file, "[leads]\nenabled = true\n").unwrap();
    lp.round(&d.current_config()).await;
    std::fs::write(&file, AB).unwrap();
    w.server.set("AB", |d| d.lead_lease = None);
    lp.round(&d.current_config()).await;
    lp.round(&d.current_config()).await;
    assert!(!w.mux.exists("AB"), "still backing off");
    assert_eq!(w.pd("AB").deaths().count, 1);
    assert_eq!(w.pd("AB").launches().today(w.clock.now()), 1);
}

#[test]
fn the_argv_adds_claudes_session_id_only_for_claude() {
    let p = "go".to_string();
    assert_eq!(
        launch_argv(&["claude".into()], "u", p.clone()),
        ["claude", "--session-id", "u", "go"]
    );
    assert_eq!(launch_argv(&["pi".into()], "u", p.clone()), ["pi", "go"]);
    assert_eq!(
        launch_argv(
            &["claude".into(), "--resume".into(), "x".into()],
            "u",
            p.clone()
        ),
        ["claude", "--resume", "x", "go"]
    );
    assert_eq!(
        launch_argv(&["claude".into(), "--resume=x".into()], "u", p),
        ["claude", "--resume=x", "go"]
    );
}

#[test]
fn old_logs_are_swept() {
    let tmp = tempfile::tempdir().unwrap();
    let pd = ProjectDir::new(tmp.path(), "AB");
    let log = pd.log_path(0, "s");
    state::write_text(&log, "x").unwrap();
    state::write_text(&pd.dir.join("deaths"), "{}").unwrap();
    assert_eq!(sweep_logs(tmp.path(), Duration::from_secs(3600)), 0);
    let f = std::fs::File::options().write(true).open(&log).unwrap();
    f.set_modified(std::time::SystemTime::now() - Duration::from_secs(7200))
        .unwrap();
    assert_eq!(sweep_logs(tmp.path(), Duration::from_secs(3600)), 1);
    assert!(!log.exists() && pd.dir.join("deaths").exists());
}

/// `leads check` and `leads list` state the taper and whether the burn
/// window is open (AB-3628), so a late-week burst is explicable.
#[test]
fn the_budget_line_states_the_taper_and_the_burn_window() {
    use crate::budget::{Allowance, Phase, Standing};
    let a = Allowance {
        allowed: 0.25,
        share: 0.5,
        phase: Phase::Paced { elapsed: 0.5 },
        resets_at_ms: Some(10 * WEEK),
        burn_opens_ms: Some(10 * WEEK - 12 * 60 * MIN),
    };
    let paced = super::cli::budget_text(
        "anthropic",
        &Standing::Under {
            used_percent: 10.0,
            allowance: a,
            source: None,
        },
    );
    assert!(paced.contains("under the paced limit (25.0%"), "{paced}");
    assert!(paced.contains("50% of the week elapsed"), "{paced}");
    assert!(paced.contains("the burn window opens"), "{paced}");
    let burn = super::cli::budget_text(
        "anthropic",
        &Standing::Under {
            used_percent: 70.0,
            allowance: Allowance {
                allowed: 1.0,
                phase: Phase::Burn,
                burn_opens_ms: None,
                ..a
            },
            source: None,
        },
    );
    assert!(burn.contains("the burn window is open"), "{burn}");
    assert!(!burn.contains("opens"), "{burn}");
}

/// AB-3126: the launch records the `[leads]` subscription it launched
/// under, in the session's environment (which `dispatch` reads) and in its
/// `current.json`.
#[tokio::test]
async fn a_launch_records_the_subscription_it_was_launched_under() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg("[leads]\nenabled = true\nsubscription = \"anthropic\"\n\
        [leads.projects.AB]\nrepo = \"/src/ab\"\n\
        [subscriptions.anthropic]\nautomatic_share = 1.0\n");
    launched(&w, &mut lp, &c).await;
    let l = &w.mux.launches()[0];
    let env: HashMap<_, _> = l.env.iter().cloned().collect();
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "anthropic");
    assert_eq!(
        w.pd("AB").current().unwrap().subscription.as_deref(),
        Some("anthropic")
    );
}

/// A fake lead login and a real repo for the launch preflight (AB-3647).
struct Login {
    _tmp: tempfile::TempDir,
    env: preflight::LeadEnv,
    repo: PathBuf,
}

impl Login {
    fn new() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let profile = tmp.path().join("profile");
        let repo = tmp.path().join("ab");
        for d in [&home, &profile, &repo] {
            std::fs::create_dir_all(d).unwrap();
        }
        tools_in(&profile);
        Login {
            env: preflight::LeadEnv {
                config_dir: Some(profile),
                home: Some(home),
                oauth_token: false,
                keychain: false,
            },
            repo: std::fs::canonicalize(&repo).unwrap(),
            _tmp: tmp,
        }
    }
    fn home(&self) -> &Path {
        self.env.home.as_deref().unwrap()
    }
    fn profile(&self) -> &Path {
        self.env.config_dir.as_deref().unwrap()
    }
    /// A login whose refresh token expires at `at`.
    fn login_until(&self, at: i64) {
        std::fs::write(
            self.profile().join(".credentials.json"),
            serde_json::json!({"claudeAiOauth": {
                "accessToken": "a", "expiresAt": at,
                "refreshToken": "r", "refreshTokenExpiresAt": at,
            }})
            .to_string(),
        )
        .unwrap();
    }
    fn trusted(&self) -> Option<bool> {
        let t = std::fs::read_to_string(self.profile().join(".claude.json")).ok()?;
        let v: serde_json::Value = serde_json::from_str(&t).unwrap();
        v["projects"][self.repo.to_str().unwrap()]["hasTrustDialogAccepted"].as_bool()
    }
    fn cfg(&self) -> Config {
        cfg(&format!(
            "[leads]\nenabled = true\n[leads.projects.AB]\nrepo = {:?}\n",
            self.repo.to_str().unwrap()
        ))
    }
}

const DAY: i64 = 24 * 60 * MIN;

/// A token in a fake server definition, which no message may show.
const SERVER_SECRET: &str = "fake-mcp-secret-4113";

/// The lead's tools in the profile `dir`, as `claude mcp add --scope user`
/// and `claude plugin install` record them (AB-4113): the two MCP servers
/// in `<dir>/.claude.json` and the plugin in `<dir>/settings.json`. For the
/// default profile the global config is `$HOME/.claude.json`, so pass the
/// home and the settings dir apart with [`tools_at`].
fn tools_in(dir: &Path) {
    tools_at(
        &dir.join(".claude.json"),
        &dir.join("settings.json"),
        &["autobahn", "autobahn-client"],
    );
}

/// `servers` in the global config `global` (each with a definition holding
/// [`SERVER_SECRET`]), merged into what is there, and the plugin enabled in
/// `settings`.
fn tools_at(global: &Path, settings: &Path, servers: &[&str]) {
    std::fs::create_dir_all(global.parent().unwrap()).unwrap();
    std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
    let mut v: serde_json::Value = std::fs::read_to_string(global)
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let mut defs = serde_json::Map::new();
    for s in servers {
        defs.insert(
            s.to_string(),
            serde_json::json!({"type": "http", "url": "http://127.0.0.1:1/mcp",
                "headers": {"Authorization": format!("Bearer {SERVER_SECRET}")}}),
        );
    }
    v["mcpServers"] = serde_json::Value::Object(defs);
    std::fs::write(global, v.to_string()).unwrap();
    std::fs::write(
        settings,
        serde_json::json!({"enabledPlugins": {"autobahn-skills@autobahn": true},
            "env": {"SOME_TOKEN": SERVER_SECRET}})
        .to_string(),
    )
    .unwrap();
}

#[tokio::test]
async fn the_preflight_seeds_repo_trust_before_the_launch() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 + 30 * DAY);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    assert_eq!(login.trusted(), None);
    launched(&w, &mut lp, &c).await;
    // The record an interactively trusted repo has, written before tmux
    // started the CLI.
    assert_eq!(login.trusted(), Some(true));
    // And the first-run answers (AB-3709): no theme picker, no Chrome
    // dialog.
    let v: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(login.profile().join(".claude.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(v["hasCompletedOnboarding"], true);
    assert_eq!(v["claudeInChromeDefaultEnabled"], false);
    let l = &w.mux.launches()[0];
    let env: HashMap<_, _> = l.env.iter().cloned().collect();
    assert_eq!(env["DISABLE_AUTOUPDATER"], "1");
    assert_eq!(
        env["CLAUDE_CONFIG_DIR"],
        login.profile().display().to_string()
    );
    assert!(!w.server.called("owner_task"), "{:?}", w.server.calls());
}

#[tokio::test]
async fn an_unrecognized_trust_record_blocks_the_launch_with_a_notice() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 + 30 * DAY);
    std::fs::write(login.profile().join(".claude.json"), "[]").unwrap();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(w.mux.launches().is_empty());
    assert_eq!(w.pd("AB").deaths(), Deaths::default());
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter()
            .any(|n| n.kind == "preflight" && n.message.contains("repo trust")),
        "{n:?}"
    );
}

#[tokio::test]
async fn expired_credentials_block_the_launch_with_one_owner_task_and_no_death() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    for _ in 0..5 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(
        w.mux.launches().is_empty(),
        "an expired login launches nothing"
    );
    assert_eq!(w.pd("AB").deaths(), Deaths::default());
    assert!(w.pd("AB").launches().today(w.clock.now()) == 0);
    let tasks: Vec<String> = w
        .server
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("owner_task"))
        .collect();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(tasks[0].contains("needs signing in"), "{tasks:?}");
    // The owner's step is asked as an action (AB-3986), once, with the
    // default answers recommended done, and remembered with the task.
    assert!(
        w.server.called("ask_owner AB-99 action done"),
        "{:?}",
        w.server.calls()
    );
    assert!(
        w.server
            .called("question_text AB-99 Sign in the lead login on box.")
    );
    assert_eq!(
        state::credentials_task(w.tmp.path()).and_then(|t| t.question),
        Some("AB-99#q1".into())
    );
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind == "credentials")
    );

    // Signed in again: the unanswered action is withdrawn, the task closes
    // and the lead launches.
    login.login_until(w.clock.now() + 30 * DAY);
    lp.round(&c).await;
    assert!(
        w.server.called("withdraw_question AB-99#q1"),
        "{:?}",
        w.server.calls()
    );
    assert!(
        w.server.called("close_owner_task AB-99"),
        "{:?}",
        w.server.calls()
    );
    assert!(w.mux.exists("AB"));
    assert!(state::credentials_task(w.tmp.path()).is_none());
    assert!(
        !read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind.starts_with("credentials"))
    );
}

/// AB-4676: a service that registered keeps running rounds after `[leads]`
/// goes off, so [`run_every`]'s idle clearing does not run; the round itself
/// clears the credentials notice it left, and leaves the owner task and its
/// question as they are (AB-4449 owns those).
#[tokio::test]
async fn a_credentials_notice_is_cleared_by_the_round_after_leads_go_off() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    assert!(lp.registered.is_some());
    let has = |kind: &str| {
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.project.is_empty() && n.kind == kind)
    };
    assert!(has("credentials"));
    set_notice(w.tmp.path(), "", "credentials-expiring", Some("held"), T0);
    let task = state::credentials_task(w.tmp.path());
    assert!(task.is_some());

    let off = cfg(&format!(
        "[leads]\nenabled = false\n[leads.projects.AB]\nrepo = {:?}\n",
        login.repo.to_str().unwrap()
    ));
    w.clock.advance(MIN);
    lp.round(&off).await;
    assert!(!has("credentials"), "{:?}", read_notices(w.tmp.path()));
    assert!(!has("credentials-expiring"));
    assert_eq!(state::credentials_task(w.tmp.path()), task);
    assert!(
        !w.server.called("close_owner_task"),
        "{:?}",
        w.server.calls()
    );
    assert!(!w.server.called("withdraw_question"));
}

/// The owner ticks the credentials action off (AB-3986): the client
/// applies the answer with a note saying it keeps checking, and the task
/// stays until a check passes. A `wont` is applied too, recorded as such.
#[tokio::test]
async fn an_answered_credentials_action_is_applied_by_the_client() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    assert!(w.server.called("ask_owner AB-99 action done"));
    w.server.set("AB", |d| {
        d.client_questions = vec![Question {
            id: "AB-99#q1".into(),
            state: "answered".into(),
            answer: Some("done".into()),
            answer_note: None,
        }]
    });
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(
        w.server
            .called("apply_answer AB-99#q1 the client checks the login"),
        "{:?}",
        w.server.calls()
    );
    // Still expired, so the task stays and nothing launches; the `done`
    // was not true, so the action is asked again, once, on the same task.
    assert!(!w.server.called("close_owner_task"));
    assert!(w.mux.launches().is_empty());
    assert_eq!(
        state::credentials_task(w.tmp.path()).and_then(|t| t.question),
        Some("AB-99#q2".into())
    );
    w.server.set("AB", |d| {
        d.client_questions = vec![Question {
            id: "AB-99#q2".into(),
            state: "open".into(),
            answer: None,
            answer_note: None,
        }]
    });
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert_eq!(asks(&w), 2, "{:?}", w.server.calls());
    assert_eq!(owner_tasks(&w), 1, "{:?}", w.server.calls());

    // A `wont` is applied and not asked again.
    w.server.set("AB", |d| {
        d.client_questions = vec![Question {
            id: "AB-99#q2".into(),
            state: "answered".into(),
            answer: Some("wont".into()),
            answer_note: None,
        }]
    });
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.server.called("apply_answer AB-99#q2 recorded"));
    w.server.set("AB", |d| d.client_questions = vec![]);
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert_eq!(asks(&w), 2, "{:?}", w.server.calls());
}

fn asks(w: &World) -> usize {
    w.server
        .calls()
        .iter()
        .filter(|c| c.starts_with("ask_owner AB-99 "))
        .count()
}

fn owner_tasks(w: &World) -> usize {
    w.server
        .calls()
        .iter()
        .filter(|c| c.starts_with("owner_task"))
        .count()
}

/// A failed ask (AB-3986 review): the task is kept, and a later round asks
/// on it, once, instead of leaving a bare label and opening no other task.
#[tokio::test]
async fn a_failed_credentials_ask_is_retried_on_the_same_task() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    *w.server.ask_fails.lock().unwrap() = 1;
    lp.round(&c).await;
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| (t.task, t.question)),
        Some(("AB-99".into(), None))
    );
    for _ in 0..4 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    assert_eq!(owner_tasks(&w), 1, "{:?}", w.server.calls());
    assert_eq!(asks(&w), 2, "one failed, one asked: {:?}", w.server.calls());
    assert_eq!(
        state::credentials_task(w.tmp.path()).and_then(|t| t.question),
        Some("AB-99#q1".into())
    );
}

/// A credentials task held without a question that someone closes by hand
/// while the login still fails (AB-4449): the server refuses the ask on the
/// closed task, the client drops it, and the next round opens another and
/// asks on it, instead of a refused ask every round.
#[tokio::test]
async fn a_credentials_task_closed_by_hand_is_replaced() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    *w.server.ask_fails.lock().unwrap() = 1;
    lp.round(&c).await;
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| (t.task, t.question)),
        Some(("AB-99".into(), None))
    );
    w.server.close_by_hand("AB-99");
    for _ in 0..10 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    let on_99 = w
        .server
        .calls()
        .iter()
        .filter(|c| c.starts_with("ask_owner AB-99 "))
        .count();
    assert_eq!(on_99, 2, "one failed, one refused: {:?}", w.server.calls());
    assert_eq!(w.server.opened_tasks(), 2, "{:?}", w.server.calls());
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| (t.task, t.question)),
        Some(("AB-100".into(), Some("AB-100#q1".into())))
    );
    assert!(w.mux.launches().is_empty());
}

/// An ask the server refuses on an open task, for example for a text that
/// is too long, round after round (AB-4449): the client keeps the task and
/// asks on it again, and closes it when the login passes. Dropped, it would
/// stay open for good.
#[tokio::test]
async fn an_ask_refused_on_an_open_task_leaves_one_task() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    *w.server.ask_refused.lock().unwrap() = true;
    for _ in 0..10 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert_eq!(asks(&w), 10, "{:?}", w.server.calls());
    assert_eq!(owner_tasks(&w), 1, "{:?}", w.server.calls());
    assert!(!w.server.called("asked "), "{:?}", w.server.calls());
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| (t.task, t.question)),
        Some(("AB-99".into(), None))
    );
    login.login_until(w.clock.now() + 30 * DAY);
    lp.round(&c).await;
    assert!(
        w.server.called("close_owner_task AB-99"),
        "{:?}",
        w.server.calls()
    );
    assert!(state::credentials_task(w.tmp.path()).is_none());
}

/// A refused token (a 401) keeps the held task too: it is asked on again,
/// with no `owner_task` call per round (AB-4449).
#[tokio::test]
async fn an_ask_with_a_refused_token_keeps_the_task() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    *w.server.ask_unauthorized.lock().unwrap() = true;
    for _ in 0..4 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert_eq!(asks(&w), 4, "{:?}", w.server.calls());
    assert_eq!(owner_tasks(&w), 1, "{:?}", w.server.calls());
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| (t.task, t.question)),
        Some(("AB-99".into(), None))
    );
}

/// The login passes and the withdrawal of the action gets no answer
/// (AB-4449): the task stays open for the round, as on a failed close, and
/// a later round withdraws the action and then closes the task, so no
/// action stays open on a done task. A withdrawal the server refuses (the
/// answer is already applied) still lets the task close.
#[tokio::test]
async fn a_failed_credentials_withdrawal_keeps_the_task_open() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    assert_eq!(
        state::credentials_task(w.tmp.path()).and_then(|t| t.question),
        Some("AB-99#q1".into())
    );
    login.login_until(w.clock.now() + 30 * DAY);
    *w.server.withdraw_fails.lock().unwrap() = 1;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.server.called("withdraw_question AB-99#q1"));
    assert!(
        !w.server.called("close_owner_task"),
        "{:?}",
        w.server.calls()
    );
    assert!(state::credentials_task(w.tmp.path()).is_some());
    w.clock.advance(MIN);
    lp.round(&c).await;
    let calls = w.server.calls();
    let withdrawals: Vec<usize> = calls
        .iter()
        .enumerate()
        .filter(|(_, c)| c.starts_with("withdraw_question AB-99#q1"))
        .map(|(i, _)| i)
        .collect();
    let close = calls
        .iter()
        .position(|c| c == "close_owner_task AB-99")
        .expect("the task closes");
    assert_eq!(withdrawals.len(), 2, "{calls:?}");
    assert!(withdrawals[1] < close, "{calls:?}");
    assert!(state::credentials_task(w.tmp.path()).is_none());
}

#[tokio::test]
async fn a_refused_credentials_withdrawal_still_closes_the_task() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    login.login_until(w.clock.now() + 30 * DAY);
    *w.server.withdraw_refused.lock().unwrap() = true;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.server.called("withdraw_question AB-99#q1"));
    assert!(
        w.server.called("close_owner_task AB-99"),
        "{:?}",
        w.server.calls()
    );
    assert!(state::credentials_task(w.tmp.path()).is_none());
    assert!(w.mux.exists("AB"));
}

/// A state file from a client before actions has no question: the task is
/// asked on, once, and no second task opens.
#[tokio::test]
async fn a_credentials_task_from_an_older_client_is_asked_on() {
    let w = World::new();
    let login = Login::new();
    login.login_until(T0 - MIN);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    // The file as a client before actions wrote it, without `question`.
    let dir = w.tmp.path().join("leads");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("credentials-task.json"),
        r#"{"kind":"expired","project":"AB","task":"AB-7"}"#,
    )
    .unwrap();
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| t.task),
        Some("AB-7".into())
    );
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.server.called("owner_task"), "{:?}", w.server.calls());
    let n = w
        .server
        .calls()
        .iter()
        .filter(|c| c.starts_with("ask_owner AB-7 action"))
        .count();
    assert_eq!(n, 1, "{:?}", w.server.calls());
    assert_eq!(
        state::credentials_task(w.tmp.path()).and_then(|t| t.question),
        Some("AB-7#q1".into())
    );
}

/// Two claude subscriptions whose profiles are `a` and `b` under the
/// login's temporary directory, for the routed preflight (AB-3041).
fn two_profiles(login: &Login, b: &Path) -> (PathBuf, Config) {
    let a = login._tmp.path().join("a");
    std::fs::create_dir_all(&a).unwrap();
    std::fs::create_dir_all(b).unwrap();
    tools_in(&a);
    tools_in(b);
    let c = cfg(&format!(
        "[leads]\nenabled = true\nsubscriptions = [\"a\", \"b\"]\n\
         [leads.projects.AB]\nrepo = {:?}\n\
         [subscriptions.a]\nprofile = {:?}\n[subscriptions.b]\nprofile = {:?}\n",
        login.repo.to_str().unwrap(),
        a.to_str().unwrap(),
        b.to_str().unwrap()
    ));
    (a, c)
}

/// A login file in `profile` whose refresh token expires at `at`.
fn login_in(profile: &Path, at: i64) {
    std::fs::write(
        profile.join(".credentials.json"),
        serde_json::json!({"claudeAiOauth": {
            "accessToken": "a", "expiresAt": at,
            "refreshToken": "r", "refreshTokenExpiresAt": at,
        }})
        .to_string(),
    )
    .unwrap();
}

/// AB-3041: the routed preflight checks the chosen subscription's own
/// login, in its own profile, even when that profile is the service's
/// own `CLAUDE_CONFIG_DIR` — not the primary's credentials file. The
/// primary's missing login is named in the notice and the owner task, and
/// stops only the launches routed to it.
#[tokio::test]
async fn the_routed_preflight_checks_the_chosen_login_in_the_services_own_profile() {
    let w = World::new();
    let login = Login::new();
    let b = login.profile().to_path_buf();
    let (_a, c) = two_profiles(&login, &b);
    login_in(&b, T0 + 30 * DAY);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let usages = serve_usages(&mut lp);
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    let env = launch_env_of(&w);
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "b");
    assert_eq!(env["CLAUDE_CONFIG_DIR"], b.display().to_string());
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter().any(|n| n.kind == "credentials"
            && n.message.contains("under an expired login")
            && n.message.contains("subscription a's login")),
        "{n:?}"
    );
    assert!(
        w.server
            .called("owner_task AB automatic leads on box: the lead login of subscription a needs signing in"),
        "{:?}",
        w.server.calls()
    );
}

/// AB-3041: the ordinary routed case — the chosen profile differs from
/// the service's, which has no login at all: the launch is checked and
/// seeded in the chosen profile and runs there.
#[tokio::test]
async fn the_routed_preflight_checks_and_seeds_the_chosen_profile() {
    let w = World::new();
    let login = Login::new();
    let b = login._tmp.path().join("b");
    let (a, c) = two_profiles(&login, &b);
    login_in(&a, T0 + 30 * DAY);
    login_in(&b, T0 + 30 * DAY);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let usages = serve_usages(&mut lp);
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert_eq!(
        launch_env_of(&w)["CLAUDE_CONFIG_DIR"],
        b.display().to_string()
    );
    // Seeded in b's profile, not the service's.
    assert!(b.join(".claude.json").is_file());
    assert_eq!(login.trusted(), None);
    assert!(
        !read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind.starts_with("credentials")),
    );
}

/// AB-3041: a routed lead that dies has its usage recorded from its own
/// profile, and a prompt it stopped at is to be answered in that login.
#[tokio::test]
async fn a_dead_routed_lead_is_read_and_asked_about_in_its_own_profile() {
    let w = World::new();
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    let c = cfg(TWO_SUBS);
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + WEEK / 2));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + WEEK / 4));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    let cur = w.pd("AB").current().unwrap();
    assert_eq!(cur.profile.as_deref(), Some(Path::new("/profiles/b")));
    w.mux.with("AB", |p| p.screen = CHROME_DIALOG.into());
    w.clock.advance(3 * MIN);
    lp.round(&c).await;
    assert!(
        w.server
            .called(&format!("record_usage_profile {} /profiles/b", cur.session)),
        "{:?}",
        w.server.calls()
    );
    lp.round(&c).await;
    assert!(
        w.server
            .calls()
            .iter()
            .any(|l| l.starts_with("question_text") && l.contains("CLAUDE_CONFIG_DIR=/profiles/b")),
        "{:?}",
        w.server.calls()
    );
}

/// AB-3041: `leads check` names the subscription the next launch would
/// run under and why — an open burn window here — and runs the preflight
/// in that subscription's login, not the primary's.
#[tokio::test]
async fn leads_check_names_the_route_and_checks_its_login() {
    let w = World::new();
    let login = Login::new();
    let b = login._tmp.path().join("b");
    // a resets sooner but never burns; b's default window is open. a's
    // login is missing, b's valid.
    let (_a, c) = two_profiles(&login, &b);
    let mut c = c;
    c.subscriptions.get_mut("a").unwrap().burn_window_hours = Some(0.0);
    login_in(&b, T0 + 30 * DAY);
    let mut lp = w.lp();
    let usages = serve_usages(&mut lp);
    set_sub_usage(&usages, "a", 10.0, Some(w.clock.now() + 6 * 60 * MIN));
    set_sub_usage(&usages, "b", 10.0, Some(w.clock.now() + 10 * 60 * MIN));
    let now = w.clock.now();
    let pools = super::lead_pools(&c, &lp.budget, now).await;
    let logins = super::lead_logins(&c, &login.env, now);
    let p = c.leads.project("AB").unwrap();
    let (text, bad) = super::cli::launch_lines(p, &pools, &logins);
    assert!(
        text.contains("route: under subscription b (") && text.contains("burn window is open"),
        "{text}"
    );
    assert!(
        text.contains("preflight (subscription b's login): ok"),
        "{text}"
    );
    assert!(!bad, "{text}");
    // Routed to a, its missing login fails the preflight.
    set_sub_usage(&usages, "b", 100.0, Some(w.clock.now() + 10 * 60 * MIN));
    // A fresh budget, so the new reading is not served from the cache.
    let budget = crate::budget::Budget::with_fake(Some(crate::budget::FakeUsage(Arc::new({
        let u = usages.clone();
        move |name, _| {
            u.lock()
                .unwrap()
                .get(name)
                .cloned()
                .ok_or_else(|| anyhow::anyhow!("no reading"))
        }
    }))));
    let pools = super::lead_pools(&c, &budget, now).await;
    let (text, bad) = super::cli::launch_lines(p, &pools, &logins);
    assert!(text.contains("route: under subscription a ("), "{text}");
    assert!(
        text.contains("preflight (subscription a's login): FAILED"),
        "{text}"
    );
    assert!(bad, "{text}");
}

#[tokio::test]
async fn a_login_near_its_expiry_warns_once_and_launches() {
    let w = World::new();
    let login = Login::new();
    // Inside the default 48 hours.
    login.login_until(T0 + DAY);
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    launched(&w, &mut lp, &c).await;
    for _ in 0..3 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    let tasks: Vec<String> = w
        .server
        .calls()
        .into_iter()
        .filter(|c| c.starts_with("owner_task"))
        .collect();
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(tasks[0].contains("expires soon"), "{tasks:?}");
    assert_eq!(
        state::credentials_task(w.tmp.path()).map(|t| t.kind),
        Some("expiring".into())
    );

    // The warning is configurable: at 12 hours this login is no warning,
    // and the task closes.
    let mut c12 = c.clone();
    c12.leads.credentials_warn_hours = Some(12);
    lp.round(&c12).await;
    assert!(w.server.called("close_owner_task AB-99"));
}

#[tokio::test]
async fn a_non_claude_lead_cli_is_not_preflighted() {
    let w = World::new();
    let login = Login::new();
    // No credentials at all; the CLI is not claude.
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let mut c = login.cfg();
    c.leads.projects.get_mut("AB").unwrap().command = vec!["pi".into()];
    launched(&w, &mut lp, &c).await;
    assert_eq!(
        login.trusted(),
        None,
        "nothing written for a CLI it does not know"
    );
    let env: HashMap<_, _> = w.mux.launches()[0].env.iter().cloned().collect();
    assert!(!env.contains_key("DISABLE_AUTOUPDATER"));
    assert!(!w.server.called("owner_task"));
}

#[tokio::test]
async fn demand_asks_carry_each_projects_opt_ins() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg("[leads]\nenabled = true\n\
        [leads.projects.AB]\nrepo = \"/a\"\nready_aged = true\n\
        [leads.projects.WEB]\nrepo = \"/w\"\nresearch_inbox = true\n\
        ready_aged_minutes = 90\n\
        [leads.projects.OPS]\nrepo = \"/o\"\nready_aged = true\nready_aged_minutes = 20\n");
    lp.round(&c).await;
    let mut asks = w.server.asks.lock().unwrap().clone();
    asks.sort_by(|a, b| a.0.cmp(&b.0));
    let ask = |research_inbox, ready_aged_minutes| DemandAsk {
        research_inbox,
        ready_aged_minutes,
    };
    assert_eq!(
        asks,
        [
            ("AB".to_string(), ask(false, Some(45))),
            ("OPS".to_string(), ask(false, Some(20))),
            // ready_aged_minutes alone does not opt in.
            ("WEB".to_string(), ask(true, None)),
        ]
    );
}

/// Two claude subscriptions never gated by a budget, in this order: `first`
/// and `second`, each `(name, profile)`, for the AB-4113 tests.
fn two_unlimited(login: &Login, first: (&str, &str), second: (&str, &str)) -> Config {
    cfg(&format!(
        "[leads]\nenabled = true\nsubscriptions = [{:?}, {:?}]\n\
         [leads.projects.AB]\nrepo = {:?}\n\
         [subscriptions.{}]\nautomatic_share = 1\nprofile = {:?}\n\
         [subscriptions.{}]\nautomatic_share = 1\nprofile = {:?}\n",
        first.0,
        second.0,
        login.repo.to_str().unwrap(),
        first.0,
        first.1,
        second.0,
        second.1,
    ))
}

/// AB-4113: a subscription whose profile is the default directory
/// (`~/.claude`) launches with CLAUDE_CONFIG_DIR removed, not set: set to
/// `~/.claude`, Claude Code reads `~/.claude/.claude.json`, which lacks the
/// user-scope MCP servers of `~/.claude.json`. The preflight reads and
/// seeds `$HOME/.claude.json`, and the record has no profile. Under another
/// directory the variable is set. The service's own CLAUDE_CONFIG_DIR (the
/// login's `profile` here) is not inherited either way.
#[tokio::test]
async fn a_default_profile_subscription_launches_without_claude_config_dir() {
    let login = Login::new();
    let home = login.home().to_path_buf();
    // The default login: its servers in ~/.claude.json, its plugin and
    // credentials in ~/.claude.
    tools_at(
        &home.join(".claude.json"),
        &home.join(".claude/settings.json"),
        &["autobahn", "autobahn-client"],
    );
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    login_in(&home.join(".claude"), T0 + 30 * DAY);
    let other = login._tmp.path().join("other");
    std::fs::create_dir_all(&other).unwrap();
    tools_in(&other);
    login_in(&other, T0 + 30 * DAY);
    let other_s = other.to_str().unwrap();

    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = two_unlimited(&login, ("main", "~/.claude"), ("work", other_s));
    launched(&w, &mut lp, &c).await;
    let l = &w.mux.launches()[0];
    let env: HashMap<_, _> = l.env.iter().cloned().collect();
    assert_eq!(env["AUTOBAHN_LEAD_SUBSCRIPTION"], "main");
    assert!(!env.contains_key("CLAUDE_CONFIG_DIR"), "{env:?}");
    assert_eq!(l.unset, ["CLAUDE_CONFIG_DIR"]);
    let cur = w.pd("AB").current().unwrap();
    assert_eq!(cur.profile, None);
    // The preflight seeded the global config the CLI will read.
    let v: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(home.join(".claude.json")).unwrap()).unwrap();
    assert_eq!(
        v["projects"][login.repo.to_str().unwrap()]["hasTrustDialogAccepted"],
        true
    );
    assert!(!home.join(".claude/.claude.json").exists());
    assert_eq!(login.trusted(), None, "not in the service's profile");

    // The other directory first: set to it, nothing removed.
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = two_unlimited(&login, ("work", other_s), ("main", "~/.claude"));
    launched(&w, &mut lp, &c).await;
    let l = &w.mux.launches()[0];
    let env: HashMap<_, _> = l.env.iter().cloned().collect();
    assert_eq!(env["CLAUDE_CONFIG_DIR"], other_s);
    assert!(l.unset.is_empty(), "{:?}", l.unset);
    assert_eq!(
        w.pd("AB").current().unwrap().profile.as_deref(),
        Some(other.as_path())
    );
}

/// AB-4113: the login of the default profile is the default login in the
/// preflight, in its credentials and in what the owner is told to run.
#[test]
fn a_default_profile_is_the_default_login() {
    let login = Login::new();
    let home = login.home().to_path_buf();
    std::fs::create_dir_all(home.join(".claude")).unwrap();
    login_in(&home.join(".claude"), T0 + 30 * DAY);
    for p in ["~/.claude", "~/.claude/", "~/.claude/."] {
        let c = cfg(&format!(
            "[leads]\nenabled = true\nsubscriptions = [\"main\", \"work\"]\n\
             [leads.projects.AB]\nrepo = \"/src/ab\"\n\
             [subscriptions.main]\nprofile = {p:?}\n\
             [subscriptions.work]\nprofile = \"/profiles/w\"\n"
        ));
        let logins = super::lead_logins(&c, &login.env, T0);
        assert_eq!(logins[0].env.config_dir, None, "{p}");
        assert_eq!(
            logins[0].env.global_config(),
            Some(home.join(".claude.json"))
        );
        assert_eq!(
            logins[0].check.state,
            preflight::State::Ok,
            "{}",
            logins[0].check.detail
        );
        assert!(
            logins[0]
                .check
                .detail
                .contains(&home.join(".claude").display().to_string()),
            "{}",
            logins[0].check.detail
        );
        assert!(
            !logins[0].check.detail.contains("CLAUDE_CONFIG_DIR="),
            "{}",
            logins[0].check.detail
        );
        assert_eq!(
            logins[1].env.config_dir.as_deref(),
            Some(Path::new("/profiles/w"))
        );
    }
}

/// AB-4113: a subscription whose login lacks one of the lead's MCP servers
/// drops out of the routing, and the lead launches under the next one with
/// budget; the reason, the notice and `leads check` name the login, the
/// file and the server, and no server's definition.
#[tokio::test]
async fn a_login_without_the_lead_tools_drops_out_of_the_routing() {
    let login = Login::new();
    let a = login._tmp.path().join("a");
    let b = login._tmp.path().join("b");
    // a lacks autobahn-client; b has both.
    tools_at(
        &a.join(".claude.json"),
        &a.join("settings.json"),
        &["autobahn"],
    );
    tools_in(&b);
    login_in(&a, T0 + 30 * DAY);
    login_in(&b, T0 + 30 * DAY);
    let c = two_unlimited(
        &login,
        ("a", a.to_str().unwrap()),
        ("b", b.to_str().unwrap()),
    );
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert_eq!(launch_env_of(&w)["AUTOBAHN_LEAD_SUBSCRIPTION"], "b");
    let reason = w.pd("AB").current().unwrap().subscription_reason.unwrap();
    let file = a.join(".claude.json").display().to_string();
    for want in [
        "skipped subscription a",
        "lacks the lead's tools",
        &format!("CLAUDE_CONFIG_DIR={}", a.display()),
        &file,
        "no MCP server autobahn-client",
    ] {
        assert!(reason.contains(want), "{want}: {reason}");
    }
    assert!(!reason.contains(SERVER_SECRET), "{reason}");
    assert!(
        did.iter().any(|l| l.contains("skipped subscription a")),
        "{did:?}"
    );
    let n = read_notices(w.tmp.path());
    let tools = n.iter().find(|n| n.kind == "lead-tools").expect("{n:?}");
    assert!(
        tools.message.contains("subscription a's login")
            && tools.message.contains(&file)
            && tools.message.contains("autobahn-client"),
        "{}",
        tools.message
    );
    for n in &n {
        assert!(!n.message.contains(SERVER_SECRET), "{}", n.message);
    }
    // `leads check` routes the same way and says why.
    let pools = super::lead_pools(&c, &lp.budget, w.clock.now()).await;
    let logins = super::lead_logins(&c, &login.env, w.clock.now());
    let (text, bad) = super::cli::launch_lines(c.leads.project("AB").unwrap(), &pools, &logins);
    assert!(text.contains("route: under subscription b ("), "{text}");
    assert!(
        text.contains(&file) && text.contains("autobahn-client"),
        "{text}"
    );
    assert!(text.contains("lead tools: ok"), "{text}");
    assert!(!bad, "{text}");
    assert!(!text.contains(SERVER_SECRET), "{text}");
}

/// AB-4113: with no login that has the lead's tools, nothing launches and
/// nothing dies; the round's wait, the notice and `leads check` name each
/// login, its file and the missing server.
#[tokio::test]
async fn no_login_with_the_lead_tools_launches_nothing_and_kills_nothing() {
    let login = Login::new();
    let a = login._tmp.path().join("a");
    let b = login._tmp.path().join("b");
    tools_at(
        &a.join(".claude.json"),
        &a.join("settings.json"),
        &["autobahn"],
    );
    tools_at(
        &b.join(".claude.json"),
        &b.join("settings.json"),
        &["autobahn-client"],
    );
    login_in(&a, T0 + 30 * DAY);
    login_in(&b, T0 + 30 * DAY);
    let c = two_unlimited(
        &login,
        ("a", a.to_str().unwrap()),
        ("b", b.to_str().unwrap()),
    );
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    w.demand("AB", 20 * MIN);
    for _ in 0..5 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(w.mux.launches().is_empty());
    assert_eq!(w.pd("AB").deaths(), Deaths::default());
    let n = read_notices(w.tmp.path());
    let tools = n.iter().find(|n| n.kind == "lead-tools").expect("{n:?}");
    for want in [
        a.join(".claude.json").display().to_string(),
        b.join(".claude.json").display().to_string(),
        "no MCP server autobahn-client".into(),
        "no MCP server autobahn at".into(),
        format!("CLAUDE_CONFIG_DIR={}", b.display()),
    ] {
        assert!(tools.message.contains(&want), "{want}: {}", tools.message);
    }
    let pools = super::lead_pools(&c, &lp.budget, w.clock.now()).await;
    let logins = super::lead_logins(&c, &login.env, w.clock.now());
    let (text, _) = super::cli::launch_lines(c.leads.project("AB").unwrap(), &pools, &logins);
    assert!(
        text.contains("route: no launch: every pool is spent, unknown or unfit"),
        "{text}"
    );
    assert!(text.contains("lacks the lead's tools"), "{text}");
    for n in &n {
        assert!(!n.message.contains(SERVER_SECRET), "{}", n.message);
    }
    assert!(!text.contains(SERVER_SECRET), "{text}");

    // The servers added to a: the next round launches under it, and the
    // notice names only b.
    tools_in(&a);
    lp.round(&c).await;
    assert_eq!(launch_env_of(&w)["AUTOBAHN_LEAD_SUBSCRIPTION"], "a");
    let n = read_notices(w.tmp.path());
    let tools = n.iter().find(|n| n.kind == "lead-tools").expect("{n:?}");
    assert!(
        tools.message.contains("subscription b's login")
            && !tools.message.contains("subscription a's login"),
        "{}",
        tools.message
    );
}

/// AB-5290: the lead-tools notice is refreshed while a lead runs, so the
/// servers added to the login it named clear it in the next round, with
/// the lead still running.
#[tokio::test]
async fn fixing_a_login_clears_the_lead_tools_notice_while_a_lead_runs() {
    let login = Login::new();
    let a = login._tmp.path().join("a");
    let b = login._tmp.path().join("b");
    tools_at(
        &a.join(".claude.json"),
        &a.join("settings.json"),
        &["autobahn"],
    );
    tools_in(&b);
    login_in(&a, T0 + 30 * DAY);
    login_in(&b, T0 + 30 * DAY);
    let c = two_unlimited(
        &login,
        ("a", a.to_str().unwrap()),
        ("b", b.to_str().unwrap()),
    );
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").current().is_some());
    let has_notice = || {
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.project == "AB" && n.kind == "lead-tools")
    };
    assert!(has_notice());
    tools_in(&a);
    lp.round(&c).await;
    assert!(w.pd("AB").current().is_some(), "the lead still runs");
    assert_eq!(w.mux.launches().len(), 1);
    assert!(!has_notice(), "{:?}", read_notices(w.tmp.path()));
}

/// AB-5290: a project the owner disabled launches nothing, so a login
/// without the lead's tools gives it no lead-tools notice, and one left
/// from before is cleared.
#[tokio::test]
async fn a_disabled_project_has_no_lead_tools_notice() {
    let login = Login::new();
    let a = login._tmp.path().join("a");
    let b = login._tmp.path().join("b");
    for d in [&a, &b] {
        tools_at(
            &d.join(".claude.json"),
            &d.join("settings.json"),
            &["autobahn"],
        );
        login_in(d, T0 + 30 * DAY);
    }
    let c = two_unlimited(
        &login,
        ("a", a.to_str().unwrap()),
        ("b", b.to_str().unwrap()),
    );
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    let has_notice = || {
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.project == "AB" && n.kind == "lead-tools")
    };
    assert!(has_notice());
    w.pd("AB").set_disabled(Some("owner")).unwrap();
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(!has_notice(), "{:?}", read_notices(w.tmp.path()));
    assert!(w.mux.launches().is_empty());
}

/// AB-4113: the service's own login (no subscription) without the lead's
/// tools fails the preflight: no launch, no death, and the notice names
/// the file and the server.
#[tokio::test]
async fn the_services_own_login_without_the_lead_tools_is_not_launched() {
    let login = Login::new();
    login.login_until(T0 + 30 * DAY);
    std::fs::remove_file(login.profile().join("settings.json")).unwrap();
    let w = World::new();
    let mut lp = w.lp();
    lp.preflight = Some(login.env.clone());
    let c = login.cfg();
    w.demand("AB", 20 * MIN);
    for _ in 0..5 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(w.mux.launches().is_empty());
    assert_eq!(w.pd("AB").deaths(), Deaths::default());
    let n = read_notices(w.tmp.path());
    let pf = n.iter().find(|n| n.kind == "preflight").expect("{n:?}");
    assert!(
        pf.message.contains("lead tools")
            && pf
                .message
                .contains(&login.profile().join("settings.json").display().to_string())
            && pf.message.contains("autobahn-skills"),
        "{}",
        pf.message
    );
}

/// A meminfo file under `w`'s tmp dir with `avail_mib` MiB available.
fn fake_meminfo(w: &World, avail_mib: u64) -> PathBuf {
    let p = w.tmp.path().join("meminfo");
    std::fs::write(
        &p,
        format!(
            "MemTotal:       {} kB\nMemAvailable:   {} kB\n",
            128 * 1024 * 1024,
            avail_mib * 1024
        ),
    )
    .unwrap();
    p
}

/// AB-4231: under `[host] min_available_mib` a launch is deferred with a
/// notice naming the gate; over it the launch proceeds, its scope carries
/// the configured memory bounds, and the notice clears.
#[tokio::test]
async fn the_host_floor_defers_a_launch_until_memory_frees() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = fake_meminfo(&w, 4096);
    let c = cfg(&format!(
        "[host]\nmin_available_mib = 8192\nlead_memory_high_mib = 2048\n\
         lead_memory_max_mib = 3072\n{AB}"
    ));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"));
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter().any(|n| n.kind == "host-min_available_mib"
            && n.message.contains("min_available_mib: 4096 MiB available")),
        "{n:?}"
    );
    lp.meminfo = fake_meminfo(&w, 16384);
    let did = lp.round(&c).await;
    assert!(w.mux.exists("AB"), "{did:?}");
    assert_eq!(
        w.mux.launches()[0].props,
        ["--property=MemoryHigh=2048M", "--property=MemoryMax=3072M"]
    );
    assert!(
        !read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind.starts_with("host")),
        "the host notice clears"
    );
}

/// AB-4231: `[host] max_agent_jobs` counts lead sessions; at the cap the
/// next project's launch waits.
#[tokio::test]
async fn the_agent_cap_defers_a_second_lead() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = PathBuf::from("/nonexistent/meminfo");
    let c = cfg(&format!(
        "[host]\nmax_agent_jobs = 1\n{AB}[leads.projects.CD]\nrepo = \"/src/cd\"\n"
    ));
    w.demand("AB", 20 * MIN);
    w.demand("CD", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    let up = ["AB", "CD"].iter().filter(|k| w.mux.exists(k)).count();
    assert_eq!(up, 1, "one lead under a cap of one");
    let n = read_notices(w.tmp.path());
    assert!(
        n.iter()
            .any(|n| n.kind == "host-max_agent_jobs" && n.message.contains("max_agent_jobs")),
        "{n:?}"
    );
}

/// AB-4231: `leads check` prints the host gate with the current reading,
/// and the scope bounds; at the floor it names the gate, and that is not a
/// fault of the setup.
#[tokio::test]
async fn leads_check_prints_the_host_gate_and_reading() {
    let login = Login::new();
    let w = World::new();
    let args = super::cli::Args {
        config: None,
        state_dir: None,
        server: None,
        token: None,
        command: None,
    };
    let budget =
        crate::budget::Budget::with_fake(Some(crate::budget::FakeUsage(Arc::new(|_, _| {
            anyhow::bail!("no reading")
        }))));
    let c = cfg(&format!(
        "[host]\nmin_available_mib = 8192\nmax_agent_jobs = 4\n\
         job_memory_max_mib = 4096\n\
         [leads]\nenabled = true\ntmux = \"/nonexistent/tmux\"\n\
         [leads.projects.AB]\nrepo = {:?}\ncommand = [\"/opt/claude-lead\"]\n",
        login.repo.to_str().unwrap()
    ));
    let low = fake_meminfo(&w, 4096);
    let (text, _) = super::cli::check_with(
        &args,
        &c,
        w.tmp.path(),
        Some("AB"),
        &budget,
        &login.env,
        &low,
    )
    .await
    .unwrap();
    assert!(
        text.contains("host: 4096 MiB available (floor 8192 MiB)")
            && text.contains("0 agent session(s) and job(s) running (cap 4)")
            && text.contains(
                "launches wait and dispatches queue: min_available_mib: 4096 MiB available"
            ),
        "{text}"
    );
    assert!(
        text.contains("host: job scopes get --property=MemoryMax=4096M"),
        "{text}"
    );
    let high = fake_meminfo(&w, 16384);
    let (text, _) = super::cli::check_with(
        &args,
        &c,
        w.tmp.path(),
        Some("AB"),
        &budget,
        &login.env,
        &high,
    )
    .await
    .unwrap();
    assert!(
        text.contains("host: 16384 MiB available (floor 8192 MiB)") && !text.contains("wait"),
        "{text}"
    );
}

/// B2 of the AB-4231 review: while the floor holds, a new reading updates
/// the notice's text in place and keeps its `since_ms`, so the sessions
/// are not told again at each reading; a change of gate is a new notice.
#[tokio::test]
async fn the_host_notice_keeps_its_since_while_the_reading_moves() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = fake_meminfo(&w, 4096);
    let c = cfg(&format!(
        "[host]\nmin_available_mib = 8192\nmax_agent_jobs = 1\n{AB}"
    ));
    w.demand("AB", 20 * MIN);
    lp.round(&c).await;
    let floor = |w: &World| {
        read_notices(w.tmp.path())
            .into_iter()
            .find(|n| n.kind == "host-min_available_mib")
    };
    let first = floor(&w).unwrap();
    w.clock.advance(MIN);
    lp.meminfo = fake_meminfo(&w, 4000);
    lp.round(&c).await;
    let second = floor(&w).unwrap();
    assert!(second.message.contains("4000 MiB available"), "{second:?}");
    assert_eq!(second.since_ms, first.since_ms);
    // The cap holds instead: the floor's notice goes, the cap's comes.
    let _job = crate::host::fake_running_job(w.tmp.path(), "j1");
    lp.meminfo = fake_meminfo(&w, 16384);
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(floor(&w).is_none());
    assert!(
        read_notices(w.tmp.path())
            .iter()
            .any(|n| n.kind == "host-max_agent_jobs"),
        "{:?}",
        read_notices(w.tmp.path())
    );
    assert!(!w.mux.exists("AB"));
}

/// B3 of the AB-4231 review: at exactly the floor, one round used to
/// launch every lead on one reading. Now a launch starts the settle time,
/// and the next lead waits for it to pass and for a fresh reading.
#[tokio::test]
async fn a_launch_at_the_floor_holds_the_next_for_the_settle_time() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = fake_meminfo(&w, 8192);
    let c = cfg(&format!(
        "[host]\nmin_available_mib = 8192\nadmission_settle_secs = 2\n\
         {AB}[leads.projects.CD]\nrepo = \"/src/cd\"\n"
    ));
    w.demand("AB", 20 * MIN);
    w.demand("CD", 20 * MIN);
    // Launches, not live sessions: the fake clock's minutes end a session
    // that never claims its lease.
    let up = |w: &World| w.mux.launches().len();
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert_eq!(up(&w), 1, "one launch per settle time");
    std::thread::sleep(std::time::Duration::from_millis(2100));
    // The first lead's memory shows now: under the floor, so still one.
    lp.meminfo = fake_meminfo(&w, 8000);
    lp.round(&c).await;
    w.clock.advance(MIN);
    assert_eq!(up(&w), 1);
    lp.meminfo = fake_meminfo(&w, 8192);
    lp.round(&c).await;
    assert_eq!(up(&w), 2);
}

/// M3 and M7 of the AB-4231 review: a round counts the jobs running on
/// the state directory against the cap, and does not launch while another
/// admission holds `locks/host.lock`.
#[tokio::test]
async fn a_round_counts_jobs_and_waits_for_the_host_lock() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = PathBuf::from("/nonexistent/meminfo");
    let c = cfg(&format!("[host]\nmax_agent_jobs = 1\n{AB}"));
    w.demand("AB", 20 * MIN);
    let _job = crate::host::fake_running_job(w.tmp.path(), "j1");
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"), "a running job fills the cap of one");
    crate::host::end_fake_job(w.tmp.path(), "j1");
    let lock = crate::host::try_lock(w.tmp.path()).unwrap().unwrap();
    for _ in 0..2 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(!w.mux.exists("AB"), "another admission holds the lock");
    drop(lock);
    // A child another test thread forked before its exec may hold the
    // lock's descriptor a moment longer (AB-1281): retry the round.
    for _ in 0..200 {
        lp.round(&c).await;
        if w.mux.exists("AB") {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(w.mux.exists("AB"));
}

/// N5 of the second AB-4231 review: a lead launch holds `locks/host.lock`
/// through the launch, so no queued job passes the gate on a count that
/// does not have the new lead yet.
#[tokio::test]
async fn a_launch_holds_the_host_lock_through_the_launch() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = PathBuf::from("/nonexistent/meminfo");
    *w.mux.host_lock_probe.lock().unwrap() = Some(w.tmp.path().to_path_buf());
    let c = cfg(&format!("[host]\nmax_agent_jobs = 4\n{AB}"));
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(w.mux.exists("AB"));
    assert_eq!(*w.mux.host_lock_free_at_launch.lock().unwrap(), vec![false]);
}

/// N4 of the second AB-4231 review: without `[host]`, a round reads no
/// gate, and a host notice left from a config that had one is cleared.
#[tokio::test]
async fn without_host_a_round_clears_the_host_notices() {
    let w = World::new();
    let mut lp = w.lp();
    lp.meminfo = fake_meminfo(&w, 4096);
    w.demand("AB", 20 * MIN);
    let gated = cfg(&format!("[host]\nmin_available_mib = 8192\n{AB}"));
    for _ in 0..3 {
        lp.round(&gated).await;
        w.clock.advance(MIN);
    }
    let host_notice = |w: &World| {
        read_notices(w.tmp.path())
            .into_iter()
            .any(|n| n.kind.starts_with("host-"))
    };
    assert!(host_notice(&w));
    assert!(!w.mux.exists("AB"));
    for _ in 0..3 {
        lp.round(&cfg(AB)).await;
        w.clock.advance(MIN);
    }
    assert!(!host_notice(&w));
    assert!(w.mux.exists("AB"));
}

/// Item 1 of AB-4114: when a pane is dead, `Ended` is saved with
/// `oom: None` before awaiting the journal read, so a service stop during
/// that wait does not lose the exit status.
#[tokio::test]
async fn a_dead_pane_is_saved_before_the_oom_journal_read_returns() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    w.demand("AB", 20 * MIN);
    for _ in 0..3 {
        lp.round(&c).await;
        w.clock.advance(MIN);
    }
    assert!(w.mux.exists("AB"));
    w.mux.with("AB", |p| p.dead = Some(Some(1)));
    *w.mux.oom_hangs.lock().unwrap() = true;
    let res = tokio::time::timeout(std::time::Duration::from_millis(100), lp.round(&c)).await;
    assert!(res.is_err(), "expected round to block in oom()");
    let cur = ProjectDir::new(w.tmp.path(), "AB").current().unwrap();
    let ended = cur.ended.expect("ended must be saved before oom() returns");
    assert_eq!(ended.status, Some(1));
    assert_eq!(ended.oom, None);
}

/// Stops the service while it reads the journal for a session that ended
/// as `how` says, and returns the session's id.
async fn stop_in_the_journal_read(
    w: &World,
    c: &Config,
    suspend: bool,
    how: impl FnOnce(&World),
) -> String {
    let mut lp = w.lp();
    launched(w, &mut lp, c).await;
    w.lead_claims("AB");
    w.clock.advance(MIN);
    lp.round(c).await;
    let s = w.pd("AB").current().unwrap().session;
    if suspend {
        w.lead_suspends("AB");
    }
    how(w);
    *w.mux.oom_hangs.lock().unwrap() = true;
    let r = tokio::time::timeout(std::time::Duration::from_millis(100), lp.round(c)).await;
    assert!(r.is_err(), "the round waits for the journal");
    drop(lp);
    *w.mux.oom_hangs.lock().unwrap() = false;
    s
}

/// A lead that handed off and then exited 1 is one death, not a clean end,
/// also when the server is down for the next service's first round.
#[tokio::test]
async fn a_stop_during_the_journal_read_keeps_the_exit_status() {
    let w = World::new();
    let c = cfg(AB);
    let s = stop_in_the_journal_read(&w, &c, true, |w| {
        w.mux.with("AB", |p| p.dead = Some(Some(1)))
    })
    .await;
    let mut lp = w.lp();
    *w.server.down.lock().unwrap() = true;
    w.clock.advance(MIN);
    lp.round(&c).await;
    assert!(w.pd("AB").current().unwrap().ended.is_some());
    *w.server.down.lock().unwrap() = false;
    for _ in 0..5 {
        w.clock.advance(MIN);
        lp.round(&c).await;
    }
    let e = w.pd("AB").last_end().unwrap();
    assert_eq!((e.session, e.clean), (s, false));
    assert!(e.reason.unwrap().contains("exit status 1"));
    assert_eq!(w.pd("AB").deaths().count, 1);
    assert!(w.pd("AB").current().is_none());
    assert_eq!(w.mux.launches().len(), 1);
}

/// The same for a session whose pane is gone.
#[tokio::test]
async fn a_stop_during_the_journal_read_keeps_a_missing_panes_end() {
    let w = World::new();
    let c = cfg(AB);
    let s = stop_in_the_journal_read(&w, &c, false, |w| {
        w.mux.panes.lock().unwrap().clear();
    })
    .await;
    let saved = w.pd("AB").current().unwrap().ended;
    assert!(saved.is_some(), "saved before the journal read");
    w.lp().round(&c).await;
    assert_eq!(w.pd("AB").deaths().count, 1);
    assert!(w.server.called(&format!("release AB {s}")));
    assert!(w.pd("AB").current().is_none());
}

/// The next service reads the journal again, so the OOM reason is kept.
#[tokio::test]
async fn a_stop_during_the_journal_read_keeps_the_oom_reason() {
    let w = World::new();
    let c = cfg(AB);
    let s = stop_in_the_journal_read(&w, &c, false, |w| {
        w.mux.with("AB", |p| {
            p.dead = Some(None);
            p.signal = Some(15);
        })
    })
    .await;
    let unit = tmux::scope_unit("AB", &s);
    w.mux.oom.lock().unwrap().push((unit, tmux::Oom::Stopped));
    w.lp().round(&c).await;
    let reason = w.pd("AB").last_end().unwrap().reason.unwrap();
    assert!(reason.contains("OOM kill in it, signal 15"), "{reason}");
}

/// The session's lease expired, it claimed again and wrote a doc while it
/// held the lease, and the lease then ran out a second time. Until the
/// sweep records that, `last_end` is the first expiry, which the doc is
/// newer than: the lead, waiting for a background agent, is not exited.
#[tokio::test]
async fn a_second_expiry_not_swept_yet_does_not_exit_the_lead() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    w.clock.advance(MIN);
    w.lead_claims("AB");
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux
        .with("AB", |p| p.screen = "1 background agent\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 2).await;
    w.server
        .set("AB", |d| d.expired_lease = d.lead_lease.take());
    nothing_typed(&w, &mut lp, &c, 3).await;
}

/// The same with another session's lease: it claimed after this session's
/// expiry, wrote its doc, and its lease ran out and is not swept yet.
#[tokio::test]
async fn another_sessions_expiry_not_swept_yet_does_not_exit_the_lead() {
    let w = World::new();
    let mut lp = w.lp();
    let c = cfg(AB);
    claimed(&w, &mut lp, &c).await;
    w.lease_expires("AB");
    w.server.set("AB", |d| {
        d.lead_lease = Some(Lease {
            session: "other".into(),
            holder: "x".into(),
            client: None,
            reserved: false,
        })
    });
    w.doc_written("handoffs/lead-2026-12-29");
    w.mux
        .with("AB", |p| p.screen = "1 background agent\n│ > \n".into());
    nothing_typed(&w, &mut lp, &c, 2).await;
    w.server
        .set("AB", |d| d.expired_lease = d.lead_lease.take());
    nothing_typed(&w, &mut lp, &c, 3).await;
}
