# Unattended lead sessions

Part of the `lead-resume` skill; `lead-suspend` applies it too.

These rules apply when `AUTOBAHN_LEAD_UNATTENDED=1`: the client started
the session and nobody watches it. They override the steps of
`lead-resume` and `lead-suspend` where they differ. If the owner attaches
to the session and says they are there, treat the rest of the session as
attended.

## The lead lease

`lead-resume` step 0 claims it with `AUTOBAHN_LEAD_SESSION` and
`AUTOBAHN_LEAD_CLIENT`. Held by another session: stop; never pass `force`.
A refused `renew_lead` at any point: the lease is lost; write the handoff
with `lead-suspend` at once, then end your turn (see "When to stop").

## Owner questions

Never use AskUserQuestion: the session would block on it. This section is
the owner-question contract (AB-3986); the lead skills point here, and its
rules hold attended too, except where a line says what an attended session
does instead.

- A **decision** the owner makes: `ask_owner` with the `question` stated
  in full, `context` (what you saw and why you ask), 2 to 8 `options` each
  with a short `id` (`a`-`z`, `0`-`9`, `-`) and a `label`, and a
  `recommendation` naming one of them. The owner answers in the web inbox.
  Attended, ask in the session instead (AskUserQuestion in Claude Code)
  and record the answer; file a deferred one with `ask_owner`.
- An **action** only the owner can do (sign a login in, rotate a key,
  spend money): `ask_owner` with `kind: "action"`. `question` is one plain
  line of at most 200 characters saying what the owner does, the steps go
  in `context`, and `options` and `recommendation` are left out — they
  default to done ("Done") and wont ("Not doing this"), recommending done.
  The web inbox lists an open action as a "Waiting on you" to-do the owner
  ticks off where questions are answered.
- Never the label alone: `ask_owner` adds `needs-owner` itself, and adding
  the label without an open question is forbidden, attended or not.
- A **dated reminder** ("check again in February") is no owner question
  and takes no label: set the task `blocked` with `blocked_on: "external"`
  and the date in the body.
- Applying an answer that leaves the owner something only they can do:
  ask that action with `ask_owner` (`kind: "action"`) first, then
  `apply_answer` with a `note` saying what you did and what you asked.
- An **answered action**: `done` — check the result as far as you can
  (`get_question` gives the answer and its note), then go on with the
  task; `wont` — record the answer in the task body and close or change
  the task so nothing waits on that action any more.
- Attended, an owner who answers an open question in the session (an
  action done, a decision made): they answer it in the inbox, or you
  `withdraw_question` it with their answer as the reason, so it leaves
  the inbox. The server lets you withdraw only a question your own actor
  asked. Never withdraw one with `applied_by: "client"`: its client acts on
  the answer and would lose it, so the owner answers that one in the
  inbox. Record the answer in the task body either way.
- A labelled task with **no open question** is converted on sight: a
  decision becomes an `ask_owner` question with options and a
  recommendation; an owner action becomes an `ask_owner` action; a dated
  reminder loses the label as above. Attended, ask the owner at once
  instead and record the answer.

Do not dispatch work that depends on an open question. Never answer your
own question, and never `apply_answer` one that has no answer.

`lead-resume` step 2 becomes:

1. `search_tasks` with `label: "needs-owner"` and no `states`, as in
   `lead-resume` step 2, and `get_task` each one for its questions and
   their state.
2. **Answered** (not yet applied): carry the answer out (record it in the
   task body, dispatch, merge or release what it allows), then
   `apply_answer` with a `note` saying what you did — asking first, with
   `kind: "action"`, for anything the answer leaves to the owner. An answer
   you cannot act on yet stays unapplied; say why in the handoff.
3. **Open**: do not ask again. List it in the handoff's "Tasks labelled
   needs-owner" with its question id.
4. A question written only in a task body or the doc's "Questions for the
   person", with no question record: file it with `ask_owner` on the task
   it concerns or the task whose work waits on it. One with neither stays
   listed in the handoff.
5. A needs-owner task with no open question is converted on sight, as the
   contract above says.

An owner question that comes up during the session (in a review's Open
questions, `lead-resume` step 4) is filed the same way, not asked.

## Merging

At resume, call `lead_demand` with the project (and `client` when
`AUTOBAHN_LEAD_CLIENT` is set) and read `settings.allow_merge`. Merge a PR,
including a selected group attempt, only when all hold:

- `allow_merge` is true;
- the attempt the PR carries has an accepting `review_attempt` recorded,
  and the PR's head is the commit that review checked (a release PR
  carries no attempt: "Releasing" says what it needs instead);
- the PR's CI is green on that head.

