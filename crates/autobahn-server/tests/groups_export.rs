//! The attempt-group part of `training-export`: `groups.jsonl`, and the
//! preference pairs made from a group's selection
//! (docs/design.md, "Attempt groups", section 7).

use std::collections::BTreeMap;

use autobahn_server::dataset::{self, Options};
use autobahn_server::model::{
    Actor, AgentInfo, AttemptOutcome, ClaimCheck, CodeRef, NewAttempt, NewHandoff, NewReview,
    SiblingRef, TaskState, TextSource, Verdict,
};
use autobahn_server::service::{GroupClaim, NewGroup, NewSelection, NewTask, Service};
use serde_json::Value;

const BASE: &str = "93d4dfc0123456789abcdef0123456789abcdef0";
const REPO: &str = "https://example.com/acme/web.git";

struct World {
    svc: Service,
    alice: Actor,
    lead: Actor,
    pi: Actor,
}

async fn world() -> World {
    let svc = Service::open("sqlite::memory:").await.unwrap();
    let alice = svc.create_user("alice", "Alice", false).await.unwrap();
    let (lead, _) = svc
        .create_token("alice", Some("claude-code"), "laptop")
        .await
        .unwrap();
    let (pi, _) = svc
        .create_token("alice", Some("pi-local"), "worker")
        .await
        .unwrap();
    svc.create_customer(None, "acme", "Acme").await.unwrap();
    svc.add_member("acme", "alice").await.unwrap();
    svc.create_project(&alice, "acme", "web", "Website", "", None)
        .await
        .unwrap();
    svc.set_training_opt_in("acme", true).await.unwrap();
    World {
        svc,
        alice,
        lead,
        pi,
    }
}

async fn task(w: &World) -> String {
    w.svc
        .create_task(
            &w.alice,
            NewTask {
                project: "WEB".into(),
                title: "Fix the footer".into(),
                state: Some(TaskState::Ready),
                ..Default::default()
            },
        )
        .await
        .unwrap()
        .reference
}

fn job(n: u32) -> String {
    format!("19a2b3c4-100-{n}-0a1b2c3d")
}

fn gid(n: u32) -> String {
    format!("g19a2b3c4-100-{n}-0a1b2c3d")
}

fn agent(job: &str) -> AgentInfo {
    AgentInfo {
        agent: "pi".into(),
        model: Some("qwen".into()),
        session_id: Some(job.into()),
        machine: None,
    }
}

async fn create(w: &World, reference: &str, workers: usize) {
    w.svc
        .create_group(
            &w.lead,
            &NewGroup {
                task: reference.into(),
                group: gid(1),
                repo: REPO.into(),
                base_commit: BASE.into(),
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["pi".into(); workers],
            },
        )
        .await
        .unwrap();
}

/// A pi session as the client uploads it: the system prompt names the
/// worktree as `/workspace`.
fn session(answer: &str) -> String {
    [
        r#"{"type":"session","version":3,"id":"s"}"#.to_string(),
        r#"{"type":"message","id":"1","parentId":null,"message":{"role":"system","content":"You are pi. Working directory: /workspace"}}"#.to_string(),
        r#"{"type":"message","id":"2","parentId":"1","message":{"role":"user","content":[{"type":"text","text":"Do the task."}]}}"#.to_string(),
        format!(
            r#"{{"type":"message","id":"3","parentId":"2","message":{{"role":"assistant","content":[{{"type":"text","text":"{answer}"}}]}}}}"#
        ),
    ]
    .join("\n")
}

fn review(verdict: Verdict) -> NewReview {
    NewReview {
        verdict,
        findings: match verdict {
            Verdict::Reject => vec!["wrong".into()],
            Verdict::Accept => vec![],
        },
        claims: vec![ClaimCheck {
            claim: "did it".into(),
            supported: true,
            evidence: None,
        }],
        corrected_handoff: None,
        corrected_by: None,
        agent: Some(AgentInfo {
            agent: "claude-code".into(),
            model: Some("opus".into()),
            ..Default::default()
        }),
        prompt_template: None,
        prompt_template_version: None,
        usage: None,
        usage_window: None,
        usage_omitted: None,
    }
}

