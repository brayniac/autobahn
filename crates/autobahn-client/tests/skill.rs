//! Keeps the autobahn-skills plugin in step with the servers: every tool a
//! skill's tool table names must exist on the server it is listed under.

use std::collections::BTreeSet;

const SKILL: &str = include_str!("../../../plugins/autobahn-skills/skills/autobahn/SKILL.md");
const DELEGATE: &str = include_str!("../../../plugins/autobahn-skills/skills/delegate/SKILL.md");
const LEAD_SUSPEND: &str =
    include_str!("../../../plugins/autobahn-skills/skills/lead-suspend/SKILL.md");
const LEAD_RESUME: &str =
    include_str!("../../../plugins/autobahn-skills/skills/lead-resume/SKILL.md");
const MAINTAIN: &str = include_str!("../../../plugins/autobahn-skills/skills/maintain/SKILL.md");
const RESEARCH: &str = include_str!("../../../plugins/autobahn-skills/skills/research/SKILL.md");

/// Each skill's directory name, its SKILL.md, and the fewest rows its tool
/// table may have (a table shorter than that was probably not parsed).
const SKILLS: [(&str, &str, usize); 6] = [
    ("autobahn", SKILL, 10),
    ("delegate", DELEGATE, 10),
    ("lead-suspend", LEAD_SUSPEND, 10),
    ("lead-resume", LEAD_RESUME, 10),
    ("maintain", MAINTAIN, 6),
    ("research", RESEARCH, 10),
];

/// Rows of the form "| `tool` | server | ..." from a skill's tool tables:
/// every row whose first cell is a backticked name, in a table headed
/// "| Tool | Server | Use |".
fn table_rows(skill: &str) -> Vec<(String, String)> {
    let mut rows = Vec::new();
    let mut in_table = false;
    for l in skill.lines() {
        if !l.starts_with('|') {
            in_table = false;
            continue;
        }
        if l == "| Tool | Server | Use |" {
            in_table = true;
            continue;
        }
        if !in_table {
            continue;
        }
        let cells: Vec<&str> = l.split('|').map(str::trim).collect();
        // ["", "`tool`", "server", "use", ""]
        if cells.len() < 4 {
            continue;
        }
        if let Some(tool) = cells[1].strip_prefix('`').and_then(|c| c.strip_suffix('`')) {
            rows.push((tool.to_string(), cells[2].to_string()));
        }
    }
    rows
}

#[test]
fn every_tool_in_the_skills_exists() {
    let server: BTreeSet<String> = autobahn_server::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let client: BTreeSet<String> = autobahn_client::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    for (name, skill, min_rows) in SKILLS {
        let rows = table_rows(skill);
        assert!(
            rows.len() >= min_rows,
            "{name}: tool table not found or too short: {rows:?}"
        );
        let missing: Vec<String> = rows
            .iter()
            .filter(|(tool, srv)| match srv.as_str() {
                "autobahn" => !server.contains(tool),
                "autobahn-client" => !client.contains(tool),
                _ => true,
            })
            .map(|(tool, srv)| format!("{tool} on {srv}"))
            .collect();
        assert!(
            missing.is_empty(),
            "{name} names tools that do not exist: {missing:?}"
        );
    }
}

#[test]
fn every_client_tool_is_in_the_skill() {
    // The client is small and every tool is part of the procedure, so a new
    // client tool without a line in the skill is probably an omission.
    let listed: BTreeSet<String> = table_rows(SKILL)
        .into_iter()
        .filter(|(_, s)| s == "autobahn-client")
        .map(|(t, _)| t)
        .collect();
    let client: BTreeSet<String> = autobahn_client::mcp::Mcp::tool_names()
        .into_iter()
        .collect();
    let unlisted: Vec<&String> = client.difference(&listed).collect();
    assert!(
        unlisted.is_empty(),
        "client tools missing from the skill: {unlisted:?}"
    );
}