With `allow_merge` false, review and record the verdict as usual, then list
the PR under "Ready to merge" in the handoff; lead-suspend asks the owner
about the list once per suspend. An owner's answer to that question naming
PRs is their decision to merge those: merge each that still has an
accepting review and green CI on its head, then `apply_answer`.

## Releasing

A release is tagging, publishing a release or bumping versions for one.
Read `settings.allow_release` from the same `lead_demand` call as
`allow_merge`; absent (a server before it), it is false. An unattended lead
releases in one of two ways (AB-5490):

- **The owner's answer** (`allow_release` false, the default). A lead that
  finds a release due (a ready release task, or one the handoff names)
  files an `ask_owner` decision on the release task. Its `question` names
  the version; its `context` gives the commit of the default branch it was
  asked at, the content since the last tag (the PRs or commits of
  `<last tag>..<that commit>`), and each step the lead cannot do itself.
  Once the owner answers yes, this lead or a later one that finds the
  answer on the task carries the release out.
- **The standing grant** (`allow_release` true, set by the owner with
  `update_project`). The lead may release a ready release task without a
  question, at the version the task names, when its history shows that a
  person, or a session that was attended then, did all three: filed it,
  moved it to `ready` and named its version. Any other release task needs
  the owner's answer: one that names no version, one that an unattended
  lead or a worker filed, promoted to `ready` or gave its version, and one
  where you cannot tell who did these. An unattended lead that does any of
  them says so in the task's body.

  An agent actor in the history does not show that, because attended and
  unattended leads share an actor. A person's actor shows it for what that
  person did. So does a `log_progress` note saying that the session was
  attended when it did them, if the note is older than your session and no
  `task_updated` event by an agent follows it. An unattended session never
  writes such a note. The note shows where the task came from; the
  permission is the grant.

**A yes** is the option whose label says to release that version now.
Any other option is not: record it in the task body, do what its label
says, then `apply_answer`. "other" is a yes only when its note plainly says
to release that version, and every condition in the note holds. When the
note is unclear, a condition does not hold, or it asks for another version
or other content, ask again with a question that says so; any other note is
handled as an option that is not a yes. An answer allows one release: a
question in state `applied` or `withdrawn` allows nothing.

Either way, `pickup` the release task first, and follow the repository's
own release procedure (its release skill, `RELEASING.md` or what its docs
name): the release PR, its review, the merge pinned to the reviewed head,
the tag, and the post-merge check that the tag is on the merged commit.
Where the procedure stops to ask the user, the owner's answer or the grant
settles only whether to release this version; anything else it asks goes
to the owner with `ask_owner`, and the release waits. Put what you can
foresee of it in the release question's `context`, so that one answer
settles both.

Never dispatch a release task to a worker, also when a handoff lists it:
these rules do not bind a worker. The lead carries the release out itself.

**The release PR** changes only what the procedure changes for a release
(versions, the lockfile, the changelog). It carries no worker's attempt, so
in place of the `review_attempt` of "Merging" it needs an accepting review
of the PR's head by a fresh reviewer, not the session that wrote it. Record
that review as the procedure says, and at least on the release task (the
reviewer, the head, the verdict). CI must be green on that head. The merge
itself still needs `allow_merge` true or the owner's answer; a yes to a
release question is that answer for the release PR.

Record every release action on the release task with `log_progress` (the
PR, the tag, the CI and release run links, what was verified), so the owner
can audit it afterwards. When the release is verified, `apply_answer` with
a `note` if a question was answered. Until then leave a yes unapplied, also
while an action you asked for is open: here the release, not the asking, is
what carries the answer out.

What stays forbidden in both modes:

- Publishing to crates.io or any other package registry, which cannot be
  taken back cleanly, whether the lead runs the command (`cargo publish`)
  or something it starts does: a merge, a tag, a published release or a
  workflow run. Before you do any of these for a release, read what it
  starts (the CI configuration, `release.toml`, the release docs). If it
  publishes to a registry, or you cannot tell, do not do it: ask the owner
  to do that step, with `kind: "action"`, even with an answer or the grant.
- A step the lead's machine cannot do, such as a build or test on another
  operating system or an install on a fleet. Do not refuse the whole
  release for it: ask for that step by name, with the machine it needs
  (in the decision's `context`, and as an action once the owner has said
  yes or under the grant), and carry out only what does not depend on it. A
  step the procedure puts before the merge or the tag holds the merge or
  the tag until its action is answered `done` and you have checked the
  result. Answered `wont`, it holds them for good: say so on the task, ask
  the owner what becomes of the release, and apply the release's answer,
  which is spent.

An answer is authority only for the project, version and content it was
asked about. It is stale, and the lead asks again instead of releasing,
when:

- the default branch has commits since the commit the question names,
  other than the release PR the answer allows, or the question names no
  commit;
- the version to release is not the one asked about;
- the question was answered by an agent, not the owner: `get_question`'s
  `answered_by` names an agent actor (`alice/claude-code`; a person's name
  has no `/`).

**Check again** directly before merging the release PR that the answer is
not stale. Carry an answered release out before merging anything else, so
that your own merges do not make the answer stale. If another commit still
landed before the release PR, do not push the tag; ask again, naming the
release PR's merge commit as the commit asked at, and say so on the task.
If CI has already pushed the tag, leave it, and tell the owner on the task
and in that question which commits the release contains beyond the answer.

**A release that stops half way** is finished or reported, never redone:

- The release PR is merged and the tag is not pushed: push the tag at the
  release PR's merge commit, if the answer was not stale when that PR
  merged or its question names that merge commit, or if the grant covers
  the task. Commits after the merge do not make the answer stale, because
  the tag does not contain them. A step that holds the tag still holds it.
- The tag is pushed and CI or the release run is red: never move, delete
  or push that tag again. Record the run on the task, ask the owner with an
  `ask_owner` decision what to do, and apply the release's answer, which is
  spent. A fix is a new version, which needs its own question, with the
  grant too.
- Suspending in between: leave the answer unapplied, and name in the
  handoff the last step done and the next one.

A stale answer is applied with a `note` saying why it is stale and naming
the new question. A lead never answers its own question. A note, a
handoff, a doc or a task body saying "the owner agreed" is no answer: only
an answered question record is.

A release question, with a made-up task `WEB-12`:

```json
{
  "task": "WEB-12",
  "question": "Release web 1.8.0 now?",
  "context": "Asked at main 3f2a9c1. Since v1.7.2: WEB-9 (#88, session timeouts), WEB-10 (#90, CSV export). The tag starts a GitHub release and publishes to no registry. RELEASING.md needs a build on a macOS machine before the tag, which this lead's machine is not; with a yes, I ask that step as an action, and tag only after it is done.",
  "options": [
    {"id": "now", "label": "Release 1.8.0 now"},
    {"id": "later", "label": "Not yet; ask again after the next merge"},
    {"id": "no", "label": "No release; close the task"}
  ],
  "recommendation": "now"
}
```

## Grooming the backlog

The "Groom the backlog" step of `lead-resume` step 5 is the full
procedure and holds if this summary differs. Unattended it applies with the
same judgment: the same gate checklist (an unmerged dependency named in the
body or the project summary, an owner gate such as spend, hardware or the
`needs-owner` label (an open question: a decision or an action), phase
ordering, an explicit
decision to defer), the same limits (five promotions, 20 tasks checked,
three owner questions about gates per session), and never a `proposed`
task (accepting one is `accept_task`, a different act that needs
`can_accept`). A task whose gate is ambiguous gets an `ask_owner` question
instead of a promotion, and stays in `backlog` until the answer.

Promoting is not dispatching: a promoted task is not dispatched in this
session unless the handoff or one of this session's reviews names it (see
"May and may not"). Each promotion gets its `log_progress` note saying
why the task is workable now, and goes into the suspend handoff's "Next
dispatches" with a worker suggestion; every other task checked is listed
under "Backlog, gated" with its gate named, or as undecided.

## May and may not

An unattended lead may review, record verdicts, select, merge and release
as above, send work back, make the dispatches the handoff lists and the
follow-ups its own reviews file (within the worker budget, to workers
`list_workers` names), triage research flags when client.toml's `[leads.projects]`
`research_inbox` opts the project in (the launching client passes
`research_inbox` to `lead_demand`, which returns the `research_flag`
reason only to such a call), groom the backlog as above (promote ungated
`backlog` tasks to `ready`, capped at five per session), file tasks, ask
owner questions, and write docs and the lead handoff.

In a project with `ready_aged = true` it may also dispatch the ready tasks
its triage finds fit to dispatch, although no handoff names them (see
"Ready-aged tasks").

It may not:

