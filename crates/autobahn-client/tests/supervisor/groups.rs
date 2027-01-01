//! Attempt groups (docs/design.md, "Attempt groups", implementation task
//! 3): a group's dispatch, the resume pass, its cancel, and what a group
//! job's supervisor and recovery send the server.

use super::*;
use autobahn_client::groups::{self, GroupArgs, GroupView, HandoffChoice, Outcome};
use autobahn_client::jobfiles::Layout;

/// A group id no dispatch here made.
const OTHER_GROUP: &str = "g6b20d219-76631-34-7259dacc";

/// A dispatcher whose workers `pi-local` and `second` run `w` with one
/// token, so one actor fills every slot.
fn two(w: WorkerConfig) -> D {
    let mut d = D::new(w.clone());
    d.workers.push(("second".into(), w));
    d
}

/// `w` with its stdout recorded as a Claude Code trajectory.
fn talks(mut w: WorkerConfig) -> WorkerConfig {
    w.trajectory_stdout = true;
    w.trajectory_format = Some("claude-stream-json".into());
    w
}

/// The gated worker, which first prints a `get_task` result holding `job`,
/// then a shell command that names it.
fn names_job(s: &Setup, job: &str) -> WorkerConfig {
    let lines = [
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t1", "name": "mcp__autobahn__get_task",
             "input": {"task": "WEB-1"}}]}}),
        json!({"type": "user", "message": {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1",
             "content": [{"type": "text", "text": format!("session {job}")}]}]}}),
        json!({"type": "assistant", "message": {"role": "assistant", "content": [
            {"type": "tool_use", "id": "t2", "name": "Bash",
             "input": {"command": format!("git show origin/task/x-{job}")}}]}}),
    ];
    let echo: String = lines.iter().map(|l| format!("echo '{l}'\n")).collect();
    talks(worker(&script(
        s,
        "names.sh",
        &format!("{echo}{}", gated_script()),
    )))
}

/// What [`names_job`]'s attempt records.
fn named(job: &str) -> Value {
    json!([{ "job": job, "sources": ["input", "server"] }])
}

/// One job of each worker of [`two`], with the setup's remote as `repo_url`.
fn args(s: &Setup) -> GroupArgs {
    GroupArgs {
        workers: vec!["pi-local".into(), "second".into()],
        repo_url: Some(s.remote.display().to_string()),
        ..Default::default()
    }
}

async fn start(d: &Arc<Dispatcher>, s: &Setup) -> GroupView {
    d.dispatch_group(&other_tracker(s), "WEB-1", &s.repo, args(s))
        .await
        .unwrap()
}

/// The same with one gated first job that has started. Returns the group id
/// and the job id.
async fn started(d: &Arc<Dispatcher>, s: &Setup) -> (String, String) {
    let v = start(d, s).await;
    assert_eq!(v.jobs.len(), 1, "{v:?}");
    let job = v.jobs[0].id.clone();
    wait_file(&job_dir(s, &job).join("started"), 30).await;
    (v.group, job)
}

fn go(s: &Setup, id: &str) {
    std::fs::write(job_dir(s, id).join("go"), "").unwrap();
}

async fn pass(d: &Arc<Dispatcher>, s: &Setup) -> Outcome {
    let mut o = groups::resume_groups(d, &s.other_token).await;
    assert_eq!(o.len(), 1, "{o:?}");
    o.remove(0).1
}

fn dispatched(o: Outcome) -> (i64, String) {
    match o {
        Outcome::Dispatched { slot, job } => (slot, job),
        o => panic!("{o:?}"),
    }
}

async fn group(s: &Setup, id: &str) -> Value {
    let v: Value = other_tracker(s)
        .call("get_group", json!({ "group": id }))
        .await
        .unwrap();
    v["group"].clone()
}

fn layout(s: &Setup) -> Layout {
    Layout::new(&s.tmp.path().join("state"))
}

/// The names in `groups/`.
fn group_files(s: &Setup) -> Vec<String> {
    std::fs::read_dir(s.tmp.path().join("state/groups"))
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

fn local_job_count(s: &Setup) -> usize {
    layout(s).job_ids().len()
}

async fn handoffs(s: &Setup) -> Vec<Value> {
    let v: Value = other_tracker(s)
        .call(
            "list_handoffs",
            json!({ "task": "WEB-1", "detail": "full" }),
        )
        .await
        .unwrap();
    v["items"]
        .as_array()
        .unwrap_or_else(|| panic!("{v}"))
        .clone()
}

/// Every handoff of WEB-1 belongs to `group`, there are `n`, and the task
/// has no current handoff.
async fn assert_group_handoffs(s: &Setup, group: &str, n: usize) -> Vec<Value> {
    let hs = handoffs(s).await;
    assert_eq!(hs.len(), n, "{hs:?}");
    for h in &hs {
        assert_eq!(h["group"], group, "{h}");
    }
    let t = task(s, "WEB-1").await;
    assert!(t["latest_handoff"].is_null(), "{}", t["latest_handoff"]);
    hs
}

async fn slots(s: &Setup, id: &str) -> Vec<(String, i64)> {
    group(s, id).await["slots"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| {
            (
                x["state"].as_str().unwrap().to_string(),
                x["start_failures"].as_i64().unwrap_or(0),
            )
        })
        .collect()
}

/// The slot's attempt as `get_group` returns it.
async fn attempt_of_slot(s: &Setup, n: i64) -> Value {
    let a = attempts(s, "WEB-1").await;
    let g = serde_json::to_value(&a[0]).unwrap()["group"]
        .as_str()
        .unwrap()
        .to_string();
    let v: Value = other_tracker(s)
        .call("get_group", json!({ "group": g }))
        .await
        .unwrap();
    v["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["slot"] == n)
        .unwrap_or_else(|| panic!("{v}"))
        .clone()
}

fn slot(state: &str, failures: i64) -> (String, i64) {
    (state.to_string(), failures)
}

/// Push a commit to the remote's `main` from a clone of its own.
fn advance_main(s: &Setup) -> String {
    let c = s.tmp.path().join("clone");
    git(
        s.tmp.path(),
        &[
            "clone",
            "-q",
            s.remote.to_str().unwrap(),
            c.to_str().unwrap(),
        ],
    );
    git(&c, &["config", "user.name", "bob"]);
    git(&c, &["config", "user.email", "bob@example.com"]);
    git(&c, &["commit", "-q", "--allow-empty", "-m", "later"]);
    git(&c, &["push", "-q", "origin", "main"]);
    git(&c, &["rev-parse", "HEAD"])
}

fn local_branches(s: &Setup) -> String {
    git(
        &s.repo,
        &[
            "for-each-ref",
            "--format=%(refname)",
            "refs/heads/task",
            "refs/remotes/origin/task",
        ],
    )
}

/// The whole path: one job per slot, one after the other, from one base and
/// one prompt; each job's branch is its own and is gone from the local
/// repository when the job ends; the default branch's head at each job's
/// start is recorded. Both slots run as one actor.
#[tokio::test]
async fn a_group_runs_its_slots_one_after_the_other() {
    let s = setup().await;
    let saves_prompt = format!(
        "git branch --show-current\nprintf %s \"$1\" > \"$AUTOBAHN_JOB_DIR/prompt-seen\"\n{}",
        gated_script()
    );
    let d = two(talks(worker(&script(&s, "g.sh", &saves_prompt)))).build(&s);
    let base = git(&s.repo, &["rev-parse", "HEAD"]);
    let v = start(&d, &s).await;
    let g = v.group.clone();
    assert!(autobahn_types::is_group_id(&g), "{g}");
    assert_eq!((v.state.as_str(), &v.base.commit), ("open", &base));
    assert_eq!((v.jobs.len(), v.planned.len()), (1, 1), "{v:?}");
    assert_eq!((v.jobs[0].slot, v.planned[0].slot), (0, 1));
    assert_eq!(v.needs_lead, None);
    let one = v.jobs[0].id.clone();
    let branch = |j: &str| format!("task/web-1-{g}-{j}");
    assert_eq!(v.jobs[0].branch, branch(&one));
    wait_file(&job_dir(&s, &one).join("started"), 30).await;
    let st = state(&s, &one);
    assert_eq!(st["schema"], 3, "{st}");
    assert_eq!((&st["group"], &st["group_slot"]), (&json!(g), &json!(0)));
    assert!(matches!(pass(&d, &s).await, Outcome::Waiting(_)));
    // The default branch moves; the second job's base does not.
    let later = advance_main(&s);
    go(&s, &one);
    let j = wait_done(&d, &one, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    let hs = assert_group_handoffs(&s, &g, 1).await;
    assert_eq!(hs[0]["code"]["commit"], remote_tip(&s, &branch(&one)));
    assert_eq!(hs[0]["code"]["branch"], branch(&one));
    // End-of-job cleanup.
    assert_eq!(local_branches(&s), "");
    if j.worktree.exists() {
        let head = hygiene::git_command(&j.worktree, &["symbolic-ref", "-q", "HEAD"])
            .status()
            .unwrap();
        assert!(!head.success(), "the worktree is on a branch");
        assert_eq!(
            git(&j.worktree, &["rev-parse", "HEAD"]),
            remote_tip(&s, &branch(&one))
        );
    }
    let (n, two) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 1);
    assert_eq!(state(&s, &two)["job"]["worker"], "second");
    wait_file(&job_dir(&s, &two).join("started"), 30).await;
    // The second dispatch's fetch does not leave the first job's branch
    // for this worker to see.
    assert!(!local_branches(&s).contains(&one), "{}", local_branches(&s));
    let seen = |j: &str| std::fs::read_to_string(job_dir(&s, j).join("prompt-seen")).unwrap();
    let second_prompt = seen(&two);
    go(&s, &two);
    wait_done(&d, &two, 60).await;
    assert!(second_prompt.contains("Do it."), "{second_prompt}");
    let file = groups::read(&layout(&s), &g).unwrap().unwrap();
    assert_eq!(second_prompt, file.prompt);
    assert!(!file.prompt.contains(&one));
    assert_group_handoffs(&s, &g, 2).await;
    assert_eq!(
        git(&s.remote, &["merge-base", &branch(&two), "main"]),
        base,
        "the second job started from another base"
    );
    assert_eq!(
        slots(&s, &g).await,
        vec![slot("ended", 0), slot("ended", 0)]
    );
    assert_eq!(group(&s, &g).await["state"], "finished");
    assert!(matches!(pass(&d, &s).await, Outcome::Waiting(_)));
    let a = [attempt_of_slot(&s, 0).await, attempt_of_slot(&s, 1).await];
    for (i, (job, head)) in [(&one, &base), (&two, &later)].into_iter().enumerate() {
        assert_eq!(a[i]["job_id"], *job, "{}", a[i]);
        assert_eq!(a[i]["default_branch_commit"], *head, "{}", a[i]);
        assert_eq!(a[i]["sibling_refs"], json!([]), "{}", a[i]);
        assert_eq!(state(&s, job)["default_branch_commit"], *head);
    }
}

/// `samples` repeats each worker, and the repository comes from the
/// project when `repo_url` is absent.
#[tokio::test]
async fn samples_and_the_projects_repository() {
    let s = setup().await;
    let d = D::new(quick(&s)).build(&s);
    let a = GroupArgs {
        workers: vec!["pi-local".into()],
        samples: Some(2),
        ..Default::default()
    };
    let lead = other_tracker(&s);
    let e = d
        .dispatch_group(&lead, "WEB-1", &s.repo, a.clone())
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("repo_url"), "{e:#}");
    let url = s.remote.display().to_string();
    s.svc
        .update_project(&s.admin, "WEB", None, None, None, Some(&url), None, None)
        .await
        .unwrap();
    let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
    assert_eq!(v.base.repo, url);
    wait_done(&d, &v.jobs[0].id, 60).await;
    let (n, j) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 1);
    wait_done(&d, &j, 60).await;
    assert_group_handoffs(&s, &v.group, 2).await;
}

/// Every refusal leaves no group file, no job and no group on the server.
#[tokio::test]
async fn a_refused_group_dispatch_leaves_nothing() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let base = git(&s.repo, &["rev-parse", "HEAD"]);
    let later = advance_main(&s);
    let one = |f: &dyn Fn(&mut GroupArgs)| {
        let mut a = args(&s);
        f(&mut a);
        a
    };
    let cases = [
        (one(&|a| a.workers.clear()), "workers is empty"),
        (one(&|a| a.workers.truncate(1)), "samples of 2 or more"),
        (one(&|a| a.samples = Some(0)), "at least 1"),
        (one(&|a| a.samples = Some(17)), "limit of 32"),
        (one(&|a| a.workers[1] = "absent".into()), "absent"),
        (one(&|a| a.base = Some("main".into())), "not a commit id"),
    ];
    for (a, want) in cases {
        let e = d
            .dispatch_group(&lead, "WEB-1", &s.repo, a.clone())
            .await
            .unwrap_err();
        assert!(format!("{e:#}").contains(want), "{a:?}: {e:#}");
    }
    assert_eq!(group_files(&s), Vec::<String>::new());
    // The server refuses a second live group on the task.
    let held = OTHER_GROUP.to_string();
    let _: Value = lead
        .call(
            "create_group",
            json!({ "task": "WEB-1", "group": held, "repo": args(&s).repo_url,
                "base_commit": base, "prompt_sha256": "a".repeat(64),
                "task_text_sha256": "b".repeat(64), "workers": ["pi-local", "second"] }),
        )
        .await
        .unwrap();
    d.dispatch_group(&lead, "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    assert_eq!(group_files(&s), Vec::<String>::new());
    assert_eq!(local_job_count(&s), 0);
    // A handoff fixes the base of a prompt that carries it.
    let _: Value = lead
        .call("claim_task", json!({ "task": "WEB-2" }))
        .await
        .unwrap();
    let _: Value = lead
        .call(
            "release_task",
            json!({ "task": "WEB-2", "handoff": { "body": "## Goal\nCARRIED",
                "code": { "repo": s.remote, "branch": "main", "commit": base } } }),
        )
        .await
        .unwrap();
    let moved = one(&|a| a.base = Some(later.clone()));
    let e = d
        .dispatch_group(&lead, "WEB-2", &s.repo, moved.clone())
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("handoff: \"none\""), "{e:#}");
    assert_eq!(group_files(&s), Vec::<String>::new());
    let v = d
        .dispatch_group(
            &lead,
            "WEB-2",
            &s.repo,
            GroupArgs {
                handoff: HandoffChoice::None,
                ..moved
            },
        )
        .await
        .unwrap();
    assert_eq!(v.base.commit, later);
    let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert!(!f.prompt.contains("CARRIED"));
    assert_eq!(f.handoff_id, None);
    wait_done(&d, &v.jobs[0].id, 60).await;
}