fn attempt(reference: &str, n: u32, outcome: AttemptOutcome) -> NewAttempt {
    NewAttempt {
        task: reference.into(),
        agent: agent(&job(n)),
        worker: Some("pi-local".into()),
        outcome,
        error: None,
        base_commit: BASE.into(),
        code: Some(CodeRef {
            repo: REPO.into(),
            branch: Some(format!("task/web-1-{n}")),
            commit: format!("abcdef{n}"),
        }),
        handoff_id: None,
        duration_ms: Some(1000),
        prompt: "the prompt".into(),
        prompt_sources: vec![],
        prompt_template: None,
        prompt_template_version: None,
        trajectory: Some(session(&format!("answer {n}"))),
        trajectory_format: Some(dataset::PI_SESSION.into()),
        diff: Some(format!("+change {n}")),
        usage: None,
        job_id: Some(job(n)),
        served_models: None,
        agent_session_id: None,
        sibling_refs: None,
        default_branch_commit: Some(BASE.into()),
        delivered_memories: vec![],
        memory_arm: None,
        memory_fetch_status: None,
        idempotency_key: None,
    }
}

/// Claim slot `slot` as job `n`, release it, upload an attempt and review
/// it. Returns the attempt id.
async fn run(
    w: &World,
    t: &str,
    slot: i64,
    n: u32,
    outcome: AttemptOutcome,
    verdict: Option<Verdict>,
) -> String {
    run_with(w, t, slot, n, outcome, verdict, |_| {}).await
}

async fn run_with(
    w: &World,
    t: &str,
    slot: i64,
    n: u32,
    outcome: AttemptOutcome,
    verdict: Option<Verdict>,
    edit: impl FnOnce(&mut NewAttempt),
) -> String {
    w.svc
        .claim_task_in(
            &w.pi,
            t,
            None,
            Some(&agent(&job(n))),
            Some(&GroupClaim {
                group: gid(1),
                slot,
            }),
        )
        .await
        .unwrap();
    let h = NewHandoff {
        body: format!("## Done\nwork of job {n}"),
        code: None,
        agent: Some(agent(&job(n))),
    };
    w.svc
        .release_task_job(
            &w.pi,
            t,
            Some(TaskState::Review),
            None,
            Some(&h),
            false,
            Some(&job(n)),
            None,
        )
        .await
        .unwrap();
    let mut a = attempt(t, n, outcome);
    edit(&mut a);
    let id = w.svc.record_attempt(&w.pi, &a).await.unwrap().id;
    if let Some(v) = verdict {
        w.svc
            .review_attempt(&w.lead, t, &id, &review(v))
            .await
            .unwrap();
    }
    id
}

async fn select(w: &World, chosen: &str, ranking: Option<Vec<Vec<String>>>) {
    w.svc
        .select_attempt(
            &w.lead,
            &NewSelection {
                group: gid(1),
                chosen: Some(chosen.into()),
                ranking,
                reason: "smaller diff".into(),
                agent: "claude-code".into(),
                model: "opus".into(),
            },
        )
        .await
        .unwrap();
}

fn lines(dir: &std::path::Path, name: &str) -> Vec<Value> {
    std::fs::read_to_string(dir.join(name))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

async fn export(w: &World) -> (tempfile::TempDir, dataset::Counts) {
    export_with(w, vec![], true).await
}

async fn export_with(
    w: &World,
    exclude_models: Vec<String>,
    check_prompts: bool,
) -> (tempfile::TempDir, dataset::Counts) {
    let dir = tempfile::tempdir().unwrap();
    let opts = Options {
        exclude_models,
        check_prompts,
        map_labels: BTreeMap::new(),
    };
    let counts = dataset::export(&w.svc, dir.path(), &opts).await.unwrap();
    (dir, counts)
}

#[tokio::test]
async fn a_two_attempt_group_exports_one_pair_with_the_chosen_side_good() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    let a = run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let b = run(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    select(&w, &b, None).await;

    let (dir, counts) = export(&w).await;
    let pairs = lines(dir.path(), "dpo_attempts.jsonl");
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0]["chosen_attempt"], b.as_str());
    assert_eq!(pairs[0]["rejected_attempt"], a.as_str());
    assert_eq!(pairs[0]["group"], gid(1).as_str());
    assert_eq!(counts.dpo_attempts, 1);

    let groups = lines(dir.path(), "groups.jsonl");
    assert_eq!(groups.len(), 1);
    let g = &groups[0];
    assert_eq!(g["state"], "finished");
    assert_eq!(g["base"]["commit"], BASE);
    assert_eq!(g["selection"]["chosen"], b.as_str());
    assert_eq!(g["selection"]["reason"], "smaller diff");
    let at = g["attempts"].as_array().unwrap();
    assert_eq!(at.len(), 2);
    assert_eq!(at[0]["slot"], 0);
    assert_eq!(at[1]["slot"], 1);
    assert_eq!(at[1]["chosen"], true);
    assert_eq!(at[0]["tier"], 1);
    assert_eq!(at[1]["tier"], 0);
    assert_eq!(at[1]["default_branch_commit"], BASE);
    assert!(at[1]["started_at"].is_string());
    assert_eq!(at[1]["system"], "You are pi. Working directory: /workspace");
    assert_eq!(at[1]["diff"], "+change 1");
    assert!(at[1]["messages"].is_array());
}