#[test]
fn frontmatter_names_each_skill() {
    for (name, skill, _) in SKILLS {
        let fm = skill
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .map(|(f, _)| f);
        let fm = fm.unwrap_or_else(|| panic!("{name}: SKILL.md starts with a frontmatter block"));
        assert!(fm.lines().any(|l| l == format!("name: {name}")), "{fm}");
        assert!(fm.lines().any(|l| l.starts_with("description: ")), "{fm}");
    }
}

const CLAUDE_PLUGIN_MANIFEST: &str =
    include_str!("../../../plugins/autobahn-skills/.claude-plugin/plugin.json");
const ANTIGRAVITY_PLUGIN_MANIFEST: &str =
    include_str!("../../../plugins/autobahn-skills/.antigravity-plugin/plugin.json");
const ANTIGRAVITY_HOOKS: &str = include_str!("../../../plugins/autobahn-skills/hooks.json");

#[test]
fn antigravity_plugin_manifest_matches_claude_version_and_hooks_parse() {
    let claude: serde_json::Value =
        serde_json::from_str(CLAUDE_PLUGIN_MANIFEST).expect("claude plugin.json");
    let agy: serde_json::Value =
        serde_json::from_str(ANTIGRAVITY_PLUGIN_MANIFEST).expect("antigravity plugin.json");
    assert_eq!(
        agy["version"], claude["version"],
        "keep .antigravity-plugin/plugin.json version in step with .claude-plugin/plugin.json"
    );
    let hooks: serde_json::Value =
        serde_json::from_str(ANTIGRAVITY_HOOKS).expect("antigravity hooks.json");
    let notices = &hooks["autobahn-notices"];
    for event in ["SessionStart", "PreInvocation", "Stop"] {
        let cmd = notices[event][0]["command"]
            .as_str()
            .unwrap_or_else(|| panic!("missing {event} command in hooks.json"));
        assert!(
            cmd.contains("autobahn-client notices --hook antigravity"),
            "{event}: {cmd}"
        );
    }
}

#[path = "../../../test-support/hygiene.rs"]
mod hygiene;

/// The maintainer's triage worker is told what it must not do (AB-147).
#[test]
fn the_maintain_skill_states_the_forbidden_actions() {
    let section = MAINTAIN
        .split("## Forbidden actions")
        .nth(1)
        .and_then(|s| s.split("\n## ").next())
        .expect("maintain skill has a Forbidden actions section");
    for must in [
        "Change code",
        "push",
        "merge",
        "Delete a branch",
        "Write anything to GitHub",
        "POST, PATCH, PUT or DELETE",
        "label",
        "close",
    ] {
        assert!(section.contains(must), "Forbidden actions lacks {must:?}");
    }
    // The sweep task's body carries the same section.
    assert!(autobahn_client::maintain::SKILL.contains("## Forbidden actions"));
}

/// The lead skills say not to use `pkill -f` or `killall`, which killed
/// other jobs' workers whose arguments held their prompts (AB-2359).
#[test]
fn the_lead_skills_forbid_pkill_and_killall() {
    for (name, skill) in [
        ("delegate", DELEGATE),
        ("lead-resume", LEAD_RESUME),
        ("lead-suspend", LEAD_SUSPEND),
    ] {
        let text = collapse_ws(skill);
        assert!(
            text.contains("Do not use `pkill -f` or `killall`"),
            "{name} does not forbid pkill -f and killall"
        );
        assert!(text.contains("process id"), "{name}: stop by process id");
    }
}

const LEAD_UNATTENDED: &str =
    include_str!("../../../plugins/autobahn-skills/skills/lead-resume/references/unattended.md");