/// A `create_group` with no response keeps the file. A repeat with other
/// arguments is refused, and one with the same arguments goes on with the
/// same group and makes one job.
#[tokio::test]
async fn a_lost_create_group_is_repeated_with_the_same_arguments() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let cfg = client_toml(&s);
    let p = s.tmp.path().join("pause");
    let mut c = McpProc::start_env_vars(
        &s,
        &cfg,
        &[(
            "AUTOBAHN_TEST_PAUSE",
            &format!("group_after_file={}", p.display()),
        )],
    )
    .await;
    let call = json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
        "repo_url": s.remote, "repo_path": s.repo });
    let id = c.next;
    c.next += 1;
    c.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"dispatch","arguments":call}}))
        .await;
    wait_file(&s.tmp.path().join("pause.paused"), 60).await;
    proxy.stop().await;
    std::fs::write(&p, "").unwrap();
    let r = c.recv(id).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("got no response"), "{r}");
    let files = groups::files(&layout(&s));
    assert_eq!(files.len(), 1);
    let g = files[0].id.clone();
    proxy.restart().await;
    let mut other = call.clone();
    other["samples"] = json!(3);
    let r = c.call_raw("dispatch", other).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("other arguments"), "{r}");
    let v = c.call("dispatch", call.clone()).await;
    assert_eq!(v["group"], g, "{v}");
    assert_eq!(v["jobs"].as_array().unwrap().len(), 1, "{v}");
    // Repeated once more: the claimed slot is the first call's job.
    let again = c.call("dispatch", call).await;
    assert_eq!(again["group"], g);
    assert_eq!(again["jobs"][0]["id"], v["jobs"][0]["id"]);
    assert_eq!(local_job_count(&s), 1);
    let job = v["jobs"][0]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// `wait_job`, `job_status` and `cancel_job` on a group id over MCP, and
