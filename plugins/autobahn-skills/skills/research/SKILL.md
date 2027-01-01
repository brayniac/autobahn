---
name: research
description: Work the research inbox — the proposed tasks labelled `research-flag` that the researcher files for each arXiv paper it flags. The lead triages each flag on its abstract against the project's brief, open work and docs, and answers clear misses and clear hits at once; for a paper that may matter it files a reading task labelled `research-read` and dispatches it. The worker reads the paper, checks what the project already knows, writes the project doc `research/<flag ref>-<slug>` (claims, evidence, mechanism, where it applies, what to try and how to measure it, limits), files the tasks it calls for, and ends with a verdict line. The lead checks the doc against the paper, answers the flag the way the server and the researcher read it (accept or decline for a proposed flag; label and complete for one that is not proposed and has no accept or decline; complete only, for one already accepted or declined; revise an answered flag's verdict with the label `verdict-revised`), accepts or declines the worker's tasks, and completes the reading task. Use when answering research flags, when a lead session has run out of other work, when filing or working a `research-read` task, and when reviewing one.
---

# research

The researcher (`crates/researcher` in the autobahn repository) judges arXiv
papers against a project's profile and files each paper it flags as a task
in that project: title `research: <paper title>`, labels `research-flag` and
`research-<profile>`, priority 2 for a strong verdict and 3 otherwise. The
body holds the arXiv link, the abstract, a question and a section "How to
answer". Open flags are the project's research inbox.

This skill has three parts. The lead triages flags on the abstract and
answers most of them at once. A worker reads the papers that pass, in a
separate reading task. The lead reviews the reading and answers the flag.

## Tools

| Tool | Server | Use |
| --- | --- | --- |
| `search_tasks` | autobahn | open flags (`label: "research-flag"`); reading tasks (`label: "research-read"`) |
| `get_task` | autobahn | a flag's body, `proposed`, `updated_at`, labels and history |
| `project_brief` | autobahn | the project's summary, open tasks and doc index, for triage |
| `search_knowledge` | autobahn | what the project already knows about the paper's topic |
| `list_docs` | autobahn | earlier `research/` docs in the project |
| `read_doc` | autobahn | an earlier research doc, or the one a worker wrote |
| `write_doc` | autobahn | the worker's `research/<ref>-<slug>` doc; the lead's correction to it |
| `create_task` | autobahn | the lead's reading task; the worker's follow-up tasks |
| `log_progress` | autobahn | the one-sentence note before answering a flag |
| `accept_task` | autobahn | answer a proposed flag "relevant"; accept a proposed follow-up task |
| `update_task` | autobahn | decline a proposed flag or task (state `canceled`); label a flag that is not proposed; revise an answered flag's verdict |
| `complete_task` | autobahn | answer a flag that is not proposed; complete a reading task with no repository |
| `list_workers` | autobahn-client | find a worker that can fetch web pages for a reading task |
| `dispatch` | autobahn-client | start a worker on a reading task |
| `pickup` | autobahn-client | check out a reading task's attempt to review it |
| `checkpoint` | autobahn-client | send a reading task back with the review's findings |
| `review_attempt` | autobahn-client | record the review of a reading task's attempt |
| `ask_owner` | autobahn | file an owner question found in the review, unattended |
| `complete` | autobahn-client | complete a reading task dispatched in a repository |

## Rules from the server

Each rule is cited from the autobahn repository at the version this skill
ships with.

- A proposed task cannot be claimed, dispatched or completed until a trusted
  actor with `can_accept` accepts it: `claim_task` and `complete_task` refuse
  it (`crates/autobahn-server/src/service/tasks.rs:1027` and `:1347`), and
  `dispatch` claims through `claim_task`
  (`crates/autobahn-client/src/dispatch.rs:1344`). So a flag cannot be
  dispatched while it is open, and accepting it is the "relevant" answer.
  The worker therefore reads in a separate task, the reading task.
- The researcher reads an answer once: `run_feedback` reads only flags with
  no recorded answer (`crates/researcher/src/post.rs:2236`). After that it
  reads a flag again only when it carries the label `verdict-revised`
  (`read_revisions`, `post.rs:2366`); see "Revising an answer". Once it
  does, every later change is read, and the newest accept, decline or
  revision is the answer. On a flag without `verdict-revised`, a second
  accept or decline, or any other label edit, is not read. Do not answer a
  flag until you have decided.