#[tokio::test]
async fn a_chosen_attempt_that_is_not_good_forms_no_pair() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let b = run(&w, &t, 1, 1, AttemptOutcome::Succeeded, None).await;
    // Accepted, but a claim of the handoff is unsupported: the verdict holds
    // and the attempt is not good.
    let mut r = review(Verdict::Accept);
    r.claims = vec![ClaimCheck {
        claim: "x".into(),
        supported: false,
        evidence: None,
    }];
    w.svc.review_attempt(&w.lead, &t, &b, &r).await.unwrap();
    select(&w, &b, None).await;
    let (dir, counts) = export(&w).await;
    assert_eq!(counts.dpo_attempts, 0);
    assert!(lines(dir.path(), "dpo_attempts.jsonl").is_empty());
    assert_eq!(lines(dir.path(), "groups.jsonl").len(), 1);
}

#[tokio::test]
async fn a_replaced_attempt_is_not_paired() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    // Slot 0 succeeded but was rejected, then slot 2 re-runs it (a replaced
    // slot is one whose job did not succeed, so use a failed attempt).
    let failed = run(&w, &t, 0, 0, AttemptOutcome::Failed, Some(Verdict::Reject)).await;
    let a = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], Some(&job(0)))
        .await
        .unwrap();
    assert_eq!(a.slots.len(), 1);
    let good = run(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let rerun = run(
        &w,
        &t,
        a.slots[0],
        2,
        AttemptOutcome::Succeeded,
        Some(Verdict::Reject),
    )
    .await;
    select(&w, &good, None).await;

    let (dir, counts) = export(&w).await;
    let pairs = lines(dir.path(), "dpo_attempts.jsonl");
    assert_eq!(pairs.len(), 1, "{pairs:?}");
    assert_eq!(pairs[0]["chosen_attempt"], good.as_str());
    assert_eq!(pairs[0]["rejected_attempt"], rerun.as_str());
    assert!(
        pairs
            .iter()
            .all(|p| p["rejected_attempt"] != failed.as_str())
    );
    let g = &lines(dir.path(), "groups.jsonl")[0];
    let at = g["attempts"].as_array().unwrap();
    let f = at.iter().find(|x| x["attempt"] == failed.as_str()).unwrap();
    assert_eq!(f["replaced_by"], job(2).as_str());
    assert!(f["tier"].is_null());
    assert_eq!(counts.dpo_attempts, 1);
}

#[tokio::test]
async fn group_attempts_leave_the_plain_pass() {
    // Two attempts of one task with the same base and prompt: outside a group
    // they pair; in a group they pair only through the selection, so a
    // rejected attempt and an accepted one the selection did not rank above
    // it form no plain-pass pair.
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    let a = run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    run(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Reject),
    )
    .await;
    select(&w, &a, None).await;
    let (dir, counts) = export(&w).await;
    // One pair, written once, by the group pass.
    assert_eq!(counts.dpo_attempts, 1);
    assert_eq!(counts.dpo_group_pairs, 1);
    assert_eq!(lines(dir.path(), "dpo_attempts.jsonl").len(), 1);
}

#[tokio::test]
async fn an_abandoned_group_with_a_selection_is_written_and_one_without_is_not() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    let a = run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    // Abandon with slot 1 never started, then select among what ran.
    w.svc
        .abandon_group(&w.lead, &gid(1), "out of time")
        .await
        .unwrap();
    // Without a selection yet: skipped.
    let (dir, counts) = export(&w).await;
    assert!(lines(dir.path(), "groups.jsonl").is_empty());
    assert_eq!(counts.groups, 0);
    assert_eq!(counts.skipped.get("groups: no selection"), Some(&1));

    select(&w, &a, None).await;
    let (dir, counts) = export(&w).await;
    let groups = lines(dir.path(), "groups.jsonl");
    assert_eq!(groups.len(), 1);
    assert_eq!(groups[0]["state"], "abandoned");
    assert_eq!(counts.groups, 1);
    assert!(!counts.skipped.contains_key("groups: no selection"));
    // One attempt only: no pair.
    assert_eq!(counts.dpo_attempts, 0);
}