/// `cancel_job` refused in a worker's client.
#[tokio::test]
async fn the_tools_take_a_group_id() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let mut c = McpProc::start(&s, &cfg).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
                "repo_url": s.remote, "repo_path": s.repo }),
        )
        .await;
    let g = v["group"].as_str().unwrap().to_string();
    let job = v["jobs"][0]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    let st = c.call("job_status", json!({ "job": g })).await;
    assert_eq!(st["group"]["group"], g, "{st}");
    assert_eq!(st["group"]["jobs"][0]["phase"], "running", "{st}");
    let w = c
        .call("wait_job", json!({ "job": g, "timeout_seconds": 1 }))
        .await;
    assert_eq!(w["returned"], "timeout", "{w}");
    let mut inside = McpProc::start_env(&s, &cfg, Some(&job)).await;
    let r = inside.call_raw("cancel_job", json!({ "job": g })).await;
    assert_eq!(r["isError"], true, "{r}");
    inside.stdin = None;
    let _ = inside.child.wait().await;
    assert_eq!(group(&s, &g).await["state"], "open");
    go(&s, &job);
    let w = c
        .call("wait_job", json!({ "job": g, "timeout_seconds": 60 }))
        .await;
    assert_eq!(w["returned"], format!("job {job} ended"), "{w}");
    let v = c.call("cancel_job", json!({ "job": g })).await;
    assert_eq!(v["state"], "abandoned", "{v}");
    assert!(groups::files(&layout(&s)).is_empty());
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A remote an earlier worker pointed elsewhere is not used: the pass
/// stops, and goes on at the lead's dispatch once another remote has the
/// group's URL.
#[tokio::test]
async fn the_next_jobs_remote_is_found_by_url() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let v = start(&d, &s).await;
    wait_done(&d, &v.jobs[0].id, 60).await;
    let elsewhere = s.tmp.path().join("elsewhere.git");
    git(
        s.tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            s.remote.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    git(
        &s.repo,
        &["remote", "set-url", "origin", elsewhere.to_str().unwrap()],
    );
    let o = pass(&d, &s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let o = pass(&d, &s).await;
    assert!(
        matches!(&o, Outcome::NeedsLead(w) if w.contains("stopped")),
        "{o:?}"
    );
    assert_eq!(local_job_count(&s), 1);
    let lead = other_tracker(&s);
    let view = d.group_view(&lead, &v.group, vec![]).await.unwrap();
    assert!(view.needs_lead.unwrap().contains("stopped"));
    assert_eq!(view.last_error.unwrap().slot, Some(1));
    git(
        &s.repo,
        &["remote", "add", "up", s.remote.to_str().unwrap()],
    );
    let after = d.dispatch_slot(&lead, "WEB-1", &v.group).await.unwrap();
    let two = after.jobs.iter().find(|j| j.slot == 1).unwrap();
    wait_done(&d, &two.id, 60).await;
    assert!(branch_on_remote(&s, &two.branch));
    assert_eq!(
        git(&elsewhere, &["branch", "--list", "task/*-*-*"])
            .lines()
            .count(),
        1
    );
}

/// A changed task text stops the pass until the lead acts. Another error is
/// recorded and the next pass tries again.
#[tokio::test]
async fn the_pass_stops_on_a_refusal_and_retries_other_errors() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let v = start(&d, &s).await;
    wait_done(&d, &v.jobs[0].id, 60).await;
    // This client's config has no `second`.
    let without = D::new(quick(&s)).build(&s);
    for n in 1..=2 {
        let o = pass(&without, &s).await;
        assert!(matches!(o, Outcome::Error(_)), "{o:?}");
        let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
        assert_eq!(f.errors.len(), n, "{:?}", f.errors);
        assert_eq!(f.stopped, None);
    }
    edit_body(&s).await;
    let o = pass(&d, &s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert!(f.stopped.is_some());
    for _ in 0..2 {
        let o = pass(&d, &s).await;
        assert!(matches!(o, Outcome::NeedsLead(_)), "{o:?}");
    }
    assert_eq!(slots(&s, &v.group).await[1], slot("planned", 0));
    assert_eq!(local_job_count(&s), 1);
}

/// [`two`] with `second` billing subscription `account-b`.
fn two_with_b(s: &Setup) -> D {
    let mut d = two(quick(s));
    d.workers[1].1.billing = Billing::Subscription;
    d.workers[1].1.subscription = Some("account-b".into());
    d
}

/// `d` as an unattended lead launched under `account-a` (AB-3126).
fn unattended_on_a(mut d: D) -> D {
    d.extra_env = vec![
        ("AUTOBAHN_LEAD_UNATTENDED".into(), "1".into()),
        ("AUTOBAHN_LEAD_SUBSCRIPTION".into(), "account-a".into()),
    ];
    d
}

/// An unattended lead's client runs the resume pass over the profile's
/// groups too (AB-3126). A slot its scope refuses is left waiting, with no
/// `stopped` or error in the group file, and the attended client that made
/// the group still dispatches it.
#[tokio::test]
async fn a_leads_pass_leaves_a_slot_off_its_subscription_for_another_client() {
    let s = setup().await;
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
    let lead = unattended_on_a(two_with_b(&s)).build(&s);
    for _ in 0..2 {
        let o = pass(&lead, &s).await;
        assert!(
            matches!(&o, Outcome::Waiting(w)
                if w.contains("\"account-b\"") && w.contains("\"account-a\"")),
            "{o:?}"
        );
    }
    let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert_eq!(f.stopped, None);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert_eq!(slots(&s, &v.group).await[1], slot("planned", 0));
    assert_eq!(local_job_count(&s), 1);
    let (n, _) = dispatched(pass(&attended, &s).await);
    assert_eq!(n, 1);
}

/// An unattended lead's group with a slot off its subscription is refused
/// whole, before the group file, the server's group or any job is made
/// (AB-3126).
#[tokio::test]
async fn an_unattended_leads_group_off_its_subscription_is_refused_before_it_is_made() {
    let s = setup().await;
    let d = unattended_on_a(two_with_b(&s)).build(&s);
    let e = d
        .dispatch_group(&other_tracker(&s), "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    let m = format!("{e:#}");
    assert!(
        m.contains("refused") && m.contains("\"account-b\"") && m.contains("\"account-a\""),
        "{m}"
    );
    assert!(group_files(&s).is_empty(), "{:?}", group_files(&s));
    assert_eq!(local_job_count(&s), 0);
    // The server holds no live group on the task: an attended client's
    // group dispatch of it is not refused.
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
}

/// A lead's explicit `dispatch(task, group)` of an existing group's slot
/// off its subscription is refused by `start_slot`'s own scope check, with
/// no job made and nothing recorded in the group file (AB-3659). Removing
/// that check dispatches the slot.
#[tokio::test]
async fn a_leads_explicit_dispatch_of_a_slot_off_its_subscription_is_refused() {
    let s = setup().await;
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
    let lead = unattended_on_a(two_with_b(&s)).build(&s);
    let e = lead
        .dispatch_slot(&other_tracker(&s), "WEB-1", &v.group)
        .await
        .unwrap_err();
    let m = format!("{e:#}");
    assert!(
        m.contains("refused") && m.contains("\"account-b\"") && m.contains("\"account-a\""),
        "{m}"
    );
    let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert_eq!(f.stopped, None);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert_eq!(slots(&s, &v.group).await[1], slot("planned", 0));
    assert_eq!(local_job_count(&s), 1);
}

/// A refused explicit slot dispatch leaves an existing `stopped` marker in
/// place (AB-3659): the lead's refusal is about the lead, not the group's
/// stop, so an attended client's pass must still see the stop and the cause
/// still to be fixed. Clearing `stopped` before the scope check erases it.
#[tokio::test]
async fn a_refused_explicit_slot_dispatch_keeps_the_stopped_marker() {
    let s = setup().await;
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
    edit_body(&s).await;
    let o = pass(&attended, &s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let before = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert!(before.stopped.is_some());
    let lead = unattended_on_a(two_with_b(&s)).build(&s);
    lead.dispatch_slot(&other_tracker(&s), "WEB-1", &v.group)
        .await
        .unwrap_err();
    let after = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert_eq!(after.stopped, before.stopped);
    assert!(matches!(
        pass(&attended, &s).await,
        Outcome::NeedsLead(w) if w.contains("stopped")
    ));
    assert_eq!(local_job_count(&s), 1);
}

/// A scope-refused interrupted-repeat group dispatch — `dispatch(task,
/// workers, ...)` repeated with identical arguments over an existing group
/// file — keeps an existing `stopped` marker (AB-3772): the repeat clears
/// the stop in `start_slot`, after its scope check. Clearing `stopped` in
/// `dispatch_group` before `dispatch_next` runs erases it.
#[tokio::test]
async fn a_refused_interrupted_repeat_group_dispatch_keeps_the_stopped_marker() {
    let s = setup().await;
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
    edit_body(&s).await;
    let o = pass(&attended, &s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let before = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert!(before.stopped.is_some());
    let lead = unattended_on_a(two_with_b(&s)).build(&s);
    let e = lead
        .dispatch_group(&other_tracker(&s), "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    let m = format!("{e:#}");
    assert!(
        m.contains("refused") && m.contains("\"account-b\"") && m.contains("\"account-a\""),
        "{m}"
    );
    let after = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert_eq!(after.stopped, before.stopped);
    assert!(matches!(
        pass(&attended, &s).await,
        Outcome::NeedsLead(w) if w.contains("stopped")
    ));
    assert_eq!(local_job_count(&s), 1);
}

/// Adding a slot to a stopped group whose next planned slot the lead's scope
/// refuses keeps the `stopped` marker (AB-3982). The added worker is in scope;
/// the older planned slot is not. Clearing `stopped` in `add_slots` before
/// `dispatch_next` runs (the old `g.stopped = None;` in its update) erases it.
#[tokio::test]
async fn adding_a_slot_whose_next_slot_is_refused_keeps_the_stopped_marker() {
    let s = setup().await;
    let attended = two_with_b(&s).build(&s);
    let v = start(&attended, &s).await;
    wait_done(&attended, &v.jobs[0].id, 60).await;
    edit_body(&s).await;
    let o = pass(&attended, &s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let before = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert!(before.stopped.is_some());
    let lead = unattended_on_a(two_with_b(&s)).build(&s);
    let e = lead
        .add_slots(
            &other_tracker(&s),
            "WEB-1",
            &v.group,
            vec!["pi-local".into()],
            None,
        )
        .await
        .unwrap_err();
    let m = format!("{e:#}");
    assert!(m.contains("refused") && m.contains("\"account-b\""), "{m}");
    assert_eq!(slots(&s, &v.group).await.len(), 3);
    let after = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    assert_eq!(after.stopped, before.stopped);
    assert!(matches!(
        pass(&attended, &s).await,
        Outcome::NeedsLead(w) if w.contains("stopped")
    ));
    assert_eq!(local_job_count(&s), 1);
}

/// Stops the pass of a two-slot group on its remote: `origin` points
/// elsewhere, so the next job's remote is not found. Returns the group id.
/// To recover, the caller adds a remote (`up`) with the group's URL.
async fn stopped_on_remote(d: &Arc<Dispatcher>, s: &Setup) -> String {
    let v = start(d, s).await;
    wait_done(d, &v.jobs[0].id, 60).await;
    let elsewhere = s.tmp.path().join("elsewhere.git");
    git(
        s.tmp.path(),
        &[
            "clone",
            "-q",
            "--bare",
            s.remote.to_str().unwrap(),
            elsewhere.to_str().unwrap(),
        ],
    );
    git(
        &s.repo,
        &["remote", "set-url", "origin", elsewhere.to_str().unwrap()],
    );
    let o = pass(d, s).await;
    assert!(matches!(o, Outcome::Error(_)), "{o:?}");
    let f = groups::read(&layout(s), &v.group).unwrap().unwrap();
    assert!(f.stopped.is_some());
    v.group
}

/// Adding a slot to a stopped group whose next slot is allowed clears
/// `stopped` (AB-3982): `start_slot` clears it after its scope check.
#[tokio::test]
async fn adding_a_slot_whose_next_slot_is_allowed_clears_the_stopped_marker() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let g = stopped_on_remote(&d, &s).await;
    git(
        &s.repo,
        &["remote", "add", "up", s.remote.to_str().unwrap()],
    );
    let v = d
        .add_slots(
            &other_tracker(&s),
            "WEB-1",
            &g,
            vec!["pi-local".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(v.jobs.len(), 2, "{v:?}");
    let f = groups::read(&layout(&s), &g).unwrap().unwrap();
    assert_eq!(f.stopped, None);
}

/// An allowed repeat of `dispatch(task, workers, ...)` over a stopped group
/// clears `stopped` (AB-3982). Passing `clear_stop: false` on that path
/// leaves the marker.
#[tokio::test]
async fn an_allowed_repeat_group_dispatch_clears_the_stopped_marker() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let g = stopped_on_remote(&d, &s).await;
    git(
        &s.repo,
        &["remote", "add", "up", s.remote.to_str().unwrap()],
    );
    let v = d
        .dispatch_group(&other_tracker(&s), "WEB-1", &s.repo, args(&s))
        .await
        .unwrap();
    assert_eq!(v.group, g);
    assert_eq!(v.jobs.len(), 2, "{v:?}");
    let f = groups::read(&layout(&s), &g).unwrap().unwrap();
    assert_eq!(f.stopped, None);
}

/// The experiment resume's `Live` backend asks the dispatcher's scope, so
/// an unattended lead's pass over a parked task whose worker is off its
/// subscription is out of scope, and an attended one is not (AB-3659).
/// Making `Live::out_of_scope` return `None` fails the first assertion.
#[tokio::test]
async fn the_experiment_live_backend_asks_the_dispatchers_scope() {
    use autobahn_client::experiment::{Backend, Live};
    let s = setup().await;
    let live = |d: Arc<Dispatcher>| Live {
        tracker: other_tracker(&s),
        dispatcher: d,
        worker: "second".into(),
        repo_dir: s.repo.clone(),
    };
    let lead = live(unattended_on_a(two_with_b(&s)).build(&s));
    let why = lead.out_of_scope().expect("off the lead's subscription");
    assert!(
        why.contains("\"account-b\"") && why.contains("\"account-a\""),
        "{why}"
    );
    assert_eq!(live(two_with_b(&s).build(&s)).out_of_scope(), None);
}

/// The pass runs for another session of the profile and not for another
/// profile.
#[tokio::test]
async fn only_the_groups_profile_runs_its_pass() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let v = start(&d, &s).await;
    wait_done(&d, &v.jobs[0].id, 60).await;
    let mut b = two(quick(&s));
    b.profile = Some(s.tmp.path().join("profile-b").display().to_string());
    let o = groups::resume_groups(&b.build(&s), &s.other_token).await;
    assert!(o.is_empty(), "{o:?}");
    let (_, j) = dispatched(pass(&two(quick(&s)).build(&s), &s).await);
    wait_done(&d, &j, 60).await;
}

/// A slot claimed by a job that this state directory has no record of, with
/// no lease on the task, is reported and not dispatched again.
#[tokio::test]
async fn a_claimed_slot_whose_job_is_gone_is_reported() {
    let s = setup().await;
    let mut b = two(quick(&s));
    b.dhooks.stop_after_claim = true;
    let d = b.build(&s);
    let lead = other_tracker(&s);
    d.dispatch_group(&lead, "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    let id = only_job(&s);
    let g = state(&s, &id)["group"].as_str().unwrap().to_string();
    std::fs::remove_dir_all(ctl(&s, &id)).unwrap();
    let d = two(quick(&s)).build(&s);
    // Leased: the job could still be on its way.
    assert!(matches!(pass(&d, &s).await, Outcome::Waiting(_)));
    sweep_leases(&s).await;
    let o = pass(&d, &s).await;
    assert!(
        matches!(&o, Outcome::NeedsLead(w) if w.contains(&id)),
        "{o:?}"
    );
    let view = d.group_view(&lead, &g, vec![]).await.unwrap();
    assert!(view.needs_lead.unwrap().contains(&id));
    let w = d
        .wait_group(&lead, &g, Duration::from_secs(60), true)
        .await
        .unwrap();
    assert!(w.returned.unwrap().contains("needs the lead"));
    assert_eq!(slots(&s, &g).await[0], slot("claimed", 0));
}

/// The same for a job that is `done` here while its slot stays claimed.
#[tokio::test]
async fn a_claimed_slot_whose_job_is_done_is_reported() {
    let s = setup().await;
    let d = two(gated(&s)).build(&s);
    let (g, id) = started(&d, &s).await;
    kill_supervisor_and_worker(&s, &id).await;
    sweep_leases(&s).await;
    let p = ctl(&s, &id).join("state.json");
    let mut st = state(&s, &id);
    st["phase"] = json!("done");
    std::fs::write(&p, st.to_string()).unwrap();
    let o = pass(&d, &s).await;
    assert!(
        matches!(&o, Outcome::NeedsLead(w) if w.contains(&id)),
        "{o:?}"
    );
    assert_eq!(slots(&s, &g).await[0].0, "claimed");
}

/// `cancel_job` abandons the group before it cancels the job, so a resume
/// pass between the cancel and the job's release, or after the release,
/// dispatches nothing.
#[tokio::test]
async fn no_slot_is_dispatched_between_a_cancel_and_the_release() {
    let s = setup().await;
    let d = two(gated(&s)).build(&s);
    let (g, job) = started(&d, &s).await;
    let cfg = client_toml(&s);
    let p = s.tmp.path().join("pause");
    let mut c = McpProc::start_env_vars(
        &s,
        &cfg,
        &[(
            "AUTOBAHN_TEST_PAUSE",
            &format!("group_after_abandon={}", p.display()),
        )],
    )
    .await;
    let id = c.next;
    c.next += 1;
    c.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"cancel_job","arguments":{"job":g}}}))
        .await;
    wait_file(&s.tmp.path().join("pause.paused"), 30).await;
    assert_eq!(group(&s, &g).await["state"], "abandoning");
    let o = pass(&d, &s).await;
    assert!(
        matches!(&o, Outcome::Waiting(w) if w.contains("abandoning")),
        "{o:?}"
    );
    // The job ends by itself before the cancel reaches it.
    go(&s, &job);
    wait_done(&d, &job, 60).await;
    let o = pass(&d, &s).await;
    assert!(matches!(o, Outcome::Removed(_)), "{o:?}");
    assert_eq!(local_job_count(&s), 1);
    std::fs::write(&p, "").unwrap();
    let r = c.recv(id).await;
    assert_ne!(r["isError"], true, "{r}");
    assert_eq!(r["structuredContent"]["state"], "abandoned", "{r}");
    assert!(groups::files(&layout(&s)).is_empty());
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A canceled running job takes the stop path, whose handoff is a group
/// handoff, and the group ends with it.
#[tokio::test]
async fn cancel_stops_the_running_job() {
    let s = setup().await;
    let d = two(gated(&s)).build(&s);
    let (g, job) = started(&d, &s).await;
    d.cancel_group(&other_tracker(&s), &g).await.unwrap();
    let j = wait_done(&d, &job, 60).await;
    assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
    assert_eq!(group(&s, &g).await["state"], "abandoned");
    let hs = assert_group_handoffs(&s, &g, 1).await;
    assert!(hs[0]["code"]["commit"].is_string(), "{}", hs[0]);
    assert_eq!(local_branches(&s), "");
}

/// A finished group with no selection is abandoned by its cancel; an
/// unknown one is an error; a file the server has no group for is removed.
#[tokio::test]
async fn cancel_of_finished_and_unknown_groups() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let v = start(&d, &s).await;
    wait_done(&d, &v.jobs[0].id, 60).await;
    let (_, j) = dispatched(pass(&d, &s).await);
    wait_done(&d, &j, 60).await;
    assert_eq!(group(&s, &v.group).await["state"], "finished");
    let mut f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
    // Refused while the task is leased, and the file stays.
    let _: Value = lead
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    d.cancel_group(&lead, &v.group).await.unwrap_err();
    assert_eq!(groups::files(&layout(&s)).len(), 1);
    let _: Value = lead
        .call("release_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let c = d.cancel_group(&lead, &v.group).await.unwrap();
    assert_eq!(c.state, "abandoned");
    assert!(groups::files(&layout(&s)).is_empty());
    let unknown = OTHER_GROUP.to_string();
    let e = d.cancel_group(&lead, &unknown).await.unwrap_err();
    assert!(format!("{e:#}").contains("no group"), "{e:#}");
    f.id = unknown.clone();
    std::fs::write(
        layout(&s).group_file(&unknown),
        serde_json::to_vec(&f).unwrap(),
    )
    .unwrap();
    let c = d.cancel_group(&lead, &unknown).await.unwrap();
    assert_eq!(c.state, "unknown");
    assert!(groups::files(&layout(&s)).is_empty());
}

/// A queued group job canceled by `cancel_job` ends its slot; dispatch's
/// own cancel at the start timeout returns it to `planned` with a start
/// failure, which the pass leaves to the lead.
#[tokio::test]
async fn a_cancel_and_a_start_timeout_before_the_worker_differ() {
    for by_lead in [true, false] {
        let s = setup().await;
        let mut w = gated(&s);
        // The start timeout only counts for a job that is not queued.
        w.max_jobs = by_lead.then_some(1);
        let mut b = two(w);
        let p = s.tmp.path().join("pause");
        let busy = if by_lead {
            // WEB-2 has the one slot, so the group's first job is queued.
            let d = D::new({
                let mut w = gated(&s);
                w.max_jobs = Some(1);
                w
            })
            .build(&s);
            Some(d.dispatch("WEB-2", "pi-local", &s.repo).await.unwrap())
        } else {
            b.hooks.pause = Some(("before_gate".into(), p.clone()));
            b.dhooks.dispatch_wait_ms = Some(6000);
            None
        };
        let d = b.build(&s);
        let lead = other_tracker(&s);
        let r = d.dispatch_group(&lead, "WEB-1", &s.repo, args(&s)).await;
        let (g, id) = if by_lead {
            let v = r.unwrap();
            assert_eq!(v.jobs[0].phase, "queued", "{v:?}");
            d.cancel(&v.jobs[0].id).await.unwrap();
            (v.group, v.jobs[0].id.clone())
        } else {
            r.unwrap_err();
            let id = only_job(&s);
            let g = state(&s, &id)["group"].as_str().unwrap().to_string();
            std::fs::write(&p, "").unwrap();
            (g, id)
        };
        let j = wait_done(&d, &id, 60).await;
        assert_eq!(j.end.as_deref(), Some("canceled"), "{j:?}");
        let want = if by_lead {
            slot("canceled", 0)
        } else {
            slot("planned", 1)
        };
        assert_eq!(slots(&s, &g).await[0], want);
        if let Some(b) = busy {
            go(&s, &b.id);
            wait_done(&d, &b.id, 60).await;
        } else {
            let o = pass(&d, &s).await;
            assert!(
                matches!(&o, Outcome::NeedsLead(w) if w.contains("failed to start")),
                "{o:?}"
            );
            assert_eq!(local_job_count(&s), 1);
        }
    }
}

/// A dispatch that died after its claim is released by recovery: its slot
/// goes back to `planned` with a start failure.
#[tokio::test]
async fn an_interrupted_dispatch_returns_its_slot() {
    let s = setup().await;
    let mut b = two(quick(&s));
    b.dhooks.stop_after_claim = true;
    let lead = other_tracker(&s);
    b.build(&s)
        .dispatch_group(&lead, "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    let id = only_job(&s);
    let g = state(&s, &id)["group"].as_str().unwrap().to_string();
    let d = two(quick(&s)).build(&s);
    d.job(&id).await.unwrap();
    wait_done(&d, &id, 60).await;
    assert_eq!(slots(&s, &g).await[0], slot("planned", 1));
    assert!(handoffs(&s).await.is_empty());
    // The same call again goes on with the group, and its handoff is the
    // group's.
    let v = start(&d, &s).await;
    assert_eq!(v.group, g);
    let j = v.jobs.iter().find(|j| j.slot == 0).unwrap().id.clone();
    wait_done(&d, &j, 60).await;
    assert_group_handoffs(&s, &g, 1).await;
}

/// An older client that settles an interrupted dispatch of a group job
/// releases with neither `job` nor `job_outcome` and drops `group` from
/// state.json. The slot returns to `planned`, and this client goes on.
///
/// This covers only a lease taken before the server's migration 0027. On a
/// later one the server refuses such a release, which clients up to 0.1.27
/// make: it names no job (CHANGELOG.md, the upgrade notes for that
/// migration).
#[tokio::test]
async fn an_older_client_settling_a_group_dispatch_returns_the_slot() {
    let s = setup().await;
    let mut b = two(quick(&s));
    b.dhooks.stop_after_claim = true;
    let lead = other_tracker(&s);
    b.build(&s)
        .dispatch_group(&lead, "WEB-1", &s.repo, args(&s))
        .await
        .unwrap_err();
    let id = only_job(&s);
    let mut st = state(&s, &id);
    let g = st["group"].as_str().unwrap().to_string();
    leases_without_session(&s).await;
    let _: Value = worker_tracker(&s)
        .call(
            "release_task",
            json!({ "task": "WEB-1", "state": "ready",
                "note": format!("job {id}: dispatch died before the supervisor started") }),
        )
        .await
        .unwrap();
    let o = st.as_object_mut().unwrap();
    o.remove("group");
    o.remove("group_slot");
    o.insert("phase".into(), json!("done"));
    std::fs::write(ctl(&s, &id).join("state.json"), st.to_string()).unwrap();
    assert_eq!(slots(&s, &g).await[0], slot("planned", 1));
    let d = two(quick(&s)).build(&s);
    assert!(matches!(pass(&d, &s).await, Outcome::NeedsLead(_)));
    let v = d.dispatch_slot(&lead, "WEB-1", &g).await.unwrap();
    let j = v.jobs.iter().find(|j| j.slot == 0).unwrap().id.clone();
    wait_done(&d, &j, 60).await;
    assert_eq!(slots(&s, &g).await[0].0, "ended");
}

/// A schema-2 single job recovered by this client stays schema 2 and is not
/// marked as once owned by a stage-1 supervisor.
#[tokio::test]
async fn a_schema_2_job_recovered_keeps_its_schema() {
    let s = setup().await;
    let d = D::new(gated(&s)).build(&s);
    let job = finished_without_owner(&s, &d).await;
    assert_eq!(state(&s, &job.id)["schema"], 2);
    let d2 = D::new(gated(&s)).build(&s);
    d2.job(&job.id).await.unwrap();
    wait_done(&d2, &job.id, 60).await;
    let st = state(&s, &job.id);
    assert_eq!(st["schema"], 2, "{st}");
    assert!(st.get("stage1_owned").is_none_or(|v| v == false), "{st}");
    assert!(st.get("group").is_none(), "{st}");
}

/// S2 and S4 for a group job: the re-claim before the push, and the one at
/// a renewal, carry the group and slot.
#[tokio::test]
async fn a_group_job_reclaims_a_swept_lease() {
    for at_renewal in [false, true] {
        let s = setup().await;
        let mut b = two(gated(&s));
        if at_renewal {
            b.hooks.renew_every_ms = Some(500);
        }
        let d = b.build(&s);
        let (g, job) = started(&d, &s).await;
        sweep_leases(&s).await;
        let claimed_again = async || {
            after_claim(&task(&s, "WEB-1").await, &job)
                .iter()
                .any(|e| e["kind"] == "task_claimed")
        };
        if at_renewal {
            let t = std::time::Instant::now();
            while !claimed_again().await {
                assert!(t.elapsed() < Duration::from_secs(20), "no re-claim (S4)");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        go(&s, &job);
        let j = wait_done(&d, &job, 60).await;
        assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
        assert!(claimed_again().await, "no re-claim (S2)");
        assert_eq!(slots(&s, &g).await[0], slot("ended", 0));
        assert_eq!(task(&s, "WEB-1").await["task"]["state"], "review");
        assert_group_handoffs(&s, &g, 1).await;
    }
}

/// Recovery stores a group handoff and searches the trajectory: here the
/// second slot's job, which printed the first one's id, with the worker's
/// handoff and without one.
#[tokio::test]
async fn recovery_writes_a_group_handoff_and_searches_the_trajectory() {
    for with_handoff in [true, false] {
        let s = setup().await;
        let d = two(quick(&s)).build(&s);
        let v = start(&d, &s).await;
        let (g, one) = (v.group, v.jobs[0].id.clone());
        wait_done(&d, &one, 60).await;
        let (_, job) = dispatched(pass(&two(names_job(&s, &one)).build(&s), &s).await);
        if with_handoff {
            kill_supervisor_and_finish(&s, &job).await;
        } else {
            kill_supervisor_and_worker(&s, &job).await;
        }
        let d2 = two(gated(&s)).build(&s);
        d2.job(&job).await.unwrap();
        wait_done(&d2, &job, 60).await;
        assert_group_handoffs(&s, &g, 2).await;
        assert_eq!(slots(&s, &g).await[1], slot("ended", 0));
        assert_eq!(local_branches(&s), "");
        let a = attempt_of_slot(&s, 1).await;
        assert_eq!(a["sibling_refs"], named(&one), "{a}");
        assert!(a["default_branch_commit"].is_string(), "{a}");
    }
}

/// The fallback `write_handoff` of a job whose task another actor took.
#[tokio::test]
async fn the_fallback_handoff_is_a_group_handoff() {
    let s = setup().await;
    let d = two(gated(&s)).build(&s);
    let (g, job) = started(&d, &s).await;
    let o = other_tracker(&s);
    let _: Value = o
        .call("release_task", json!({ "task": "WEB-1", "force": true }))
        .await
        .unwrap();
    go(&s, &job);
    wait_done(&d, &job, 60).await;
    let hs = assert_group_handoffs(&s, &g, 1).await;
    assert!(
        hs[0]["body"].as_str().unwrap().contains("UNPRINTED-LINE"),
        "{}",
        hs[0]
    );
    assert_eq!(slots(&s, &g).await[0].0, "ended");
}

/// A release kept in `release.pending.json` and made at a later client
/// start. The attempt built while the server was unreachable has its
/// `sibling_refs`, and the pass waits for both files.
#[tokio::test]
async fn a_kept_release_writes_a_group_handoff() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    // The second job reads the first one's id from a command it runs.
    let first = two(worker(&script(&s, "quick.sh", QUICK))).build(&s);
    let v = start(&first, &s).await;
    let one = v.jobs[0].id.clone();
    wait_done(&first, &one, 60).await;
    let mut b = two(names_job(&s, &one));
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.retry_budget_ms = Some(500);
    b.hooks.stage1_keep_release = true;
    let d = b.build(&s);
    let (_, two_id) = dispatched(pass(&d, &s).await);
    wait_file(&job_dir(&s, &two_id).join("started"), 30).await;
    proxy.stop().await;
    go(&s, &two_id);
    wait_done(&d, &two_id, 60).await;
    wait_lock_free(&s, &two_id, 10).await;
    assert!(ctl(&s, &two_id).join("release.pending.json").is_file());
    proxy.restart().await;
    assert!(matches!(pass(&d, &s).await, Outcome::Waiting(_)));
    let d2 = two(gated(&s)).build(&s);
    assert_eq!(d2.resume_pending_releases().await.len(), 1);
    assert_eq!(d2.resume_pending_attempts().await.len(), 1);
    assert_group_handoffs(&s, &v.group, 2).await;
    assert_eq!(slots(&s, &v.group).await[1], slot("ended", 0));
    let a = attempt_of_slot(&s, 1).await;
    assert_eq!(a["sibling_refs"], named(&one), "{a}");
}

/// The sweep removes a group's lock file once its task is done, and not
/// before.
#[tokio::test]
async fn the_sweep_removes_the_files_of_a_closed_task() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let v = start(&d, &s).await;
    wait_done(&d, &v.jobs[0].id, 60).await;
    let lock = layout(&s).group_lock(&v.group);
    d.cancel_group(&other_tracker(&s), &v.group).await.unwrap();
    assert!(lock.is_file());
    assert!(groups::sweep(&d, &s.other_token).await.is_empty());
    assert!(lock.is_file());
    s.svc
        .update_task(
            &s.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(groups::sweep(&d, &s.other_token).await, vec![v.group]);
    assert!(group_files(&s).is_empty());
}

/// A failed group job's kept worktree has no local branch or tracking ref
/// for its commit. The sweep asks the remote: it keeps the worktree when
/// the remote lacks the commit, and removes it when the branch is there.
#[tokio::test]
async fn gc_asks_the_remote_about_a_group_jobs_worktree() {
    for on_remote in [true, false] {
        let s = setup().await;
        let fails = format!("{QUICK}\nexit 3");
        let d = two(worker(&script(&s, "fails.sh", &fails))).build(&s);
        let v = start(&d, &s).await;
        let j = wait_done(&d, &v.jobs[0].id, 60).await;
        assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
        let tip = remote_tip(&s, &j.branch);
        assert_eq!(git(&j.worktree, &["rev-parse", "HEAD"]), tip);
        assert!(
            !hygiene::git_command(&j.worktree, &["symbolic-ref", "-q", "HEAD"])
                .status()
                .unwrap()
                .success(),
            "the kept worktree is on a branch"
        );
        assert_eq!(local_branches(&s), "");
        // The group cleanup deleted the local branch, so it left the marker
        // that keeps the removal off another job's informational line.
        let markers = std::fs::read_dir(s.repo.join(".git/autobahn-job-branches"))
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().ends_with(".removed"))
            .count();
        assert_eq!(markers, 1, "no removal marker for {}", j.branch);
        if !on_remote {
            git(
                &s.remote,
                &["update-ref", "-d", &format!("refs/heads/{}", j.branch)],
            );
        }
        let r = sweep(&s, &gc_options(ended_ms(&s, &j.id) + 4 * DAY_MS)).await;
        assert_eq!(j.worktree.exists(), !on_remote, "{}", r.render());
    }
}

fn spawn_service_once(s: &Setup, cfg: &Path, n: u32, vars: &[(&str, &str)]) -> ServiceProc {
    let mut cmd = tokio::process::Command::new(env!("CARGO_BIN_EXE_autobahn-client"));
    cmd.arg("service")
        .arg("--once")
        .args(["--token", &s.token])
        .env("WORKER_TOKEN", &s.token);
    ServiceProc::spawn(s, cfg, n, cmd, vars)
}

/// A slot whose attempt upload failed leaves `attempt.pending.json`: the group
/// view warns on it while it still fails, and a later resume pass retries the
/// upload itself and starts the next slot once it succeeds.
#[tokio::test]
async fn a_pending_attempt_upload_is_retried_by_the_pass_and_warned_in_view() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let p = s.tmp.path().join("upload-pause");
    let mut b = two(quick(&s));
    b.hooks.pause = Some(("in_uploading".into(), p.clone()));
    b.hooks.retry_first_delay_ms = Some(50);
    b.hooks.retry_budget_ms = Some(300);
    let d = b.build(&s);
    let v = start(&d, &s).await;
    let g = v.group;
    let job0 = v.jobs[0].id.clone();
    wait_file(&s.tmp.path().join("upload-pause.paused"), 30).await;
    // The release already succeeded; stop the proxy so only the attempt upload fails.
    proxy.stop().await;
    std::fs::write(&p, "").unwrap();
    wait_done(&d, &job0, 60).await;
    wait_lock_free(&s, &job0, 10).await;
    assert!(ctl(&s, &job0).join("attempt.pending.json").is_file());
    let pending_copy = std::fs::read(ctl(&s, &job0).join("attempt.pending.json")).unwrap();
    proxy.restart().await;
    assert!(attempts(&s, "WEB-1").await.is_empty());
    assert_eq!(slots(&s, &g).await[0].0, "ended");
    // A pass whose upload still fails (bad worker token) leaves the pending file,
    // starts nothing, and `group_view` warns naming the job and reason.
    let mut bad = two(quick(&s));
    bad.hooks.retry_first_delay_ms = Some(50);
    bad.hooks.retry_budget_ms = Some(300);
    bad.extra_env.push(("WORKER_TOKEN".into(), "wrong".into()));
    let bad = bad.build(&s);
    let o = pass(&bad, &s).await;
    assert!(
        matches!(&o, Outcome::Waiting(w) if w.contains(&job0) && w.contains("attempt.pending.json")),
        "{o:?}"
    );
    assert!(ctl(&s, &job0).join("attempt.pending.json").is_file());
    assert_eq!(local_job_count(&s), 1);
    let lead = other_tracker(&s);
    let view = bad.group_view(&lead, &g, vec![]).await.unwrap();
    assert_eq!(view.state, "open");
    assert!(
        view.warnings
            .iter()
            .any(|w| w.contains(&job0) && w.contains("attempt.pending.json")),
        "{:?}",
        view.warnings
    );
    // Once the upload succeeds on a later pass, the pending file clears and slot 1 starts.
    let d_ok = two(quick(&s)).build(&s);
    let (n, job1) = dispatched(pass(&d_ok, &s).await);
    assert_eq!(n, 1);
    assert!(!ctl(&s, &job0).join("attempt.pending.json").exists());
    wait_done(&d_ok, &job1, 60).await;
    assert_eq!(attempts(&s, "WEB-1").await.len(), 2);
    let final_view = d_ok.group_view(&lead, &g, vec![]).await.unwrap();
    assert!(final_view.warnings.is_empty(), "{:?}", final_view.warnings);
    // A pending attempt the server refuses for good becomes
    // `attempt.rejected.json`, and `group_view` warns naming the job.
    let mut bad_pending: Value = serde_json::from_slice(&pending_copy).unwrap();
    bad_pending["attempt"]["base_commit"] = json!("not-a-sha");
    std::fs::write(
        ctl(&s, &job1).join("attempt.pending.json"),
        serde_json::to_vec(&bad_pending).unwrap(),
    )
    .unwrap();
    assert!(matches!(pass(&d_ok, &s).await, Outcome::Waiting(_)));
    assert!(!ctl(&s, &job1).join("attempt.pending.json").exists());
    assert!(ctl(&s, &job1).join("attempt.rejected.json").is_file());
    let rejected_view = d_ok.group_view(&lead, &g, vec![]).await.unwrap();
    assert!(
        rejected_view
            .warnings
            .iter()
            .any(|w| w.contains(&job1) && w.contains("attempt.rejected.json")),
        "{:?}",
        rejected_view.warnings
    );
}

#[derive(Clone, Default)]
struct LogBuf(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for LogBuf {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogBuf {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Group files and lock files record their server: a client of another server
/// sharing the state directory skips them in `sweep` and the resume pass, and
/// refuses them in `dispatch` and `cancel_group`.
#[tokio::test]
async fn another_servers_group_is_skipped_and_refused() {
    let s1 = setup().await;
    let s2 = setup().await;
    let d1 = two(quick(&s1)).build(&s1);
    let mut b2 = two(quick(&s2));
    b2.state = Some(s1.tmp.path().join("state"));
    let d2 = b2.build(&s2);
    let v = start(&d1, &s1).await;
    wait_done(&d1, &v.jobs[0].id, 60).await;
    let f = groups::read(&layout(&s1), &v.group).unwrap().unwrap();
    assert_eq!(f.server, s1.base);
    // Cancel WEB-1 on the second server.
    s2.svc
        .update_task(
            &s2.admin,
            "WEB-1",
            autobahn_server::service::TaskPatch {
                state: Some(TaskState::Canceled),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    // `sweep` on server 2 must not touch server 1's group or lock file.
    assert!(groups::sweep(&d2, &s2.other_token).await.is_empty());
    assert!(layout(&s1).group_file(&v.group).is_file());
    assert!(layout(&s1).group_lock(&v.group).is_file());
    // The resume pass on server 2 skips server 1's group and logs it once at
    // `warn` naming both server URLs.
    let buf = LogBuf::default();
    let dispatch = tracing::Dispatch::new(
        tracing_subscriber::fmt()
            .with_max_level(tracing::Level::WARN)
            .with_ansi(false)
            .with_writer(buf.clone())
            .finish(),
    );
    {
        use tracing::instrument::WithSubscriber;
        assert!(
            groups::resume_groups(&d2, &s2.other_token)
                .with_subscriber(dispatch.clone())
                .await
                .is_empty()
        );
        assert!(
            groups::resume_groups(&d2, &s2.other_token)
                .with_subscriber(dispatch.clone())
                .await
                .is_empty()
        );
    }
    let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert_eq!(logged.matches(&v.group).count(), 1, "{logged}");
    assert!(
        logged.contains(&s1.base) && logged.contains(&s2.base),
        "{logged}"
    );
    // `dispatch` and `cancel_group` on server 2 refuse and leave the file alone.
    let lead2 = other_tracker(&s2);
    let e = d2
        .dispatch_slot(&lead2, "WEB-1", &v.group)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains(&s1.base), "{e:#}");
    let e = d2.cancel_group(&lead2, &v.group).await.unwrap_err();
    assert!(format!("{e:#}").contains(&s1.base), "{e:#}");
    assert!(layout(&s1).group_file(&v.group).is_file());
    // A group file with no `server` field says it records no server (not
    // "created for server , but"), in refusals, `group_view` and the pass log.
    let mut no_server = f.clone();
    no_server.id = OTHER_GROUP.to_string();
    no_server.server.clear();
    std::fs::write(
        layout(&s1).group_file(OTHER_GROUP),
        serde_json::to_vec(&no_server).unwrap(),
    )
    .unwrap();
    let e = d2
        .dispatch_slot(&lead2, "WEB-1", OTHER_GROUP)
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("records no server") && !msg.contains("server ,"),
        "{msg}"
    );
    let e = d2.cancel_group(&lead2, OTHER_GROUP).await.unwrap_err();
    let msg = format!("{e:#}");
    assert!(
        msg.contains("records no server") && !msg.contains("server ,"),
        "{msg}"
    );
    {
        use tracing::instrument::WithSubscriber;
        assert!(
            groups::resume_groups(&d2, &s2.other_token)
                .with_subscriber(dispatch.clone())
                .await
                .is_empty()
        );
        assert!(
            groups::resume_groups(&d2, &s2.other_token)
                .with_subscriber(dispatch.clone())
                .await
                .is_empty()
        );
    }
    let logged = String::from_utf8(buf.0.lock().unwrap().clone()).unwrap();
    assert_eq!(logged.matches(OTHER_GROUP).count(), 1, "{logged}");
    assert!(
        logged.contains("records no server") && logged.contains(&s2.base),
        "{logged}"
    );
    std::fs::remove_file(layout(&s1).group_file(OTHER_GROUP)).unwrap();
    // Server 1's own client still finishes the group.
    let (n, job1) = dispatched(pass(&d1, &s1).await);
    assert_eq!(n, 1);
    wait_done(&d1, &job1, 60).await;
}

/// When a resume pass starts the slot first — during `dispatch(task, group)` or
/// right after `create_group` in the first `dispatch(task, workers)` — the
/// dispatch returns the group view instead of reporting failure.
#[tokio::test]
async fn dispatch_returns_the_group_view_when_the_pass_started_the_slot() {
    // 1. `dispatch(task, group)` racing with a pass between its read and `start_slot`,
    //    and again once the last slot is already running.
    {
        let s = setup().await;
        let cfg = client_toml(&s);
        let mut c1 = McpProc::start(&s, &cfg).await;
        let v = c1
            .call(
                "dispatch",
                json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
                    "repo_url": s.remote, "repo_path": s.repo }),
            )
            .await;
        let g = v["group"].as_str().unwrap().to_string();
        let job0 = v["jobs"][0]["id"].as_str().unwrap().to_string();
        wait_file(&job_dir(&s, &job0).join("started"), 30).await;
        let p = s.tmp.path().join("before-start");
        let mut c2 = McpProc::start_env_vars(
            &s,
            &cfg,
            &[(
                "AUTOBAHN_TEST_PAUSE",
                &format!("group_before_start_slot={}", p.display()),
            )],
        )
        .await;
        go(&s, &job0);
        c1.call("wait_job", json!({ "job": job0, "timeout_seconds": 60 }))
            .await;
        let id = c2.next;
        c2.next += 1;
        c2.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"dispatch","arguments":{"task":"WEB-1","group":g}}}))
            .await;
        wait_file(&s.tmp.path().join("before-start.paused"), 30).await;
        let mut svc = spawn_service_once(&s, &cfg, 1, &[]);
        assert_eq!(svc.exit_within(30).await, Some(0), "{}", svc.log());
        let job1 = layout(&s)
            .job_ids()
            .into_iter()
            .find(|j| j != &job0)
            .expect("pass should have started slot 1");
        wait_file(&job_dir(&s, &job1).join("started"), 30).await;
        std::fs::write(&p, "").unwrap();
        let r = c2.recv(id).await;
        assert_ne!(r["isError"], true, "{r}");
        let jobs = r["structuredContent"]["jobs"].as_array().unwrap();
        assert!(
            jobs.iter().any(|j| j["id"] == job1 && j["slot"] == 1),
            "{r}"
        );
        assert_eq!(local_job_count(&s), 2);
        let f = groups::read(&layout(&s), &g).unwrap().unwrap();
        assert_eq!(f.stopped, None, "{:?}", f.stopped);
        assert!(f.errors.is_empty(), "{:?}", f.errors);
        // Calling `dispatch(task, group)` again while the last slot is already
        // running also returns the group view instead of "no planned slot".
        let again = c1
            .call("dispatch", json!({ "task": "WEB-1", "group": g }))
            .await;
        assert!(
            again["jobs"]
                .as_array()
                .unwrap()
                .iter()
                .any(|j| j["id"] == job1),
            "{again}"
        );
        go(&s, &job1);
        c1.call("wait_job", json!({ "job": job1, "timeout_seconds": 60 }))
            .await;
        c1.stdin = None;
        c2.stdin = None;
        let _ = c1.child.wait().await;
        let _ = c2.child.wait().await;
    }
    // 2. First `dispatch(task, workers)` racing with a pass right after `create_group`.
    {
        let s = setup().await;
        let cfg = client_toml(&s);
        let p = s.tmp.path().join("after-create");
        let mut c = McpProc::start_env_vars(
            &s,
            &cfg,
            &[(
                "AUTOBAHN_TEST_PAUSE",
                &format!("group_after_create={}", p.display()),
            )],
        )
        .await;
        let id = c.next;
        c.next += 1;
        c.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":"dispatch","arguments":{
                "task":"WEB-1","workers":["pi-local"],"samples":2,
                "repo_url":s.remote,"repo_path":s.repo}}}))
            .await;
        wait_file(&s.tmp.path().join("after-create.paused"), 30).await;
        let mut svc = spawn_service_once(&s, &cfg, 2, &[]);
        assert_eq!(svc.exit_within(30).await, Some(0), "{}", svc.log());
        let job0 = only_job(&s);
        wait_file(&job_dir(&s, &job0).join("started"), 30).await;
        std::fs::write(&p, "").unwrap();
        let r = c.recv(id).await;
        assert_ne!(r["isError"], true, "{r}");
        let jobs = r["structuredContent"]["jobs"].as_array().unwrap();
        assert_eq!(jobs.len(), 1, "{r}");
        assert_eq!(jobs[0]["id"], job0, "{r}");
        assert_eq!(local_job_count(&s), 1);
        go(&s, &job0);
        c.call("wait_job", json!({ "job": job0, "timeout_seconds": 60 }))
            .await;
        c.stdin = None;
        let _ = c.child.wait().await;
    }
}