/// The lead skills claim, renew and release the lead lease, and an
/// unattended lead follows the rules of `design/lead-sessions-in-tmux`,
/// sections 5, 6 and 8 (AB-2512).
#[test]
fn the_lead_skills_state_the_lease_and_unattended_rules() {
    let resume = collapse_ws(LEAD_RESUME);
    for must in [
        "## 0. Claim the lead lease",
        "`claim_lead`",
        "`AUTOBAHN_LEAD_SESSION`",
        "`AUTOBAHN_LEAD_CLIENT`",
        "`autobahn-client leads`",
        "`force: true`",
        "A refused renewal means the lease is lost",
        "## Unattended",
        "`references/unattended.md`",
        "`AUTOBAHN_LEAD_UNATTENDED=1`",
    ] {
        assert!(resume.contains(must), "lead-resume lacks {must:?}");
    }

    let suspend = collapse_ws(LEAD_SUSPEND);
    for must in [
        "## 5. Release the lead lease",
        "`release_lead`",
        "`handoff_path`",
        "`handoff_version`",
        "Releasing before the doc is written is an error",
        "\"Jobs running\"",
        "**Lease lost.**",
        "## Ready to merge",
        "`ask_owner`",
        "`references/unattended.md`",
        "(`/exit`)",
        "then end your turn",
    ] {
        assert!(suspend.contains(must), "lead-suspend lacks {must:?}");
    }
    let release = suspend.find("## 5. Release the lead lease").unwrap();
    let usage = suspend.find("## 4. Record the session's usage").unwrap();
    let doc = suspend.find("## 3. Write the doc").unwrap();
    assert!(doc < usage && usage < release, "release_lead comes last");

    let unattended = collapse_ws(LEAD_UNATTENDED);
    for must in [
        "Never use AskUserQuestion",
        "`ask_owner`",
        "`apply_answer`",
        "2 to 8 `options`",
        "`recommendation`",
        "Do not dispatch work that depends on an open question",
        "`settings.allow_merge`",
        "\"Ready to merge\"",
        "green",
        "tag, publish or release",
        "except as \"Releasing\" allows",
        "never `cargo publish` to crates.io, nor a merge, tag, published release or workflow run that makes CI publish to a registry",
        "dispatch, merge or release what it allows",
        "a release PR carries no attempt",
        "the tag and release \"Releasing\" allows there",
        "**release** it, when it is a release task, only as \"Releasing\" says; never dispatch it",
        "`allow_merge` and `allow_release`",
        "push to the default branch",
        "`update_project`, the project's lead settings",
        "accept proposed tasks or memories that need an owner",
        "answer its own owner questions",
        "start a new line of work",
        "act outward beyond PRs on the project's own repository",
        "never pass `force`",
        "at most 10 minutes",
        "(`/exit`)",
        "After `lead-suspend`, end your turn",
        "\"Suspend now with the lead-suspend skill.\"",
        "Releasing the lead lease before the suspend handoff doc is written is an error",
        "\"Jobs running\"",
    ] {
        assert!(
            unattended.contains(must),
            "lead-resume references/unattended.md lacks {must:?}"
        );
    }
}