- A worker's actor loses `can_accept` when it records an attempt
  (`crates/autobahn-server/src/service/training.rs:722`), unless the actor
  has a role. It cannot accept or decline a proposed task.
- Whether the tasks a worker files arrive proposed depends on its actor's
  intake, not on `can_accept`. A held actor's `create_task` puts the task in
  `backlog` with `proposed` set, whatever state it asked for
  (`tasks.rs:509`). New actors are trusted (`docs/design.md`, "Data model"); an
  actor with the role `worker` is held
  (`crates/autobahn-server/src/service/roles.rs:117` and `:126`), so a job
  dispatched with `role: "worker"` files proposed tasks. Read `proposed` on
  each task the worker filed (see "Review").
- `accept_task` refuses a task that is not proposed (`tasks.rs:871`), and
  needs the task's `updated_at` as you read it. `update_task` on a proposed
  task accepts no state but `canceled` (`tasks.rs:626`); that is a decline
  and needs `can_accept` (`tasks.rs:602`). `log_progress` does not change
  `updated_at`, so a note before an accept does not make the read stale.

## How a flag is answered

The flag's "How to answer" section is what the researcher wrote when it
filed the flag. Two forms exist:

- Accept or decline (researcher 0.9.5 and later, `task_body` in
  `crates/researcher/src/post.rs:1860`): a one-sentence progress note, then
  accept the task (relevant) or decline it by setting its state to canceled
  (not relevant).
- Label and complete (older flags): add the label `relevant` or
  `not-relevant`, then complete the task with a one-sentence summary.

The researcher reads both, in `answer` (`post.rs:1965`):

- An accept (`task_accepted` event) is `relevant` and a decline (a
  `task_updated` event with `declined: true`) is `not-relevant`, labels or
  not. The reason is the answering actor's newest progress note at or before
  that event.
- A flag with neither event is read by its state: `done` with exactly one of
  the labels `relevant` and `not-relevant` is that answer, with the
  completion summary as the reason. A `canceled` flag that was not declined,
  and a `done` flag with neither label or both, are recorded as no answer.
- An open proposed flag is waiting.

The server's `proposed` field decides which form you can use, and it can
differ from the body. Flags filed before the researcher's actor was held were
later marked proposed with their old bodies; on those, `complete_task` is
refused. Pick the form from `get_task`:

| `proposed` | Relevant | Not relevant |
| --- | --- | --- |
| `true` | `log_progress` (one sentence), then `accept_task` with the `updated_at` you read | `log_progress` (one sentence), then `update_task` with `state: "canceled"` and the label list plus `not-relevant` |
| `false`, history has `task_accepted`, or `task_updated` with `declined: true` | already answered: do not label it unless you are revising it ("Revising an answer"); `complete_task` with a one-sentence summary | already answered: do not label it unless you are revising it ("Revising an answer"); `complete_task` with a one-sentence summary |
| `false`, neither event | `update_task` with the label list plus `relevant`, then `complete_task` with a one-sentence summary | `update_task` with the label list plus `not-relevant`, then `complete_task` with a one-sentence summary |

When the body's form and the table agree, this is following the body. When
they differ, follow the table: it gives the answer the body asks for in the
only form the server allows. Never cancel a flag that is not proposed; that
is recorded as no answer. `update_task`'s `labels` replaces the whole list,
so pass the labels `get_task` returned plus the new one.

An accepted flag is a task in `backlog`. Complete it after answering, with
`complete_task` and a summary naming the doc and the reading task, so it does
not sit in the backlog. Completing it after the accept does not change the
answer the researcher reads: `answer` looks for the accept before it reads
the state (`post.rs:2000`).