/// When a resume pass's `start_slot` hits an "already has a job" refusal for
/// the group's own job, `start_slot` neither records an error nor stops the
/// group, so the next pass still dispatches the remaining slot.
#[tokio::test]
async fn the_start_slot_refusal_exemption_leaves_the_group_unstopped() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let mut c = McpProc::start(&s, &cfg).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 3,
                "repo_url": s.remote, "repo_path": s.repo }),
        )
        .await;
    let g = v["group"].as_str().unwrap().to_string();
    let job0 = v["jobs"][0]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job0).join("started"), 30).await;
    go(&s, &job0);
    c.call("wait_job", json!({ "job": job0, "timeout_seconds": 60 }))
        .await;
    let p = s.tmp.path().join("pass-race");
    let mut svc1 = spawn_service_once(
        &s,
        &cfg,
        1,
        &[(
            "AUTOBAHN_TEST_PAUSE",
            &format!("group_pass_before_dispatch={}", p.display()),
        )],
    );
    wait_file(&s.tmp.path().join("pass-race.paused"), 30).await;
    // The lead starts slot 1 while the pass is paused before `start_slot`.
    let v1 = c
        .call("dispatch", json!({ "task": "WEB-1", "group": g }))
        .await;
    let job1 = v1["jobs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|j| j["slot"] == 1)
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_file(&job_dir(&s, &job1).join("started"), 30).await;
    std::fs::write(&p, "").unwrap();
    assert_eq!(svc1.exit_within(30).await, Some(0), "{}", svc1.log());
    let f = groups::read(&layout(&s), &g).unwrap().unwrap();
    assert_eq!(f.stopped, None, "{:?}", f.stopped);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    go(&s, &job1);
    c.call("wait_job", json!({ "job": job1, "timeout_seconds": 60 }))
        .await;
    // The group was not stopped: the next pass dispatches slot 2.
    let mut svc2 = spawn_service_once(&s, &cfg, 2, &[]);
    assert_eq!(svc2.exit_within(30).await, Some(0), "{}", svc2.log());
    assert_eq!(local_job_count(&s), 3);
    let job2 = layout(&s)
        .job_ids()
        .into_iter()
        .find(|j| j != &job0 && j != &job1)
        .expect("slot 2 should have started");
    wait_file(&job_dir(&s, &job2).join("started"), 30).await;
    go(&s, &job2);
    c.call("wait_job", json!({ "job": job2, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A cancel (either local `cancel_job` or server-side `abandon_group`) that
/// lands between a resume pass's read and its claim starts no job and leaves
/// no recreated group file.
#[tokio::test]
async fn a_cancel_between_a_pass_read_and_claim_starts_no_job() {
    for local_cancel in [false, true] {
        let s = setup().await;
        let cfg = client_toml(&s);
        let mut c = McpProc::start(&s, &cfg).await;
        let v = c
            .call(
                "dispatch",
                json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
                    "repo_url": s.remote, "repo_path": s.repo }),
            )
            .await;
        let g = v["group"].as_str().unwrap().to_string();
        let job0 = v["jobs"][0]["id"].as_str().unwrap().to_string();
        wait_file(&job_dir(&s, &job0).join("started"), 30).await;
        go(&s, &job0);
        c.call("wait_job", json!({ "job": job0, "timeout_seconds": 60 }))
            .await;
        let p = s.tmp.path().join("pass-cancel");
        let mut svc = spawn_service_once(
            &s,
            &cfg,
            1,
            &[(
                "AUTOBAHN_TEST_PAUSE",
                &format!("group_pass_before_dispatch={}", p.display()),
            )],
        );
        wait_file(&s.tmp.path().join("pass-cancel.paused"), 30).await;
        if local_cancel {
            let v = c.call("cancel_job", json!({ "job": g })).await;
            assert_eq!(v["state"], "abandoned", "{v}");
        } else {
            let _: Value = other_tracker(&s)
                .call(
                    "abandon_group",
                    json!({ "group": g, "reason": "other client canceled" }),
                )
                .await
                .unwrap();
        }
        std::fs::write(&p, "").unwrap();
        assert_eq!(svc.exit_within(30).await, Some(0), "{}", svc.log());
        assert_eq!(local_job_count(&s), 1);
        assert_eq!(group(&s, &g).await["state"], "abandoned");
        assert!(task(&s, "WEB-1").await["task"]["lease_holder"].is_null());
        if local_cancel {
            assert!(groups::files(&layout(&s)).is_empty());
        }
        c.stdin = None;
        let _ = c.child.wait().await;
    }
}

/// When slot 0 has released on the server (`ended`) but its local job is still
/// `uploading`, `dispatch(task, group)` for slot 1 must return an error rather
/// than `Ok` with slot 1 still planned.
#[tokio::test]
async fn dispatch_slot_refuses_while_previous_slot_is_still_uploading() {
    let s = setup().await;
    let p = s.tmp.path().join("upload-pause");
    let mut b = two(quick(&s));
    b.hooks.pause = Some(("in_uploading".into(), p.clone()));
    let d = b.build(&s);
    let v = start(&d, &s).await;
    let g = v.group;
    let job0 = v.jobs[0].id.clone();
    wait_file(&s.tmp.path().join("upload-pause.paused"), 30).await;
    assert_eq!(slots(&s, &g).await[0].0, "ended");
    assert_eq!(state(&s, &job0)["phase"], "uploading");
    let lead = other_tracker(&s);
    let e = d.dispatch_slot(&lead, "WEB-1", &g).await.unwrap_err();
    assert!(
        format!("{e:#}").contains(&job0) && format!("{e:#}").contains("uploading"),
        "{e:#}"
    );
    assert_eq!(local_job_count(&s), 1);
    let f = groups::read(&layout(&s), &g).unwrap().unwrap();
    assert_eq!(f.stopped, None, "{:?}", f.stopped);
    std::fs::write(&p, "").unwrap();
    wait_done(&d, &job0, 60).await;
    let (n, job1) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 1);
    wait_done(&d, &job1, 60).await;
    assert_eq!(
        slots(&s, &g).await,
        vec![slot("ended", 0), slot("ended", 0)]
    );
}

/// A worker that fails the first time it runs and does the quick job after.
fn fails_once(s: &Setup) -> WorkerConfig {
    let marker = s.tmp.path().join("ran-once");
    worker(&script(
        s,
        "once.sh",
        &format!(
            "if [ ! -e {m} ]; then touch {m}; exit 1; fi\n{QUICK}",
            m = marker.display()
        ),
    ))
}

/// A job that failed for a reason outside the worker is re-run as a new slot
/// that replaces it: the new slot starts from the group's base with the
/// group's prompt, the replaced slot is `replaced`, its attempt stays
/// listed, and it cannot be selected.
#[tokio::test]
async fn a_rerun_slot_replaces_a_failed_one() {
    let s = setup().await;
    let d = two(fails_once(&s)).build(&s);
    let lead = other_tracker(&s);
    let v = start(&d, &s).await;
    let (g, first) = (v.group.clone(), v.jobs[0].id.clone());
    let base = v.base.commit.clone();
    let j = wait_done(&d, &first, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert_eq!(slots(&s, &g).await[0], slot("ended", 0));
    // Re-run it. The group's lowest planned slot, 1, is dispatched.
    let v = d
        .add_slots(
            &lead,
            "WEB-1",
            &g,
            vec!["pi-local".into()],
            Some(first.clone()),
        )
        .await
        .unwrap();
    assert_eq!(v.jobs.len(), 2, "{v:?}");
    assert_eq!(v.jobs[0].slot_state, "replaced", "{v:?}");
    assert_eq!(
        (
            v.planned.len(),
            v.planned[0].slot,
            v.planned[0].worker.as_str()
        ),
        (1, 2, "pi-local"),
        "{v:?}"
    );
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none(),
        "the pending add is cleared by the answer"
    );
    wait_done(&d, &v.jobs[1].id, 60).await;
    let (n, rerun) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 2);
    wait_done(&d, &rerun, 60).await;
    let gr = group(&s, &g).await;
    assert_eq!(gr["state"], "finished");
    let slots_now = gr["slots"].as_array().unwrap();
    assert_eq!(slots_now[0]["state"], "replaced");
    assert_eq!(slots_now[2]["replaces_job_id"], json!(first), "{gr}");
    assert_eq!(slots_now[2]["job_id"], json!(rerun));
    // From the group's base, with the group's prompt.
    assert_eq!(
        git(
            &s.remote,
            &["merge-base", &format!("task/web-1-{g}-{rerun}"), "main"]
        ),
        base
    );
    // The replaced attempt is kept and listed, but is not chosen.
    let replaced = attempt_of_slot(&s, 0).await;
    assert_eq!(replaced["job_id"], json!(first), "{replaced}");
    let id = replaced["id"].as_str().unwrap().to_string();
    for n in [1, 2] {
        let a = attempt_of_slot(&s, n).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let _: Value = lead
            .call(
                "review_attempt",
                json!({ "task": "WEB-1", "attempt": a, "verdict": "accept",
                        "agent": { "agent": "claude-code", "model": "opus" } }),
            )
            .await
            .unwrap();
    }
    let e = lead
        .call::<Value>(
            "select_attempt",
            json!({ "group": g, "chosen": id, "reason": "x", "agent": "claude-code",
                    "model": "opus" }),
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("replaced"), "{e:#}");
}