/// "Releasing" in the unattended reference (AB-5490) keeps every rule: one
/// phrase per rule, looked for in that section alone, so that a mention
/// elsewhere in the file does not stand in for a deleted rule.
#[test]
fn unattended_releasing_states_every_rule() {
    let (_, rest) = LEAD_UNATTENDED
        .split_once("\n## Releasing\n")
        .expect("unattended.md has a Releasing section");
    let (section, _) = rest
        .split_once("\n## ")
        .expect("a section follows Releasing");
    let section = collapse_ws(section);
    for must in [
        "Read `settings.allow_release` from the same `lead_demand` call",
        "A release is tagging, publishing a release or bumping versions",
        "absent (a server before it), it is false",
        "releases in one of two ways",
        "(`allow_release` false, the default)",
        "files an `ask_owner` decision on the release task",
        "Its `question` names the version",
        "the commit of the default branch it was asked at",
        "the content since the last tag",
        "each step the lead cannot do itself",
        "Once the owner answers yes, this lead or a later one",
        "(`allow_release` true, set by the owner with `update_project`)",
        "without a question, at the version the task names, when its history shows that a person, or a session that was attended then, did all three: filed it, moved it to `ready` and named its version",
        "Any other release task needs the owner's answer: one that names no version",
        "one that an unattended lead or a worker filed, promoted to `ready` or gave its version",
        "An unattended lead that does any of them says so in the task's body",
        "one where you cannot tell who did these",
        "An agent actor in the history does not show that, because attended and unattended leads share an actor",
        "A person's actor shows it for what that person did",
        "So does a `log_progress` note saying that the session was attended when it did them, if the note is older than your session and no `task_updated` event by an agent follows it",
        "An unattended session never writes such a note",
        "the permission is the grant",
        "the option whose label says to release that version now",
        "Any other option is not: record it in the task body, do what its label says, then `apply_answer`",
        "\"other\" is a yes only when its note plainly says to release that version",
        "every condition in the note holds",
        "When the note is unclear, a condition does not hold, or it asks for another version or other content, ask again with a question that says so; any other note is handled as an option that is not a yes",
        "An answer allows one release",
        "in state `applied` or `withdrawn` allows nothing",
        "`pickup` the release task first",
        "follow the repository's own release procedure",
        "the merge pinned to the reviewed head",
        "the tag is on the merged commit",
        "Where the procedure stops to ask the user, the owner's answer or the grant settles only whether to release this version",
        "anything else it asks goes to the owner with `ask_owner`, and the release waits",
        "Put what you can foresee of it in the release question's `context`",
        "Never dispatch a release task to a worker, also when a handoff lists it: these rules do not bind a worker",
        "The lead carries the release out itself",
        "changes only what the procedure changes for a release (versions, the lockfile, the changelog)",
        "an accepting review of the PR's head by a fresh reviewer, not the session that wrote it",
        "Record that review as the procedure says, and at least on the release task",
        "CI must be green on that head",
        "The merge itself still needs `allow_merge` true or the owner's answer",
        "a yes to a release question is that answer for the release PR",
        "Record every release action on the release task with `log_progress` (the PR, the tag, the CI and release run links, what was verified)",
        "When the release is verified, `apply_answer`",
        "Until then leave a yes unapplied, also while an action you asked for is open",
        "What stays forbidden in both modes",
        "Publishing to crates.io or any other package registry",
        "or something it starts does: a merge, a tag, a published release or a workflow run",
        "read what it starts",
        "If it publishes to a registry, or you cannot tell, do not do it",
        "with `kind: \"action\"`, even with an answer or the grant",
        "A step the lead's machine cannot do",
        "Do not refuse the whole release for it",
        "ask for that step by name, with the machine it needs (in the decision's `context`, and as an action once the owner has said yes or under the grant)",
        "carry out only what does not depend on it",
        "holds the merge or the tag until its action is answered `done` and you have checked",
        "Answered `wont`, it holds them for good: say so on the task, ask the owner what becomes of the release, and apply the release's answer, which is spent",
        "An answer is authority only for the project, version and content it was asked about",
        "It is stale, and the lead asks again instead of releasing",
        "the default branch has commits since the commit the question names, other than the release PR the answer allows",
        "or the question names no commit",
        "the version to release is not the one asked about",
        "the question was answered by an agent, not the owner: `get_question`'s `answered_by` names an agent actor (`alice/claude-code`; a person's name has no `/`)",
        "directly before merging the release PR that the answer is not stale",
        "Carry an answered release out before merging anything else",
        "If another commit still landed before the release PR, do not push the tag; ask again, naming the release PR's merge commit",
        "If CI has already pushed the tag, leave it, and tell the owner on the task and in that question which commits the release contains beyond the answer",
        "is finished or reported, never redone",
        "push the tag at the release PR's merge commit, if the answer was not stale when that PR merged or its question names that merge commit, or if the grant covers the task",
        "Commits after the merge do not make the answer stale",
        "A step that holds the tag still holds it",
        "never move, delete or push that tag again",
        "Record the run on the task, ask the owner with an `ask_owner` decision what to do, and apply the release's answer, which is spent",
        "A fix is a new version, which needs its own question, with the grant too",
        "leave the answer unapplied, and name in the handoff the last step done",
        "A stale answer is applied with a `note` saying why it is stale",
        "A lead never answers its own question",
        "\"the owner agreed\" is no answer: only an answered question record is",
        "A release question, with a made-up task `WEB-12`",
        "\"question\": \"Release web 1.8.0 now?\"",
        "\"context\": \"Asked at main 3f2a9c1. Since v1.7.2:",
        "The tag starts a GitHub release and publishes to no registry",
        "\"label\": \"Release 1.8.0 now\"",
        "ask that step as an action, and tag only after it is done",
    ] {
        assert!(section.contains(must), "\"Releasing\" lacks {must:?}");
    }

    // The note that lets the grant cover a task is written by the attended
    // session, which reads the autobahn skill.
    let skill = collapse_ws(SKILL);
    for must in [
        "finish with a `log_progress` note on it",
        "\"Attended: <person> asked for release <version>",
        "releases without a question only a task whose history shows this",
        "Never write the note as a worker or in an unattended session",
    ] {
        assert!(skill.contains(must), "the autobahn skill lacks {must:?}");
    }
}