#[tokio::test]
async fn the_manifest_counts_match_the_files() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let b = run(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    select(&w, &b, None).await;
    // A second task whose group has no selection.
    let t2 = task(&w).await;
    w.svc
        .create_group(
            &w.lead,
            &NewGroup {
                task: t2,
                group: gid(2),
                repo: REPO.into(),
                base_commit: BASE.into(),
                handoff_id: None,
                prompt_sha256: "a".repeat(64),
                task_text_sha256: "b".repeat(64),
                workers: vec!["pi".into()],
            },
        )
        .await
        .unwrap();

    let (dir, counts) = export(&w).await;
    let manifest: Value =
        serde_json::from_str(&std::fs::read_to_string(dir.path().join("manifest.json")).unwrap())
            .unwrap();
    let c = &manifest["counts"];
    assert_eq!(c["groups"], lines(dir.path(), "groups.jsonl").len());
    assert_eq!(c["groups"], 1);
    assert_eq!(
        c["dpo_attempts"],
        lines(dir.path(), "dpo_attempts.jsonl").len()
    );
    assert_eq!(c["dpo_attempts"], 1);
    assert_eq!(
        c["dpo_group_pairs"],
        lines(dir.path(), "dpo_attempts.jsonl")
            .iter()
            .filter(|p| p["group"].is_string())
            .count()
    );
    assert_eq!(c["dpo_group_pairs"], 1);
    assert_eq!(c["skipped"]["groups: no selection"], 1);
    assert_eq!(counts.groups, 1);
}

/// A group of two accepted attempts, `b` chosen. `edit` changes each
/// attempt before it is recorded.
async fn two_accepted(w: &World, edit: impl Fn(&mut NewAttempt)) -> (String, String) {
    let t = task(w).await;
    create(w, &t, 2).await;
    let a = run_with(
        w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
        &edit,
    )
    .await;
    let b = run_with(
        w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
        &edit,
    )
    .await;
    select(w, &b, None).await;
    (a, b)
}

fn excluded_source(a: &mut NewAttempt) {
    a.prompt_sources = vec![TextSource {
        author: "bob/claude-code".into(),
        model: Some("opus".into()),
    }];
}

#[tokio::test]
async fn an_excluded_prompt_source_withholds_the_groups_prompt() {
    let w = world().await;
    two_accepted(&w, excluded_source).await;

    let (dir, counts) = export_with(&w, vec!["opus".into()], true).await;
    let g = &lines(dir.path(), "groups.jsonl")[0];
    assert!(g["prompt"].is_null(), "{g}");
    for a in g["attempts"].as_array().unwrap() {
        assert_eq!(a["excluded"], true);
        assert!(a["messages"].is_null());
        assert!(a["diff"].is_null());
    }
    assert_eq!(counts.dpo_attempts, 0);

    // With the prompt check off the prompt stays.
    let (dir, _) = export_with(&w, vec!["opus".into()], false).await;
    let g = &lines(dir.path(), "groups.jsonl")[0];
    assert_eq!(g["prompt"], "the prompt");
    assert!(g["attempts"][0]["messages"].is_array());
}

#[tokio::test]
async fn an_excluded_worker_model_drops_the_attempts_but_not_the_prompt() {
    let w = world().await;
    two_accepted(&w, |_| {}).await;
    for check_prompts in [true, false] {
        let (dir, counts) = export_with(&w, vec!["qwen".into()], check_prompts).await;
        let g = &lines(dir.path(), "groups.jsonl")[0];
        assert_eq!(g["prompt"], "the prompt");
        for a in g["attempts"].as_array().unwrap() {
            assert_eq!(a["excluded"], true);
            assert!(a["messages"].is_null());
            assert!(a["diff"].is_null());
        }
        assert_eq!(counts.dpo_attempts, 0);
    }
}