/// A pending request the server never saw is sent by the next call with the
/// same arguments, which then adds its slots: the warning says they were
/// added after the call began, and does not promise that another identical
/// call adds slots. With `replaces`, that call is refused, as the job's slot
/// is already replaced (AB-4397).
#[tokio::test]
async fn a_reused_request_the_server_never_saw_adds_its_slots() {
    let s = setup().await;
    let d = two(fails_once(&s)).build(&s);
    let lead = other_tracker(&s);
    let v = start(&d, &s).await;
    let (g, first) = (v.group.clone(), v.jobs[0].id.clone());
    let j = wait_done(&d, &first, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    groups::update(&layout(&s), &g, |f| {
        f.pending_add = Some(groups::PendingAdd {
            request: "r0123456789abcdef".into(),
            workers: vec!["pi-local".into()],
            replaces: Some(first.clone()),
        })
    })
    .await
    .unwrap();
    let v = d
        .add_slots(
            &lead,
            "WEB-1",
            &g,
            vec!["pi-local".into()],
            Some(first.clone()),
        )
        .await
        .unwrap();
    assert_eq!(slots(&s, &g).await.len(), 3, "{v:?}");
    let w = v.warnings.join("\n");
    assert!(
        w.contains("repeated the pending add_group_jobs request r0123456789abcdef")
            && w.contains("its slots [2] were added after this call began")
            && w.contains("is a new add, which the server may refuse")
            && !w.contains("had added")
            && !w.contains("adds new slots"),
        "{v:?}"
    );
    wait_done(&d, &v.jobs[1].id, 60).await;
    let (n, rerun) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 2);
    wait_done(&d, &rerun, 60).await;
    let e = d
        .add_slots(&lead, "WEB-1", &g, vec!["pi-local".into()], Some(first))
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("cannot be replaced"), "{e:#}");
    assert_eq!(slots(&s, &g).await.len(), 3);
}