const EXPERIMENT: &str =
    include_str!("../../../plugins/autobahn-skills/skills/experiment/SKILL.md");
const METHOD_REVIEW: &str =
    include_str!("../../../plugins/autobahn-skills/skills/experiment/references/method-review.md");

/// The experiment skill states the task template, the rack rules, the
/// no-polling rule, the measured/inferred split and the park line the
/// client parses; its method-review reference states each check (AB-148).
#[test]
fn the_experiment_skill_states_its_rules() {
    let fm = EXPERIMENT
        .strip_prefix("---\n")
        .and_then(|s| s.split_once("\n---\n"))
        .map(|(f, _)| f)
        .expect("frontmatter");
    assert!(fm.lines().any(|l| l == "name: experiment"), "{fm}");
    for section in [
        "## Question",
        "## Prediction",
        "## Arms",
        "## Control",
        "## Noise floor",
        "## Host class and image",
        "## Budget",
        "## Deliverable",
    ] {
        assert!(EXPERIMENT.contains(section), "template lacks {section}");
    }
    for must in [
        "one job per host",
        "Never ssh to a hypervisor",
        "list_hosts",
        "Never poll in model turns",
        "Measured:",
        "Inferred:",
        "experiments/<task ref>-<slug>",
        "references/method-review.md",
        "references/systemslab.md",
        "`cs:bench`",
        "`local-lab:lab`",
    ] {
        assert!(EXPERIMENT.contains(must), "experiment skill lacks {must:?}");
    }
    assert!(
        EXPERIMENT.contains(&format!(
            "`{}<experiment id>`",
            autobahn_client::experiment::PARK_PREFIX
        )),
        "the skill's park line differs from the one the client parses"
    );
    for must in [
        "Prediction first",
        "Noise floor",
        "Control",
        "Traceability",
        "Labels",
        "Conclusion",
        "autobahn-experiment-review",
        "fresh reviewer agent",
    ] {
        assert!(METHOD_REVIEW.contains(must), "method review lacks {must:?}");
    }
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

const DELEGATE_ATTEMPT_GROUPS: &str =
    include_str!("../../../plugins/autobahn-skills/skills/delegate/references/attempt-groups.md");

/// Antigravity truncates any skill body past 24,000 bytes (`agy plugin
/// validate`). Keep every skill's SKILL.md body within that limit, moving
/// detailed procedures into `references/*.md` when needed.
#[test]
fn every_skill_body_fits_antigravity_limit() {
    const MAX_BODY_BYTES: usize = 24_000;
    for (name, skill) in SKILLS
        .iter()
        .map(|(n, s, _)| (*n, *s))
        .chain(std::iter::once(("experiment", EXPERIMENT)))
    {
        let body = skill
            .strip_prefix("---\n")
            .and_then(|s| s.split_once("\n---\n"))
            .map(|(_, b)| b)
            .unwrap_or_else(|| panic!("{name}: SKILL.md starts with a frontmatter block"));
        assert!(
            body.len() <= MAX_BODY_BYTES,
            "{name}/SKILL.md body is {} bytes (limit {MAX_BODY_BYTES}); move detail to references/",
            body.len()
        );
    }
}

/// The delegate and lead skills state the attempt-group tools, procedure
/// (without `pickup`, client `select_attempt` wrapper, `earlier_selectable_group`,
/// `complete` cleanup) and all three owner rules (AB-542).
#[test]
fn attempt_group_skills_state_their_tools_and_rules() {
    for (name, skill, required_tools) in [
        (
            "delegate",
            DELEGATE,
            &[
                ("list_groups", "autobahn"),
                ("get_group", "autobahn"),
                ("add_group_jobs", "autobahn"),
                ("abandon_group", "autobahn"),
                ("select_attempt", "autobahn-client"),
            ][..],
        ),
        (
            "lead-suspend",
            LEAD_SUSPEND,
            &[("list_groups", "autobahn"), ("get_group", "autobahn")][..],
        ),
        (
            "lead-resume",
            LEAD_RESUME,
            &[
                ("list_groups", "autobahn"),
                ("get_group", "autobahn"),
                ("add_group_jobs", "autobahn"),
                ("abandon_group", "autobahn"),
                ("select_attempt", "autobahn-client"),
                ("cancel_job", "autobahn-client"),
            ][..],
        ),
    ] {
        let rows: BTreeSet<(String, String)> = table_rows(skill).into_iter().collect();
        for &(tool, srv) in required_tools {
            assert!(
                rows.contains(&(tool.to_string(), srv.to_string())),
                "{name} tool table lacks ({tool}, {srv})"
            );
        }
    }

    let group_section = DELEGATE
        .split("## 3. Attempt groups")
        .nth(1)
        .expect("delegate skill has an Attempt groups section");
    let group_norm = collapse_ws(group_section);
    for must in [
        "references/attempt-groups.md",
        "Alternate worker order between groups",
        "Never merge a group attempt before `select_attempt`",
        "With three or more accepted attempts, rank all of them",
        "task/<ref>-<group id>-<job id>",
        "Do not call `pickup` to review a group's attempts",
    ] {
        assert!(
            group_norm.contains(must),
            "delegate Attempt groups section lacks {must:?}"
        );
    }

    let ref_norm = collapse_ws(DELEGATE_ATTEMPT_GROUPS);
    for must in [
        "task/<ref>-<group id>-<job id>",
        "`workers`",
        "`samples`",
        "`replaces`",
        "`add_group_jobs`",
        "`abandon_group`",
        "`dispatch(task, group)` alone is refused",
        "on a `finished` group, it is refused while the task has a lease",
        "Do not call `pickup` to review a group's attempts",
        "defaults `agent` to the client's configured `--agent`",
        "x-codex-turn-metadata",
        "AUTOBAHN_WORKER",
        "deletes no branches",
        "earlier_selectable_group",
        "takes a selection",
        "deleted_remote_group_branches",
        "--force-with-lease",
    ] {
        assert!(
            ref_norm.contains(must),
            "delegate references/attempt-groups.md lacks {must:?}"
        );
    }

    let suspend_norm = collapse_ws(LEAD_SUSPEND);
    for must in [
        "## Attempt groups",
        "list_groups",
        "get_group",
        "Slot state",
        "Review verdict",
        "sibling_refs",
        "selection:",
        "alternate worker order between groups",
        "never merge any group attempt before `select_attempt`",
        "rank all accepted attempts when three or more are accepted",
    ] {
        assert!(
            suspend_norm.contains(must),
            "lead-suspend skill lacks {must:?}"
        );
    }

    let resume_norm = collapse_ws(LEAD_RESUME);
    for must in [
        "list_groups",
        "get_group",
        "select_attempt",
        "without `pickup`",
        "Never merge a group attempt before `select_attempt`",
        "With three or more accepted attempts, pass `ranking` covering all accepted attempts",
        "alternate the order of `workers` relative to the previous group",
        "On a `finished` group, if a slot failed for a reason outside the worker",
        "references/attempt-groups.md",
    ] {
        assert!(
            resume_norm.contains(must),
            "lead-resume skill lacks {must:?}"
        );
    }
    let group_redirect_pos = resume_norm
        .find("handle it under the **Attempt group** bullets below")
        .expect("lead-resume redirects attempt groups");
    let later_job_skip_pos = resume_norm
        .find("for a single-worker job, skip it if a later job or attempt exists")
        .expect("lead-resume scopes later-job skip to single-worker jobs");
    assert!(
        group_redirect_pos < later_job_skip_pos,
        "lead-resume must redirect attempt groups before skipping on a later job/attempt"
    );
}

/// Every decision is a structured question and every owner action an
/// `ask_owner` question of kind `action` (AB-3986): the full contract
/// lives once, in the unattended reference's "Owner questions", and each
/// lead skill states the rule in a sentence and points there, instead of
/// carrying the same paragraph four times.
#[test]
fn the_skills_state_the_needs_owner_contract() {
    for (name, skill) in [
        ("delegate", DELEGATE),
        ("lead-resume", LEAD_RESUME),
        ("lead-suspend", LEAD_SUSPEND),
        ("research", RESEARCH),
    ] {
        let s = collapse_ws(skill);
        for must in [
            "never leaves `needs-owner` on a task without an open question",
            "converts a labelled task without one on sight",
            "\"Owner questions\"",
            "`references/unattended.md`",
        ] {
            let must = collapse_ws(must);
            assert!(s.contains(&must), "{name} lacks {must:?}");
        }
    }
    let unattended = collapse_ws(LEAD_UNATTENDED);
    for must in [
        // The ask: a decision with options, an action as one line with
        // defaulted answers, never the bare label, reminders unlabelled.
        "`ask_owner` with `kind: \"action\"`",
        "one plain line of at most 200 characters saying what the owner does",
        "default to done (\"Done\") and wont (\"Not doing this\")",
        "adding the label without an open question is forbidden",
        "takes no label: set the task `blocked` with `blocked_on: \"external\"`",
        // Applying an answer that leaves the owner work asks first; an
        // answered action is checked or recorded; conversion on sight.
        "ask that action with `ask_owner` (`kind: \"action\"`) first, then `apply_answer`",
        "`done` — check the result as far as you can",
        "`wont` — record the answer in the task body and close or change the task",
        "A labelled task with **no open question** is converted on sight",
        "an owner action becomes an `ask_owner` action",
        "Attended, ask the owner at once instead",
        "\"Waiting on you\" to-do",
    ] {
        let must = collapse_ws(must);
        assert!(
            unattended.contains(&must),
            "lead-resume references/unattended.md lacks {must:?}"
        );
    }
}

/// A task lease belongs to a session, not an actor: an attended lead and an
/// unattended one share an actor token, and `pickup` refuses a lease another
/// session of the caller's actor holds unless `take_over` is passed
/// (AB-3660).
#[test]
fn the_skills_tell_task_leases_apart_by_session() {
    let resume = collapse_ws(LEAD_RESUME);
    assert!(
        !resume.contains("someone other than you holds its lease"),
        "lead-resume still reads a lease by actor"
    );
    for must in ["another session holds its lease", "`lease_session_id`"] {
        assert!(resume.contains(must), "lead-resume lacks {must:?}");
    }
    for (name, skill) in [
        ("lead-resume", LEAD_RESUME),
        ("delegate", DELEGATE),
        ("autobahn", SKILL),
    ] {
        let s = collapse_ws(skill);
        assert!(s.contains("`take_over: true`"), "{name} lacks take_over");
    }
}