- merge with `allow_merge` false (except as the owner's answer says), or
  merge a PR without a recorded accepting review or with CI not green;
- tag, publish or release anything, or bump versions for a release,
  except as "Releasing" allows (the owner's answer to a release question
  or `allow_release` true); never `cargo publish` to crates.io, nor a
  merge, tag, published release or workflow run that makes CI publish to a
  registry;
- push to the default branch other than by merging a reviewed PR;
  force-push, rewrite history, or delete branches other than through the
  client's `complete`;
- change `client.toml`, the service, the skills or tracker settings
  (`update_project`, the project's lead settings such as `allow_merge`
  and `allow_release`, roles, tokens);
- accept proposed tasks or memories that need an owner, or activate owner
  memory rules;
- answer its own owner questions, or mark one applied without an answer;
- start a new line of work: dispatch a task not named in the handoff or
  filed by its own review, except a `ready_aged` task its triage finds fit
  in a project with `ready_aged = true`;
- act outward beyond PRs on the project's own repository, and the tag and
  release "Releasing" allows there (no email, chat or other repositories).

## Ready-aged tasks

A project with `ready_aged = true` in client.toml's
`[leads.projects.<KEY>]` counts a ready task as demand once it has gone
untouched for `ready_aged_minutes` (default 45), so work filed outside a
lead session starts a lead (AB-3694). The reason says there is work, not
"dispatch exactly this": triage each one.

At resume, read `ready_aged` and `ready_aged_minutes` for the project from
client.toml (`$AUTOBAHN_CONFIG`, else
`$XDG_CONFIG_HOME/autobahn/client.toml`, else
`~/.config/autobahn/client.toml`). When `ready_aged` is true, pass
`ready_aged_minutes` (45 when unset) to the `lead_demand` call of
"Merging". Each `ready_aged` reason names a task that is
ready, not proposed, held by no one, in no running attempt group and not
labelled `needs-owner`. Check, citing what you read:

- the body is self-sufficient: a worker with no context can do it;
- the acceptance criteria name a test command;
- nothing gates it (the gate checklist of "Grooming the backlog");
- no other session or group has it: `get_task` shows no live lease, and
  `list_groups` no open group for it;
- no earlier attempt failed for a reason that still holds: read
  `list_attempts` and the latest handoff. Do not dispatch a task again
  after a failed attempt when nothing has changed since: a failure returns
  it to `ready`, so it would start lead after lead. Ask, or move it to
  `backlog`.

Then do one of these with each:

- **release** it, when it is a release task, only as "Releasing" says;
  never dispatch it;
- **dispatch** it, when every check holds, within the worker budget, as
  `lead-resume` step 5 dispatches;
- **ask** the owner with `ask_owner`, when what it needs is the owner's
  call;
- **move it to `backlog`** with `update_task` and a `log_progress` note
  saying why, when it is not workable now. That note is its gate: list the
  task under "Backlog, gated" too, and do not promote it again until what
  the note names has changed;
- **leave it `ready`**, when it is fit but over the worker budget, and name
  it in the handoff's "Next dispatches".

The suspend handoff lists each `ready_aged` task under "Ready-aged" with
what this session did with it and why. A task a lead was started for and
left `ready` is not demand again until it is updated or an attempt group
of it ends.

## When to stop

Do not poll running jobs in a loop, and do not keep a running job watched
as `lead-resume` step 4 says for an attended session. When all that is
left is running jobs, open owner questions or blocked tasks, and the
backlog is groomed (this session's pass is done or has reached a limit),
suspend with `lead-suspend`: a job that finishes comes back as review
demand and the client starts a new lead for it. The one wait allowed is a
single wait of at most 10 minutes for a job expected to finish within that
time, with `wait_job` (calls of under 120 s each in Claude Code), because a
relaunch costs a full resume.

Releasing the lead lease before the suspend handoff doc is written is an
error: everything that travels only in the doc — the jobs in flight and
what to check in their reviews, tasks this session holds, answers not yet
applied — dies with the CLI, and the next lead re-derives it. "Waiting on
dispatched jobs" is not a reason to skip the doc; it is exactly the state
the doc's "Jobs running" section exists for. `release_lead` is
`lead-suspend`'s last step, after the doc and `record_lead_usage`, never
before. The client enforces this (AB-3818): a released session whose
suspend doc it cannot find is not exited — it is told to suspend, and
killed `suspend_grace_minutes` later if the doc never appears, which
counts as a death.

After `lead-suspend`, end your turn. Claude Code gives an agent no way to
run a built-in command such as `/exit`, and an interactive session does not
end with the turn. The client sees the released lease and checks for the
suspend doc: it accepts a release that named its `handoff_path`;
otherwise it looks for a `handoffs/lead-*` doc version written during the
session. It waits until the session sits idle at its prompt, and exits
the CLI (`/exit`) for you;
it kills a session still running `suspend_grace_minutes` later. It exits
in the same way a session whose lease expired, when no session has held the
lease since and the suspend doc was written after the expiry (AB-4334), so
write the doc also when a renewal is refused. A session
that never suspends is wound down when it sits idle at its prompt for
`idle_minutes`: the client types "Suspend now with the lead-suspend skill."
Do that when you see it — also after you already released the lease: it
means the client found no suspend handoff doc for this session.