/// Slots are added to an open group, a finished group is reopened, and a
/// group with a selection refuses them. The retry of a lost call is in
/// `a_lost_add_group_jobs_is_repeated_with_the_same_arguments`.
#[tokio::test]
async fn slots_are_added_to_an_open_group() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let v = start(&d, &s).await;
    let g = v.group.clone();
    wait_done(&d, &v.jobs[0].id, 60).await;
    // More than one worker with `replaces` is refused before any call.
    let e = d
        .add_slots(
            &lead,
            "WEB-1",
            &g,
            vec!["pi-local".into(), "second".into()],
            Some(v.jobs[0].id.clone()),
        )
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("exactly one worker"), "{e:#}");
    let v = d
        .add_slots(
            &lead,
            "WEB-1",
            &g,
            vec!["second".into(), "pi-local".into()],
            None,
        )
        .await
        .unwrap();
    assert_eq!(slots(&s, &g).await.len(), 4, "{v:?}");
    // A first add repeated no request, so it says nothing of one (AB-4397).
    assert!(
        !v.warnings
            .iter()
            .any(|w| w.contains("repeated the pending")),
        "{v:?}"
    );
    // The call dispatched slot 1; the pass runs the rest after it.
    assert_eq!(v.jobs.len(), 2, "{v:?}");
    wait_done(&d, &v.jobs[1].id, 60).await;
    for want in [2, 3] {
        let (n, j) = dispatched(pass(&d, &s).await);
        assert_eq!(n, want);
        wait_done(&d, &j, 60).await;
    }
    assert_eq!(group(&s, &g).await["state"], "finished");
    // A finished group is reopened by more slots.
    let v = d
        .add_slots(&lead, "WEB-1", &g, vec!["second".into()], None)
        .await
        .unwrap();
    assert_eq!(slots(&s, &g).await.len(), 5);
    assert_eq!((v.state.as_str(), v.jobs.len()), ("open", 5), "{v:?}");
    wait_done(&d, &v.jobs[4].id, 60).await;
    // A selection ends it.
    let mut ids = Vec::new();
    for n in 0..5 {
        let a = attempt_of_slot(&s, n).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let _: Value = lead
            .call(
                "review_attempt",
                json!({ "task": "WEB-1", "attempt": a, "verdict": "accept",
                        "agent": { "agent": "claude-code", "model": "opus" } }),
            )
            .await
            .unwrap();
        ids.push(a);
    }
    let a = ids[0].clone();
    let _: Value = lead
        .call(
            "select_attempt",
            json!({ "group": g, "chosen": a, "ranking": [ids], "reason": "x",
                    "agent": "claude-code", "model": "opus" }),
        )
        .await
        .unwrap();
    let e = d
        .add_slots(&lead, "WEB-1", &g, vec!["second".into()], None)
        .await
        .unwrap_err();
    assert!(format!("{e:#}").contains("selection"), "{e:#}");
    assert_eq!(slots(&s, &g).await.len(), 5);
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .is_none_or(|f| f.pending_add.is_none()),
        "a refusal clears the pending add"
    );
}

/// An argv-mode worker cannot take a prompt over `MAX_ARG_PROMPT`; the add
/// is refused before `pending_add` is written or the server is called.
#[tokio::test]
async fn adding_a_slot_checks_the_prompt_length_first() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let v = start(&d, &s).await;
    let g = v.group.clone();
    wait_done(&d, &v.jobs[0].id, 60).await;
    groups::update(&layout(&s), &g, |f| f.prompt = "x".repeat(100 * 1024))
        .await
        .unwrap();
    let e = d
        .add_slots(&other_tracker(&s), "WEB-1", &g, vec!["second".into()], None)
        .await
        .unwrap_err();
    assert!(
        format!("{e:#}").contains("too long for a command-line argument"),
        "{e:#}"
    );
    assert_eq!(slots(&s, &g).await.len(), 2);
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none()
    );
}

/// An `add_group_jobs` with no response keeps its `request` in the group
/// file. A repeat with other workers or `replaces` is refused without a
/// call. A repeat with the same arguments reuses the request, so slots the
/// server already added are not added again.
#[tokio::test]
async fn a_lost_add_group_jobs_is_repeated_with_the_same_arguments() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let cfg = client_toml(&s);
    // No resume pass: it would start slot 1 and hold the task's lease, which
    // the server refuses to add slots under.
    let mut toml = std::fs::read_to_string(&cfg).unwrap();
    toml.push_str("\n[resume]\ninterval_minutes = 0\n");
    std::fs::write(&cfg, toml).unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
                "repo_url": s.remote, "repo_path": s.repo }),
        )
        .await;
    let g = v["group"].as_str().unwrap().to_string();
    let job = v["jobs"][0]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;

    let p = s.tmp.path().join("pause");
    let mut c = McpProc::start_env_vars(
        &s,
        &cfg,
        &[(
            "AUTOBAHN_TEST_PAUSE",
            &format!("group_before_add_slots={}", p.display()),
        )],
    )
    .await;
    let call = json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] });
    let id = c.next;
    c.next += 1;
    c.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"dispatch","arguments":call}}))
        .await;
    wait_file(&s.tmp.path().join("pause.paused"), 60).await;
    proxy.stop().await;
    std::fs::write(&p, "").unwrap();
    let r = c.recv(id).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("got no response"), "{r}");
    proxy.restart().await;
    let pending = groups::read(&layout(&s), &g)
        .unwrap()
        .unwrap()
        .pending_add
        .expect("a call with no response keeps pending_add");
    assert_eq!(slots(&s, &g).await.len(), 2);

    // The server applies the saved request, as if its response was lost.
    let _: Value = other_tracker(&s)
        .call(
            "add_group_jobs",
            json!({ "group": g, "request": pending.request,
                    "workers": ["pi-local"], "replaces": null }),
        )
        .await
        .unwrap();
    assert_eq!(slots(&s, &g).await.len(), 3);

    // Other arguments are refused: no call, no new slot, request kept.
    let mut other = call.clone();
    other["workers"] = json!(["pi-local", "pi-local"]);
    let r = c.call_raw("dispatch", other).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains(&pending.request), "{r}");
    let mut other = call.clone();
    other["replaces"] = json!(job);
    let r = c.call_raw("dispatch", other).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains(&pending.request), "{r}");
    assert_eq!(slots(&s, &g).await.len(), 3);
    let kept = groups::read(&layout(&s), &g).unwrap().unwrap().pending_add;
    assert_eq!(kept.map(|k| k.request), Some(pending.request.clone()));

    // The same arguments reuse the request: no duplicate slot, and the
    // pending add is cleared.
    let v = c.call("dispatch", call).await;
    assert_eq!(slots(&s, &g).await.len(), 3, "{v}");
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none()
    );
    // It dispatched the lowest planned slot, which is slot 1.
    assert_eq!(v["jobs"].as_array().unwrap().len(), 2, "{v}");
    let job = v["jobs"][1]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// Makes a two-slot group with its first job done and no resume pass, and
/// returns the config, the group id and the first job's id.
async fn a_group_to_add_to(s: &Setup) -> (PathBuf, String, String) {
    let cfg = client_toml(s);
    // No resume pass: it would start slot 1 and hold the task's lease, which
    // the server refuses to add slots under.
    let mut toml = std::fs::read_to_string(&cfg).unwrap();
    toml.push_str("\n[resume]\ninterval_minutes = 0\n");
    std::fs::write(&cfg, toml).unwrap();
    let mut c = McpProc::start(s, &cfg).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "workers": ["pi-local"], "samples": 2,
                "repo_url": s.remote, "repo_path": s.repo }),
        )
        .await;
    let g = v["group"].as_str().unwrap().to_string();
    let job = v["jobs"][0]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(s, &job).join("started"), 30).await;
    go(s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
    (cfg, g, job)
}

/// Starts a client paused at `group_after_add_slots` in a `dispatch` that
/// adds one `pi-local` slot to `g`; returns it, the call's id and the pause
/// file, once the server has added the slot.
async fn paused_after_add(s: &Setup, cfg: &Path, g: &str) -> (McpProc, u64, PathBuf) {
    paused_at(s, cfg, g, "group_after_add_slots").await
}

/// [`paused_after_add`] with the client paused at the fault point `point`,
/// which comes after the add.
async fn paused_at(s: &Setup, cfg: &Path, g: &str, point: &str) -> (McpProc, u64, PathBuf) {
    let p = s.tmp.path().join("pause");
    let mut c = McpProc::start_env_vars(
        s,
        cfg,
        &[("AUTOBAHN_TEST_PAUSE", &format!("{point}={}", p.display()))],
    )
    .await;
    let id = c.next;
    c.next += 1;
    c.send(json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
        "params":{"name":"dispatch","arguments":
            { "task": "WEB-1", "group": g, "workers": ["pi-local"] }}}))
        .await;
    wait_file(&s.tmp.path().join("pause.paused"), 60).await;
    assert_eq!(slots(s, g).await.len(), 3);
    (c, id, p)
}