The one sentence names the project's problem and how the paper bears on it,
or why it does not ("acts at the cluster scheduler, which PROJ does not
control"). After a reading, add the doc path.

### Revising an answer

A recorded answer can be changed: when a full reading or a later review
shows the answer was wrong, when the owner disagrees with it, or when two
leads answered the same flag differently. Revise it in two calls, as a
trusted actor (a lead or the owner; the held researcher's label edit of a
closed flag is refused, `crates/autobahn-server/src/service/tasks.rs:702`):

1. `log_progress` with one sentence: the new verdict's reason, naming the
   doc or review that changed it.
2. `update_task` with `labels`: the labels `get_task` returned, without the
   old verdict label (`relevant` or `not-relevant`), plus the new one and
   `verdict-revised`. Change nothing else: no state, no accept.

The next `match feedback` run finds the flag by its label and replaces its
recorded answer with the new verdict, with your note as the reason and your
actor as the source (`revision`, `post.rs:1902`). The first answer stays in
the task's history: the accept or decline event and the note before it. To
revise it again, the same two calls with the labels swapped; the label
`verdict-revised` stays.

Do not revise by accepting a declined flag or canceling an accepted one.
`accept_task` on a declined flag reopens it into the backlog and a cancel is
not a decline. Neither is read once the answer is recorded, unless the flag
already carries `verdict-revised`: then the newest accept, decline or
revision is the answer, so a later accept or decline replaces the revision. A flag that
stands for two profiles (its second profile has a `link:` row and a progress
note naming it) has one recorded answer, the first profile's, and a revision
changes that answer only. A flag the researcher recorded as `missing`, and
an answer given in the researcher's web form, are not revised.

## 1. Triage (lead)

Do this when the lead is out of other work (`lead-resume`, step 5).

1. List the inbox: `search_tasks` with the project, `label:
   "research-flag"` and `proposed: true`. Take priority 2 (strong) first,
   then newest first. Then list `proposed: false` flags too. Most were
   accepted earlier and left open. For each, `get_task` it and read its
   history:
   - It has a `task_accepted` event, or a `task_updated` event with
     `declined: true`: it is already answered, and the researcher reads that
     answer whatever the labels (`post.rs:2000`). Do not label it, unless
     you are revising it ("Revising an answer"). If a
     worker attempt is on it, review that per `delegate` first. Then complete
     it with `complete_task` and a one-sentence summary.
   - It has neither event: it is unanswered. Triage it as below and answer it
     with label and complete.
2. List the open reading tasks: `search_tasks` with `label: "research-read"`.
   Skip a flag that one of them names.
3. Read the project once per session: `project_brief` (summary, open tasks,
   doc index), `list_docs` for earlier `research/` docs, and the journal
   index if the project's repository keeps one.
4. For each flag, `get_task` it, read the abstract against what you read in
   step 3, and run `search_knowledge` with the paper's main technique. Then
   pick one outcome.

**Not relevant: answer now.** Any of these is enough:

- the paper works at a layer the project does not build or control;
- its result needs a condition the project cannot meet (a workload, a
  hardware feature, a data shape), stated in the abstract;
- it has no mechanism or measurement the project could use (a survey with
  nothing new to the project, a position paper);
- a `research/` doc or a journal entry already covers the same idea and the
  abstract adds nothing to it.

**Relevant, nothing to learn beyond the abstract: answer now.** The abstract
settles it and a reading would not change what the project does: the paper
confirms a choice the project already made and recorded, or an open task or
doc already covers the idea. Name that task or doc in the note.

**Possibly relevant: file a reading task.** The abstract names a mechanism,
data structure, algorithm or measurement that touches a component or an open
task of the project, and whether it transfers depends on what only the paper
says: its assumptions, its workload, its baselines or its numbers.

When unsure between "not relevant" and "possibly relevant", a reading costs
one worker job. Read a strong flag that names a component of the project;
decline a weak one unless it does.

### Filing the reading task

`create_task` in the flag's project, from
[references/reading-task.md](references/reading-task.md), with `labels:
["research-read"]`, `state: "ready"` and the flag's priority. The body
carries the whole procedure, because a worker may run without this skill
(pi runs with `--no-skills`). Fill in the flag ref, the arXiv URL, the
paper's title, the doc path and the project's problems the lead thinks it
may bear on.

Dispatch the reading task now (the `delegate` skill, step 1) to a worker
that can fetch web pages. Leave the flag alone until the reading is
reviewed.

## 2. Reading (worker)

A worker dispatched on a `research-read` task follows the task body
([references/reading-task.md](references/reading-task.md)). In short:

1. Fetch the paper: the arXiv abstract page, then the HTML version
   (`arxiv.org/html/<id>`), else the PDF. Read the method, the setup and the
   results, not only the abstract and conclusion.
2. Check what the project already knows: `search_knowledge` with the paper's
   technique and the problems it bears on, `list_docs` and `read_doc` on
   earlier `research/` docs, and the journal in the repository if there is
   one. Do not repeat what is recorded; cite it.
3. Decide relevance against the project's actual problems, naming each one:
   a component, a file, an open task or a recorded measurement.
4. If relevant, write the doc `research/<flag ref in lower case>-<slug>` in
   the flag's project with `write_doc`, with the sections in the
   template's step 4: the paper; claims and evidence (setup, baselines,
   numbers), with what the paper measured kept apart from what it argues;
   the mechanism; where it applies in the project (files, components, open
   tasks); what to try, with the measurement that would show it works;
   limits and reasons it might not transfer; what the project already
   knows; links.