#[tokio::test]
async fn groups_of_an_opted_out_customer_or_project_are_not_written() {
    let w = world().await;
    two_accepted(&w, |_| {}).await;
    w.svc.set_training_opt_in("acme", false).await.unwrap();
    let (dir, counts) = export(&w).await;
    assert!(lines(dir.path(), "groups.jsonl").is_empty());
    assert!(lines(dir.path(), "dpo_attempts.jsonl").is_empty());
    assert_eq!(counts.groups, 0);
    // The group is not looked at, so it is not counted as skipped either.
    assert!(counts.skipped.is_empty(), "{:?}", counts.skipped);

    // Back in through the customer, out through the project.
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    w.svc
        .set_project_training("WEB", Some(false))
        .await
        .unwrap();
    let (dir, counts) = export(&w).await;
    assert!(lines(dir.path(), "groups.jsonl").is_empty());
    assert_eq!(counts.groups, 0);
    assert!(counts.skipped.is_empty(), "{:?}", counts.skipped);

    w.svc.set_project_training("WEB", None).await.unwrap();
    let (dir, _) = export(&w).await;
    assert_eq!(lines(dir.path(), "groups.jsonl").len(), 1);
}

#[tokio::test]
async fn a_group_run_while_opted_out_is_not_exported_after_opting_in() {
    let w = world().await;
    w.svc.set_training_opt_in("acme", false).await.unwrap();
    two_accepted(&w, |_| {}).await;
    w.svc.set_training_opt_in("acme", true).await.unwrap();
    let (dir, counts) = export(&w).await;
    // No prompt was stored, so no attempt is exportable and the record
    // would be empty; the selection reason is not written either.
    assert!(lines(dir.path(), "groups.jsonl").is_empty());
    assert_eq!(counts.groups, 0);
    assert_eq!(counts.skipped.get("groups: no stored attempts"), Some(&1));
}

#[tokio::test]
async fn sibling_refs_are_exported() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    run(
        &w,
        &t,
        0,
        0,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let b = run_with(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
        |a| {
            a.sibling_refs = Some(vec![SiblingRef {
                job: job(0),
                sources: vec!["input".into()],
            }]);
        },
    )
    .await;
    select(&w, &b, None).await;
    let (dir, _) = export(&w).await;
    let g = &lines(dir.path(), "groups.jsonl")[0];
    let at = g["attempts"].as_array().unwrap();
    assert!(at[0]["sibling_refs"].is_null());
    assert_eq!(
        at[1]["sibling_refs"],
        serde_json::json!([{ "job": job(0), "sources": ["input"] }])
    );
}

#[tokio::test]
async fn a_replaced_slots_late_rejected_attempt_is_not_paired() {
    let w = world().await;
    let t = task(&w).await;
    create(&w, &t, 2).await;
    // Slot 0's job is claimed and released with no attempt, then re-run in
    // a new slot; its attempt arrives afterwards, succeeded and rejected.
    w.svc
        .claim_task_in(
            &w.pi,
            &t,
            None,
            Some(&agent(&job(0))),
            Some(&GroupClaim {
                group: gid(1),
                slot: 0,
            }),
        )
        .await
        .unwrap();
    w.svc
        .release_task_job(
            &w.pi,
            &t,
            Some(TaskState::Review),
            None,
            Some(&NewHandoff {
                body: "## Done\nwork of job 0".into(),
                code: None,
                agent: Some(agent(&job(0))),
            }),
            false,
            Some(&job(0)),
            None,
        )
        .await
        .unwrap();
    let added = w
        .svc
        .add_group_jobs(&w.lead, &gid(1), "r1", &["pi".into()], Some(&job(0)))
        .await
        .unwrap();
    let late = w
        .svc
        .record_attempt(&w.pi, &attempt(&t, 0, AttemptOutcome::Succeeded))
        .await
        .unwrap()
        .id;
    w.svc
        .review_attempt(&w.lead, &t, &late, &review(Verdict::Reject))
        .await
        .unwrap();
    let good = run(
        &w,
        &t,
        1,
        1,
        AttemptOutcome::Succeeded,
        Some(Verdict::Accept),
    )
    .await;
    let _ = added;
    w.svc
        .abandon_group(&w.lead, &gid(1), "the replacement never ran")
        .await
        .unwrap();
    select(&w, &good, None).await;

    let (dir, counts) = export(&w).await;
    let g = &lines(dir.path(), "groups.jsonl")[0];
    let at = g["attempts"].as_array().unwrap();
    assert!(at.iter().any(|x| x["attempt"] == late.as_str()));
    assert!(lines(dir.path(), "dpo_attempts.jsonl").is_empty());
    assert_eq!(counts.dpo_attempts, 0);
}