/// Repeats the add of [`paused_after_add`] and checks that the server's
/// slots are each there once, that `pending_add` is cleared and that slot 1
/// is dispatched; then lets that job finish.
async fn repeat_the_add(s: &Setup, cfg: &Path, g: &str) {
    let mut c = McpProc::start(s, cfg).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    let all = slots(s, g).await;
    assert_eq!(all.len(), 3, "each slot once: {all:?} {v}");
    let w = v["warnings"].to_string();
    assert!(
        w.contains("repeated the pending")
            && w.contains("an earlier call had added its slots [2], so no new slots were added")
            && w.contains("is a new add, which the server may refuse"),
        "the repeat says it added no new slots: {v}"
    );
    assert!(
        groups::read(&layout(s), g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none()
    );
    assert_eq!(v["jobs"].as_array().unwrap().len(), 2, "{v}");
    let job = v["jobs"][1]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(s, &job).join("started"), 30).await;
    go(s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A client killed after `add_group_jobs` answered, before the next slot
/// was dispatched, keeps `pending_add`, so a repeat of the same `dispatch`
/// adds no slot twice (AB-4059). Clearing `pending_add` before
/// `dispatch_next` made the repeat add a fourth slot.
#[tokio::test]
async fn a_repeat_after_a_kill_past_the_add_adds_each_slot_once() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_some(),
        "the add's request is kept until the slot is dispatched"
    );
    repeat_the_add(&s, &cfg, &g).await;
}

/// A failed `fetch` after the slots were added says to repeat the
/// `dispatch` with the same arguments, and that repeat adds no slot twice
/// (AB-4059).
#[tokio::test]
async fn a_failed_fetch_after_the_add_names_the_next_step() {
    let mut s = setup().await;
    let proxy = behind_proxy(&mut s).await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, id, p) = paused_after_add(&s, &cfg, &g).await;
    proxy.stop().await;
    std::fs::write(&p, "").unwrap();
    let r = c.recv(id).await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("were added to group")
            && m.contains("repeat the dispatch with the same arguments"),
        "{m}"
    );
    c.stdin = None;
    let _ = c.child.wait().await;
    proxy.restart().await;
    repeat_the_add(&s, &cfg, &g).await;
}

/// A kill after the next slot's `fetch`, just before its dispatch, keeps
/// `pending_add` too, so the repeat adds no slot twice (AB-4059). Clearing
/// it right after the `fetch` made the repeat add a fourth slot.
#[tokio::test]
async fn a_repeat_after_a_kill_before_start_slot_adds_each_slot_once() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_at(&s, &cfg, &g, "group_before_start_slot").await;
    c.child.kill().await.unwrap();
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_some(),
        "the add's request is kept until the slot is dispatched"
    );
    repeat_the_add(&s, &cfg, &g).await;
}

/// Dispatches the lowest planned slot of `g` with `dispatch(task, group)`
/// and lets its job finish.
async fn run_next_slot(c: &mut McpProc, s: &Setup, g: &str) {
    let v = c
        .call("dispatch", json!({ "task": "WEB-1", "group": g }))
        .await;
    let job = v["jobs"].as_array().unwrap().last().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_file(&job_dir(s, &job).join("started"), 30).await;
    go(s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
}

/// After a kill past the add, `dispatch(task, group)` runs the added slot
/// and leaves `pending_add`. A later call with the same arguments reuses
/// the request, so it adds nothing, and its view says so (AB-4059).
#[tokio::test]
async fn an_add_that_reuses_a_pending_request_says_it_added_no_slot() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    run_next_slot(&mut c, &s, &g).await;
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(slots(&s, &g).await.len(), 3, "{v}");
    let w = v["warnings"].to_string();
    assert!(
        w.contains("repeated the pending") && w.contains("no new slots were added"),
        "{v}"
    );
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none()
    );
    let job = v["jobs"][2]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// When every added slot ran between the kill and the repeat, the repeat
/// finds no slot to dispatch: its error says the slots were already added
/// and that another identical call is a new add, which the server may
/// refuse (AB-4397), `pending_add` is gone, and an add with other arguments
/// is no longer refused (AB-4059).
/// Keeping `pending_add` on that answer left the group refusing every
/// other add.
#[tokio::test]
async fn a_repeat_on_a_finished_group_clears_the_request() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    run_next_slot(&mut c, &s, &g).await;
    run_next_slot(&mut c, &s, &g).await;
    let r = c
        .call_raw(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("is finished")
            && m.contains("were already added")
            && m.contains(
                "another dispatch with the same arguments is a new add, which the server \
                 may refuse"
            )
            && !m.contains("adds new slots"),
        "{m}"
    );
    assert_eq!(slots(&s, &g).await.len(), 3);
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none()
    );
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local", "pi-local"] }),
        )
        .await;
    assert_eq!(slots(&s, &g).await.len(), 5, "{v}");
    let job = v["jobs"].as_array().unwrap().last().unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A repeat after a kill past the add, on a group abandoned in between,
/// clears the request and says the group takes no more slots, not that
/// another identical call adds new ones; the next add is refused
/// (AB-4397).
#[tokio::test]
async fn a_repeat_on_an_abandoned_group_promises_no_more_slots() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let _: Value = other_tracker(&s)
        .call("abandon_group", json!({ "group": g, "reason": "test" }))
        .await
        .unwrap();
    assert_eq!(group(&s, &g).await["state"], "abandoned");
    let mut c = McpProc::start(&s, &cfg).await;
    let call = json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] });
    let r = c.call_raw("dispatch", call.clone()).await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("is abandoned")
            && m.contains("were already added")
            && m.contains("the group takes no more slots")
            && !m.contains("adds new slots"),
        "{m}"
    );
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .is_none_or(|f| f.pending_add.is_none())
    );
    let r = c.call_raw("dispatch", call).await;
    assert_eq!(r["isError"], true, "{r}");
    assert!(r.to_string().contains("takes no more slots"), "{r}");
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A repeat after a kill past the add, on a group that finished and then
/// got a selection, says the group takes no more slots, not that another
/// identical call is a new add (AB-4397).
#[tokio::test]
async fn a_repeat_on_a_selected_group_promises_no_more_slots() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    run_next_slot(&mut c, &s, &g).await;
    run_next_slot(&mut c, &s, &g).await;
    assert_eq!(group(&s, &g).await["state"], "finished");
    let lead = other_tracker(&s);
    let mut ids = Vec::new();
    for n in 0..3 {
        let a = attempt_of_slot(&s, n).await["id"]
            .as_str()
            .unwrap()
            .to_string();
        let _: Value = lead
            .call(
                "review_attempt",
                json!({ "task": "WEB-1", "attempt": a, "verdict": "accept",
                        "agent": { "agent": "claude-code", "model": "opus" } }),
            )
            .await
            .unwrap();
        ids.push(a);
    }
    let _: Value = lead
        .call(
            "select_attempt",
            json!({ "group": g, "chosen": ids[0], "ranking": [ids], "reason": "x",
                    "agent": "claude-code", "model": "opus" }),
        )
        .await
        .unwrap();
    let r = c
        .call_raw(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("is finished")
            && m.contains("were already added")
            && m.contains("the group takes no more slots")
            && !m.contains("is a new add"),
        "{m}"
    );
    assert_eq!(slots(&s, &g).await.len(), 3);
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A repeat after a kill past the add, on a group abandoned while the added
/// slot's job runs here, finds it abandoning and says the group takes no
/// more slots (AB-4397).
#[tokio::test]
async fn a_repeat_on_an_abandoning_group_promises_no_more_slots() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    let v = c
        .call("dispatch", json!({ "task": "WEB-1", "group": g }))
        .await;
    let job = v["jobs"][1]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    let _: Value = other_tracker(&s)
        .call("abandon_group", json!({ "group": g, "reason": "test" }))
        .await
        .unwrap();
    assert_eq!(group(&s, &g).await["state"], "abandoning");
    let r = c
        .call_raw(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("is abandoning")
            && m.contains("were already added")
            && m.contains("the group takes no more slots")
            && !m.contains("is a new add"),
        "{m}"
    );
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A repeat after a kill past the add, while the added slot's job runs
/// here, returns the group view and clears the request (AB-4397). Keeping
/// it left the group refusing every other add.
#[tokio::test]
async fn a_repeat_while_a_slot_runs_here_clears_the_request() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    let v = c
        .call("dispatch", json!({ "task": "WEB-1", "group": g }))
        .await;
    let job = v["jobs"][1]["id"].as_str().unwrap().to_string();
    wait_file(&job_dir(&s, &job).join("started"), 30).await;
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_some(),
        "dispatch(task, group) leaves the request"
    );
    let v = c
        .call(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(slots(&s, &g).await.len(), 3, "{v}");
    assert!(
        v["warnings"]
            .to_string()
            .contains("no new slots were added"),
        "{v}"
    );
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none(),
        "a slot running here clears the request"
    );
    go(&s, &job);
    c.call("wait_job", json!({ "job": job, "timeout_seconds": 60 }))
        .await;
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// A repeat after a kill past the add, on an open group whose last slot is
/// claimed elsewhere, finds no planned slot: it clears the request, says
/// the slots were already added, and that the group, being open, may take
/// another add (AB-4397).
#[tokio::test]
async fn a_repeat_with_no_planned_slot_clears_the_request() {
    let s = setup().await;
    let (cfg, g, _) = a_group_to_add_to(&s).await;
    let (mut c, _, _) = paused_after_add(&s, &cfg, &g).await;
    c.child.kill().await.unwrap();
    let mut c = McpProc::start(&s, &cfg).await;
    run_next_slot(&mut c, &s, &g).await;
    // Slot 2 is claimed by a job of no client of this state directory.
    let _: Value = other_tracker(&s)
        .call(
            "claim_task",
            json!({ "task": "WEB-1", "group": g, "slot": 2,
                    "agent": { "agent": "claude-code", "model": "opus",
                               "session_id": "6b3490dd-1-0-0123abcd" } }),
        )
        .await
        .unwrap();
    assert_eq!(group(&s, &g).await["state"], "open");
    let r = c
        .call_raw(
            "dispatch",
            json!({ "task": "WEB-1", "group": g, "workers": ["pi-local"] }),
        )
        .await;
    assert_eq!(r["isError"], true, "{r}");
    let m = r["content"][0]["text"].as_str().unwrap_or("").to_string();
    assert!(
        m.contains("has no planned slot")
            && m.contains("were already added")
            && m.contains("is a new add, which the server may refuse")
            && !m.contains("takes no more slots"),
        "{m}"
    );
    assert_eq!(slots(&s, &g).await.len(), 3);
    assert!(
        groups::read(&layout(&s), &g)
            .unwrap()
            .unwrap()
            .pending_add
            .is_none(),
        "no planned slot clears the request"
    );
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// `dispatch` refuses argument combinations that match no form.
#[tokio::test]
async fn dispatch_refuses_invalid_group_argument_combinations() {
    let s = setup().await;
    let cfg = client_toml(&s);
    let mut c = McpProc::start(&s, &cfg).await;
    let g = "g0123456789abcdef";
    let j = "0123456789abcdef";
    let bad = [
        (
            json!({ "worker": "pi-local", "replaces": j }),
            "replaces needs group and workers",
        ),
        (
            json!({ "workers": ["pi-local"], "replaces": j }),
            "replaces needs group",
        ),
        (
            json!({ "group": g, "replaces": j }),
            "replaces needs workers",
        ),
        (
            json!({ "group": g, "worker": "pi-local" }),
            "worker cannot be combined with workers or group",
        ),
        (
            json!({ "group": g, "workers": ["pi-local"], "samples": 2 }),
            "samples, base, handoff and repo_url are set when a group is made",
        ),
        (
            json!({ "group": g, "workers": ["pi-local"], "base": "abc" }),
            "samples, base, handoff and repo_url are set when a group is made",
        ),
        (
            json!({ "group": g, "workers": ["pi-local"], "handoff": "none" }),
            "samples, base, handoff and repo_url are set when a group is made",
        ),
        (
            json!({ "group": g, "workers": ["pi-local"], "repo_url": "u" }),
            "samples, base, handoff and repo_url are set when a group is made",
        ),
        (
            json!({ "worker": "pi-local", "workers": ["pi-local"] }),
            "worker cannot be combined with workers or group",
        ),
    ];
    for (mut args, want) in bad {
        args["task"] = json!("WEB-1");
        let r = c.call_raw("dispatch", args.clone()).await;
        assert_eq!(r["isError"], true, "{args}: {r}");
        let msg = r["content"][0]["text"].as_str().unwrap_or("");
        assert!(
            msg.contains(want),
            "{args}: expected error containing {want:?}, got {msg:?} (full: {r})"
        );
    }
    assert_eq!(local_job_count(&s), 0);
    assert!(group_files(&s).is_empty());
    c.stdin = None;
    let _ = c.child.wait().await;
}

/// AB-3995: slot 0's job failed and its release never reached the server,
/// so its lease stays though its failed attempt is recorded. The pass does
/// not wait the lease out: slot 1's dispatch breaks it and starts at once.
#[tokio::test]
async fn the_pass_starts_the_next_slot_over_a_failed_slots_dead_lease() {
    let s = setup().await;
    let d = two(worker(&script(
        &s,
        "bad.sh",
        "echo 'compiler exploded'\nexit 3",
    )))
    .build(&s);
    let v = start(&d, &s).await;
    let g = v.group.clone();
    let one = v.jobs[0].id.clone();
    let j = wait_done(&d, &one, 60).await;
    assert_eq!(j.end.as_deref(), Some("failed"), "{j:?}");
    assert_eq!(attempts(&s, "WEB-1").await.len(), 1);
    // The skipped release: put slot 0's lease back as its claim made it.
    sqlx::query(
        "UPDATE tasks SET state = 'in_progress', lease_session_id = ?1, \
         lease_expires_at = 9000000000000, lease_actor_id = (SELECT actor_id FROM events \
         WHERE kind = 'task_claimed' AND json_extract(data, '$.agent.session_id') = ?1)",
    )
    .bind(&one)
    .execute(s.svc.pool())
    .await
    .unwrap();
    assert!(!task(&s, "WEB-1").await["task"]["lease_holder"].is_null());
    let (n, two) = dispatched(pass(&d, &s).await);
    assert_eq!(n, 1);
    let t = task(&s, "WEB-1").await;
    let broke: Vec<&Value> = t["history"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "lease_broken")
        .collect();
    assert_eq!(broke.len(), 1, "{t}");
    assert_eq!(broke[0]["data"]["job"], one);
    wait_done(&d, &two, 60).await;
    assert_eq!(
        slots(&s, &g).await,
        vec![slot("ended", 0), slot("ended", 0)]
    );
}

/// A bare repository at `<tmp>/<name>` holding the checkout's `main`.
fn other_repo(s: &Setup, name: &str) -> String {
    let dir = s.tmp.path().join(name);
    git(
        s.tmp.path(),
        &["init", "--quiet", "--bare", dir.to_str().unwrap()],
    );
    git(
        &s.repo,
        &["push", "--quiet", dir.to_str().unwrap(), "HEAD:main"],
    );
    dir.display().to_string()
}

/// Record a handoff on WEB-1 naming `repo` at `commit` with no branch, the
/// latest handoff's body copied over: the steps of AB-188's messages, made
/// by the lead. Returns the handoff's id.
async fn record_handoff(s: &Setup, repo: &str, commit: &str) -> String {
    let lead = other_tracker(s);
    let claimed: Value = lead
        .call("claim_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    let body = claimed["latest_handoff"]["body"]
        .as_str()
        .unwrap_or("## Goal\nx\n")
        .to_string();
    let h: Value = lead
        .call(
            "write_handoff",
            json!({ "task": "WEB-1", "body": body,
                "code": { "repo": repo, "commit": commit } }),
        )
        .await
        .unwrap();
    let _: Value = lead
        .call("release_task", json!({ "task": "WEB-1" }))
        .await
        .unwrap();
    h["id"]
        .as_str()
        .or(h["handoff"]["id"].as_str())
        .unwrap_or_else(|| panic!("no handoff id in {h}"))
        .to_string()
}

async fn set_project_repo(s: &Setup, url: &str) {
    s.svc
        .update_project(&s.admin, "WEB", None, None, None, Some(url), None, None)
        .await
        .unwrap();
}

/// The group's warnings among `warnings`: those naming a repository that is
/// none of the project's.
fn foreign(warnings: &[String]) -> Vec<&String> {
    warnings
        .iter()
        .filter(|w| w.contains("not the task's project's"))
        .collect()
}

/// The phrases of the fix that cross a join of its literal; no message has
/// a run of blanks.
fn assert_reads_whole(msg: &str, phrases: &[&str]) {
    assert!(!msg.contains("  "), "a run of blanks in {msg}");
    let fix = "record a corrected one: claim_task WEB-1, then write_handoff with code.repo set \
               to the URL of the task's repository, code.commit to a commit pushed there, no \
               code.branch, and the latest handoff's body copied over (the new handoff \
               replaces it in the next worker's prompt; leave out a line `autobahn-role: none` \
               that you do not mean, as it lets the factory role of a task parked by a role \
               job go), then release_task, which with no state puts the task in ready, also \
               from review or blocked";
    for p in phrases.iter().chain([&fix]) {
        assert!(msg.contains(p), "{p:?} not in {msg}");
    }
}

/// A group whose repository comes from a handoff the checkout has no remote
/// for is refused with the full error and leaves nothing. With a remote for
/// it, the group is made: its creation's result carries the warning, each
/// job's record carries the per-job one exactly once, the claim the fix
/// starts with is refused while the group is open, between its jobs, and
/// once the group is abandoned with cancel_job the steps correct the
/// handoff and a new group starts from it, with no warning (AB-188).
#[tokio::test]
async fn a_group_from_a_handoff_of_another_repository() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let project = s.remote.display().to_string();
    set_project_repo(&s, &project).await;
    let head = git(&s.repo, &["rev-parse", "HEAD"]);
    let other = other_repo(&s, "other.git");
    let handoff = record_handoff(&s, &other, &head).await;
    let a = GroupArgs {
        workers: vec!["pi-local".into(), "second".into()],
        ..Default::default()
    };

    let e = d
        .dispatch_group(&lead, "WEB-1", &s.repo, a.clone())
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    for want in [handoff.as_str(), other.as_str(), project.as_str()] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert_reads_whole(
        &msg,
        &[
            "dispatch with repo_path set to a checkout of it. If the handoff names the wrong \
             repository, record a corrected one",
            "also from review or blocked, and dispatch again",
        ],
    );
    assert_eq!(group_files(&s), Vec::<String>::new());
    assert_eq!(local_job_count(&s), 0);

    git(&s.repo, &["remote", "add", "other", &other]);
    let v = d
        .dispatch_group(&lead, "WEB-1", &s.repo, a.clone())
        .await
        .unwrap();
    assert_eq!(v.base.repo, other);
    let made = foreign(&v.warnings);
    assert_eq!(made.len(), 1, "{:?}", v.warnings);
    assert!(made[0].contains(&handoff) && made[0].contains(&project));
    assert_reads_whole(
        made[0],
        &[&format!(
            "dispatch starts from the handoff's commit and pushes to {other}. If the handoff \
             names the wrong repository, abandon the group with cancel_job {}, then record a \
             corrected one",
            v.group
        )],
    );
    let first = v.jobs[0].id.clone();
    wait_done(&d, &first, 60).await;
    // Between its jobs the group is open, and the fix's claim is refused.
    let claim: Result<Value, _> = lead.call("claim_task", json!({ "task": "WEB-1" })).await;
    assert!(claim.is_err(), "{claim:?}");
    let (_, second) = dispatched(pass(&d, &s).await);
    wait_done(&d, &second, 60).await;
    for id in [&first, &second] {
        let j = d.job(id).await.unwrap();
        let w = foreign(&j.warnings);
        assert_eq!(w.len(), 1, "job {id}: {:?}", j.warnings);
        assert!(w[0].contains(&other) && w[0].contains(&project), "{}", w[0]);
        assert_reads_whole(
            w[0],
            &[&format!(
                "group {} pushes to {other}, the repository chosen when it was made, from the \
                 task's handoff {handoff}, which is not the task's project's ({project}). If \
                 that is wrong, abandon the group with cancel_job {}; if the task's latest \
                 handoff names the wrong repository, record a corrected one",
                v.group, v.group
            )],
        );
        assert!(w[0].ends_with("; then make a new group"), "{}", w[0]);
    }

    // Abandoned with cancel_job, the steps correct the handoff.
    d.cancel_group(&lead, &v.group).await.unwrap();
    assert_eq!(group(&s, &v.group).await["state"], "abandoned");
    record_handoff(&s, &project, &head).await;
    let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
    assert_eq!(v.base.repo, project);
    assert_eq!(v.base.commit, head);
    assert_eq!(foreign(&v.warnings), Vec::<&String>::new());
    let j = wait_done(&d, &v.jobs[0].id, 60).await;
    assert_eq!(foreign(&j.warnings), Vec::<&String>::new());
}

/// An attempt group gets the handoff commit check when it is made
/// (AB-4705): a commit whose history shares nothing with the handoff's
/// repository is refused with no group made, and a commit on no branch of
/// it whose history meets them makes the group with a warning whose fix
/// starts with abandoning it.
#[tokio::test]
async fn a_group_from_an_unpushed_handoff_commit() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let project = s.remote.display().to_string();
    set_project_repo(&s, &project).await;
    let commit = |name: &str| {
        std::fs::write(s.repo.join(name), "x\n").unwrap();
        git(&s.repo, &["add", name]);
        git(&s.repo, &["commit", "--quiet", "-m", name]);
        git(&s.repo, &["rev-parse", "HEAD"])
    };
    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit("other.txt");
    git(&s.repo, &["checkout", "--quiet", "-B", "side", "main"]);
    let local = commit("local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    let a = GroupArgs {
        workers: vec!["pi-local".into(), "second".into()],
        ..Default::default()
    };

    let handoff = record_handoff(&s, &project, &foreign).await;
    let e = d
        .dispatch_group(&lead, "WEB-1", &s.repo, a.clone())
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    for want in [
        handoff.as_str(),
        foreign.as_str(),
        project.as_str(),
        "shares no history",
    ] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert_eq!(group_files(&s), Vec::<String>::new());
    assert_eq!(local_job_count(&s), 0);

    let handoff = record_handoff(&s, &project, &local).await;
    let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
    assert_eq!(v.base.commit, local);
    let made: Vec<&String> = v.warnings.iter().filter(|w| w.contains(&local)).collect();
    assert_eq!(made.len(), 1, "{:?}", v.warnings);
    assert!(made[0].contains(&handoff) && made[0].contains(&project));
    assert_reads_whole(
        made[0],
        &[&format!(
            "If so, abandon the group with cancel_job {}, then record a corrected one",
            v.group
        )],
    );
    assert!(made[0].ends_with(", and make a new group"), "{}", made[0]);
    wait_done(&d, &v.jobs[0].id, 60).await;
    // The group file keeps the warning: a client that reads it again shows
    // it with the group, and on each of its jobs.
    let again = two(quick(&s)).build(&s);
    let view = again.group_view(&lead, &v.group, vec![]).await.unwrap();
    assert!(view.warnings.contains(made[0]), "{:?}", view.warnings);
    let job = again.job(&v.jobs[0].id).await.unwrap();
    assert!(job.warnings.contains(made[0]), "{:?}", job.warnings);
    d.cancel_group(&lead, &v.group).await.unwrap();
}