5. File the tasks the doc calls for with `create_task`: each self-contained,
   with acceptance criteria. Each body names the doc's path
   (`research/<ref>-<slug>`) and the paper's arXiv id, so the worker who
   takes it reads the doc before designing (the `autobahn` skill, "A task
   that comes from research"). An experiment uses the
   `experiment` skill's template and the label `experiment`. File them in
   `backlog`; the lead decides what goes ahead.
6. Do not touch the flag: no note, no label, no accept or decline. The
   worker's token may not be able to, and the answer is the lead's.
7. End the handoff with the verdict block:

   ```text
   Verdict: relevant | not-relevant — <one sentence: the problem and how, or why not>
   Doc: research/<ref>-<slug> (or "none")
   Tasks: PROJ-41, PROJ-42 (or "none", or "listed in the handoff")
   ```

A `not-relevant` verdict needs no doc. The handoff says why, naming what in
the paper rules it out.

## 3. Review (lead)

Follow `delegate` section 2, step 1 (`pickup`) and step 4 (Open
questions), then the steps below. Step 2 is `delegate` step 5's
`review_attempt`, with `tier` T2 and the reviewer's `reviewer_agent_id`;
skip the diff, `review_tier` and the acceptance commands. There is no diff,
so the review is of the doc.

An owner question found here follows the same contract as the lead
skills: a lead never leaves `needs-owner` on a task without an open
question, and converts a labelled task without one on sight — "Owner
questions" in the `lead-resume` skill's `references/unattended.md`
(decisions with `ask_owner`, owner actions with `kind: "action"`, dated
reminders unlabelled and `blocked` on `external`).

A worker without the autobahn MCP tools (pi runs with `--no-mcp`) cannot
call `write_doc` or `create_task`. Its handoff then holds the doc's full text
under a heading `## Doc text: research/<ref>-<slug>`, and each task's
title, body and acceptance criteria; its verdict block says `Tasks: listed in
the handoff`. After the review passes, the lead writes the doc with
`write_doc` and files the tasks with `create_task` from the handoff, and
names them in the flag's answer and the reading task's summary.

1. Check the doc against the paper. Give a fresh reviewer agent the arXiv
   URL and the doc, not the worker's verdict, and have it check each claim
   and number the doc attributes to the paper, and that measured results
   and the doc's inferences are kept apart. Check that every file, component
   and task the doc names exists.
2. Record the review with autobahn-client's `review_attempt` (`delegate`
   step 5), claim by claim, with `tier` T2 and the reviewer's
   `reviewer_agent_id`.
3. If the doc misstates the paper, send the reading task back:
   `checkpoint` with `release` and a handoff listing the findings, as the
   `delegate` skill's review step 6 says. Do not answer the flag.
4. Answer the flag from the verdict, per "How a flag is answered". Read it
   with `get_task` first: take `proposed`, `updated_at` and the labels from
   that read. If the flag was answered before the reading (declined on its
   abstract, say) and the verdict differs, revise it per "Revising an
   answer"; if it agrees, leave the answer as it is.
5. For each task the worker filed, `get_task` it:
   - `proposed: true`: `accept_task` (state `backlog` or `ready`) the ones
     to keep; decline the rest with `update_task` `state: "canceled"`.
   - `proposed: false` (the worker's actor is trusted): it is already
     backlog work. Keep it, move it to `ready`, or cancel it with
     `update_task` `state: "canceled"` and a note saying why.
6. Complete the reading task with a summary: the verdict, the doc and the
   tasks kept. Use autobahn-client's `complete` (it was dispatched in a
   repository), else `complete_task`.

### When the lead disagrees with the verdict

The lead's answer is the one the researcher records, so the lead answers
with its own verdict. An owner who disagrees with it later revises it per
"Revising an answer".

- The doc's facts are wrong: send the task back (step 3) and answer after
  the corrected reading.
- The facts hold and the lead judges relevance differently: answer the flag
  with the lead's verdict. Record the disagreement and its reason in
  `review_attempt`, and add a "Lead's verdict" line at the top of the doc
  (`write_doc` with `base_version`). If the lead's verdict is not relevant,
  decline or cancel the tasks the worker filed. Keep the doc: it records why
  the paper was ruled out.