/// A group made with `base` another commit and `handoff: "none"` does not
/// start from the handoff's commit, so it gets no handoff commit check:
/// a latest handoff whose commit shares no history with the repository,
/// or is only in this checkout, makes the group with no warning
/// (AB-4705).
#[tokio::test]
async fn a_group_with_its_own_base_is_not_checked_against_the_handoff() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let project = s.remote.display().to_string();
    set_project_repo(&s, &project).await;
    let main = git(&s.repo, &["rev-parse", "main"]);
    let commit = |name: &str| {
        std::fs::write(s.repo.join(name), "x\n").unwrap();
        git(&s.repo, &["add", name]);
        git(&s.repo, &["commit", "--quiet", "-m", name]);
        git(&s.repo, &["rev-parse", "HEAD"])
    };
    git(&s.repo, &["checkout", "--quiet", "--orphan", "elsewhere"]);
    let foreign = commit("other.txt");
    git(&s.repo, &["checkout", "--quiet", "-B", "side", "main"]);
    let local = commit("local.txt");
    git(&s.repo, &["checkout", "--quiet", "main"]);
    for c in [&foreign, &local] {
        let handoff = record_handoff(&s, &project, c).await;
        let a = GroupArgs {
            workers: vec!["pi-local".into(), "second".into()],
            base: Some(main.clone()),
            handoff: HandoffChoice::None,
            ..Default::default()
        };
        let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
        assert_eq!(v.base.commit, main);
        let named: Vec<&String> = v
            .warnings
            .iter()
            .filter(|w| w.contains(c.as_str()) || w.contains(&handoff))
            .collect();
        assert_eq!(named, Vec::<&String>::new());
        let f = groups::read(&layout(&s), &v.group).unwrap().unwrap();
        assert_eq!(f.unpushed, None);
        wait_done(&d, &v.jobs[0].id, 60).await;
        d.cancel_group(&lead, &v.group).await.unwrap();
    }
}

/// A latest handoff whose commit is not in this checkout at all (AB-4705):
/// a group that would start from it is refused with the handoff, the
/// commit and the repository, not git's message; one with `base` another
/// commit is told to pass `handoff: "none"`, and with that it is made with
/// no warning.
#[tokio::test]
async fn a_group_whose_handoff_commit_is_missing() {
    let s = setup().await;
    let d = two(quick(&s)).build(&s);
    let lead = other_tracker(&s);
    let project = s.remote.display().to_string();
    set_project_repo(&s, &project).await;
    let main = git(&s.repo, &["rev-parse", "main"]);
    let gone = "0123456789abcdef0123456789abcdef01234567";
    let handoff = record_handoff(&s, &project, gone).await;
    let from_handoff = GroupArgs {
        workers: vec!["pi-local".into(), "second".into()],
        ..Default::default()
    };
    let from_base = GroupArgs {
        base: Some(main.clone()),
        ..from_handoff.clone()
    };

    let e = d
        .dispatch_group(&lead, "WEB-1", &s.repo, from_handoff)
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    for want in [
        handoff.as_str(),
        gone,
        project.as_str(),
        "push it to a branch of",
    ] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert!(!msg.contains("rev-parse"), "{msg}");

    let e = d
        .dispatch_group(&lead, "WEB-1", &s.repo, from_base.clone())
        .await
        .unwrap_err();
    let msg = format!("{e:#}");
    for want in [main.as_str(), gone, "pass handoff: \"none\""] {
        assert!(msg.contains(want), "{want:?} not in {msg}");
    }
    assert_eq!(group_files(&s), Vec::<String>::new());
    assert_eq!(local_job_count(&s), 0);

    let a = GroupArgs {
        handoff: HandoffChoice::None,
        ..from_base
    };
    let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
    assert_eq!(v.base.commit, main);
    let named: Vec<&String> = v
        .warnings
        .iter()
        .filter(|w| w.contains(gone) || w.contains(&handoff))
        .collect();
    assert_eq!(named, Vec::<&String>::new());
    wait_done(&d, &v.jobs[0].id, 60).await;
    d.cancel_group(&lead, &v.group).await.unwrap();
}

/// A group job looks up the project's repositories only for the warning, so
/// a failed lookup leaves the check out with a note and the job starts; a
/// group made with `repo_url` makes no lookup (AB-188).
#[tokio::test]
async fn a_failed_project_lookup_does_not_strand_a_group_job() {
    let s = setup().await;
    let mut d = two(quick(&s));
    d.dhooks.project_lookup_fails = true;
    let d = d.build(&s);
    let lead = other_tracker(&s);
    let project = s.remote.display().to_string();
    set_project_repo(&s, &project).await;
    let a = GroupArgs {
        workers: vec!["pi-local".into(), "second".into()],
        ..Default::default()
    };
    let v = d.dispatch_group(&lead, "WEB-1", &s.repo, a).await.unwrap();
    assert_eq!(v.jobs.len(), 1, "{v:?}");
    let j = wait_done(&d, &v.jobs[0].id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    let note = format!(
        "could not look up the repositories of project WEB (list_projects failed (test \
         hook)), so whether group {} pushes to one of them was not checked",
        v.group
    );
    assert!(j.warnings.contains(&note), "{:?}", j.warnings);
    d.cancel_group(&lead, &v.group).await.unwrap();

    let v = start(&d, &s).await;
    let j = wait_done(&d, &v.jobs[0].id, 60).await;
    assert_eq!(j.end.as_deref(), Some("succeeded"), "{j:?}");
    assert!(
        !j.warnings.iter().any(|w| w.contains("could not look up")),
        "{:?}",
        j.warnings
    );
}
