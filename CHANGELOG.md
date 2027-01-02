# Changelog

Changes to autobahn-server, autobahn-client and researcher. The first two are
versioned together, and a `v<digit>` tag builds the server's Debian package.
researcher has its own version, named in its entries, and the tag builds its
package when that version is new.

## Unreleased

- autobahn-client: Claude Code's weekly-limit interactive dialog is now handled
  gracefully even when the `⎿` banner line has scrolled off (AB-6546, seen on
  AB-6332 and FERALLM-2475). `usage_limit_banner` recognizes the numbered menu
  ("Stop and wait for limit to reset" together with "Switch to usage credits"),
  checks for it on every poll before the claim deadline instead of waiting for
  the full convert timeout, and parses dated reset times (such as
  `Jan 7, 8am (UTC)` or `Jan 7 at 12am`) to sleep until reset when the account
  is not known to be unspent. Time-only resets and unspent accounts keep the
  AB-4996 backoff schedule.
- autobahn-server, autobahn-client: an Accounts page, `/accounts` (and
  `/accounts.json`), linked from `/leads`, shows each client's
  subscriptions with their thresholds and quota standing (AB-5349): a state
  badge (running, paused, unlimited, unknown) and its reason, a bar of used
  against allowed against 100%, the share, pacing and phase, the burn
  window, the reset and the reading's age, and the workers and lead
  projects that route to it. A row whose client has not been seen for 5
  minutes, whose window has reset since the reading, or whose reading is
  over 15 minutes old is marked stale, with the reason beside the badge
  and why the last read failed ("reading older than 15 min: login
  expired"). The client's leads round sends the summary in
  `register_client` as `budget`, built from the budget reading the round
  already made and the service's own cache, and registers again when it
  changes; it reads no usage for it. A `dispatch` from an agent session
  runs in another process with its own cache, so a subscription that only
  such workers use often reads "not read yet" (AB-6305). It carries config
  keys, shares and percentages only, never a token, a credentials or
  profile path, an account email or an error's text: why a usage is not
  read is a fixed reason (`not_signed_in`, `expired`, `unreadable`,
  `no_answer`, `no_reader`, `not_read`). A name out of bounds leaves out
  that route or entry, not the summary, and `left_out` counts what was
  left out. The server validates it (at most 32 subscriptions, 32 KiB)
  and `list_clients` returns it only to the client's owner and to an
  admin, not to a job's worker token or a held actor; for anyone else the
  field is absent. A stored summary the server cannot read is logged and
  shown as "budget unreadable". With web sign-in, `/accounts` shows only
  the signed-in person's clients, or all to an admin. An older server
  ignores the field and an older client sends none. Migration 0040 adds
  `clients.budget`. To go back, stop the service, then run on the
  database as root with sqlite3 and install the previous version:

  ```sql
  BEGIN;
  ALTER TABLE clients DROP COLUMN budget;
  DELETE FROM _sqlx_migrations WHERE version = 40;
  COMMIT;
  ```
- autobahn-client: a queued job whose token the server refuses (401) says
  so (AB-4852). Its lease check on leaving the queue adds one warning,
  "the server refused the token for the queue's lease check (HTTP 401)",
  however many checks are refused. Since the job keeps the token it was
  dispatched with, the warning says where the token is corrected and to
  cancel the job and dispatch the task again once its lease has ended. The
  job still waits; the warning goes when the server answers again or the
  job ends. A kept release whose lease check gets a 401 says that the
  token was refused, not that the server did not respond. A worker with
  both `token` and `token_env` is told to correct `token`, the one it
  uses. Advice that names a variable adds that the installed service needs
  `service install` again with the same options, in a shell that has every
  token, since it reads its variables from the env file that writes. No
  message holds a token.
- autobahn-client: a spent subscription with `automatic_share = 1` no
  longer churns lead launches (AB-4996). The budget reads the usage at a
  share of 1 too, and pauses automatic work once the account's weekly
  limit is used up (100%), until the reset, also for an account with paid
  extra usage; the notice and the budget line name the account and its
  reset, and a dispatch warns. Under 100% or for a vendor with no usage
  reader, a share of 1 is not paused, as before. With the usage unreadable
  it is not paused either, and the notice, the budget line and a dispatch's
  warning now say why it could not be read. At every share, a cached
  reading that names no reset serves failed reads for one hour, not for
  good. A lead killed at the claim deadline whose pane shows Claude Code's
  own usage-limit line records a death that names the subscription's limit
  instead of the missing MCP tools. Such a death does not count toward the
  keeps-dying halt but backs off on a count of its own, and from the second
  in a row a `usage-limit` notice names the subscription. From the fifth in
  a row it counts after all if the account reads under 90% of its weekly
  limit, so a lead that only prints the line still reaches the halt.
  `autobahn-client leads` prints why and until when a launch is backed off,
  while it is.
- client tests: `AUTOBAHN_TEST_REQUIRE_SANDBOX_RUN`, `AUTOBAHN_TEST_SYSTEMD`
  and `AUTOBAHN_TEST_LAUNCHSERVICES` now reach the tests that read them;
  the test hygiene scrub removed them, so a sandbox or systemd test could
  skip with the variable set and pass (AB-5451). A skipped sandbox or
  systemd test prints `test skipped: <test>: <reason>`, also in a plain
  `cargo test` run.
- skills (au 0.4.37), docs: wording left from the AB-3995 and AB-3694
  reviews (AB-4160). `lead-suspend`'s "Ready-aged" template and
  docs/design.md name every outcome of a ready-aged task's triage that
  `lead-resume/references/unattended.md` names, in its order: released,
  dispatched, asked, moved to `backlog`, or left `ready` over the worker
  budget; the 0.1.37 entry named only three. Only the full task row carries
  `in_progress_from` (`TaskBrief` and `TaskAck` do not), and a task a dead
  job claimed from `backlog` goes to `ready` after the break and after a
  failed worker; only a job that never started returns it to `backlog`.
- autobahn-server: the two values the stage of a task at a past time needs
  are recorded (AB-4043; `docs/pipeline.md` section 3.2). Every
  `task_released` event has `blocked_on`, the value the release left:
  `external` for a parked experiment task, else null. Migration 0039 adds
  `group_jobs.ended_at`, set when a slot first leaves `planned` or
  `claimed` for `ended`, `canceled` or `replaced` (a release, a handoff or
  an attempt of its job, or `add_group_jobs` with `replaces`), and kept
  when an ended or canceled slot is replaced or its group is reopened. The
  migration fills it for the slots already ended, canceled or replaced:
  the creation time of the slot job's attempt, else the group's
  `updated_at` or the slot's `claimed_at`, whichever is later. `get_task`
  and `catch_up` return the new key in the event's data; no tool returns
  `ended_at`. To go back, stop the service, then run on the database as
  root with sqlite3 and install the previous version:

  ```sql
  BEGIN;
  ALTER TABLE group_jobs DROP COLUMN ended_at;
  DELETE FROM _sqlx_migrations WHERE version = 39;
  COMMIT;
  ```
- autobahn-server: Accept and Decline of a proposed task from the web UI
  (AB-5906), on each proposed task of `/inbox` and on the task's own page,
  for a signed-in person whose actor has `can_accept` and is not held.
  Accept takes a target state (`backlog` or `ready`) and an optional
  priority; Decline takes a one-line reason, recorded as a `progress` note
  just before the decline, as a lead's `log_progress` and `update_task`
  record it. Both send the `updated_at` the page read; a task that changed
  since is refused with a 409 that carries the task as it is now, which the
  page shows. New routes `POST /api/tasks/{ref}/accept` and `/decline`
  take only a web sign-in session; every bearer token (a person's, an
  agent's, an answer token, a role's or a job's) gets 403 there. They call
  `Service::accept_task` and `Service::update_task`, the MCP tools' own
  functions; `update_task` gains `TaskPatch::decline`, which refuses a task
  that is not proposed or changed since it was read. The reason is at most
  500 characters, with no control characters or line separators. A task in
  a project the UI hides is answered as a missing one; a research flag (the
  `research-flag` label) and a task already done or canceled are refused,
  and their pages show no controls. `inbox.json` gains `auth.can_accept`,
  `items[].updated_at` and `items[].research_flag`. The task page links its
  first script, `web/src/task-intake.ts`.
- autobahn-client: the credentials task's action (AB-4449). When someone
  closed the task by hand and the login still fails, the client opens
  another the next round. Before, its ask was refused every round and the
  inbox showed nothing. When the login passes and withdrawing the action
  gets no answer, the task stays open until a later round withdraws it; a
  withdrawal the server refuses still lets the task close.
- autobahn-client: tests only (AB-5680). `tests/dispatch.rs` waits for a
  job through one helper, `wait_job`, with one limit of 600 s instead of
  30 to 300 s per test; it returns as soon as the job ends. A sandboxed
  job's end took over 60 s at a load of about 100, almost all of it in
  starting each sandboxed git command with a ruleset of one rule per
  `/tmp` entry (`docs/journal/2027-01-01-sandboxed-job-wait.md`).
- autobahn-client: notices and `leads` rows no longer stay once leads are
  off (AB-4676). A service that has registered clears the `credentials` and
  `credentials-expiring` notices in its next round after `[leads]` goes off
  (or when no enabled project is led with claude); the credentials task and
  its question are left as they are. `leads` shows the row "the day's last
  launch is kept for new demand" only while `[leads]` is on and the project
  is listed, enabled and not disabled by the owner, and the row goes when
  the project's leads are turned off on the server. The reserve keeps its
  "since" time across a restart, and its hourly log line keeps its count
  when another gate's wait comes between reserved passes. With a huge
  `stale_demand_minutes` the log says the suppression does not expire,
  rather than print a number as its expiry.
- autobahn-server: `autobahn-admin token-revoke --when-idle[=<duration>]`
  and `token-list --holders`, to finish a token rotation (AB-4965;
  docs/agents.md "Tokens", "Rotating a token"). `--when-idle` (with `--id`,
  `--label` or the token) revokes only a token whose last use, or creation
  if never used, is at least the duration old (default 30 minutes, at least
  5), in one write transaction; otherwise it revokes nothing, prints when
  the token was last used and what holds it, and exits with status 3.
  `--holders` lists each active token with how long it has been idle and
  the lead sessions and jobs whose lease it took or extended in the last 30
  minutes and that still hold it, or `none`. Neither prints a token.
  Migration 0038 adds `token_leases`, written in each transaction that sets
  or extends a lead lease or a task lease. To go back, stop the service,
  then run on the database as root with sqlite3 and install the previous
  version:

  ```sql
  BEGIN;
  DROP TABLE token_leases;
  DELETE FROM _sqlx_migrations WHERE version = 38;
  COMMIT;
  ```
- autobahn-client: gc's check of a sandboxed job's own clone (AB-5491). A
  `.DS_Store` under `refs/heads` or `refs/tags`, which the macOS Finder can
  leave, no longer keeps the clone past every retention; git skips it too.
  A ref file with a name git refuses (`a..b`, a part that starts with a dot)
  now keeps the clone, as git skips it and would not count its commit. The
  clone is made with `git init --ref-format=files`, so a user's
  `init.defaultRefFormat=reftable` no longer keeps every clone past its
  retention; a git before 2.45, which has no such option, gets a plain
  `init`.

## 0.1.39 - 2027-01-01

- Skills (au 0.4.36): a worker on a task that comes from research is
  pointed at `search_papers` and `get_paper` (AB-5972), now that the server
  release with them (0.1.38, AB-5856) is deployed. The `autobahn` skill's
  "A task that comes from research" gains a third step, `search_papers` with
  the mechanism terms for sibling papers and `get_paper` for the cited
  paper's full text when the doc's summary is not enough, and both tools
  join its tool table. The reading-task template's `## Research` section
  gains a bullet naming them.
- autobahn-server, autobahn-client: the dispatch prompt says when an
  earlier attempt was rejected, and `search_knowledge` hits carry the
  attempt's verdict (AB-5332; AB doc `research/ab-1468-exposure-channels`,
  channels 1, 2, 7 and 8). The task's current handoff, as `claim_task` and
  `get_task` return it, has `review`: the newest review of the attempt it
  belongs to, counting only reviews by a trusted actor with `can_accept` on.
  That is the attempt tied to it, or for a handoff tied to none (a lead's
  send-back) or to a failed or parked attempt with no such review, the attempt
  of the handoff before it. `review` has `own`, the attempt's commit, the
  verdict, the findings and the unsupported claims (at most 20 of each, each
  text cut at 2,000 characters, with the number left out). When it is a
  reject, the prompt says so before the handoff and lists them, in at most
  16 KiB. It says that the worktree's code is that attempt's when the handoff
  names the attempt's commit; for another commit it says that the code may or
  may not include it and how to check. A handoff hit of `search_knowledge`
  that is an attempt's own, and a review hit, have `verdict` (`accept` or
  `reject`) from the same reviews. A prompt with no rejected attempt is
  unchanged, and so is one built from a server that does not send `review`;
  the prompt template version changes.
- researcher 0.9.12: `serve --token-file <path>` (env
  `RESEARCHER_API_TOKEN_FILE`) requires a bearer token on the JSON API
  (AB-6235). Every `/api/v1` route but `/api/v1/health` answers `401` with
  the code `unauthorized` unless the request sends
  `Authorization: Bearer <token>`, before the method or route is checked.
  `/stream` and the HTML pages stay open. Without the flag the API is open
  as before.
- autobahn-server: `serve --researcher-token-file <path>` (env
  `AUTOBAHN_RESEARCHER_TOKEN_FILE`) sends the token in that file to the
  researcher of `--researcher-url`, for `search_papers`, `get_paper` and the
  `/research` pages (AB-6235). The file must be mode 0600 and hold one
  value. A researcher that answers `401` makes the tools fail with
  `researcher_unauthorized`; no tool output or error holds the token. Set
  the server's token before the researcher's.

## 0.1.38 - 2027-01-01

- autobahn-server: a fleet-wide pipeline page, `/pipeline`, and
  `/pipeline.json` (AB-4046; `docs/pipeline.md` section 4). One row per
  project the UI shows, with its open tasks counted by stage as `/p/KEY`
  counts them (needs you, blocked, inbox, backlog, research, ready,
  development, measuring, review, merge), each count linking to
  `/p/KEY?stage=`, and the tasks done in the period (`?days=`). Under each
  project, the tasks that wait on you, are measuring, in review, to merge
  or under development, 20 per stage with "+N more". The tasks are read in
  one query across the projects, without their body and acceptance text.
  "Pipeline" is in the nav; hidden projects are left out, as on `/`.
- autobahn-server, skills (au 0.4.35): a `ready_dispatch` in `lead_demand`
  dates from the latest of the lead handoff doc, the task's last update and
  the end of its newest attempt group, as `ready_aged` does since AB-4157
  (AB-4462). Abandoning a group before any slot was claimed does not update
  the task, so a task named in Next dispatches that such a group left
  `ready` kept a `since` from before the lead's clean end, and the client
  filtered it out. `lead-resume/references/unattended.md` says a task a lead
  left `ready` is demand again once it is updated or an attempt group of it
  ends. It and `lead-suspend` also say that the client exits a lead that
  wrote its handoff after its lease expired (AB-4334).
- autobahn-server: `/activity` reads as a feed (AB-4430;
  `docs/web-ui-redesign.md` sections 4.6 and 4.2 item 7). Each event shows
  its age and its one-line summary, with the JSON in a closed `<details>`;
  events group under `Today`, `Yesterday` and the date (UTC). The window is
  offered as links, `6 h · 24 h · 3 d · 7 d · 30 d`, the current one bold.
  `?project=KEY` narrows the feed on the server, as on `/usage`: a project
  select, `project: KEY ✕` to clear it, and a note for an unknown or hidden
  key, which lists no event. The recent memory activations (last 14 days)
  are listed after the events, under `?project=KEY` only that project's;
  they stay on `/` until the overview is slimmed. `/activity.json` gains
  `window_links`, `project_filter`, `project_note`, `project_clear_href`,
  `project_keys`, `memory_activations` and, per item, `at_age` and `day`.
  `/p/KEY` lists its last 5 events (was 20) as summaries with ages, the
  JSON in a `<details>`, and links `/activity?project=KEY`; its data gains
  `events[].at_age` and `activity_href`.
- autobahn-server, autobahn-client, skills (au 0.4.34): an unattended lead
  may release, on the owner's answer or by a per-project grant (AB-5490).
  `lead-resume/references/unattended.md` gains "Releasing": with
  `lead.allow_release` false (the default), an owner's yes to a release
  question on the release task, carrying the version, the commit it was
  asked at and the content since the last tag, lets the lead carry the
  release out by the repository's own procedure (release PR, recorded
  review, pinned merge, tag, tag check), recording each action on the task.
  With `allow_release` true no question is needed, except for a task that
  names no version or that an unattended lead or a worker filed, promoted
  or gave its version. Publishing to a registry, by command or by CI, stays
  the owner's; a step needing a machine the lead lacks is asked for by
  name, and holds the merge or the tag when it comes before them. An answer
  is stale once the default branch moves past the asked commit, the version
  changes, or an agent answered it. The release PR needs a fresh reviewer's
  accepting review and green CI, and a release that stops half way is
  finished or reported, never redone.
  `update_project` takes `lead: {allow_release: bool}`, refused for a held
  actor as `allow_merge` is; `get_project`, `list_projects` and
  `lead_demand`'s `settings` return it, and the client parses it. An older
  client that leaves the field out keeps the stored value; a server before
  it sends none, which the client and the skill read as false. Migration
  0037 adds `projects.lead_allow_release`, default 0. To go back, stop the
  service, then run on the database as root with sqlite3 and install the
  previous version:

  ```sql
  BEGIN;
  ALTER TABLE projects DROP COLUMN lead_allow_release;
  DELETE FROM _sqlx_migrations WHERE version = 37;
  COMMIT;
  ```
- autobahn-client: the job-tree check covers what git follows from a linked
  worktree's registered git directory (AB-5865). `git::job_tree_git_dir`
  requires its `commondir` to name the shared repository and refuses a
  symlink, a hard link, a FIFO or a device in it (`.lock` names aside;
  `modules` is not walked), and a reftable `tables.list` that names a table
  outside its directory. A `HEAD` symlink that `core.preferSymlinkRefs` made
  and the socket of git's fsmonitor daemon pass. Every site that runs git in
  an unsandboxed job's tree gets it. `complete` runs `git worktree remove
  --force` after its own status in the checked directories, so git runs no
  second, unpinned status in the tree. A clean tree with a submodule checked
  out is still kept, also when the submodule's path is not UTF-8, with the
  warning "... which removing the worktree would remove". gc finds changes in
  a submodule at such a path too.
- Skills (au 0.4.32): reviewers check where a test's expected values
  come from (AB-4298; AB doc `research/ab-3711-fault-enforcing-tests`).
  `delegate` section 2 step 3 and `references/review-t1.md` step 2: trace
  each asserted value of an added or changed test to the task body, the
  acceptance criteria, a project doc or a hand derivation, tests that
  expect an error first; a value only the new code supports is a finding,
  blocking when it contradicts the task text, else a question to the
  worker. An edited or deleted test that existed at the base is checked
  against the task body, and the handoff should say why it changed.
- autobahn-server: the inbox is the owner's queue, and leads have their own
  page, `/leads` (AB-4429; `docs/web-ui-redesign.md` sections 4.3 and 4.4).
  `/inbox` drops its intro paragraphs and the Leads section. Above the first
  question it shows one line for how this browser answers: `Signed in as NAME ·
  Sign out`, `Answering is off: not signed in. Sign in.`, or `Answering is off:
  no answer token in this browser. Set one.`; in the two "off" modes the
  question forms and the "Waiting on you" buttons are disabled. With nothing to
  answer, only the signed-in line shows, so `Sign out` is always there. A token
  set or forgotten in another tab takes effect without a reload. Alerts and
  failed notifications become one "Problems" section, shown only when there is
  one. Proposed tasks read Task, Title, Project, By, Age and a `view` link.
  `/inbox/token` shows each sign-in mode on its own, with the token how-to in a
  closed `<details>`. `/leads` and `/leads.json` list each project's lead
  grouped by state (needs a lead, held, expired, off, quiet) with its holder,
  expiry, demand and oldest demand as ages, and the registered clients with
  their projects, tags, last seen and state. The navigation links it.
  `/inbox.json` keeps its `leads` field and adds `items[].created_age`.
- researcher: a lead can revise a research flag's recorded answer (AB-4309). A
  progress note with the reason, then a label edit that swaps `relevant` and
  `not-relevant` and adds `verdict-revised`. `match feedback` searches each
  project with recorded answers for that label (full tasks, for `updated_at`),
  reads each such task changed since its answer, and replaces the `feedback` row
  with the new verdict, the note as its reason and the lead as its source (new
  write op `feedback.revise`). A run costs one search per such project plus one
  `get_task` per revised task changed since its answer; a revised task changed
  again later is read every run, and once a merged project has a task with the
  label, its recorded tasks are each read every run for their current refs. Once
  a flag carries the label, a later accept or decline is read too. Rows recorded
  under a renamed or merged project's old key are matched to their tasks. The
  first answer stays in the task's history. The summary counts `answers
  revised`. A shared task's revision changes only its holder's row; a linked
  profile still has no row. Web answers and `missing` rows are not revised. No
  autobahn-server change and no schema change. Deploy `match feedback` and
  `serve` together: an older `serve` refuses `feedback.revise`, and that run
  exits 1 and tries again next time. The `research` skill documents the revision
  (autobahn-skills 0.4.33).
- autobahn-server: two MCP tools read the researcher's arXiv corpus
  mid-task (AB-5856). `search_papers` searches titles and abstracts and
  returns ranked hits with id, title, abstract snippet, categories,
  submission time and arxiv.org link (`k` up to 25, `category`, `since`).
  `get_paper` returns a paper's text in parts of at most 50,000
  characters, with `next_offset` for the next part; the researcher fetches
  and extracts the PDF the first time. Both use the researcher of
  `--researcher-url`, which needs researcher 0.9.11 with `--mirror` for
  full text. A failure is a tool error that starts with a code naming the
  cause, such as `not_in_bucket`, `extraction_failed`, `busy`,
  `researcher_unavailable` or `not_configured`.
- autobahn-server: the task page `/t/{ref}` shows its metadata as one
  line and its usage as one line (AB-4427; `docs/web-ui-redesign.md`
  section 4.5 items 2-3). The Created by / Updated / Workstream / Assignee
  / Lease table becomes `created by alice 3 d ago · updated 26 h ago · ws
  obs · assignee alice/pi · lease alice/pi, expires in 20 min`, each time
  an age in a `<time datetime>`. Usage reads `2 rounds · $4.50 (1 of 2
  records costed)` (", accepted" after the rounds once an attempt is
  accepted; "no usage recorded" or "cost unknown" otherwise), with links
  to the attempts and the project's spend; the per-kind table and the
  counting note are in a closed `<details class="method">`, and the
  Rounds / Accepted table is gone.
- researcher: `serve` searches titles and abstracts and returns a paper's
  full text (AB-5854). `GET /api/v1/papers/search?q=...` ranks the
  matches in a new FTS5 index, `papers_fts`, by bm25 and returns each
  hit's id, title, a snippet of the abstract with the matches marked
  `**`, its categories, its submission time and its arxiv.org link.
  `k`, `category`, `since` and `until` filter the results, and FTS5
  syntax in `q` is treated as words. `GET /api/v1/papers/<id>/text`
  returns the paper's text page by page. The first time a paper is asked
  for, `serve` mirrors that one PDF into `serve --mirror` (or
  `RESEARCHER_MIRROR`, which `researcher-serve.service` now reads from
  `/etc/researcher/mirror.env`), extracts it with pdftotext and records it
  in `pdfs` and `texts`. It does this one paper at a time and never in
  bulk. A missing object is `404 not_in_bucket` and a failed extraction
  is `422 extraction_failed`. Schema 13: the migration builds the index
  under the write lock, which took 550 s for a 777 MB index on a
  synthetic corpus of 1.09M papers, so migrate with the timers stopped
  (crate README). researcher goes to 0.9.11.
- autobahn-client: dispatch checks that the task's latest handoff's commit
  was pushed to the handoff's repository before the job starts (AB-4705).
  Only a branch the remote has now counts: a remote-tracking ref of a
  deleted branch, or a reflog entry, may come from another repository the
  remote pointed at. A commit that is not in the checkout, or whose history
  shares nothing with the repository's live branches, is refused, and the
  error names the handoff, the commit and the repository and says what to
  do. A commit on no live branch whose history meets one (a branch deleted
  after a squash merge, a force-pushed branch, or a commit pushed only to a
  fork), one in a shallow clone, or one on a remote with no branches starts
  with a warning. The fetch uses its own refspec, so a repository's custom
  or single-branch refspec no longer matters, and a handoff whose branch
  was deleted on the remote no longer fails at the fetch. A fetch that
  fails because another one moved a ref is run once more. An attempt group
  gets the same check when it is made, unless its `base` is another commit,
  and keeps the warning for `job_status` and its jobs; a `no_push` job's
  result is ignored.
- Skills (au 0.4.31): a task that comes from research starts from the
  research (AB-5855). The `autobahn` skill's "A task that comes from
  research": when the body or a linked doc cites a `research/<ref>-<slug>`
  doc or an arXiv id, `read_doc` it before designing and start from its
  "What to try" section, and `search_knowledge` with the paper's mechanism
  terms, not the task title; a design that departs from the doc says why in
  the handoff. `delegate` step 2: a dispatched research-derived task names
  its doc and arXiv id in the body, since a worker may run with
  `--no-skills`, and for a worker without the autobahn MCP tools (pi,
  `--no-mcp`) pastes the doc's "What to try" section. The `research`
  skill and its reading-task template: each filed task's body has a
  `## Research` section with the doc path and the arXiv id.
- client: a lead session whose lead lease expired before it suspended is
  exited and reaped on the next poll, not after the idle wind-down and
  `suspend_grace_minutes` (AB-4334). Its `release_lead` was refused, so
  the leads service took it for a lead that had not suspended and held
  its slot for up to 45 minutes. Now a session that sits idle at its
  prompt, whose lease expired with nobody holding it since, and that
  wrote a `handoffs/lead-*` doc at or after the expiry gets `/exit`, and
  its end is clean, dated the second after the doc; so is such a session
  whose CLI exits with status 0 before a poll sees it idle. A session that
  holds its lease, was taken over or wrote its only doc before the expiry
  is still left to the idle rule, and one that claims its lease again
  after the `/exit` is watched as a lead again. The service does not
  renew the lease itself: the lead-usage recorder does (AB-4294).
- autobahn-server: the web usage page `/usage` is the spend page
  (AB-4426; `docs/web-ui-redesign.md` sections 4.2 item 6 and 4.7). It
  gains the three heatmaps (they stay on `/` until the overview is
  slimmed) and `?project=KEY`, which narrows the page, its heatmaps and
  its scorecard to that project, names the filter as `project: KEY ✕`
  with a link that clears it, keeps it in the period and JSON links, and
  offers a project select. An unknown or hidden key shows a note and
  lists no project. Every note on how the figures are counted (cost,
  what is not counted, unattributed lead, task spend, cost coverage, the
  heatmap legend and the scorecard's method) is said once, in a closed
  "How these numbers are counted" `<details>` under the heading; the
  By-project and Top-tasks cells show the dollar value, with the share
  of records with a recorded cost as the cell's title. The project page
  `/p/{KEY}`'s usage section is one line, `Spend 30 d: $X · N attempts ·
  N reviews · N lead windows`, linking to `/usage?project=KEY`; its
  chart, tables, heatmaps and notes are gone, and the period links move
  under the pipeline's done count, which they also set. Its data carries
  `usage` as that line (`days`, `total`, the three counts and `href`) in
  place of the report, and no `heatmaps`. `/p/{KEY}/usage.json` is
  unchanged. A repeated `?project=` answers 400. The task page's usage
  section links the project's spend to `/usage?project=KEY` alone.
- researcher: when two profiles post to one autobahn project and both flag a
  paper, `match post` creates one task, also when the first profile's
  `create_task` response was lost or its run stopped halfway. The second
  profile's `posted` row is kind `link:<profile>` with no `task_ref`
  (`posted.link`), the task gets a progress note naming the second profile,
  and a stronger verdict raises it. A task autobahn reports gone does not
  hold the paper. A second profile on its first attempt that finds no task
  while another profile's row with no ref is under 30 minutes old creates
  none and is tried again 30 minutes later, since that `create_task` may
  still commit. The summary counts `linked` and waiting pairs, and
  `--dry-run` counts `link` and `wait` apart from `create`, also for two new
  flags of one paper in one run (AB-5484). Pairs already posted twice are
  unchanged.
- autobahn-server: a periodic stuck-state scan (AB-4879;
  `docs/stuck-scan.md`). `serve` runs it every `--stuck-scan-minutes` (default
  5; 0 turns it off) over every active project, with four detectors that read
  tracker state only: `demand_unserved` (lead demand needed for 2 hours, filed
  once no lead has run for 2 hours while a capable client is alive),
  `ready_undemanded` (a ready, unheld task for 6 hours in a lead-enabled
  project, filed while it has no demand and no lead runs), `attempt_untouched`
  (a task's newest attempt unreviewed and untouched past the job's own events
  for 12 hours) and `group_idle` (an open attempt group with no job running
  and no activity for 30 minutes; a claimed slot whose task has been unheld
  for 12 hours counts as not running). The last two are filed once no lead has
  run for their threshold, or once they have matched for three thresholds.
  `--stuck-threshold DETECTOR=MINUTES` overrides a threshold. A finding stays
  open while its subject matches, whatever leads do, and clears when it does
  not; one that matches again from a later start is cleared and filed anew
  (`demand_unserved` only for demand that began after it was filed, so a
  backlog finished task by task is pushed once). Each scan records one
  `stuck_found` and one `stuck_cleared` event per project, on the project,
  never on a task, and queues one `lead_alert` push per project for the
  findings not pushed yet, linking to `/activity`, in the transaction that
  marks them pushed. A project's first successful scan files what it finds
  quietly (no push), and so does a shape seen again with the same start that
  was pushed or quiet before (after a silence is lifted or a project merge).
  Editing a task, or claiming and releasing it, is a new start and can be
  pushed again. A merge carries the source's silences to the destination,
  where they cover the whole project. A project whose detectors fail is logged
  and counted, and the scan goes on. The scan changes no task. New MCP tools
  `stuck_findings` (the last scan, open findings, silences; the counts over
  every project only for an admin) and `stuck_silence` (silence one detector
  for a project, with a reason; refused for a held actor and a job's worker),
  the route `GET /api/stuck`, and the command `autobahn-server stuck`.
  Migration 0036 adds `stuck_findings`, `stuck_silences`, `stuck_scans` and
  `stuck_scanned_projects`.
  To roll it back without restoring a backup, stop the server and run:

  ```sql
  DROP TABLE stuck_scanned_projects;
  DROP TABLE stuck_scans;
  DROP TABLE stuck_silences;
  DROP INDEX stuck_findings_subject;
  DROP INDEX stuck_findings_project;
  DROP INDEX stuck_findings_open;
  DROP TABLE stuck_findings;
  DELETE FROM _sqlx_migrations WHERE version = 36;
  ```
- autobahn-server: every recorded event has a one-line summary in words
  (`event_summary`; `docs/web-ui-redesign.md` rule L6, AB-4425): "claimed
  for 120 min, from ready", "released to review", "question #q1 asked (2
  options, recommends keep)"; a kind with no summary of its own reads as its
  name in words. The task page's History shows it, with the event's JSON in
  a `<details>` on the row instead of a Data column. The event rows of
  `/activity.json` and of the `/p/{KEY}` page data carry it in a new field
  `summary`.
- autobahn-server: the web project page `/p/{KEY}` opens on a pipeline
  view of its tasks by derived stage (AB-4045; `docs/pipeline.md` section
  4): a Waiting band ("Needs you" — tasks waiting for a person and every
  task with an open owner question, closed ones too — then "Blocked")
  above a strip of inbox, backlog, research, ready, development,
  measuring, review and merge, each with 20 rows and a "+N more" link to
  `?stage=`, and a count of tasks done in the period. A task with only
  the `needs-owner` label is not listed, only counted as needing
  conversion. The board is at `?view=board`; a URL with `?state=` or
  `?proposed=` and no `?view=` still opens the board, so existing links
  keep working. An unknown `?view=` or `?stage=` shows a note. The
  workstream label on a task page and the workstream legend on the
  pipeline now open the pipeline filtered to that workstream, not the
  board; the legend under `?view=board` and the board's cards keep to the
  board.
- autobahn-client: the leads' `lead tools` preflight reads the
  `projects` entry Claude Code uses (AB-5290): for a linked git worktree
  the main checkout's only, for a worktree of a bare repository the bare
  directory's, for a subdirectory of a checkout the root's. The key's
  `.claude/settings.local.json` is read after the repo's own, except for a
  bare repository or the home folder, as in the CLI. A server in
  `deniedMcpServers`, or a `.mcp.json` server in `disabledMcpjsonServers`,
  counts as off. A disabled or denied server and a plugin set to `false`
  are reported as such, with the file and the project key, instead of as
  missing. An unrelated project entry such as `"mcpServers": []` no longer
  fails the global config, and a disabled project gets no `lead-tools`
  notice.
- autobahn-client: a dispatch refused because no remote of the checkout
  fetches from the repository of the task's latest handoff names the
  handoff (id, author, time), its repository and the project's, and says
  how to fix it: dispatch from a checkout of that repository, or record a
  corrected handoff (`claim_task`, `write_handoff` with the right
  `code.repo`, no `code.branch` and the old body copied over,
  `release_task`) (AB-188). A handoff whose repository is none of the
  project's (`repo` or `repos`, compared after normalizing) still
  dispatches when a remote fetches from it, with a warning in the job's
  `warnings` whose fix starts with `cancel_job` for the job. Attempt groups
  get the same refusal and a warning whose fix starts with abandoning the
  group; a group job that cannot look up the project's repositories starts
  without the check, with a note in its `warnings`.
- autobahn-client: on a logged-in macOS profile, automatic leads no
  longer stop with "subscription <name>'s weekly usage could not be read:
  the token in the credentials file <profile>/.credentials.json expired"
  when the profile also holds a stale `.credentials.json` (AB-5862). The
  budget read used the file whenever it existed and looked at the keychain
  only when it did not, so an expired file hid the keychain item the CLI
  keeps its login in, and the leads loop launched no unattended lead on
  that subscription. Affected: 0.1.37, and earlier builds with the
  keychain read of AB-3693 (one such client reported 0.1.36). On macOS the
  read now takes the file and the profile's keychain item, uses the one
  whose access token has not expired (the later expiry when both are
  live), and when neither is live names both in the error. That error no
  longer says an interactive session refreshes the file when a keychain
  item exists: it says the CLI keeps its login in the item and a file it
  no longer writes can be removed. A configured `credentials` file of
  another name alone decides unless `keychain_service` is set, since it
  may be another account's login. The keychain lookup runs off the async
  runtime and is stopped after 8 seconds, so a keychain dialog holds up a
  round of the leads loop, `leads`, `leads check` or the dispatch of a job
  billed to a subscription by at most that per lookup; a live file then
  still serves, with one warning in the log. A 401 and a failed lookup give
  advice that fits the source. On macOS the launch preflight no longer blocks
  every lead on a present file that is expired, has no token or does not parse,
  and raises no "expires soon" owner task for one: it reports the file as not
  checked and says it may be stale and can be removed. A Mac whose only login is
  an expired file is therefore no longer stopped by the preflight. The budget
  read stops it only when a `[leads]` subscription with `automatic_share` below
  1 is set and the service holds no reading of the current weekly window;
  otherwise the lead launches and fails to sign in, and the death backoff and
  owner question apply. Linux reads the file alone, and its messages and
  preflight are unchanged. `leads check`'s credentials line still reads only the
  file, and on macOS says the keychain is not read by it; the budget line names
  the source the token came from.
- A role-parked task is no longer resumed or dispatched with no role after a
  later handoff (AB-4670). A handoff with no role that repeats or changes the
  park lines, written by a lead or by a worker running under its own token, no
  longer lets the resume pass start the task with no role: the pass looks back
  over the task's handoffs (up to 100, `list_handoffs`' most) for the newest one
  a role job parked, on any ids, and refuses as for a role that cannot be used,
  with a note naming both handoffs (a new `RoleMissing` outcome; exit status 1;
  no try counted). A full window of 100 with neither a role job's park nor a
  drop is refused too. `dispatch` with no role refuses such a task before its
  claim, naming the role; an `experiment` task with a full window is refused the
  same way, and a new group dispatch is refused before `create_group`, so it
  leaves no open group. The role lasts until it is dropped, also after the resumed job
  has finished. To let the role go on purpose, a trusted actor that may accept
  tasks writes a handoff, with no job token, with the line `autobahn-role:
  none`; the server stores it as `drops_role` (`list_handoffs` returns it), and
  for a held actor, a worker actor or a job the line is text, as it is in a
  handoff the server composes from another one (`select_attempt`'s). For the
  resume pass to dispatch the task with no role, keep the park lines in that
  handoff. The refusals are the client's, so upgrade every client that resumes
  or dispatches; a new client on a server without 0035 refuses every role-parked
  task with no role, and the drop line has no effect until the server is
  upgraded. `autobahn-client resume --dry-run` now prints the role refusal a
  pass would give. The experiment skill tells the lead to pass `role` when
  dispatching a parked task by hand; autobahn-skills goes to 0.4.30. Migration
  0035 adds `handoffs.drops_role`, default 0, with no backfill. To go back, stop
  the service, then run on the database as root with sqlite3 and install the
  previous version:

  ```sql
  BEGIN;
  ALTER TABLE handoffs DROP COLUMN drops_role;
  DELETE FROM _sqlx_migrations WHERE version = 35;
  COMMIT;
  ```
- autobahn-client: after a clean lead end, a task the suspend's own handoff
  doc lists under Next dispatches starts the next lead after
  `min_gap_minutes` when the ended session was not launched for it
  (AB-4867). lead-suspend writes the doc seconds before it releases, so the
  listing was dated before the end and held for `[leads]
  stale_demand_minutes`. A launch now records the tasks its demand named
  (`launched_for` in `current` and `last_end`), and a listing of one of
  those again is held as before, so a task that waits all day costs no
  more launches at the default `max_sessions_per_day` of 6 (at a cap of 24,
  one more a day for its first listing). A list that changes each session
  starts a lead after each cooldown, up to the cap less one: such a
  listing, like an expired reason, does not take the day's last launch,
  which stays for new demand such as an owner's answer. A record written
  before this counts every task as one the session was launched for. A
  task left in `review` after a clean end
  already launches a lead once that window ends; no `review_aged` option
  was added.
- autobahn-client: the background recorder of a lead session's usage runs
  every 10 minutes instead of 30, and renews the session's lead lease also
  when the session has no new message, by sending `record_lead_usage` with
  no window (AB-4294). A lead whose turn waits for a background reviewer
  makes no call, so its lease expired after 30 minutes. The server refuses
  the renewal once the lease was released, expired or taken over, and the
  recorder ends with the client process. The background renewal stops once
  the latest message of the session and of its subagents is 2 hours old,
  by the messages' timestamps, not the files' modification times, and
  starts again at the next message if the lease is still held, so a lead
  left open does not hold the lease for good. A message stamped after now
  does not count, nor hides the earlier ones. A subagent call the server
  does not answer stops the later subagents but not the session's own
  stream, so a dead server costs two retry budgets at most for each
  session recorded, not one per subagent (a default call that switches
  after `/clear` records two sessions, so four), and the next call records
  what was left.
  `record_lead_usage`'s result gains
  `lease_renewed`. autobahn-skills goes to 0.4.29: lead-resume's "Keeping
  the lease" says what the client renews and its bound; `renew_lead`
  before a merge, `select_attempt` and `dispatch`, after a long wait and on
  `lease_renewed: false` once claimed stays.
- autobahn-server: web sign-in refuses a discovery document whose
  `authorization_endpoint` is not https, as it already did for the token
  endpoint and JWKS. For a loopback http issuer, each of the three endpoints
  must now be https or http on a loopback host; before, none was checked, so
  the client secret could be sent in clear to an http token endpoint on
  another host (AB-4566).
- autobahn-client: the supervisor's git in a job's tree after its worker
  started checks the tree's `.git` from its files first and runs with the
  checked directories set, under the job's sandbox when it has one
  (AB-4850): the finish commit, the side-branch commit, the attempt diff,
  and the progress watcher's and recovery's `HEAD` reads. A tree that fails
  the check gets no commit: the job fails with an error that says nothing
  was committed or pushed and the worker's files are kept in the worktree
  (for the side branch, the job's "side branch push refused" warning says
  so), and the attempt has no diff. The push check's `ls-remote` never
  runs in a sandboxed job's own clone: it runs in the supervisor's own
  repository with a bundle push, else in the shared repository, and in
  the checked tree for an unsandboxed job; for a `no_push` job it runs no
  git. gc checks an unsandboxed job's linked worktree against the shared
  repository of its spec, and, for a tree whose spec is gone, refuses a
  repository inside the job's own directory. Job-tree git runs with
  `GIT_OPTIONAL_LOCKS=0`, so a status that looks into a submodule rewrites
  no index there, and `complete`'s status and `worktree remove` pass
  `--no-optional-locks`. The job end warns when the build output of a
  kept tree was not searched because git cannot run there.
- autobahn-client: gc removes a sandboxed job's kept clone after its
  retention when the remote holds its work (AB-4850). A push from the
  supervisor's own repository does not move the clone's remote-tracking
  refs, so gc counted the pushed commits as on no remote and kept the
  clone past every retention; it now asks the remote, as it did for an
  attempt group's job. The clone's branches and tags count with its
  `HEAD`, except those the shared repository holds for the same object, and
  a clone with a stash, or with a branch, tag or stash ref that cannot be
  read, is kept: these go with the clone when it is removed.
- autobahn-client: S9 recovery, branch cleanup and `complete` check a job
  tree's `.git` before they use it, and gc's git in a sandboxed job's clone
  runs under the job's sandbox (AB-2546). The check reads the files, not
  git: the worktree path must not be a symlink, and `.git` must be a
  sandboxed job's own clone or a linked worktree that the shared repository
  registered for that path. git then runs with `GIT_DIR`, `GIT_WORK_TREE`
  and `GIT_COMMON_DIR` set to the checked directories. S9 removes a
  leftover `index.lock` there with no git. Branch cleanup's `update-ref`
  runs under the job's sandbox, when it has one. A worker that rewrote
  `.git` could make recovery remove another repository's `index.lock`, or
  make branch cleanup detach its HEAD. Now that step is skipped with a
  warning. gc runs no git in an own clone whose sandbox is not known or
  cannot start: it keeps the tree and skips its build output. git in a job
  tree runs with `GIT_NO_LAZY_FETCH=1`.
- autobahn-client: tests only (AB-4316). An audit of every client.toml key,
  switch and environment variable against a test that reaches it through
  the parser (`docs/journal/2026-12-30-config-loader-audit.md`) found 23
  keys that no test parsed with a value it then checked, two copies of the
  config made after the parse with no test from client.toml text (the
  sandboxed worker's copy and the job's spec.json), and environment
  variables no test set: the worker's base allowlist, what `service
  install` captures, and what the sandbox reads from a worker's
  environment. Tests now cover each; five variables and the default
  location of client.toml are left (the journal's "Left to do"). No setting
  is dropped. The
  worker's copy leaves out the `skip_serializing` worker fields
  (`subscription`, `api_credit`, `idle_timeout_minutes`,
  `result_grace_seconds`, `gateway`, `needs_lease`, `autobahn_mcp_servers`),
  which nothing in a worker's client reads; the doc comment now says so.
- autobahn-client: a job supervisor or recovery whose token the server
  refuses (HTTP 401) says so (AB-4042). Before the push, at a release, at
  the side-branch handoff and at recovery's `whoami`, the warning was "the
  server did not respond", which sent the reader looking for a network
  fault. It now reads, for example, "the server refused the token before the
  push (HTTP 401); correct the variable WORKER_TOKEN that client.toml names
  for worker pi-local, and restart the client; the next recovery retries
  (...)". A worker whose token is inline is told to "correct the token
  client.toml gives worker <name>", and a role job to correct the variable
  that `[roles.<role>].token_env` names. The sentence, without the error, is
  kept in `token_refused` in `state.json`, and the job's `supervisor_gone`
  notice adds it; every recovery clears it when it starts. A repeated
  `whoami` refusal leaves one warning. The job is still left to the next
  recovery, as before, so a corrected token lets it finish. An unreachable
  server keeps the old message. No warning or notice holds a token.
- autobahn-client: a lead session's exit status is kept when the service
  stops while it reads the journal for an OOM kill; before, a lead that
  handed off and then failed could be recorded as ended clean. When
  `systemd-run` gives no answer or fails without a message, the lead's pane
  says so, and the log line for a lead outside its own scope also covers
  leads started by an older client (AB-4114).
- autobahn-client: a worker that fails on its own, by exiting with a
  failing status or by being stopped after a failing result, and whose
  last Claude Code result event in its stream (`trajectory_stdout`)
  reports an error, such as a reached model limit, has that text added to
  its job error: `worker exited with exit status: 1: You've hit your limit
  …` (AB-4295). The text is made one line, with control characters removed,
  and cut to 300 characters. `job_status`, the notices and the handoff's
  "did not finish cleanly" line show it. It decides nothing: the API-credit
  guard reads the job error without it, so a job that only quotes the
  credit error does not exhaust the credit.

## 0.1.37 - 2026-12-30

- autobahn-server: `update_task` records `title`, `body` and `acceptance` in
  its `task_updated` event only when the value changes, as it already did for
  `labels` and `workstream` (AB-3909). A caller that resent an unchanged body
  with a label edit on a running job's task made the job's supervisor read a
  re-scope and report a lost lease.
- autobahn-server: task reads carry a derived SDLC stage (AB-4044;
  `docs/pipeline.md`). `get_task`, `search_tasks` and `project_brief`
  return `stage` (one of inbox, backlog, research, ready, development,
  measuring, review, merge, needs-you, blocked, done, canceled — the
  `blocked` stage is narrower than the `blocked` state: a parked
  experiment is `measuring`, a task waiting for a person is `needs-you`)
  and `needs_owner` (an open owner question, or an open task labelled
  `needs-owner`); `get_task` and a full `search_tasks` also return
  `stage_detail`, one line on what the task is doing or waiting on,
  which is presentation, not contract. The fields are derived at read
  time from existing data (`crates/autobahn-server/src/service/stage.rs`)
  and never stored; no behaviour reads them, no tool takes them, and
  other reads omit them. The merge stage ("accepted, unmerged") stays
  shut while the newest dispatched job's attempt is not yet uploaded,
  except for a job its holder released without a handoff, which never
  ran.
- A parked role job is resumed with its role (AB-2258). The experiment
  resume pass (`[resume.projects]`) dispatched a task that a job with a
  factory role had parked again with no role, so the second run used the
  worker's own token. The server now stores the role of the job that wrote
  each handoff (`list_handoffs` returns `role`; migration 0034 adds a
  nullable column, with no backfill), and the pass dispatches the task with
  that role and its own job tokens. When the role cannot be used there (no
  `[roles.<role>]` or `token_env`, the variable unset, or the
  `[resume.projects]` worker not meeting the role's requirements), the task
  is not dispatched at all: it gets one progress note per parked handoff,
  the log a warning per pass, `autobahn-client resume` exits 1, and no try
  is counted, so a client with the token dispatches it. A task parked by a
  job with no role is resumed as before. A client from before this ignores
  the role, so upgrade every client that resumes tasks before you deploy
  roles. To go back, which drops the stored roles, stop the service, then run
  on the database as root with sqlite3 and install the previous version:

  ```sql
  BEGIN;
  ALTER TABLE handoffs DROP COLUMN role;
  DELETE FROM _sqlx_migrations WHERE version = 34;
  COMMIT;
  ```
- The web inbox's "Unstructured" owner-question section is gone, and an
  owner's own to-do is a question the owner ticks off (AB-3986).
  `ask_owner` takes `kind`: `decision` (the default; everything as before)
  or `action` — something only the owner can do, stated as one plain line
  of at most 200 characters (the steps go in `context`), with `options`
  and `recommendation` left out, defaulting to `done` ("Done") and `wont`
  ("Not doing this"), recommending `done`. The kind shows in
  `get_question`, `get_task`, `lead_demand`'s `client_questions` and the
  push notification's payload. The inbox lists an open decision as a
  question card and an open action under "Waiting on you" as one line with
  its answers, context folded, through the same answer path — never
  "answer by editing the task"; a task with both shows each once. A
  labelled task with no open question shows only as a "needs conversion"
  count: lead hygiene debt, not something the owner reads. `/inbox.json`
  drops `unstructured` and adds `waiting`, the open actions (`id`,
  `anchor`, `reference`, `project`, `title`, `action`, `context_html`,
  `options`, `recommendation`, `allow_other`, `asked_by`, `asked`,
  `asked_age`, `client_applied`), and `needs_conversion`, the count of
  open labelled tasks with no open question. The overview badge counts
  open questions per kind ("1 owner decision, 1 owner action" under
  "Needs you", whatever state the task is in) and labelled tasks without one
  as the lead's ("1 to convert" under "With lead"), matching the inbox instead
  of the bare label. The derived `stage` agrees: the label with no open
  question sets `needs_owner` and leaves the task in its own stage, not in
  `needs-you`.
  autobahn-client asks the owner's step on its credentials task as an
  action (`applied_by: "client"`, explicit done/wont options so an older
  server without `kind` files a decision with the same answers), applies
  an answer with a note saying it keeps checking, and withdraws an open
  one when a later check passes and it closes the task. A failed ask, a
  `done` while the login still fails, and a task held by an older client's
  state file are asked again on the same task the next round; a `wont` is
  not asked again. The lead skills
  (delegate, lead-resume, lead-suspend, research) state the contract in a
  sentence and point at "Owner questions" in lead-resume's
  `references/unattended.md`: a decision is `ask_owner`, an owner action
  is `ask_owner` with `kind: "action"`, never the label alone; applying an
  answer that leaves the owner work asks the action first; a dated
  reminder takes no label and goes `blocked` on `external`; a labelled
  task with no open question is converted on sight. autobahn-skills goes
  to 0.4.28.
  Migration 0033 adds `owner_questions.kind` with a `decision` default.
  To go back, stop the service, then run on the database as root with
  sqlite3 and install the previous version:

  ```sql
  BEGIN;
  ALTER TABLE owner_questions DROP COLUMN kind;
  DELETE FROM _sqlx_migrations WHERE version = 33;
  COMMIT;
  ```

- autobahn-server: the web UI signs people in with OpenID Connect instead
  of a pasted answer token, when configured (AB-3948). A new `serve
  --config FILE` (env `AUTOBAHN_SERVER_CONFIG`, not the client's
  `AUTOBAHN_CONFIG`; empty counts as unset) reads a TOML file naming
  `public_origin`, the `[oidc]` provider (issuer, client_id,
  client_secret_file, owned by the user `serve` runs as, mode 0600), an
  optional `[session]` lifetime and state file, and `[[web.users]]`
  entries mapping a verified email to a user's human actor; `serve` warns
  about an entry whose actor names no such user. `GET /api/oidc/login`
  302s to the provider, `GET /api/oidc/callback` finishes the flow
  (authorization code with PKCE, ported from brayniac/bark) and sets an
  `HttpOnly`, `SameSite=Strict`, `Secure` cookie
  (`__Host-autobahn_session`) holding an opaque session id, and `POST
  /api/logout` ends the session; with `[session] state_file` set, sessions
  survive a restart. The session is accepted exactly where an answer token
  is, so the inbox answers as the signed-in person and `owner_answered`
  names them; a non-allowlisted account gets a refusal and no cookie, and
  every cookie-authenticated write, logout included, must carry the page's
  own `Origin`. `public_origin` and the issuer must be https off loopback.
  The inbox and token pages show the signed-in state and a sign-in link
  when the config is set, and delete an answer token stored in the
  browser. Without `--config` nothing else changes: the sign-in routes
  stay unrouted, `/inbox/token` keeps working, the inbox pages' data gains
  `"auth": null` and startup logs that sign-in is off. `Secure` cookies
  need HTTPS at `public_origin`; the front end terminates TLS, not this
  server (README, "Web sign-in").
- autobahn-client: the API-credit guard counts an ended API-billed job of
  a credit-backed worker whose spec names no credit (dispatched before the
  worker got `api_credit`) against the credit that backs the worker now,
  rather than waiting for the cost endpoint; a job the worker ran on a
  subscription is not counted (AB-3983). The `lead-route`, `unsandboxed`,
  `lead-tools`, `preflight` and `launch` notices of a project are cleared
  once it is removed from the config or disabled, or `[leads]` is turned
  off, also when the service starts with `[leads]` off; so are the `host-*`,
  `tmux`, `socket` and lead-login notices then.
- autobahn-client: a lead whose subscription's `profile` is `~/.claude`
  launches with `CLAUDE_CONFIG_DIR` unset again (AB-4113, a regression of
  AB-3041). Set to `~/.claude`, Claude Code reads `~/.claude/.claude.json`
  instead of `~/.claude.json`, so the lead started without the `autobahn`
  MCP servers, could not claim its lease and died at the 3-minute timeout,
  three in a row stopping the project (a stopped project needs
  `autobahn-client leads reset`). The launch now removes the variable
  (also from the leads' tmux server's environment), and the preflight,
  the usage reading and the owner texts treat that profile as the default
  login. The preflight also checks, by name only, that the lead's login
  has the MCP servers `autobahn` and `autobahn-client` and the plugin
  `autobahn-skills@autobahn`; a subscription whose login lacks one is
  skipped by the routing (the `lead-tools` notice and `leads check` name
  the file and what is missing), and with none left nothing launches. A
  second profile needs a login, both servers and the plugin set up in it.
- autobahn-client: the `lead-tools` check now ignores read errors when the
  required MCP servers or plugin are found in another file, skips `null`
  entries under `projects`, checks a git worktree's main checkout and
  ancestor `.mcp.json` files, respects `disabledMcpServers` and repo
  `enabledPlugins: false`, and refreshes the `lead-tools` notice even
  while a lead is running or there is no demand (AB-4148).
- autobahn-server: with web sign-in configured, an issuer spelled
  `HTTPS://` no longer skips the check that the provider's token endpoint
  and JWKS are https; the scheme is compared parsed (AB-4136).
- autobahn-client: an OOM kill of one process in an unattended lead's tmux
  pane no longer ends the whole lead session (AB-3891). tmux puts each pane
  in its own systemd scope, and the user manager's default `OOMPolicy=stop`
  stopped all of it with SIGTERM when the kernel killed a build or test: the
  lead, its MCP client and the job supervisors and workers it had started,
  logged only as "died (exit status 143)". On Linux the pane now runs a
  wrapper that waits for tmux's own scope (at most 10 s, or 2 s where tmux
  asks for none), checks that `systemd-run --user --scope` works in the
  tmux server's environment, and runs the lead's command in a scope of its
  own with `OOMPolicy=continue`, so only the killed process fails. Where it
  does not work the lead runs as before, with a line in the pane. The
  launch does not wait for the wrapper: each round reads which unit the
  pane runs in until it is the lead's own scope, and logs once when it is
  another. On macOS the launch is unchanged. A pane ended by a signal is
  still classified by its exit status alone. A session that dies of an OOM
  kill says so ("systemd stopped its scope after an OOM kill in it",
  "killed by the OOM killer"), read from the journal of its own scope and
  of the unit last read for it, and an earlier OOM kill the lead survived
  is noted after the real reason, in the log and in `leads list`, which now
  shows the reason for every death. `leads check` says what a launch does.
- autobahn-client: adding slots to a group no longer erases its `stopped`
  marker before the scope check (AB-3982). `add_slots` cleared the stop once
  the server had the slots, then started the group's lowest planned slot,
  which can belong to a worker off an unattended lead's subscription; the
  refusal left the genuine stop gone. The stop is now cleared in
  `start_slot`, after its scope check.
- A dispatch now breaks the lease of a job that has already recorded a
  failed attempt, instead of waiting out the 60-minute expiry (AB-3995).
  In one night four tasks sat un-redispatchable for up to an hour because
  a failed job's supervisor skipped its release (AB-3841's misdiagnosed
  lease loss) and the lease had to rot; a lease whose holder has formally
  declared failure protects nothing. `claim_task` gains `over_failed_job`:
  inside the claim's transaction it verifies that the named job holds the
  live lease and that its newest attempt at the task, recorded by the
  lease's own actor, is `failed` (a canceled worker's attempt is `failed`
  too), then ends the lease as the sweeper would (a task claimed from
  `review` goes back to `review`, any other to `ready`), records a
  `lease_broken` event naming the holder, the job and the attempt, applies
  a pending group abandon, and claims. A claim refused after the break
  rolls it back, and two racing dispatches cannot both break one lease.
  Task reads gain `in_progress_from` while a task is in progress. The
  client's `dispatch` sends the field when the lease's session id is a job
  id whose newest attempt at the task failed, gives the task back to the
  dead job's origin if the new job fails too, and notes the takeover in
  the job's warnings and the client log; a group's resume pass starts the
  next slot over such a lease instead of waiting. Any other lease (its
  holder may be alive and mid-upload) is refused exactly as before. A job
  canceled before its worker ran records no attempt, so its lease is not
  breakable; its supervisor releases the task itself. `lease_broken` ends
  a lease interval for lead-usage attribution and is listed by
  `catch_up`. Lease durations are unchanged (the 60-minute expiry stays
  the backstop for a hard-killed supervisor), and lead leases are
  untouched.
- researcher: one failed judge request out of thousands no longer fails
  the daily run (AB-4027). On 2026-12-28 the run judged 18,404 of 18,405
  pairs over 6h53m, one reply was cut off at max_tokens, `match judge`
  exited 1, and the unit showed failed. A failed request is now sent once
  more within the run, as a single request — after a max_tokens cutoff
  with a larger reply budget, after a transport failure or persistent
  5xx/429 unchanged — at most 5 retries per run, below the stop after 10
  consecutive failures, so a gateway outage still fails fast. The run
  exits 0 when the pairs still failed are at most 5 and at most 0.1% of
  the pairs attempted (a later run whose window includes the paper tries
  it again), listing each failed pair id and reason before the summary;
  it exits 1 above that, or when every pair failed, so a run of fewer than
  1,000 pairs exits 1 on any failed pair. On success the run's last line
  is now a summary with attempted, judged and failed counts (on failure
  the error follows it), so the next incident is diagnosable from the
  daily log's tail. researcher goes to 0.9.10.
- Web UI: first slice of the AB-3999 redesign (`docs/web-ui-redesign.md`;
  audit in `docs/web-ui-audit.md`, taken against the committed
  `seed_ui_fixture` example). The task page shows every time, History
  included, as a relative age ("3 d ago", "in 20 min") in a `<time>`
  element carrying the RFC 3339 instant; a lease past its expiry reads
  "expired 3 h ago"; attempt durations are humanized ("32 min", not
  "1920s"). The overview's Backlog, Ready, In progress, Review and Blocked
  counts link to the board filtered to that state (`?state=`); a zero
  stays text, and so do Proposed and Research flags, because the board's
  `?proposed=true` lists both kinds together. The overview's heatmap and
  cost method paragraphs collapse into a closed "How these numbers are
  counted" details element.
- autobahn-client: a scope-refused interrupted-repeat group dispatch no
  longer erases the group's `stopped` marker (AB-3772). A repeated
  `dispatch(task, workers, ...)` with identical arguments cleared the stop
  before any scope check ran, so when an unattended lead on another
  subscription repeated an attended client's interrupted dispatch, the
  refusal left the genuine stop gone and the next attended pass retried
  instead of stopping. The repeat now clears the stop in `start_slot`,
  after its scope check, as `dispatch(task, group)` has since AB-3659.
- autobahn-client: the messages of a repeated `dispatch(task, group,
  workers)` say what happened (AB-4397). After an interrupted add, an
  error for a group that is abandoning, abandoned or has a selection says
  it takes no more slots, where it said another identical call adds new
  ones; that call was refused. For another group, the error and the
  warning of a call that reused a pending request say the next identical
  call is a new add, which the server may refuse, where they said it adds
  new slots; under a lease, with `replaces`, or for a finished group whose
  task has another live group, it was refused. The warning
  says whether the request's slots were added before the call began,
  found by comparing them with the group's slots before the call. The
  refusal of an add with other arguments no longer says the pending
  request's next slot has no dispatch outcome, which a `dispatch(task,
  group)` or the resume pass may have given it.
- Ready work filed outside a lead session can wake a lead (AB-3694).
  `lead_demand` takes `ready_aged_minutes` (1 to 43200) and then returns a
  `ready_aged` reason for each task that is ready, not proposed, held by no
  one, in no running attempt group and not labelled `needs-owner`,
  untouched for that long; `since` is when it crossed. A task also named
  in the lead handoff's Next dispatches is reported under both kinds. A
  project opts in with `ready_aged = true` in client.toml's
  `[leads.projects.<KEY>]`, with `ready_aged_minutes` defaulting to 45; a
  value outside 1 to 43200 is refused when client.toml is loaded. A task
  that crosses the threshold while a lead runs starts one more lead after
  that lead's clean end; one a lead was started for and left is not demand
  again until it is updated. A client.toml with either key is refused by
  older clients; an older server ignores the parameter and returns no such
  reason. autobahn-skills goes to 0.4.27: in an opted-in project an
  unattended lead may dispatch an aged ready task its triage finds fit,
  although no handoff names it, and otherwise asks the owner or moves the
  task to `backlog`, saying in its handoff ("Ready-aged") what it did with
  each.
- autobahn-client: a job's supervisor no longer reads another actor's
  unrelated event on the claimed task — a lead's `log_progress` or an
  `owner_answer_applied` — as a lease loss (AB-3841). On the first
  unattended fleet night, three workers' failure reports led with a bogus
  "the job's lease was lost (event N … follows the job's claim)" line
  while `get_task` still showed the job's own lease. Only an event that
  takes the lease or the task (another session's claim or renewal, a
  release, a completion, a handoff, a group abandon, an `update_task` that
  changes the state or the title, body or acceptance) counts now; a label,
  priority, assignee, workstream or `blocked_on` edit does not. Whether the
  lease still names the job is checked on the renewal response's holder and
  session before any push, as before. A genuine loss — the lease expires and
  another session claims (AB-3660's session-scoped semantics), or the task
  is re-scoped meanwhile — is still reported.
- The web lead status page says when `lead.enabled = false` suppresses
  demand (AB-3756). Such a project showed "quiet" beside nonzero demand
  counts, with nothing naming the setting; its row now reads
  "Off: lead.enabled = false" beside the counts, and sorts after expired
  leases and before quiet projects. `/inbox.json`'s lead rows gain the
  `off` status. A disabled project with no demand still reads "quiet".
- A merged-away project (what `project-merge` leaves as `<KEY>_MERGED`) no
  longer appears in any listing: `list_projects` leaves it out even with
  `include_inactive`, so the API, the MCP tool, the web overview, the usage
  and activity pages, the inbox's lead rows and the scorecard never show it
  (AB-3805). `lead_alerts` with no project named and `catch_up` over every
  project leave it out too, so the events that stay on its row (its own
  creation, updates, renames and training changes) no longer show on the
  activity page or in an unscoped `catch_up`. Its old key and refs still
  resolve to the destination, and its exact `_MERGED` key still reads it.
- autobahn-server: `GET /api/activity` with no project named, over every
  project or over a customer, leaves out the events that stay on a
  merged-away project's `<KEY>_MERGED` row, as `catch_up` does (AB-3919).
  Events with no project still appear, and naming the `_MERGED` key still
  returns its events.
- autobahn-client: automatic lead launches route across several configured
  subscriptions by reset time (AB-3041). `[leads] subscriptions` lists the
  pools; each `[subscriptions.<name>]` can set `vendor`, `profile` (the
  login's config directory, set in the launch env as `CLAUDE_CONFIG_DIR`
  for claude or `profile_env` for another vendor) and its own AB-3628
  pacing knobs. A pool with an explicit `vendor` serves only leads of that
  vendor; one without, and the singular `[leads] subscription`, serve
  every lead as before. A lead command no configured pool serves is not
  launched, with a notice naming its vendor. A
  subscription of a vendor other than claude has no usage reader: it must
  set `automatic_share` to 1 or 0, and is never read with a Claude login.
  A launch runs under the subscription whose burn window is open, else the
  one whose window resets soonest; a spent or unknown one falls through,
  and with every pool spent nothing launches. Each login is checked in its
  own profile with its own credentials file, and the credentials notices
  name it. The choice and its reason are logged and recorded on the lead
  (`leads check` shows them, with the preflight in that login), and
  dispatch reads the recorded subscription for the AB-3126 scope check as
  before; an attended caller is warned for a worker on none of the listed
  subscriptions.
- autobahn-client: an Anthropic account's monthly API credit is an optional
  second pool (AB-3041): `[subscriptions.<name>.api_credit]` with
  `grant_usd` and `cycle_day` (no API reports either; AB-3275), the
  required `reserve_usd` (0 allowed), and optionally `admin_key_env` plus
  `api_key_id` or `workspace_id`, by which the cycle's spend is read from
  the Admin API cost endpoint, plus the cost the client's own ended
  credit-backed jobs reported since the reading's `data_refreshed_at`; the
  reserve covers the 4-24 h data lag and jobs still running. A job whose
  agent ended on the API's "credit balance is too low" error, or that
  failed with it, exhausts the credit until the cycle ends; a job that
  only quoted the text does not. These records are kept in a per-credit
  ledger in the state directory, so gc's removal of a job directory does
  not drop them. A `billing = "api"` worker names the pool
  with `api_credit = "<name>"`, and its dispatch is refused — before the
  claim, unlike the weekly budget's warning — while the credit is exhausted
  or unreadable, unless `allow_over_credit = true` on the table; the
  override is logged and warns on the job.
- A client-start or service pass no longer leaves a done role job's token
  files and tokens until the next pass when the job's `supervisor.lock` is
  held for a moment. The pass's own earlier steps take that lock, and a child
  the client forks meanwhile holds a copy until it starts its program; the
  revocation now tries again for up to 1 s, as the kept-release resume does
  (AB-3651).
- autobahn-client: the job-end sweep no longer reports a process that was
  mid-exit as left running (AB-3757). A scoped sweep (tests, and a debug
  build's sweep-scope hook) skipped such a process at the signal — its cwd
  link is already unreadable during an `exit_group` — while its stat state
  was not yet Z, so the start-time re-read still counted it; a non-empty
  `left` is now confirmed by a second read after one kill-round gap
  (100 ms). An unscoped sweep self-corrected with an extra round, so
  production job ends only gain the more truthful report. The leftover-scan
  tests also stop counting a concurrent run's processes from another
  checkout: their fixed job ids made both runs' sleepers carry the same
  `AUTOBAHN_WORKER` marker, which the scan matches machine-wide by design
  (real job ids are unique per dispatch); each test id is now unique per
  run.
- With a project's `lead.enabled` true, `attention` leaves out `review`
  and `open_questions` (AB-3790): a task in review is lead demand, and the
  reviewing lead triages the open questions of its handoff. For a task in
  any other state no lead starts because of a question: it stays in the
  latest handoff until someone picks the task up, and neither `attention`
  nor the overview badge shows it. The left-out items stay reachable in
  `lead_demand`, `project_brief`, `search_tasks` and the task's latest
  handoff. Every other kind is listed as before, since no unattended lead
  handles it: `failed_attempt`, `lease_expired`, `blocked` on a person or
  unset (AB-3697), `proposed` and the memory kinds. With `lead.enabled`
  false every kind is listed. `lead.enabled` is true unless set, so a
  project that no lead runs should set it to false. The web overview's
  "With lead" badge now counts tasks in review from the task counts, so a
  queued review still reads "With lead"; under leads an open handoff
  question no longer counts toward it, nor toward the Attention column. The
  delegate skill says so (autobahn-skills 0.4.24).
- autobahn-client: a demand reason that arose while the previous lead ran
  no longer stalls the project after that lead's clean end (AB-3981). The
  leads loop filtered any reason whose `since` predated the last clean
  end, presuming the lead handled everything pending when it suspended;
  but a suspend takes minutes, and a reason arriving between the lead's
  last demand check and its end — an owner's answer, 48 seconds before a
  clean end, in the reported instance — was filtered on every later pass,
  silently, while the server kept saying `needed: true`. The filter now
  compares against the ended session's launch (recorded on `last_end`;
  records from before this release fall back to the end time), so only
  demand the lead was launched for is presumed handled. When the server
  reports demand but every reason is filtered, the loop now logs one line
  per 60 passes (about hourly) naming the count and the boundary, instead
  of nothing. `ready_dispatch` reasons stay filtered against the end,
  because the server dates them from the newest handoff doc version, so a
  lead's own listing of a still-waiting task does not launch another lead.
- Skills (au 0.4.26): lead-resume's backlog-grooming note says that after
  a clean suspend the client ignores dispatches listed before it, not all
  older reasons (AB-3981).
- autobahn-client: the leads loop no longer exits an unattended lead that
  released its lead lease without a suspend handoff (AB-3818). Until now
  such a lead was `/exit`ed, and the state only the handoff doc carries
  (jobs running and what to check in their reviews, held task leases,
  answers not yet applied) was lost with the CLI. Before typing `/exit`
  into a released session, the client now checks that the release named a
  `handoff_path`, or that a `handoffs/lead-YYYY-MM-DD` doc version was
  written during the session (`list_docs`, so the check works against a
  0.1.36 server). If neither, it types "Suspend now with the lead-suspend
  skill." instead, and kills the session `suspend_grace_minutes` after the
  nudge if the doc never appears, the kill reason naming the missing
  `handoffs/lead-*` doc; `leads list` shows the nudged session. After the
  nudge the twice-the-grace deadline for a busy session counts from the
  nudge, and a `list_docs` that keeps failing ends the session at that
  deadline. The end classification reads the doc as ground truth too (a
  repeated `release_lead` keeps the stored release), so a lead that
  suspends only when nudged, or that forgot only the `handoff_path`
  argument, still ends clean, dated after its doc so the doc's own "Next
  dispatches" do not launch another lead.
- Skills (au 0.4.25): a lead that runs out of non-blocked work grooms the
  backlog before the research inbox (AB-3729). lead-resume step 5 gains a
  "Groom the backlog" step: for each open, unproposed `backlog` task,
  check what actually gates it (an unmerged dependency named in the body
  or project summary, an owner gate, phase ordering, an explicit decision
  to defer), promote an ungated task to `ready` with a `log_progress`
  note saying why it is workable now, and carry it into the suspend
  handoff's "Next dispatches" with a worker suggestion, for the next
  lead to dispatch. The listing alone does not start that lead: after a
  clean suspend the client ignores dispatches listed before it (other
  reasons are filtered by the session's launch, AB-3981). The
  backlog is listed with `limit: 500`; a session stops after five
  promotions or 20 tasks checked, and a gated task whose gate still stands
  is skipped next time. At most three owner questions about gates per
  session; never a `proposed` task (accepting is `accept_task`, which
  needs `can_accept`). A gated task stays parked and is listed in the
  handoff's new "Backlog, gated" section with its gate named, or as
  undecided. An unattended lead applies the same judgment, and files an
  `ask_owner` question instead of promoting when a gate is ambiguous.
- Skills (au 0.4.23): unattended.md and lead-suspend state that releasing
  the lead lease before the suspend doc is written is an error the client
  enforces (AB-3818), and that in-flight dispatched jobs belong in the
  doc's "Jobs running" section, never excuse skipping the doc.
- autobahn-client: the leads loop's launch preflight also answers Claude
  Code's first-run prompts in the lead's profile (AB-3709): it seeds
  `hasCompletedOnboarding: true`, so a new profile shows no theme picker,
  and `claudeInChromeDefaultEnabled: false`, so a machine with the Claude
  in Chrome extension shows no "Claude in Chrome extension detected"
  prompt; an owner's own `true` is kept. `leads check` shows the check. A
  lead the launch timeout kills while its screen shows a Claude Code
  selection dialog counts as 3 deaths at once, and the owner is asked on
  the task "automatic lead for KEY stopped at a prompt the preflight does
  not know" instead of after three deaths. The prompts and their keys are
  listed in docs/design.md, "First-run prompts".
- autobahn-client: `pickup` refuses a task whose live lease the caller's
  own actor holds in another session (`lease_session_id` is not the
  caller's session id, and not a dispatched job's), naming that session and
  its latest progress note. Before, two sessions under one actor token, such
  as an attended and an unattended lead, each took the other's lease as
  their own. `take_over: true` claims it anyway and records a progress note
  saying so; the result's `taken_over_from` names the session. A job's
  lease is still refused by the server as before (AB-3660).
- Skills (au 0.4.22): lead-resume, delegate and autobahn read a task lease
  as held by a session, not an actor, and say when `take_over` is allowed
  (AB-3660).
- A lead's dispatch of a group's slot that its scope refuses (AB-3126) no
  longer clears the group's `stopped` marker (AB-3659); the marker is
  cleared only once the slot's scope check passes.
- A blocked task can say what it waits on (AB-3697): `update_task` takes
  `blocked_on`, `person` or `external` (a machine or the clock), and
  `get_task`, `search_tasks` and `project_brief` show it. `attention`'s
  `blocked` kind, and so the web UI's "Needs you", leaves out a task marked
  `external`; unset or `person` is listed as before. A task of the
  `experiment` label released to `blocked` with `autobahn-park:` lines is
  marked `external` by the server, and leaving `blocked` clears the mark.
  Migration 0032 adds a nullable column and a trigger, with no backfill.
  To go back, stop the service, then run on the database as root with
  sqlite3 and install the previous version:

  ```sql
  BEGIN;
  DROP TRIGGER tasks_blocked_on_cleared;
  ALTER TABLE tasks DROP COLUMN blocked_on;
  DELETE FROM _sqlx_migrations WHERE version = 32;
  COMMIT;
  ```

- `lead.enabled = false` now stops automatic leads (AB-3708). Before, only
  the no-capable-client alert read it, and a client that listed the
  project launched leads for it. `lead_demand` returns `needed: false` for
  such a project (its reasons are still listed, for information),
  `claim_lead` refuses a launch reservation for it (a hand-run lead's claim
  is unaffected), and the client's leads loop does not launch while
  `settings.enabled` is false, logging why. Turning it back on takes effect
  at the next round, without a restart. A lead already running is not
  wound down.
- autobahn-client: on macOS, when a subscription's credentials file does
  not exist, the automatic-work budget reads the OAuth token from the
  keychain item Claude Code keeps its login in (`Claude Code-credentials`,
  with a hash of the profile directory appended for a `CLAUDE_CONFIG_DIR`
  profile, or `[subscriptions.<name>] keychain_service`), so the budget
  is enforced there; before, the usage could not be read and the share
  was not enforced. The token is never printed or logged (AB-3693).
- autobahn-client: while a subscription's usage cannot be read, the
  service launches no unattended lead on it (before, it launched as if
  under budget); a `dispatch` on it warns on the job and proceeds
  (AB-3693).
- autobahn-client: `leads list` and `leads check` print a budget line for
  every `[subscriptions]` entry, naming the credentials file or keychain
  item its usage was read with (AB-3693).
- The client service's leads loop runs a launch preflight before it starts
  a `claude` lead (AB-3647): it seeds the repo's trust record in the CLI's
  config, blocks the launch while the lead login's credentials are missing
  or expired (with one owner task, closed once they are valid, and a
  one-time warning 48 hours before the expiry, `[leads]
  credentials_warn_hours`), and launches the CLI with
  `DISABLE_AUTOUPDATER=1`. A failed preflight is not counted as a death.
  `leads check` shows the preflight per project. A client.toml with
  `credentials_warn_hours` is refused by older clients.
- autobahn-client: an optional `[host]` table bounds the agent load of a
  shared host (AB-4231). `min_available_mib` (a floor of `MemAvailable`
  from `/proc/meminfo`) and `max_agent_jobs` (live lead sessions plus jobs
  on this client, across workers) queue a dispatch, attended or from a
  lead, behind the gate as behind `max_jobs`, with a supervisor log line
  naming the gate and the reading and the reason in `job_status`, and
  defer a lead launch (the round retries, with a notice per gate); `leads
  check` prints a `host:` line with the reading. With the floor set, each
  admission holds the next for `admission_settle_secs` (default 30), so a
  burst cannot pass the floor on one stale reading.
  `lead_memory_high_mib`/`lead_memory_max_mib` and
  `job_memory_high_mib`/`job_memory_max_mib` set `MemoryHigh=` and
  `MemoryMax=` on each lead's scope and on a new per-job `systemd-run
  --user --scope` with `OOMPolicy=continue`; where the scope cannot be
  started the lead or the job runs bare, as before. On macOS only the cap
  gates. The lead count's tmux call is bounded at 2 s, and falls back to
  the lead records, logged once, when tmux fails with its server up or
  times out. A lead launch's tmux call is bounded at 10 s, also without
  `[host]`. A zero (but `admission_settle_secs = 0`, which turns the settle
  time off), a floor at or above `MemTotal` or a max under its high is
  refused when client.toml is read; clients from before this refuse a
  client.toml with `[host]`. Without `[host]` nothing else changes (README,
  "Headless workers").
- autobahn-client: a demand reason the leads loop presumes a clean-ended
  lead handled holds a launch back for `[leads] stale_demand_minutes`
  (default 60) after that end, and no longer (AB-4263). Before, an owner's
  answer the lead carried out without `apply_answer`, a review that lead
  never reached, or the tasks its own handoff listed (dated seconds before
  its release) suppressed every later launch until someone touched a task.
  A task that waits all day, listed again by each lead, now launches a lead
  about once per window; a launch for such reasons alone does not take the
  day's last launch under `max_sessions_per_day` (unless the cap is 1),
  which is kept for new demand, and `leads` says so in the project's row.
  That last launch can still go to a retry after a lead that died, or to
  other new demand that comes first. The suppression's log line names when
  it expires, and a launch at expiry says so. `leads` and `notices` no
  longer show the "died 3 times in a row" notice after `leads reset` or
  while the project's own session runs. A client.toml with
  `stale_demand_minutes` is refused by older clients.
- autobahn-client: a `dispatch(task, group, workers)` interrupted after
  the server added the slots, by a kill or a failed `fetch` before the next
  slot was dispatched, no longer adds the slots a second time when it is
  repeated (AB-4059). The group file keeps the call's request id
  (`pending_add`) until the slot's dispatch has an outcome, and the error
  says to repeat the dispatch with the same arguments.
  A call that reuses a pending request warns that it added no new slots
  if the request had added them, and a refusal for a group with no slot to
  dispatch says the request is cleared (AB-4397 corrects what both say of
  the next identical call).
- autobahn-server: a `ready_aged` lead-demand reason dates from the later
  of the task's update and the end of its newest attempt group (AB-4157).
  A group abandoned before any slot was claimed does not update the task,
  so the reason dated from before the group, and after a lead's clean end
  the client ignored it and started no lead for the task.

- autobahn-client: an unattended lead session may dispatch only workers on
  the subscription it was launched under or `billing = "local"` workers
  (AB-3126). `dispatch` refuses any other worker before claiming the task,
  with an error naming the worker's subscription and the lead's; an attempt
  group with such a worker is refused whole. A dispatch from any other
  caller of a worker off `[leads] subscription` carries a warning and runs.
  A lead launch records its subscription in the session's
  `AUTOBAHN_LEAD_SUBSCRIPTION` and its `current.json`. A lead launched by an
  older client has no such variable and may dispatch only local workers
  until it is relaunched. An unattended lead's client leaves a group slot
  or a parked experiment task off its subscription for the service or an
  attended client: no `stopped` in the group file and no try counted.
  `scripts/connect-agent codex` now lists `AUTOBAHN_LEAD_UNATTENDED` and
  `AUTOBAHN_LEAD_SUBSCRIPTION` in `env_vars`; re-run it for an existing
  Codex profile, whose lead is otherwise treated as attended.

## 0.1.36 - 2026-12-28

Worker isolation (AB-87), off by default, a lead lease per project (AB-2510),
`lead_demand` (AB-2511), structured owner questions answered from the web
inbox (AB-2529) with push notifications by command or URL (AB-2530), lead
status per project on the inbox (AB-2543), a client capability registry with
project lead settings and a no-capable-client alert (AB-2531), the
gateway's job-end call (AB-2347), automatic lead sessions that the client
service launches and manages in tmux (AB-2513), an automatic-work budget
that pauses lead launches and warns on dispatches at a share (default half)
of the subscription account's weekly quota, read the way Claude Code's
`/usage` reads it (`[subscriptions.<name>]`, AB-2514), paced across the
week with a burn window before the reset (AB-3628), and an option for
researcher to judge only the papers in each profile's categories (AB-2348).
autobahn-skills goes to 0.4.21 and
researcher to 0.9.9.

### Upgrading from 0.1.35

- Back up the server's database first, with the backup snippet under
  "Upgrading from 0.1.25" below and `v=0.1.35`. This release adds migrations
  0028 (table `lead_leases`), 0029 (table `owner_questions` and column
  `tokens.kind`), 0030 (table `notifications`) and 0031 (tables `clients`
  and `lead_alerts`, columns `projects.lead_enabled`, `lead_requires` and
  `lead_allow_merge`), so a 0.1.35 `autobahn-server` refuses the migrated
  database. To go back without losing what was written since the upgrade,
  stop the service, run this on the database as root with sqlite3, and
  install 0.1.35. Lead leases, last releases, owner questions, answer
  tokens, notifications, registered clients, lead settings and lead alerts
  are lost; the `lead_*` and `owner_*` events stay. The answer tokens are
  deleted first because 0.1.35 would accept them as full tokens.

  ```sql
  BEGIN;
  DROP INDEX lead_alerts_open;
  DROP TABLE lead_alerts;
  ALTER TABLE projects DROP COLUMN lead_allow_merge;
  ALTER TABLE projects DROP COLUMN lead_requires;
  ALTER TABLE projects DROP COLUMN lead_enabled;
  DROP INDEX clients_last_seen;
  DROP TABLE clients;
  DELETE FROM _sqlx_migrations WHERE version = 31;
  DROP INDEX notifications_project;
  DROP INDEX notifications_due;
  DROP TABLE notifications;
  DELETE FROM _sqlx_migrations WHERE version = 30;
  DELETE FROM tokens WHERE kind IS NOT NULL;
  ALTER TABLE tokens DROP COLUMN kind;
  DROP INDEX owner_questions_state;
  DROP TABLE owner_questions;
  DELETE FROM _sqlx_migrations WHERE version = 29;
  DROP TABLE lead_leases;
  DELETE FROM _sqlx_migrations WHERE version = 28;
  COMMIT;
  ```

- Clients of 0.1.35 and earlier refuse a client.toml that has
  `[isolation]`. Upgrade every client that reads the file, and restart the
  sessions and the service that use it, before adding it. A client from
  before AB-2518 also refuses `[isolation] tcp_ports`.
- `extend_job` requests are now written in `supervisors/<id>/extend/`
  (AB-2518). A supervisor started by an older client does not read them
  there, so `extend_job` for a job that was running before the upgrade
  reports that the supervisor did not apply it; the job keeps its
  deadline.
- autobahn-skills 0.4.18 changes the delegate skill's text only. Update it
  as under "Upgrading from 0.1.34" below.
- autobahn-skills 0.4.20's lead-resume claims the lead lease, and
  lead-suspend releases it, with tools this release's server adds. Against
  a 0.1.35 server the skill says it has no lease and carries on as before.
- Clients of 0.1.35 and earlier refuse a client.toml that has `[leads]`.
  Upgrade every client that reads the file, and restart the service, before
  adding it.
- autobahn-skills 0.4.21 tells an unattended lead to end its turn after
  lead-suspend instead of running `/exit`, which Claude Code does not let an
  agent run; the client service exits the session. Update it as under
  "Upgrading from 0.1.34" below.

### Added

- autobahn-client: automatic lead sessions (AB-2513). With `[leads] enabled
  = true` and a project in `[leads.projects.<KEY>]` (`repo`, `command`),
  `autobahn-client service` asks the server's `lead_demand` every minute and
  starts a lead for the project in tmux, on its own socket
  `<state_dir>/leads/tmux.sock`, when demand has lasted two passes, its
  oldest reason is `start_after_minutes` old (default 10), and the cooldown
  (`min_gap_minutes`, 30), the daily cap (`max_sessions_per_day`, 6),
  `max_concurrent` (2), the server's capability match and the lead lease
  allow. It registers the machine with `register_client` (tags `os:`,
  `arch:`, `worker:`, `isolated:`, `label:` from `[leads] labels`; cores and
  memory for display), reserves the lease before each launch, winds a lead
  down when the project is unlisted or disabled, `[leads]` is turned off,
  `leads stop` asks, or it sits idle at its prompt for `idle_minutes` (30),
  and kills it `suspend_grace_minutes` (15) after the suspend instruction. A
  session that ends is classified clean (handoff released, usage recorded)
  or died; deaths back off from 30 minutes to 4 hours, and after 3 in a row
  the client stops and asks the owner, on a task "automatic lead for KEY
  keeps dying", whether to reset or disable. Leads survive a service
  restart, which adopts them. No lead is launched while a headless worker
  runs without `[isolation]` unless `allow_unsandboxed_workers = true`.
  client.toml changes apply without a restart. New command
  `autobahn-client leads [list | stop KEY | reset KEY | check [KEY]]`;
  problems show in `autobahn-client notices`. See README, "Automatic lead
  sessions".
- autobahn-server: structured owner questions (AB-2529). MCP tools and HTTP
  routes `ask_owner` (`POST /api/tasks/{ref}/questions`), `get_question`
  (`GET /api/questions/{id}`), `answer_question`
  (`POST /api/questions/{id}/answer`), `apply_answer` (`.../apply`) and
  `withdraw_question` (`.../withdraw`). A question has 2 to 8 options and a
  recommendation, and an id `<task ref>#q<n>`. `ask_owner` adds the
  `needs-owner` label and returns the open question with the same text
  instead of asking twice; only a person may answer, and the label goes
  when no open question is left. `get_task` returns a task's questions.
  `lead_demand` gains the reason `owner_answered` (an answered question not
  yet applied) and, with `client`, `client_questions`: the questions that
  client asked with `applied_by: "client"`, which wake no lead and which
  only that client may apply. `catch_up` reports `owner_question_asked`,
  `owner_answered`, `owner_answer_applied` and `owner_question_withdrawn`.
  Migration 0029 adds table `owner_questions` and column `tokens.kind`.
- autobahn-server: answer tokens, `autobahn-admin token-create HANDLE
  --answer` (AB-2529). The server accepts one only for `answer_question`,
  `get_question`, `whoami`, `GET /api/me` and the question read and answer
  routes.
- autobahn-server web UI: `/inbox` gains a Questions section, one card per
  open owner question with its options as radio buttons, the
  recommendation marked and an "other" note when allowed, and lists
  `needs-owner` tasks with no structured question as unstructured;
  `/inbox.json` carries both (AB-2529). The answer is posted to
  `POST /api/questions/{id}/answer` with the answer token that the new
  `/inbox/token` page keeps in the browser's local storage. `/t/{ref}`
  shows the task's questions and answers. The UI's own routes stay GET-only
  and the CSP is unchanged.
- autobahn-server web UI: lead status per project (AB-2543). `/inbox` gains
  a Leads section, one row per project: the lead lease (holder, session,
  claimed, renewed, expires in), or a lease that expired and is not yet
  swept, shown as expired; otherwise how the last session ended (released
  cleanly, or died when its lease expired); and the open `lead_demand`
  reasons counted by kind, e.g. "2 reviews, 1 answered question". Projects
  that need a lead and have none come first, highlighted. `/inbox.json`
  carries the rows as `leads` and `/p/{key}` shows its own as `lead`. The
  rows come from `lead_demand` without `research_inbox` or
  `finished_experiments`, so research flags and returned experiments do not
  count there. `lead_lease` and `lead_demand` gain `expired_lease` and
  `last_end` (`kind` `released` or `expired`), present only when set.
- autobahn-server: push notifications for owner questions (AB-2530). `serve`
  gains `--notify-command PROGRAM` (`AUTOBAHN_NOTIFY_COMMAND`), run with no
  shell and no arguments with the notification as JSON on stdin and a 10 s
  timeout, exit 0 meaning sent; `--notify-url URL` (`AUTOBAHN_NOTIFY_URL`),
  POSTed the JSON, 2xx meaning sent; `--public-url URL`
  (`AUTOBAHN_PUBLIC_URL`), the base for the links; and `--notify-payload
  full|minimal` (`AUTOBAHN_NOTIFY_PAYLOAD`). The full payload has the task
  title and each question's first 200 characters, option labels and
  recommendation, never its context; minimal has kind, project, task and
  url only. Questions on one project within 2 minutes go out as one
  notification, 2 minutes after the first. Delivery runs in the 60 s
  background loop from the new `notifications` table (migration 0030), so a
  restart loses nothing; a failure is retried after 1, 5 and 30 minutes,
  then marked failed and listed under "Failed notifications" on `/inbox`
  (`/inbox.json`: `notifications`). With neither flag set, notifications are
  recorded only. The packaged unit's sandbox applies to the command.
- autobahn-server: a client capability registry and project lead settings
  (AB-2531). MCP tool `register_client {client, display, version, tags,
  facts?, lead_projects}` (`PUT /api/clients/{id}`) upserts an
  autobahn-client's row as the token's actor; an id another actor
  registered is refused, and each lead project must be one the caller can
  see. `facts` (e.g. `{"cores": 24, "mem_gb": 128}`) is shown and never
  matched. `list_clients {project}` lists the clients that may lead a
  project. `update_project` takes `lead: {enabled, requires, allow_merge}`
  (defaults true, `[]`, true), and projects carry them as `lead`.
  `lead_demand` returns them as `settings` and, with `client`, moves that
  client's `last_seen` and returns `capable`, `missing` and `capable_note`:
  a client is capable when the project is in its `lead_projects`, it has
  every tag in `lead.requires` and it was seen within 5 minutes.
  `claim_lead` with `client` now refuses (403) a client that is not capable;
  an autobahn-client must register before its claims name it. A claim
  without `client` is not checked. Clients unseen for 30 days are deleted.
  Migration 0031.
- autobahn-server: the no-capable-client alert (AB-2531). `serve` gains
  `--no-lead-alert-minutes N` (`AUTOBAHN_NO_LEAD_ALERT_MINUTES`, default
  30). When an active project with `lead.enabled` needs a lead, holds no
  lead lease and has had no capable client alive for that long, the 60 s
  background loop raises one alert for it: listed in the new Alerts section
  of `/inbox` (`/inbox.json`: `alerts`) and sent as a `lead_alert`
  notification. It clears itself, with the time and the reason, when a
  capable client is alive, the demand ends, a lease is held or the
  automatic lead is turned off. `catch_up` reports `lead_alert_raised` and
  `lead_alert_cleared`. No task is filed.
- autobahn-server web UI: `/p/{key}` shows the project's lead settings and
  the clients that list it, with their tags, facts, last seen, alive or
  stale, and the required tags each lacks (AB-2531).
- autobahn-client: `sandbox-run --spec <file> -- <program>`, the Linux
  sandbox wrapper (AB-2516). It runs the program in a user, PID and mount
  namespace with its own `/proc`, under a small init that forwards SIGTERM,
  SIGINT and SIGHUP and whose exit ends everything the program started. The
  program has no capabilities, `no_new_privs`, a seccomp filter denying
  `keyctl`, `add_key` and `request_key`, and the Landlock ruleset from the
  spec. It refuses with exit 125 on a kernel whose Landlock lacks any right
  it handles (including `RESOLVE_UNIX`, so stock 6.12 kernels) or without
  unprivileged user namespaces, and off Linux. The spec builder computes
  reads as the complement of the isolation deny list.
- autobahn-client: a sandboxed job on Linux pushes its work through a
  verified bundle, not from its clone (AB-2517). The supervisor makes a
  bare repository of its own under `supervisors/<id>/push.git` before the
  worker starts, with the push target's URLs and transport and hooks off.
  After its commit, git in the job's tree writes `out/out.bundle` in the
  job directory. The supervisor opens it without following a symlink, refuses
  it unless it is a regular file of at most 4 GiB, and verifies it with
  `git bundle unbundle` into that repository. The history check, the push
  and `ls-remote` then run there, so no git command outside the sandbox
  reads the clone's config or hooks. macOS keeps pushing from the clone.
- autobahn-client: `[isolation] enabled = true` now works on Linux
  (AB-2518). Dispatch checks with `sandbox-run --check` that the kernel's
  Landlock accepts every right the sandbox handles, `RESOLVE_UNIX` and both
  scopes included, and that user namespaces can be made, and refuses the
  dispatch naming what failed otherwise. The worker runs under
  `sandbox-run` with a ruleset kept in the job's `spec.json` and
  `supervisors/<id>/sandbox/ruleset.json`: reads everywhere but the
  credential paths; writes only beneath the job's worktree, `tmp`, `cargo`,
  `sccache`, `trajectory`, `out`, agent directory, `CARGO_TARGET_DIR` when
  it is in the job directory, and `supervisors/<id>/extend/`; unix socket
  connects only beneath the job directory and to the refusal socket; TCP
  connects only to `[isolation] tcp_ports`, the server's and the gateway's
  ports and `ports` grants. A self-test of nine probes runs under the same
  ruleset before each sandboxed dispatch, and a failure refuses it. The
  supervisor's commits, attempt diff and gc's status in the job's tree run
  under `sandbox-run`. The prompt says what a Linux worker can reach.
- autobahn-client: `[isolation] tcp_ports`, Linux only, default
  `[80, 443]`: the TCP ports a sandboxed worker may connect to on any host.
  `ports` grants add to it on Linux; a macOS client ignores it.
- autobahn-server: `lead_demand`, MCP tool and `GET /api/lead_demand`,
  says whether a project needs a lead session now (AB-2511). It returns
  `needed`, the reasons (`review`, `group_decision`, `ready_dispatch`,
  `research_flag` with `research_inbox`, and `experiment_returned` from the
  caller's `finished_experiments`), each with the task and `since`, the
  oldest `since`, and the project's lead lease and last release.
- autobahn-server: `record_lead_usage` returns `lease_renewed`, false when
  the session holds no lead lease in the project, so a lead that renews
  only by recording its usage learns that it lost the lease (AB-2511).
- autobahn-server: a lead lease per project and optional scope, so at most
  one lead session works a project (AB-2510). MCP tools and HTTP endpoints
  `claim_lead`, `renew_lead` and `release_lead`
  (`POST /api/projects/{key}/lead/claim`, `/renew`, `/release`). The lease
  lasts 30 minutes, renewed by `renew_lead` and by `record_lead_usage` for
  the holding session. A claim while another session holds it is refused,
  naming the holder, session, client and since; `force` takes it over and
  records `forced_over`. `reserve` takes a 5-minute launch reservation that
  the same session's claim converts. The release stores the session, time
  and handoff doc. `catch_up` reports `lead_claimed`, `lead_released`,
  `lead_expired` and `lead_forced`. Migration 0028 adds table
  `lead_leases`.
- autobahn-client: `[isolation] enabled = true` in client.toml runs each
  dispatched worker under a macOS Seatbelt profile (`sandbox-exec`), in a
  git repository of its own that borrows the shared repository's objects
  read-only. The worker cannot read gcloud, aws, gh, ssh, gpg, keychain,
  token or browser profile files, or paths in `[isolation] deny_read`;
  cannot write under the home directory, Homebrew or Claude Code's scratch
  directory outside its job directory, or anywhere in the shared
  repository; cannot change its own repository's git config or hooks;
  cannot connect to a unix socket outside its job directory other than the
  client's refusal socket and the system's DNS and syslog sockets, or to a
  TCP service on this Mac other than a local autobahn server and gateway;
  and `gcloud`, `aws` and `gh` are refused and named in
  the job's warnings. At the job's end it kills this user's stopped
  processes with parent 1, started during the job, that have used under
  50 ms of CPU time, which is what a refused `open` or AppleEvent leaves;
  other stopped processes started during the job are named in its warnings.
  A self-test runs before each such dispatch and
  refuses it on failure. Off by default, so upgrading changes no worker.
  With it on, a Claude Code worker needs `CLAUDE_CODE_OAUTH_TOKEN` through
  `set_env_from_file` from a file only its owner can read; every worker
  gets its own `CARGO_HOME`, sccache cache and `TMPDIR` (its first build
  downloads its crates); `git config` and `git remote add` fail in the
  worker; `ps` does not run; and a codex worker is refused. The worker
  cannot read client.toml, so dispatch writes a copy to
  `supervisors/<id>/sandbox/client.toml` and sets `AUTOBAHN_CONFIG` to it:
  the server the job was dispatched with, `allow_api_billing`,
  `dispatch_policy`, and every configured worker's table, dispatched or
  not, without `token`, `set_env` or `set_env_from_file`. No other table
  is copied, and each worker's table is built field by field, so a field
  added to it is not copied until someone decides it may be (AB-2384).
  The worker's own autobahn-client MCP server reads the copy, reads job
  state for `job_status` and `wait_job`, and writes only its own job's
  `extend_job` request files (AB-2361). The subcommands the worker runs
  (`memory-*`, `resume`, `journal-sync`, `gc`, `maintain`, `service`) read
  the copy too, with defaults for the tables it leaves out. Grants per
  worker or project add readable files and local ports. The deny list is
  not exhaustive. See docs/design.md, "Worker isolation" (AB-87).
- autobahn-client: when a job of a `gateway = true` worker ends after its
  worker started, whatever the outcome, its supervisor sends
  `DELETE /gateway/v1/jobs/{job_id}` to `[gateway].url` with the gateway
  token, after the job-end sweep, so the endpoint can free the job's slots
  at once. The recovery of a lost supervisor sends it too. A job whose
  worker never started normally sends nothing. A 404 is
  ignored; any other failure, after up to 3 tries of 3 s, is a job warning
  and does not change the job's outcome (AB-2347).
- researcher: `researcher-mirror.service` and `researcher-mirror.timer` run
  `mirror index` and `mirror fetch --jobs 2` daily at 06:00 UTC through a new
  `mirror.sh`, so the PDF mirror no longer depends on a hand run on the
  machine that holds the database. The root is `RESEARCHER_MIRROR` in
  `/etc/researcher/mirror.env`; a root without its `.researcher-mirror` file
  (an unmounted share) fails the run. The timer is installed disabled
  (AB-2544).
- autobahn-skills 0.4.18: the delegate skill says what a dispatched worker
  can reach with `[isolation]` off and on (AB-87).
- researcher: `profile_categories = true` under `[judge]` in an instance's
  `config.toml` makes `match judge` skip a paper for a profile when the paper
  is in none of the profile's `categories`, primary or cross-listed. It is off
  by default, so an existing instance judges every paper as before. researcher
  0.9.8 and older refuse a `config.toml` with this key, so remove it before
  going back. The pages of `serve` ignore the setting: they show skipped pairs
  as not judged and count them in the pairs and time left (AB-2348).
- autobahn-client: the automatic-work budget is paced across the weekly
  window (AB-3628). By default (`pacing = "linear"` on
  `[subscriptions.<name>]`) automatic work may use `automatic_share` × the
  share of the week elapsed, so it can no longer spend the whole share in
  the first days. In the last `burn_window_hours` (default 12) before the
  reset it may use up to `burn_share` (default 1.0), since unused quota is
  lost at the reset. `pacing = "none"` with `burn_window_hours = 0` keeps
  the flat threshold of AB-2514. The dispatch warning and the leads notice
  say which limit applies (paced limit, share spent, burn window open), each
  a notice of its own kind (`budget-<name>-paced`, `-spent`, `-burn`,
  `-burn-spent`), expiring at the window's reset; `leads check` shows the
  paced limit and when the burn window opens. A reading whose reset has
  passed is now unknown (a notice, no pause) rather than a fresh window.
  Older clients refuse a client.toml with the new keys.

### Changed

- autobahn-client: a dispatch warns when the worker's command has `{prompt}`.
  Any process on the machine can read a process's arguments, and an agent's
  `pkill -f` on a phrase from the prompt (such as `autobahn/pre-handoff`,
  which every dispatch prompt names) kills every worker started that way.
  Leave `{prompt}` out of a worker's `command` so the prompt goes on stdin.
  `claude -p` and `pi -p` read it there. The README's examples now do this,
  except agy's, which documents no plain-text prompt on stdin. The worker
  prompt and the delegate, lead-resume and lead-suspend skills say not to use
  `pkill -f` or `killall`. The prompt template's version changes (AB-2359).
- autobahn-skills 0.4.20: lead-resume gains a step 0 that claims the
  project's lead lease with `claim_lead` (session `AUTOBAHN_LEAD_SESSION`
  and client `AUTOBAHN_LEAD_CLIENT` when set). Held by another session, it
  says who and since when, gives the attach command for an automatic lead,
  and stops unless the person asks to force. Both lead skills write the
  handoff and stop at once when a `renew_lead` is refused; lead-suspend
  releases the lease last, after the handoff doc and `record_lead_usage`,
  with the doc's path and version. With `AUTOBAHN_LEAD_UNATTENDED=1` a lead
  follows lead-resume's `references/unattended.md`: owner questions go
  through `ask_owner` and `apply_answer` instead of AskUserQuestion, it
  merges only when the project's `allow_merge` is true and the PR has an
  accepting review and green CI (otherwise lead-suspend lists it under
  "Ready to merge" and asks one owner question), a list of what it may not
  do, and it suspends and exits when only running jobs, open owner
  questions or blocked tasks remain. Attended sessions work as before
  (AB-2512).
- autobahn-client: git commands the client runs in a job's worktree (the
  supervisor's commit and status, the attempt diff, gc, `complete`) run with
  `core.fsmonitor=false`, no submodule recursion and no replace refs
  (`GIT_NO_REPLACE_OBJECTS`), so a repository a worker nests in its tree
  cannot make them run a program and a `refs/replace` ref cannot change the
  history they check. With `[isolation]` on, they also skip changes inside a
  submodule (`--ignore-submodules=dirty`): such a change no longer stops the
  supervisor's commit, and a moved submodule commit is still committed.
  The attempt's diff of such a job shows a submodule whose commit moved,
  and leaves out changes inside a submodule's own files; with
  `[isolation]` off it still shows them. gc still counts such a change
  and keeps the worktree, without running git inside the submodule: its
  status, under the job's profile, skips changes inside submodules, and gc
  then compares each checked-out submodule's files with that submodule's
  index file (size, mtime, type, files it does not list), and the index
  with the submodule's HEAD commit, for a change staged there and not
  committed. That comparison is `git diff-index --cached` run in a scratch
  repository that borrows the submodule's objects, so git reads none of
  the submodule's config: a filter a worker sets in a nested repository
  runs nothing at gc. A submodule it cannot judge so (a racily clean
  entry, a split or sparse index, a checked-out nested submodule, an
  untracked file git would ignore, a HEAD it cannot resolve) counts as a
  change, and gc keeps the worktree for the person to look at. With
  `[isolation]` off, status in a job's worktree is as before (AB-87,
  AB-2357, AB-2362).

## 0.1.35 - 2026-12-22

Factory roles: autobahn-server adds actor roles and per-job tokens, with
migration 0027, and autobahn-client can dispatch a worker under a role with
tokens of its own. autobahn-skills goes to 0.4.17 with a new `research`
skill. researcher stays at 0.9.8.

### Upgrading from 0.1.34

- Back up the server's database first, with the backup snippet under
  "Upgrading from 0.1.25" below and `v=0.1.34`. This release adds migration
  0027. On the migrated database a 0.1.34 `autobahn-server` refuses to start,
  `serve` and every `autobahn-admin` command included, so going back needs
  the backup and the rollback snippet there, also with `v=0.1.34`.
- To go back without losing what was written since the upgrade, stop the
  service, run this on the database as root with sqlite3, and install 0.1.34.
  It deletes the job tokens, which 0.1.34 would accept with no expiry and no
  limit to their job. Actors that had a role keep the settings it gave them,
  but 0.1.34 does not check the role, so revoke their tokens too if they
  should not be used.

  ```sql
  BEGIN;
  DELETE FROM tokens WHERE job_id IS NOT NULL;
  DROP INDEX tokens_job_side;
  ALTER TABLE tokens DROP COLUMN job_id;
  ALTER TABLE tokens DROP COLUMN task_id;
  ALTER TABLE tokens DROP COLUMN job_side;
  ALTER TABLE tokens DROP COLUMN expires_at;
  ALTER TABLE actors DROP COLUMN role;
  ALTER TABLE tasks DROP COLUMN lease_session_id;
  DELETE FROM _sqlx_migrations WHERE version = 27;
  COMMIT;
  ```

- Install the server before the clients that will dispatch with a role. A new
  client works with a 0.1.34 server as before, and refuses a role there.
  Dispatch, `pickup`, `checkpoint` and `complete` of clients of 0.1.28 and
  later work with the new server, with one case to avoid in clients 0.1.28 to
  0.1.34: a session that uses a worker's own token and calls `checkpoint` on a
  task that one of that worker's jobs holds, or held last, commits and pushes,
  and the server then refuses the handoff. This release refuses it before it
  commits.
- Before upgrading a client, look at the `env` list of each worker in
  client.toml. A worker that lists a name starting with `AUTOBAHN_` or
  `GIT_CONFIG_`, or `GIT_DIR`, `GIT_COMMON_DIR`, `GIT_WORK_TREE` or
  `GIT_INDEX_FILE`, is no longer dispatchable, with a role or without.
  `list_workers` gives the reason.
- Clients of 0.1.34 and earlier refuse a client.toml that has `[roles.*]`,
  `set_env` or `set_env_from_file`. Upgrade every client that reads the file,
  and restart the sessions and the service that use it, before adding them.
- To let the client service finish role jobs, run
  `autobahn-client service install` again with the roles' token variables
  set.
- Let role jobs finish before going back to 0.1.34. An older client leaves an
  unfinished role job alone, and the SQL above deletes its tokens. A role
  job's kept release and pending attempt are in `role-release.pending.json`
  and `role-attempt.pending.json`, which an older client does not read.
- A client older than 0.1.28 does not name the job when it releases a job
  that has no handoff (a job canceled while queued), so the server refuses
  the release and the task stays leased until the lease ends. Upgrade such a
  client first.
- autobahn-skills 0.4.17 adds the `research` skill. It works with a 0.1.34
  server and client, so update it last. Run `git pull` in the autobahn
  checkout, then `claude plugin update autobahn-skills@autobahn` for Claude
  Code, `agy plugin install ./plugins/autobahn-skills` for Antigravity unless
  `~/.gemini/config/plugins.json` loads the checkout in place, and the `ln`
  loop under "The skills" in README.md for Codex, which links the new
  `research` directory. pi reads the skills from the checkout. Restart the
  agent sessions that should have the skill.

### Added

- autobahn-server: an actor can have a role, which decides its intake, accept,
  claim and flags settings and whether it may record reviews and complete
  tasks. Set it with `autobahn-admin token-create --role ROLE` or
  `actor-role HANDLE [--agent NAME] ROLE|none`; the commands that change one
  setting refuse an actor with a role. `whoami` shows `role`. Existing actors
  have none and keep their settings (AB-2239).
- autobahn-server: tools `mint_job_token` and `revoke_job_token`. A role's
  token issues two short-lived tokens for one dispatched job, for its
  supervisor and its worker, which expire with the job's lease. On any other
  task they are refused `claim_task`, `log_progress`, `release_task`,
  `write_handoff`, `update_task`, `record_attempt`, `complete_task`,
  `write_memory`, `add_group_jobs` and `abandon_group`. A call that names
  another job in `job`, `job_id`, `idempotency_key` or `agent.session_id` is
  refused. Reading other tasks is allowed. The worker's token is
  also refused `claim_task`, `release_task`, `write_handoff`,
  `record_attempt` and `revoke_job_token` on its own task. `whoami` shows the
  token's `job_id`, `task`, `task_id` and `job_side` (AB-2239).
- autobahn-client: `dispatch` takes `role`, with `worker`. The job then runs
  as the role's actor with two tokens of its own, issued with the token in
  the variable that `[roles.<role>].token_env` names, and revoked when the job
  is done. The worker has to be Claude Code, with a command that starts
  `claude --strict-mcp-config --mcp-config <file>` and passes none of
  `--plugin-dir`, `--plugin-url`, `--agents` and `--settings`. It gets a copy
  of that file with its own token in the autobahn and autobahn-client
  entries. Any other MCP server has to be listed in
  `[roles.<role>].extra_mcp_servers`. Dispatch refuses, before it claims the
  task, an attempt group with a role and a worker whose command, MCP file or
  environment could give it another tracker token: another MCP server, a
  variable that holds a token, or a token the client holds in any argument,
  MCP entry or variable value. The worker still runs as the same user as the
  client and can read the client's token files until AB-87 separates them.
  `job_status` shows the job's `role` (AB-1284).
- autobahn-client: worker keys `set_env`, a table of values, and
  `set_env_from_file`, a table of variable names to file paths, set variables
  in the worker's environment, so a wrapper script is not needed for that.
  Dispatch reads the files before it claims the task and removes one trailing
  newline. A client.toml with `set_env` must not be readable by others
  (AB-1284).
- autobahn-client: `service install` also writes the token variable of every
  role (AB-1284).
- autobahn-skills: a `research` skill for research flags. The lead triages
  each flag on its abstract and answers clear cases at once. A paper that may
  matter is read by a worker in a separate task labelled `research-read`,
  which writes the project doc `research/<flag ref>-<slug>` and files the
  tasks it calls for. The lead reviews the doc and answers the flag in the
  form the server allows: accept or decline when the flag is proposed, label
  and complete when it is not and has no accept or decline yet, and complete
  only, without a label, when it was already accepted or declined. A worker
  without the autobahn MCP tools puts the doc and its tasks in the handoff
  for the lead to write. `lead-resume` and `delegate` point to it
  (AB-2261).

### Changed

- autobahn-client: a worker whose `env` lists a name starting with
  `AUTOBAHN_` or `GIT_CONFIG_`, or `GIT_DIR`, `GIT_COMMON_DIR`,
  `GIT_WORK_TREE` or `GIT_INDEX_FILE`, is not dispatchable, with a role or
  without. These would replace the job's own settings or point its git at
  another repository (AB-1284).
- autobahn-client: `checkpoint` on a task that a dispatched job of the same
  actor holds, or held last, is refused before it commits. The server refuses
  that handoff too (AB-1284).
- autobahn-client: a Claude Code worker whose command passes `--agents` gets
  no shared memories, with or without a role. An agent defined there can name
  MCP servers of its own (AB-1284).
- autobahn-client: a dispatch with no role is refused when the worker's own
  token belongs to an actor that has a role. Dispatch it with that role, or
  give the worker the token of an actor with no role (AB-1284).
- autobahn-client: a job's supervisor treats its lease as lost when a renewal
  returns one held for another session of the same actor (AB-1284).
- autobahn-server: a task's lease records the session id it was claimed with,
  returned as `lease_session_id`. A lease held for a dispatched job now
  refuses a `claim_task`, `release_task` or `write_handoff` by the same actor
  that names another session or none, which used to renew, release or write
  over the running job's lease. `release_task` with `force` by a trusted
  actor still works, and a lease taken by `pickup` is still renewed from any
  session. After a job's lease lapses, `write_handoff` by the actor that held
  it also has to name the job in `agent.session_id`. While an actor holds a
  job's lease, its `record_attempt` is refused unless `job_id` is that job or
  one that has claimed the task (AB-2239).
- autobahn-server: `token-list` has a new column `expires`, before `revoked`.
  It is `-` for every token but a job's. An expired token is listed only with
  `--all` (AB-2239).

## 0.1.34 - 2026-12-21

autobahn-client changes in this release, and autobahn-skills goes to 0.4.16
with new instructions for lead sessions under pi. autobahn-server has no change
in behaviour, and researcher stays at 0.9.8.

### Upgrading from 0.1.33

- Install the client on each machine that runs agents, then restart the agent
  sessions there: a session keeps the client it started with. A server at
  0.1.33 needs no change.
- autobahn-skills 0.4.16 tells a lead session under pi how to get its session
  id. pi reads the skills from the autobahn checkout, so run `git pull` there
  before restarting pi. The Claude Code instructions do not change in
  substance; to update that copy too, run
  `claude plugin update autobahn-skills@autobahn` after the pull.

### Changed

- On a client started with `--agent antigravity`, `pickup`, `checkpoint`,
  `complete` and `select_attempt` record the model id when the session passes
  the name agy shows for the model. The client looks the name up in the output
  of `agy models`, which it keeps for 30 minutes, and records the name
  unchanged when no single model matches. A Codex, Claude Code or pi session is
  unaffected, and so is an agy session that passes its id: only a value that
  looks like a name asks agy. Headless workers already recorded the `model` of
  their `client.toml` entry (AB-1393).

### Fixed

- `record_lead_usage` now records a lead session running under pi. It failed
  before, because it read only Claude Code transcripts. Under pi, pass
  `session_id` on every call: run `echo $PI_SESSION_ID` with pi's shell tool
  and use the result. A call without it fails with an error that says so. The
  transcript is looked for in `PI_CODING_AGENT_SESSION_DIR` and one level
  below it when that is set, else one level below
  `$PI_CODING_AGENT_DIR/sessions`, else `~/.pi/agent/sessions`. A session
  stored elsewhere with pi's `--session-dir` or its `sessionDir` setting is
  not found unless `PI_CODING_AGENT_SESSION_DIR` names its directory in the
  `env` of autobahn-client's entry in pi's `mcp.json`. In a forked session,
  the messages copied from its parent are not counted; they count when the
  session they came from is recorded. The cost recorded is the one pi reports,
  not a list-price figure. A Claude Code session is recorded as before, except
  that one started from pi's shell must pass `session_id` if its version sends
  no tool-use id (AB-2226, AB-2241).

## 0.1.33 - 2026-12-19

Only researcher changes in this release. autobahn-server, autobahn-client and
the plugins are the same as in 0.1.32 apart from the version number.

### Upgrading from 0.1.32

- researcher 0.9.8 keeps database schema 12, so a database 0.9.7 has opened
  needs no migration. Installing the package restarts `researcher-serve` if
  it is running, and no other unit.
- A 0.9.7 judge run in flight goes on, and the restarted `serve` takes its
  verdicts. It holds `<db>.judge-lock` exclusive, so a new judge fails with
  `another judge run is using this database` until it ends, as before.
- Run `fetch`, `match post`, `match feedback` and `match digest` as the user
  `serve` runs as (`researcher` for the package), as 0.9.7 asked for
  `match judge`: they now write through its socket, which is mode 0600, and
  fail if they may not open it. While a 0.9.7 `serve` is still running, they
  write directly, with one warning a run naming `researcher-serve`. To keep
  every command off `serve`, set `RESEARCHER_WRITES=direct` (for the
  package's units, in `/etc/researcher/daily.env`) and leave
  `RESEARCHER_JUDGE_WRITES` unset.
- A judge started while `researcher-serve` is stopped waits 60 s at its start
  before it judges without claims, because a stopped `serve` leaves its
  socket file. Set `RESEARCHER_WRITES=direct` for a judge on such a host to
  skip the wait.
- To go back to researcher 0.9.7, install it; its package restarts a running
  `researcher-serve`. The database needs no change. A 0.9.8 judge run in
  flight goes on without claims, and a 0.9.7 judge fails with `another judge
  run is using this database` until it ends.

### Added

- researcher 0.9.8: several `match judge` runs can run on one database at once,
  such as a backfill beside the daily run. Each takes a claim from `serve` on a
  (paper, profile, model, prompt) pair before it asks the model, 512 pairs at a
  time, and holds its claims on one connection that `serve` drops when the
  judge exits. A pair another judge holds is judged after the rest of the
  range, once it is free, or skipped if that judge wrote it. A run whose
  waiting pairs stay held for an hour without their number falling ends with an
  error naming how many, and its `runs` row is `failed`. With claims a judge
  holds `<db>.judge-lock` shared; with no `serve` listening, or a `serve` from
  before this release, it holds it exclusive as before. If `serve` stops
  partway, the run goes on without claims, with one warning. `match judge`
  prints a line with the pairs it found held. The runs page shows a running
  judge even when a newer judge run, such as a backfill day, has finished
  (AB-1626).
- researcher 0.9.8: `match post`, `match feedback` and `match digest` write
  through `serve` under the retry rule `match judge` uses, and directly only
  when no `serve` listens or it cannot take the write; `RESEARCHER_WRITES`
  chooses for them too. Each prints how many writes went through `serve`, how
  many directly and how many retries it made; `match digest` prints it only
  when it sent its pairs to `serve` or tried to (AB-1627).
- researcher 0.9.8: `fetch` writes through `serve` in the same way, for
  OAI-PMH, RSS, Atom and a pull from another instance. A page's papers are
  written in parts of at most 1,000 papers or 1 MiB, each in its own
  transaction, also when no `serve` listens; with `RESEARCHER_WRITES=direct` a
  page is one transaction, as before. A pull's cursor is written with the last
  part, so a pull stopped partway can leave papers of a page stored with the
  cursor before them, and the next pull writes them again. Once a write has
  been retried for its 10 minutes, an OAI-PMH or Atom fetch stops walking its
  days, sends each later write once, and fails. `fetch` prints how many writes
  went through `serve`, how many directly and how many retries it made, also
  when it fails (AB-1628).

### Changed

- researcher 0.9.8: `match post` starts no pair, and no write but recording a
  created task's ref, once 3 minutes have passed since it started. Recording
  the ref keeps 180 s of retries of its own. The run prints how many pairs it
  left for the next one, and a run that only the deadline ended exits 0
  (AB-1627).
- researcher 0.9.8: `match feedback` stops, and exits 1, once its writes have
  taken 10 minutes, retries and waits included, so a `serve` that does not
  answer costs one run 10 minutes, not 10 for each task (AB-1627).
- researcher 0.9.8: `match digest` writes its files first and then records its
  pairs. If `serve` refuses them without recording them, the files are removed
  as before; if `serve` may still record them (a request that timed out), the
  files are kept and the command fails, so a flag is at worst reported twice,
  never recorded as reported and in no file. A digest of more than 20,000 pairs
  now fails before it writes a file, also when no `serve` listens; run that one
  with `RESEARCHER_WRITES=direct` (AB-1627).
- researcher 0.9.8: `match digest` waits up to 10 minutes for another digest
  run's `<db>.digest-lock`, as when a backfill digest meets the daily one; it
  failed at once before (AB-1627).
- researcher 0.9.8: a second verdict for a pair keeps the first, on the direct
  path and in `serve`; before, it replaced it. Two judges write the same pair
  only when one of them had no claims, such as during a `serve` restart
  (AB-1626).

### Fixed

- researcher 0.9.8: in 0.9.7, a write through `serve` (`match judge`, `run
  start`, `run finish`) stopped retrying when its next wait would pass its 10
  minutes, so it gave up up to 30 s early. The last attempt now starts as the
  10 minutes end (AB-1627).
- researcher 0.9.8: in 0.9.7, `serve` wrote a version 2 request whose line
  ended at the connection's close with no newline. A client that ran out of
  time just before sending the newline counts that attempt as not sent, so it
  could not know the request may have been written. `serve` now refuses such a
  line (AB-1627).
- researcher 0.9.8: in 0.9.7, a write through `serve` whose request was over 4
  MiB and too large to send before `serve` refused it was retried for 10
  minutes and then failed: `serve` closed the connection while the client was
  still sending, and the client took the closed connection for one to retry. A
  request only just over 4 MiB was answered `invalid` and failed at once. A
  request over 4 MiB now fails at once without being sent, or is written
  directly if no `serve` listens (AB-1628).

## 0.1.32 - 2026-12-18

Only researcher changes in this release. autobahn-server, autobahn-client and
the plugins are the same as in 0.1.31 apart from the version number.

### Upgrading from 0.1.31

- researcher 0.9.7 keeps database schema 12, so a database 0.9.6 has opened
  needs no migration.
- researcher 0.9.7: installing the package restarts `researcher-serve` if it
  is running, so it runs the new binary without a
  `systemctl restart researcher-serve` by hand. The pages and `/stream` are
  down during the restart. The package restarts no other unit, and still
  enables and starts none.
- A 0.9.6 judge run in flight keeps its old binary, and the restarted `serve`
  takes its batches. If it sends one while `serve` is restarting, it writes
  that batch and the rest of its run directly. A verdict is lost only if that
  direct write fails, and the next run judges it again.
- Run `match judge`, `run start` and `run finish` as the user `serve` runs as
  (`researcher` for the package). The write socket is mode 0600, and a command
  that may not open it now fails; 0.9.6 wrote directly. To write as another
  user, set `RESEARCHER_WRITES=direct`.
- If you set `RESEARCHER_JUDGE_WRITES=direct`, it still works, for the judge
  only. To keep `run start` and `run finish` away from `serve` too, set
  `RESEARCHER_WRITES=direct` in its place (for the package's units, in
  `/etc/researcher/daily.env`).
- To go back to researcher 0.9.6, install it and run
  `systemctl restart researcher-serve`; its package does not restart it. 0.9.6
  ignores `RESEARCHER_WRITES`, so set `RESEARCHER_JUDGE_WRITES=direct` again
  if you replaced it.

### Added

- researcher 0.9.7: `RESEARCHER_WRITES=serve|direct` chooses whether
  `match judge`, `run start` and `run finish` write through `serve` (the
  default) or on their own connection. `direct` makes no connection to
  `serve`. For the judge, `--writes` and `RESEARCHER_JUDGE_WRITES` win over it
  (AB-1625).
- researcher 0.9.7: `serve`'s write socket speaks protocol version 2, one
  operation per request (`judgements.upsert`, `runs.start`, `runs.progress`,
  `runs.finish`) with a request id. A retry with the same id is answered from
  memory for 15 minutes instead of being written again, and one that arrives
  while the first attempt is still being written is answered `pending`. A
  refused write names why: `database` (busy; try again), `storage` (disk full,
  I/O error, corrupt or read-only; logged as an error), `invalid`, `schema` or
  `protocol`. Version 1 batches from a 0.9.6 `match judge` are answered as
  before (AB-1624).
- researcher 0.9.7: `serve` logs each write with its operation, its rows and
  its waits for the connection, the lock and the commit, as a warning when it
  takes over 5 s (AB-1624).

### Changed

- researcher 0.9.7: `match judge`, `run start` and `run finish` send their
  writes through `serve` under one retry rule. 0.9.6 sent only the judge's
  verdicts there, and wrote `runs` rows directly (AB-1625):
  - A busy `serve`, no reply within 60 s or a closed connection is retried
    with the same request id, waiting 0.5 s and doubling to 30 s, for up to 10
    minutes; then the write fails. A progress update is not retried, and once
    another write has used up its 10 minutes the judge's last `runs.finish` is
    one attempt.
  - A write goes directly only when no `serve` listens (logged once a run at
    info level), or when the one listening has another schema or protocol
    version, as a 0.9.6 `serve` does (one warning a run naming
    `researcher-serve`).
  - Any other refusal fails the write. A failed write of verdicts or of the
    start or finish of its `runs` row ends `match judge` with an error; the
    next run judges the verdicts that were not written. `daily.sh` logs a
    failed `run start` or `run finish` and goes on.
  - Each write tries `serve` again, so a judge whose `serve` restarts goes
    back to it. In 0.9.6 the first batch `serve` did not take sent the rest of
    the run directly, one verdict per write. Batches now stay up to 64
    verdicts or 5 s when written directly, so a judge killed on a host with no
    `serve` can lose that many; `RESEARCHER_WRITES=direct` stores each verdict
    as it arrives.
- researcher 0.9.7: a failed progress update of `match judge` is a warning
  instead of ending the run. `match judge` prints its retries, and `run start`
  and `run finish` log how they wrote (AB-1625).
- researcher 0.9.7: `serve` takes 32 write connections at once instead of 8
  (AB-1624).

## 0.1.31 - 2026-12-18

### Upgrading from 0.1.30

- Back up the server's database first (with the backup snippet under
  "Upgrading from 0.1.25" below and `v=0.1.30`). This release adds migration
  0026, which `autobahn-server` applies when it starts. On a migrated database
  a 0.1.30 `autobahn-server` refuses to start. To go back without the backup,
  stop `autobahn-server`, run
  `ALTER TABLE attempts DROP COLUMN agent_session_id;` and
  `DELETE FROM _sqlx_migrations WHERE version = 26;` in `sqlite3` on the
  database, then start 0.1.30. Only the recorded conversation ids are lost.
- autobahn-server and autobahn-client can be upgraded in either order. A
  0.1.30 server ignores the `agent_session_id` a 0.1.31 client sends, and a
  0.1.30 client sends none. No configuration or environment variable changes.
- autobahn-client: both worker prompt templates change, so attempts
  dispatched by 0.1.31 record new `prompt_template_version` values.
- autobahn-skills 0.4.15: Claude Code installs the plugin update only when the
  version rises. Lead sessions apply the new result-claim checks of the
  experiment method review after the update; headless experiment workers get
  the new skill text from autobahn-client 0.1.31.
- researcher 0.9.6 keeps database schema 12, so a database 0.9.5 has opened
  needs no migration. From 0.9.4 or older, follow "Upgrading from 0.1.29"
  first.
- researcher 0.9.6: the package does not restart `researcher-serve`, so run
  `systemctl restart researcher-serve` after installing. Until then the 0.9.5
  `serve` has no write socket, and `match judge` writes its verdicts directly
  and logs an info line. `serve` keeps serving pages, with a warning and no
  socket, when it cannot open the database read-write or bind the socket.
  Run `match judge` as the user `serve` runs as (`researcher` for the
  package): the socket is mode 0600, and a judge that cannot connect to it
  logs a warning and writes directly.
- researcher 0.9.6: `RESEARCHER_JUDGE_WRITES=direct` in
  `/etc/researcher/daily.env`, or `match judge --writes direct`, makes the
  judge write each verdict on its own connection and never connect to
  `serve`. If you set it, remove it once `researcher-serve` 0.9.6 is running.
- researcher 0.9.6: `scripts/daily.sh` now fetches missed days after an RSS
  fetch (`BACKFILL_DAYS`, default 7), so a day an RSS run missed is filled
  without the `fetch --from` run described under "Upgrading from 0.1.29",
  while it is within `BACKFILL_DAYS`. With the backfill on, a `SETS` entry
  that is an RSS name, such as `cs.DC` or `quant-ph`, makes the script exit 1
  before any command. Change each entry to its OAI-PMH set spec (`cs:cs:DC`,
  `physics:quant-ph`), or set `BACKFILL_DAYS=0` in `/etc/researcher/daily.env`.
  `install-daily.sh` does not pass `SETS`, `BACKFILL_DAYS` or
  `RESEARCHER_JUDGE_WRITES` to the launchd agent, so on macOS set them in the
  plist's `EnvironmentVariables`, and again after each `install-daily.sh`,
  which rewrites the plist.

### Added

- autobahn-server, autobahn-client: an attempt from an `agy` worker with
  `trajectory_format = "antigravity-stream-json"` records the stream's
  `conversation_id` as `agent_session_id`, in a new nullable `attempts`
  column (migration 0026). `list_attempts` returns it, and
  `agy --conversation <id>` resumes the run. Only the id is kept; the server
  drops a value that is not 1 to 128 ASCII letters, digits, `-` or `_`.
  Attempts recorded before this, from other workers, or by a 0.1.30 client
  have none, and a 0.1.30 server ignores the field (AB-1394).
- researcher 0.9.6: `researcher serve` takes the judge's verdicts on a Unix
  socket, `<db>.write.sock` (mode 0600, not reachable from the LAN), and
  writes each batch in one transaction. `match judge` sends its verdicts there
  in batches of up to 64 rows or 5 seconds, instead of one transaction per
  verdict, and prints how many went through `serve` and how many directly.
  When `serve` does not take a batch (no socket, nothing listening, a
  refusal, or no reply within 60 s), the judge writes that batch itself and
  writes directly for the rest of the run. It logs the reason once: at info
  level when there is no socket file or nothing listens on it, as on a host
  with no `serve` or after one was killed, and as a warning otherwise.
  `serve` now also opens one read-write connection; `serve --read-only` opens
  neither it nor the socket. `match judge --writes direct`, or
  `RESEARCHER_JUDGE_WRITES=direct`, writes each verdict directly as 0.9.5 did
  (AB-565, AB-1283).
- researcher 0.9.6: after its RSS fetch, `scripts/daily.sh` fetches each day
  from `BACKFILL_DAYS` (default 7) days ago through yesterday that has no
  completed harvest, with `fetch --source oai --from <day> --until <day>`.
  Since 0.9.5 the RSS default fetched only the current announcement, so a day
  whose daily run failed or did not run was never fetched. On a day with
  nothing missing the backfill sends no request; a missed weekday of `cs` costs
  about 42 OAI-PMH requests. The backfill does not fall back to Atom, which
  would store the papers submitted on that day rather than those announced on
  it; while OAI-PMH is down the day stays missing. The backfill stops at the
  first day whose fetch fails, logs the days still missing, and does not fail
  the run. A fetch ends early at the first request that still fails after its
  retries, which takes at most 80 minutes. Requests that succeed only after
  retries are not limited, so a slow OAI-PMH endpoint can delay the judge
  longer. `BACKFILL_DAYS=0` turns it off (AB-1241).
- researcher 0.9.6: `researcher missing --from <day> [--until <day>] [--set
  <set>]...` prints the days on which a set has no completed harvest, one per
  line, reading only the database (AB-1241).

### Changed

- autobahn-client: the worker prompt and the experiment prompt tell a worker
  to run the repository's `.autobahn/pre-handoff`, if it has one, and fix
  what it reports before writing the handoff. Both prompt template versions
  change, so attempts record new `prompt_template_version` values (AB-1242).
- autobahn-client, autobahn-skills 0.4.15: the experiment prompt and the
  experiment skill ask for one result claim per compared metric in the doc's
  conclusion, naming its experiment ids, in one of these forms where it fits:
  `Significant: <metric> differs by <Y>; the noise floor is <X>.`,
  `Indeterminate: <metric> differs by <Y>, within the noise floor of <X>.`,
  or `Valid for <metric> comparison: <condition>.` paired with a
  `Significant` or `Indeterminate` claim about the same metric. The method
  review fails a compared metric with no result claim, a `Significant` claim
  whose difference is within the floor, and a `Valid for` claim whose
  condition a run did not meet; a claim in another form is reviewed on its
  evidence. The experiment prompt embeds the skill, so headless experiment
  workers get this with autobahn-client 0.1.31, and lead sessions get the
  method review with the 0.4.15 plugin. The experiment prompt template
  version changes (AB-1282).
- researcher 0.9.6: when the backfill is on (an RSS fetch, the default, with
  `BACKFILL_DAYS` above 0), `scripts/daily.sh` exits 1 before any command if
  a `SETS` entry is an RSS name (`cs.DC`, `quant-ph`) instead of an OAI-PMH
  set spec (`cs:cs:DC`, `physics:quant-ph`). The message goes to stderr
  before the run's log file is opened: to the unit's journal, or to
  `launchd.log` on macOS. The RSS fetch takes either form. Set
  `BACKFILL_DAYS=0` to keep using RSS names (AB-1241).

### Fixed

- researcher 0.9.6: `researcher serve` answers 400 for a `%` in a query name
  or value that is not followed by exactly two ASCII hex digits, on `/`,
  `/papers` and the `/api/v1/` routes. `%+1` used to decode to the byte 0x01
  and answer 200 (AB-567).
- researcher 0.9.6: `researcher serve` answers 400 for a query value that
  decodes to a NUL byte (`%00`) on `/`, `/papers` and the `/api/v1/` routes
  (AB-567).
- researcher 0.9.6: a judgement row whose `matches` is not a JSON array of
  strings no longer makes `/`, `/day/<date>`, `/api/v1/overview` and
  `/api/v1/day/{date}` answer 500. The row is left out and a warning names
  the first such row. `/` and `/day/<date>` say how many flags were left
  out; the two API routes leave the row out without saying so (AB-567).
- researcher 0.9.6: the papers heatmap on `/` is headed "Papers per
  submission day", since it counts papers by v1 submission day, not by
  ingest (AB-567).
- autobahn-server: the papers heatmap on the web UI's `/research` is headed
  "Papers per submission day", for the same reason (AB-567).

## 0.1.30 - 2026-12-17

### Upgrading from 0.1.29

- autobahn-server: no migration. `/research` stays off until
  `AUTOBAHN_RESEARCHER_URL` (or `--researcher-url`) is set. Point it at a
  `researcher serve` of 0.9.5: with 0.9.4 the paper, digest and feedback pages
  answer 501 and run status is missing, and 0.9.3 and older have no `/api/v1`.
- researcher 0.9.5: the first command that opens the database, other than
  `serve`, migrates it one way from schema 11 to 12, and 0.9.4 and older refuse
  a schema 12 database. Before installing, stop researcher's timers and
  services (`researcher-post.timer` opens the database every 2 minutes) and
  copy the database with `sqlite3 researcher.db "VACUUM INTO '<copy>'"`. A `cp`
  of `researcher.db` alone misses writes that are still in `researcher.db-wal`.
  The package does not stop or restart the timers or services. `serve` does not
  migrate, so before starting it again run `mirror status`, which does. For the
  Debian package that is
  `sudo -u researcher researcher --instance /var/lib/researcher mirror status`.
  Without `--instance` or `--db`, `researcher` creates and opens
  `researcher.db` in the current directory.
- researcher 0.9.5: `scripts/daily.sh` now fetches today's announcement from
  RSS, where it used to harvest every unfinished day of the last `WINDOW_DAYS`
  over OAI-PMH.
  - To keep the old behavior, set `FETCH_SOURCE=oai` in
    `/etc/researcher/daily.env`. `source = "oai"` in `config.toml` does not
    keep it. `install-daily.sh` does not pass `FETCH_SOURCE` to the launchd
    agent, so on macOS set it in the plist's `EnvironmentVariables`, and again
    after each `install-daily.sh`, which rewrites the plist.
  - Instances that pull a stream keep pulling it.
  - An RSS run does not fetch a day that an earlier run missed. To fill one,
    run `researcher --instance <dir> fetch --from <YYYY-MM-DD>`. If OAI-PMH is
    unreachable, that command now falls back to the Atom API, which returns no revisions of older
    papers and no deletions, and marks past days final. Pass `--source oai` to
    prevent that.
  - Days fetched only from RSS stay "harvest pending" in the heatmaps, and the
    default `stats` range does not advance past them, until an OAI-PMH or Atom
    run covers them.

### Added

- researcher 0.9.5: Atom API (`https://export.arxiv.org/api/query`) date-window
  backfill and automatic OAI-PMH fallback (AB-1239). Default date-range
  `researcher fetch --from <YYYY-MM-DD>` runs (and `--source auto`) still
  prefer OAI-PMH `arXivRaw` when healthy, and now automatically fall back to
  paced Atom API `submittedDate:[YYYYMMDD0000 TO YYYYMMDD2359]` queries for
  remaining unharvested set-days when OAI-PMH `ListSets` or `ListRecords`
  aborts with `Unreachable` (for example during an HTTP 429/503 outage);
  pass `--source oai` or `--no-fallback` to disable automatic fallback, or
  `--source atom` (`source = "atom"` in `config.toml`, or `FETCH_SOURCE=atom`
  in `scripts/daily.sh`) to backfill directly over Atom. `FETCH_SOURCE=auto`
  makes `scripts/daily.sh` use OAI-PMH with the Atom fallback.
  Maps top-level sets (`cs`, `stat`, `math`), single-category archives
  (`quant-ph`, `gr-qc`), OAI colon specs (`cs:cs:DC`, `physics:astro-ph`), and
  the `physics` group to Atom `cat:` clauses, paginates until
  `start + returned >= opensearch:totalResults` (splitting days into narrower
  minute windows if `totalResults` exceeds 10,000), paces requests at least
  `--delay-secs` (enforced `>= 3` s against live `export.arxiv.org`) with
  retry waits floored at the delay, upserts via `Db::upsert_papers` (a missing
  value does not overwrite a stored `license`, `submitted` or `comments`), and
  updates `harvests` with each feed's UTC `<updated>`
  timestamp so past days become `Final` and already-completed OAI-PMH days are
  skipped.
  - Library callers: new public module `researcher::atom_fetch`
    (`AtomHarvester`, `AtomFetchPlan`, `AtomFetchReport`, `FallbackFetchReport`,
    `run_atom_fetch`, `run_fetch_with_atom_fallback`); `researcher::atom` adds
    `category_query` and `date_window_query`; `researcher::instance::Source`
    adds the `Atom` variant; `researcher::harvest::FetchReport` adds the public
    field `completed: Vec<(String, NaiveDate)>`.
- researcher 0.9.5: daily arXiv RSS ingest (`https://rss.arxiv.org/rss/<set>`)
  with batched Atom API (`https://export.arxiv.org/api/query?id_list=...`)
  enrichment (AB-1238). `scripts/daily.sh` now defaults non-stream runs to
  `fetch --source rss` (override with `FETCH_SOURCE=oai` for OAI-PMH
  date-range harvests, and optional space-separated `SETS` for `--set`);
  instances configured with `from = "<URL>"` keep pulling their stream
  unchanged. Adds `fetch --source rss` and `--atom-batch-size <1..=100>`
  (default `75`), `source = "rss"` in instance `config.toml` (`instance get
  source` prints `rss`), pure RSS 2.0 and Atom 1.0 XML parsers (`rss.rs`,
  `atom.rs`), batched Atom `id_list` enrichment (`rss_fetch.rs`, paced by
  `--delay-secs`, enforced `>= 3` s against live `export.arxiv.org`, with
  429/503 retry waits floored at the delay) that degrades gracefully to RSS
  metadata when Atom is unreachable, and SQLite upserts (`Db::upsert_papers`)
  in which a missing value does not overwrite a stored `license`, `submitted`,
  `comments`, `latest_version` or `latest_posted`.
  - Library callers: `researcher::instance::Source` adds the `Rss` variant;
    new public modules `researcher::rss`, `researcher::atom`, and
    `researcher::rss_fetch`, plus `researcher::db::PaperUpsert` and
    `Db::upsert_papers`.
- autobahn-server: `autobahn-admin propose-tasks --label <LABEL> [--project <KEY>] [--dry-run]`
  marks existing open tasks (`backlog` or `ready`) carrying `<LABEL>`, created
  by an actor with `files_flags` on, with `proposed = 0`, no `task_accepted`
  event, and neither `relevant` nor `not-relevant` as proposed in `backlog`
  (AB-546). Each proposed task has `updated_at` advanced by the intake-gate
  rule (at least the start of the next second) and records a `task_updated`
  event with `reproposed: true` (plus `state` when moving from `ready`).
  Matching tasks holding a live lease (`lease_expires_at` in the future) are
  skipped and reported; expired leases are cleared. Runs one transaction per
  project, resolves `--project` across current keys and key aliases, supports
  `--dry-run` without writing to the database, and is idempotent on re-runs.
- researcher 0.9.5: schema v12 (`runs` table), run tracking across `match
  judge`, `mirror index`, `mirror fetch`, and `scripts/daily.sh` (via
  `researcher run start|finish`), and `GET /api/v1/runs` (AB-576,
  `docs/research-portal.md` Sections 2.3 and 6 item 4). Bumps `SCHEMA_VERSION`
  from `11` to `12` with an additive `runs` table and `(kind, id DESC)` index.
  `judge::run_judge` inserts a `kind = 'judge'` row on start (stripping any
  userinfo from `url`), updates `done`/`updated_at` every 100 pairs, and
  records `finished_at`/`status` on exit; `mirror::run_index` and
  `mirror::run_fetch` record `kind = 'mirror'` rows with `wanted` in `total`
  and mirrored wanted count in `done`; `scripts/daily.sh` records `kind =
  'daily'` runs via `researcher run start daily` and `researcher run finish
  <id> --status ok|failed`. `researcher serve` adds `GET /api/v1/runs`
  (advertised as `"runs"` in `/api/v1/health` `capabilities`, gated behind the
  4-slot heavy-query cap and `4.5 s` SQLite `progress_handler` deadline),
  reclassifying stale unfinished `running` rows (`updated_at` older than 30 min
  for `judge`, 6 h for `daily`/`mirror`) as `abandoned` rather than `current`,
  stripping URL userinfo on both write and read, and computing mirror counts
  via fast SQLite aggregates on `pdfs`/`texts` plus the latest `mirror` run row
  without calling `mirror::wanted` per request.
- autobahn-server: research portal AB-576 (`docs/research-portal.md` Sections
  2.3, 4.3, and 6 item 4, AB-576). Fetches `/api/v1/runs` in parallel with
  `/api/v1/overview` on `/research` and `/research.json` (degrading cleanly to
  `200 OK` with `runs: null` and a muted `runs_note` on `404 unknown_route`,
  non-JSON `404`, or optional-endpoint errors from an older or busy `researcher
  serve`), strips URL userinfo as defense in depth, and renders the Runs &
  Mirror status section in `Research.svelte` (`ts-rs` bindings in
  `web/src/lib/types/api.ts`, rebuilt `web-dist/`), keeping `CSP`
  (`form-action 'none'`) unchanged with zero `{@html}` and no new standalone
  HTML in `researcher serve`.
- autobahn-server: research portal AB-577b (`docs/research-portal.md` Section 6
  item 5, AB-577). Mounts `/research/papers/{*id}`, `/research/papers.json/{*id}`,
  `/research/digest`, `/research/digest.json`, `/research/feedback`, and
  `/research/feedback.json` when `--researcher-url` is configured
  (`web/research-paper.html`, `ResearchPaper.svelte`, `web/research-digest.html`,
  `ResearchDigest.svelte`, `web/research-feedback.html`, `ResearchFeedback.svelte`,
  `Digest` and `Feedback` tabs in `ResearchNav.svelte`, `ts-rs` bindings in
  `web/src/lib/types/api.ts`, rebuilt `web-dist/`). Links paper titles across
  `/research`, `/research/day/{date}`, `/research/papers`, `/research/digest`,
  and `/research/feedback` to Rust-validated `/research/papers/{id}` (supporting
  old-style arXiv IDs such as `cs/0701001`) alongside external
  `https://arxiv.org/abs/{id}` (`rel="noopener noreferrer"`). Joins live task
  triage status (`Service::task_states_by_refs`) on Paper detail, Digest, and
  Feedback `not_relevant_reasons`, and live open `research-flag` inbox counts
  (`Service::open_flags_by_project`) on Feedback, linking directly to `/t/{ref}`
  and `/p/{key}?proposed=true` with no unauthenticated web feedback form. Orders
  confirmed digest flags first and dims rejected ones, preserves `404 not_found`
  vs `unknown_route` -> `501` mapping, enforces expanded `--ui-exclude-project`
  aliases, existence-probing parity, and defense-in-depth post-filtering
  (including recomputing Feedback `totals` when hidden profiles are dropped),
  and keeps `CSP` (`form-action 'none'`) unchanged with zero `{@html}`.
- autobahn-client: `select_attempt` MCP tool calling the server's
  `select_attempt` (defaulting `agent` to the client's `--agent`, preferring
  Codex's `_meta["x-codex-turn-metadata"].model` when present, refused in a
  dispatched worker, and deleting no branches), and attempt-group branch
  cleanup in `complete` with state `done` (AB-539). Once the task's newest
  counting group (ignoring a newer group abandoned with no attempt and every
  remaining slot canceled) has a selection and the chosen attempt's branch is
  in the remote's default branch (or the selection chose no attempt),
  `complete` deletes the chosen branch and all not-chosen group branches
  (`task/<ref>-<group id>-<job id>`) across the task's groups on the remote
  (with `--force-with-lease` against each not-chosen attempt's recorded commit,
  keeping any branch that moved with a warning), locally, and their clean job
  worktrees (including detached worktrees whose `HEAD` has no unpushed commits
  beyond the attempt). When no selection exists, or while the chosen branch is
  not yet in the default branch, all group branches are kept and named in
  `git.warnings`.
  - Library callers: `autobahn_client::complete::Cleanup` adds the public field
    `deleted_remote_group_branches: Vec<String>`, and `SelectionAck` moves to
    `autobahn-types` (re-exported by `autobahn_server::model`).
- autobahn-server: research portal P2b (`docs/research-portal.md` Section 6
  item 3, AB-1232). Mounts `/research/papers` and `/research/papers.json`
  when `--researcher-url` is configured (`web/research-papers.html`,
  `web/src/pages/ResearchPapers.svelte`, `Papers` sub-nav tab in
  `ResearchNav.svelte`, `ts-rs` bindings in `web/src/lib/types/api.ts`, rebuilt
  `web-dist/`). Parses and validates `title`/`author` (200-byte cap),
  `category`, `since`/`until` (`YYYY-MM-DD`), `page`, `page_size` (`1..=100`),
  and `include_categories` via `RawQuery` (rejecting unknown parameters and
  caller-supplied `exclude_projects` with split HTML `ErrorPage` vs JSON
  `{"error": "..."}` `400` responses), joins live task triage status on flagged
  verdicts in one batched `Service::task_states_by_refs` call, constructs
  external arXiv URLs in Rust (`https://arxiv.org/abs/{validated_id}`,
  `rel="noopener noreferrer"`, zero `{@html}`), enforces expanded
  `exclude_projects` aliases plus defense-in-depth post-filtering across
  profiles, verdicts, task links, `none_profiles`, and `unjudged_profiles`
  while keeping public paper metadata visible, and implements search/filter
  submission via CSP-safe `onsubmit` + `preventDefault()` + `URLSearchParams` +
  `window.location.assign` (`form-action 'none'` unchanged) with plain
  `<a href>` `Clear` and `Previous`/`Next` pagination.
- autobahn-server: research portal P2a (`docs/research-portal.md` Section 6
  item 2, AB-1230). Adds optional `--researcher-url <URL>` /
  `AUTOBAHN_RESEARCHER_URL` to `serve` with startup URL/SSRF validation
  (requiring `http`/`https`, host, empty or `/` path, and no userinfo, query,
  or fragment; rejecting link-local/cloud-metadata IPs `169.254.0.0/16`,
  `fe80::/10`, `fd00:ec2::254`, IPv4-mapped IPv6 equivalents, `0.0.0.0`, and
  `::`; logging a startup warning on non-loopback `http`), moves `reqwest` to
  `[dependencies]` (`features = ["json", "query", "rustls"]`), and adds
  `ca-certificates` to `[package.metadata.deb] depends`. When configured, mounts
  `/research`, `/research.json`, `/research/day/{date}`, and
  `/research/day.json/{date}` in Svelte (`Research.svelte`,
  `ResearchDay.svelte`, shared `heatmap.ts` helper, `#autobahn-ui` nav toggle
  in `app::shell`/`Layout.svelte`/`templates/web/base.html`) while leaving the
  `CSP` (`form-action 'none'`) and existing `.json` schemas unchanged; when
  unset, `/research*` stays unmounted (`401` unauthenticated / `404`
  authenticated) and the `Research` nav tab stays hidden. Adds `ResearchClient`
  (`redirect::Policy::none()`, 2 s connect / 10 s & 5 s request timeouts,
  16 MiB response body cap, typed URL/query construction, split HTML `ErrorPage`
  vs JSON `{"error": "..."}` error mapping across
  `400`/`404`/`501`/`502`/`503`/`504`), extends `Hidden::load` with full
  `project_key_aliases` rename/merge expansion + existence-probing parity +
  post-filtering, and adds batched alias-aware `Service::task_states_by_refs`
  (at most 2 SQLite queries per chunk of 200 refs).
- researcher 0.9.5: `researcher serve` adds three read-only JSON API v1
  endpoints (`GET /api/v1/papers/{*id}`, `/api/v1/digest`, and
  `/api/v1/feedback`; AB-1231 / AB-577a, `docs/research-portal.md` Sections
  2.1–2.4) and advertises `paper_detail`, `digest`, and `feedback` in
  `/api/v1/health` `capabilities`. `/api/v1/papers/{*id}` validates unversioned
  arXiv IDs (including old-style `cs/0701001` and `cs.DC/0701001`, returning
  `400 bad_request` on invalid syntax and `404 not_found` when absent from
  `papers`) and returns paper metadata, mirror versions and latest text status,
  current-prompt and historical verdicts, `posted` rows, and `feedback` rows
  (omitting `feedback.client`). `/api/v1/digest` supports `date`, `mode=pending`
  (extending `digest::pending` with `mechanism` and `prompt`, returning `date:
  null` and `digest_date: null`), `project`, and `exclude_projects`, returning
  up to 90 newest `available_dates` and items ordered confirmed (`relevant`)
  first, then unanswered, then rejected (`not-relevant`) last, strong before
  weak, newest submitted first. `/api/v1/feedback` supports `since`, `until`,
  `project`, `reasons_limit` (`1..=200`, default `50`), and `exclude_projects`,
  returning per-profile and aggregate flag/recall counts, strong/weak/overall
  precision (excluding `none`, with `null` on zero denominator), and capped
  `not_relevant_reasons`. All three endpoints scope historical tables
  (`judgements`, `digested`, `posted`, `feedback`) to currently loaded visible
  profiles, serialize nullable `"project": string | null`, and enforce the
  4-slot heavy-query cap and `4.5 s` SQLite `progress_handler` deadline.

### Changed

- autobahn-server: the projects overview `/` now refreshes badges, task counts,
  last activity, recent memory activations, and heatmaps in place by polling
  `/overview.json?days=<current>` every 30 s while the tab is visible, pausing
  while hidden, fetching once on becoming visible, and skipping overlapping
  requests (AB-177). Failed fetches keep the last snapshot and show a stale
  note with the last update time until the next successful poll; a `401`
  response pauses silent polling and shows a session-expired note with a
  `Retry` button until `Retry` or a visibility resume succeeds. To permit
  same-origin `fetch`, the web UI `Content-Security-Policy` header adds
  `connect-src 'self'` (with no other new directive); because the middleware
  sends `CSP` on every UI response, this widens the policy for every web UI
  page and JSON endpoint.
- researcher 0.9.5: `match post` names the profile in a flag's title
  (`research: [<profile>] <paper title>`) and question ("Is this paper relevant
  to KEY (profile `<profile>`), and if so, to which of its problems?") when the
  run's plan maps more than one profile to the project; projects with one
  profile keep the existing title and question (AB-589).
- autobahn-skills 0.4.14: `delegate`, `lead-suspend` and `lead-resume` add
  procedures and handoff fields for stage 1 attempt groups (AB-542).
  `delegate` adds section 3 and `references/attempt-groups.md` covering
  group dispatch (`workers`/`samples`),
  extending or re-running failed slots (`dispatch` with `group` and
  `workers`/`replaces`, or `add_group_jobs`), canceling or abandoning
  (`cancel_job` with a group id, or `abandon_group`), reviewing each attempt
  from its `task/<ref>-<group id>-<job id>` branch without `pickup`,
  selecting with `autobahn-client`'s `select_attempt` (and handling
  newer-group and `earlier_selectable_group` refusals), merging only after
  `select_attempt`, and letting `complete` clean up not-chosen group branches
  and worktrees; it encodes the owner rules to alternate worker order between
  groups, never merge a group attempt before `select_attempt`, and rank all
  accepted attempts when three or more are accepted. `lead-suspend` and
  `lead-resume` add `list_groups`, `get_group`, an `## Attempt groups`
  handoff section (per-slot jobs, branches, review verdicts and selection
  status), and resume steps for open, unselected and unmerged groups.

### Fixed

- researcher 0.9.5: OAI-PMH retries (`harvest::Harvester::get`) in 0.9.1 to
  0.9.4 slept `0 s` (`wait_secs=0`) and fired immediate unpaced retries when
  an HTTP 429 or 503 response carried `Retry-After: 0` or a past HTTP-date
  (AB-1239). Retry waits in both OAI-PMH and Atom harvesters are now floored at
  the configured `--delay-secs` (default `3 s`).
- autobahn-client: two job-branch cleanup bugs around removal markers and
  `git show-ref` errors (AB-1108). First, in 0.1.28 and 0.1.29, if one
  cleanup's `git branch -D` failed (for example on a ref lock) and another
  cleanup deleted the branch and wrote its removal marker before the first
  cleanup rolled back, the first cleanup unlinked the second cleanup's marker
  and a third concurrent job reported autobahn's own cleanup on the
  informational line; rollback now unlinks the marker only if the file still
  holds the millisecond this cleanup wrote. Second, two `git show-ref` callers
  treated a non-1 `show-ref` error (such as exit 128 on a corrupt config or a
  ref pointing at a missing object) as "branch gone": failed-start cleanup
  (0.1.14 to 0.1.29) dropped the `autobahn-job-branches` record of a branch
  that could still exist, and `gc` worktree removal (0.1.11 to 0.1.29) skipped
  its unpushed-commit check (allowing a later succeeding `show-ref` to delete
  a branch with unpushed commits). Both now check refs through
  `Repo::ref_exists` and keep the branch, worktree and record on an error.
- autobahn-client: a dispatched worker that exited normally could be recorded
  as `timed_out` (`worker timed out: ...; it exited after SIGTERM`), in
  0.1.10 to 0.1.29, when a slow `git rev-parse` progress check overran the
  check interval or the worker exited during the deadline's final progress
  check (and during recovery's worker watch in 0.1.27 to 0.1.29). The
  supervisor now reaps an exited worker before ready timers or stop actions,
  races each progress check against worker exit, resets the check interval
  after a probe completes, and re-checks worker liveness before recording a
  recovery timeout (AB-1235).
- autobahn-server: `project-merge` keeps a key merged into the source naming
  its workstream when the source is itself merged (0.1.27–0.1.29). Merging OLD
  into NEW wrote `workstream_slug_aliases` rows for OLD's workstreams; merging
  NEW into a third project wrote rows only for NEW's key and its rename
  aliases (not keys merged into it earlier), so a slug NEW had since OLD's
  merge, such as one created through the key OLD, named the third project's
  own workstream of that slug under OLD (`create_task project=OLD
  workstream=X` filed the task there). The merge now writes a row for every
  key the source's projects had, and leaves a row a key already has for a slug
  alone. `project-merge` prints the `workstream_slug_aliases` rows it wrote and
  the `project_merged` event carries them as
  `workstream_slug_aliases` (AB-591).

## 0.1.29 - 2026-12-16

### Upgrading from 0.1.28

- Back up the server's database first (with the backup snippet under "Upgrading
  from 0.1.25" below and `v=0.1.28`). This release adds migrations 0024 and
  0025. On a migrated database a 0.1.28 `autobahn-server` refuses to start, so
  rolling back requires the backup, or the steps for 0025 and then 0024 below.
- autobahn-server: migration 0024 adds the empty tables for the shared memory
  in `docs/memory.md` (AB-1080): `memories`, `memories_fts`, `memory_events`
  and `attempt_memories`, nine triggers on `memories`, `attempts.memory_arm`,
  `attempts.memory_fetch_status` and `tasks.lease_suppress_memories`. The
  service methods that write, review and read memories, refuse duplicates and
  contradictions, and mark stale memories are in the server (AB-1081,
  AB-1082); the MCP tools under "Added" call them (AB-1083).
  Also in this change: a prompt may carry up to 64 `prompt_sources` (was 16),
  and `project-merge` moves the source project's project-scoped memories to the
  target.
- autobahn-server: migration 0025 adds the empty tables `journal_syncs` and
  `journal_entries` (AB-584). Upgrade the server before running
  `autobahn-client journal-sync`, which an older server answers with 404.
- autobahn-client: a `client.toml` with the new `[memory]` table (`enabled`,
  off by default, and `human_token_cmd`) is refused by `0.1.28` and older
  clients (`deny_unknown_fields`). Upgrade every `autobahn-client` that reads
  `client.toml` to `0.1.29` (this release) before adding `[memory]` (AB-1085,
  AB-1086).
- autobahn-client: `dispatch` (and attempt groups) now refuses before claiming
  when the worker's actor has `can_accept = true` (closing the first-run window
  for worker tokens created without `--worker`, `docs/memory.md` Section 3).
  If an existing worker actor still has `can_accept = true`, run
  `sudo autobahn-admin actor-accept <handle> --agent <name> deny` or recreate
  the token with `--worker` (AB-1086).
- Rolling back 0025: stop `autobahn-server`, then in `sqlite3` on the database
  run `DELETE FROM doc_sections_fts WHERE source = 'journal';`, `DELETE FROM
  knowledge_fts_rowids WHERE source = 'journal';`, `DROP TABLE
  journal_entries;`, `DROP TABLE journal_syncs;` and `DELETE FROM
  _sqlx_migrations WHERE version = 25;`. Then do the steps for 0024 before
  starting 0.1.28. A sync after the next upgrade restores the entries.
- Rolling back 0024 to 0.1.28 while keeping what was written after the
  migration: stop `autobahn-server`, then in `sqlite3` on the database run
  `PRAGMA foreign_keys = ON;` and, in this order, `DROP TABLE
  attempt_memories;`, `DROP TABLE memory_events;`, `DROP TABLE memories_fts;`,
  `DROP TABLE memories;`, `ALTER TABLE attempts DROP COLUMN memory_arm;`,
  `ALTER TABLE attempts DROP COLUMN memory_fetch_status;`, `ALTER TABLE tasks
  DROP COLUMN lease_suppress_memories;` and `DELETE FROM _sqlx_migrations
  WHERE version = 24;`, then start 0.1.28. Without the `DELETE` 0.1.28 refuses
  to start (`VersionMissing`); without the column drops a later upgrade fails
  on duplicate columns. This drops any memories written since the upgrade;
  restore the backup instead if they matter. `tests/memory_schema.rs` runs
  these steps, after those for 0025, and then the migrations before 0024.

### Added

- researcher 0.9.4: `researcher serve` adds a read-only versioned JSON API
  (`GET /api/v1/health`, `/api/v1/overview`, `/api/v1/day/{date}`, and
  `/api/v1/papers`; AB-1229, `docs/research-portal.md` Sections 2.1–2.4)
  sharing structured query/filter/sort builders with the existing standalone
  HTML pages (`/`, `/days`, `/day/<date>`, `/papers`). Every `/api/v1/*`
  response carries `"api_version": 1`; non-2xx responses return a standard JSON
  error envelope distinguishing `not_found` (missing resource) from
  `unknown_route` (unrecognized `/api/v1/*` path), alongside `bad_request`,
  `no_model`, `method_not_allowed`, `timeout`, `busy` (with `Retry-After: 1`),
  and `internal`. Profile-bearing endpoints serialize nullable `"project":
  string | null` (never substituting the profile name when `autobahn` is unset),
  support case-insensitive `exclude_projects` filtering before totals, daily
  counts, judge activity, pagination, verdicts, `none_profiles`, and
  `unjudged_profiles`, and include `feedback` on overview/day flags and batched
  `task_ref` lookups on flagged `/api/v1/papers` verdicts. `stream::Server` is
  hardened with `rusqlite`'s `hooks` feature, `8` worker threads (up from `4`)
  with a `4`-slot concurrency cap on heavy portal/API queries (leaving threads
  free for `/stream` and `/api/v1/health`), panic-safe per-request SQLite
  `progress_handler` deadlines (`9 s` for overview/papers, `4.5 s` for day ->
  `504 timeout`), and a `5 s` API `busy_timeout` (`503 busy`), unconditionally
  cleared and restored to `30 s` after `catch_unwind` returns.
- autobahn-client: shared memory delivery in `pickup` and `dispatch`, gated off
  by default behind `[memory] enabled = false` in `client.toml` (AB-1086;
  `docs/memory.md` Sections 4, 6 and 10 item 7). With it off, no request is
  made to `/api/memories/context` and every prompt and `pickup` result is
  unchanged. When enabled: `pickup` and `dispatch` fetch
  `GET /api/memories/context` with a 5-second total timeout (at most one retry,
  no retry on 404) and proceed with a warning on 404 (`unsupported`) or error
  (`error`); `dispatch` frames owner rules and agent observations in separate
  `<autobahn-owner-rules>` and `<autobahn-agent-memories>` blocks using
  `ContextMemory::render` (escaping block tags), trims argv-mode prompts over
  `MAX_ARG_PROMPT` in reverse priority order (Tier 2 first, then Tier 1 by
  least-specific scope and reverse creation order) and caps distinct agent
  `prompt_sources` at `max_prompt_sources`, pins one snapshot across all slots
  of an attempt group so slots share `prompt_sha256`, and uploads
  `delivered_memories`, `memory_arm` (`always_on`) and `memory_fetch_status` on
  `NewAttempt`. Workers receive memories only when they pass Section 4's MCP
  check (Claude Code with `--strict-mcp-config` and `--mcp-config` naming zero
  servers or only `<server>/mcp` with the worker's own token; pi with
  `--no-mcp`); Codex and Antigravity (`agy`) workers receive none until
  equivalent checks exist. `prompt_template_version` changes to cover the
  optional memory blocks.
- autobahn-client: `memory-pending [--include-stale]`, `memory-approve` (single
  or multiple IDs, `--retract --reason`, re-scoping and conflict-override flags,
  or `--batch <batch-id>`) and `memory-verify` review, approve, retract and
  verify shared memories using only a human actor's token (verified via
  `whoami`, read from `--token-stdin`, `--human-token-file`,
  `[memory] human_token_cmd` in `client.toml`, or
  `~/.config/autobahn/human-token` mode `0600`; never read from `AUTOBAHN_TOKEN`,
  never passed on the command line, and never printed or logged). `--batch`
  prints every matching item, asks for confirmation, and approves only the
  exact `(id, updated_at)` pairs it printed. Upgrade every client that reads
  `client.toml` before adding `[memory]`, as older clients refuse unknown
  tables (AB-1085).
- autobahn-server: `autobahn-admin` (`autobahn-server`) commands
  `memory-approve`, `memory-retract`, `memory-retract-actor` and
  `memory-impact` administer memories directly on the local database;
  `memory-approve` records route `autobahn-admin`, `memory-retract-actor`
  retracts `active` and `proposed` rows in one transaction while reporting
  `superseded` rows without mutating chain links, and `memory-impact` audits
  first-order `delivered = 1` attempts and second-order memories across all
  statuses (AB-1085).
- autobahn-server: `attention` adds kind `memory_activated`, and `/` and
  `/overview.json` add `memory_activations`, reporting every activation of an
  `owner` or `user`-scoped memory (by either route, with import batches grouped)
  for 14 days with no early dismissal. `attention` lists `user`-scoped
  activations only to that user; the web UI omits their description, excludes
  `--ui-exclude-project` projects, and leaves `memory_activated` out of
  overview badges (AB-1085).
- researcher 0.9.4: `researcher serve` adds `GET /papers`, listing stored
  papers newest submission first (50 per page, excluding deleted and
  untitled rows) with each paper's verdicts under the current prompts, arXiv
  links, Previous/Next paging, and search by `title`, `author`, `category`,
  `since` and `until` (`/` links to it; AB-575).
- autobahn-server: `GET /api/memories/context` returns the shared memories to
  deliver for a task or a checkout: the owner's standing rules first, then what
  matches the task, in at most 8 KiB and 20 memories (AB-1084; called by
  `autobahn-client` when `[memory] enabled = true`, AB-1086).
- autobahn-server: `project_brief` lists the shared memories that apply in the
  project (`memories`, at most 40, `memories_total`, `owner_rules_over_cap`),
  with bodies for `detail` `full`, and its `inbox` counts `proposed_memories`,
  `stale_memories` and `stale_owner_memories`. `attention` has three new
  kinds: `proposed_memory`, `owner_rules_over_cap` and `stale_owner_memories`.
  Their items have the ids in `memories`, no `task`, and no `project` for
  memories of a customer, a repository or a person, so a reader of
  `GET /api/attention` must accept items without these fields (AB-1084).
- autobahn-server: `claim_task` takes `suppress_memories`, which hides shared
  memories from the holder until the lease is released or the task closed. It
  is for measuring work done without them (AB-1084).
- autobahn-server: an attempt records which shared memories its worker was
  given (`delivered_memories`, `memory_arm`, `memory_fetch_status`), and
  `training-export --exclude-model` leaves out attempts whose prompt held an
  excluded model's memory (AB-1084; sent by `autobahn-client` when `[memory]
  enabled = true`, AB-1086).
- autobahn-server: a worker or held actor can have 20 proposed memories
  waiting for review; `write_memory` refuses the next (AB-1084).
- autobahn-client: `dispatch` with `group` and `workers` adds slots to an
  attempt group (AB-538), one per listed worker, and reopens a finished group
  that has no selection. With `replaces: <job id>` and one worker it re-runs a
  job that failed for a reason outside the worker, as a new slot that replaces
  the old one: it starts from the group's base with the group's stored prompt,
  and the replaced slot's attempt stays listed but cannot be selected. The
  call writes its `add_group_jobs` request id to the group file first, so a
  repeat after a call that got no response adds no slot twice; a repeat with
  other arguments is refused until the first is repeated. It then dispatches
  the group's lowest planned slot.
- autobahn-server: MCP tools for shared memories, which are short facts, rules
  and preferences available to agents on every machine. `write_memory` writes
  or proposes one at `user`, `customer`, `project` or `repository` scope;
  `review_memory` accepts, retracts, verifies or flags one; `get_memory` reads
  one with its source and history. Who may do what is in `docs/memory.md`
  Section 3. Reconnect MCP clients to see the tools (AB-1083).
- autobahn-server: `search_knowledge` (MCP and `GET /api/search`) has a fifth
  source, `memory`. Active memories are in the default results and alternate
  with the other hits, so once there are memories, fewer docs, handoffs,
  reviews and journal entries fit in `limit`; pass `sources` to leave memories
  out. Over MCP, `scope`, `repo`, `mem_type`, `status`, `author`, `tainted` and
  `stale_only` filter memories, `detail` `full` adds their body, and `query`
  can be omitted to list them. A memory hit has a `memory` object, and a
  `user`-scoped one has no `customer`. The fields of other hits are unchanged
  (AB-1083).
- autobahn-server: the web task page (`/t/KEY-N`) has an "Attempt group"
  section for a task that has a group: the group's id, state, repository and
  base commit, one row per slot with its worker, model, state, attempt,
  outcome, newest review verdict and branch, and, once `select_attempt` has
  been called, the chosen attempt, its tiers and the reason. A task without a
  group is unchanged (AB-541).
- autobahn-client: `autobahn-client journal-sync --project KEY --repo DIR`
  copies the engineering journal (`docs/journal/*.md`) of a project's
  repository to the server, where `search_knowledge` finds it. It reads the
  remote's default branch, never the working tree, sends only changed entries,
  removes those deleted upstream, and refuses a checkout with no remote that
  fetches from the project's `repo`, a commit older than the synced one, and a
  held actor. `--dry-run` lists the changes. It is run by hand; nothing
  schedules it (AB-584; `docs/design.md`, "Journal sync").
- autobahn-server: `search_knowledge` (MCP and `GET /api/search`) has a fourth
  source, `journal`, for synced journal entries. Its hits carry `path` (in the
  project's repository, not a path for `read_doc`), `commit` and the entry's
  `status`. They are in the default results of a project with a synced
  journal; pass `sources` to leave them out. Entries are not docs: `list_docs`,
  `project_brief` and `export` do not show them. New routes `GET` and `POST
  /api/projects/{KEY}/journal`, and a `journal_synced` event in `catch_up`
  (AB-584).
- `training-export` writes `groups.jsonl`: one record per attempt group with
  a selection, in any state (an `abandoned` group with a selection is
  written and carries `"state": "abandoned"`). Each record has the group's
  base, prompt, selection and attempts, and each attempt has `slot`,
  `started_at`, `sibling_refs`, `default_branch_commit`, `tier`, its
  conversation and its diff. The manifest counts `groups` and
  `dpo_group_pairs`, and counts skipped groups under `groups: no selection`
  and `groups: no stored attempts` (AB-540).

### Changed

- autobahn-server: `list_groups` now returns attempt groups in insertion order
  (`rowid DESC`), matching `get_task`, `select_attempt` and `add_group_jobs`,
  so a clock step back or two groups created in the same millisecond no longer
  reorder it (AB-593).
- autobahn-server: `select_attempt` on an abandoned group with no attempt now
  names the earlier group that takes a selection when no live or newer counting
  group blocks it, and `add_group_jobs` refusing to reopen an older `finished`
  group now ends with the same next step as `select_attempt`: `select on <id>`,
  `select on <id> once it ends`, or `select on <id> once its attempt arrives,
  or start a new group` (AB-593).
- autobahn-client: a client connected to a dispatched worker (`AUTOBAHN_WORKER`
  set and not empty) now refuses `review_attempt`, before it reads a reviewer's
  transcript or calls the server, like it already refused `pickup`,
  `checkpoint`, `complete`, `dispatch`, `cancel_job` and `record_lead_usage`.
  A worker's client carries the token its agent profile registered for
  `autobahn-client`, which when one profile serves both interactive and
  dispatched runs is the interactive session's, so a worker could have recorded
  a verdict on an attempt, its own earlier ones included. The tools a worker
  may still call are unchanged: `list_workers`, `job_status`, `wait_job`,
  `extend_job` (its own job only), `subagent_usage` and `review_tier`. The
  worker prompt lists `review_attempt` among the tools a worker must not call,
  so `prompt_template_version` changes (AB-1107).
- Attempts that belong to a group no longer go through the task, base and
  prompt pairing in `dpo_attempts.jsonl`, which would have paired replaced
  and failed attempts. Their pairs come from the group's selection (a higher
  tier against a lower one, or a ranked attempt against a rejected attempt
  that succeeded and was not replaced), the chosen side must pass the same
  `is_good` check as other pairs, and the record has a `group` field (AB-540).
- researcher 0.9.4: `match post` and `match feedback` stop and exit 1 after 3
  consecutive pairs or tasks that fail because autobahn is unreachable (no
  connection, a timeout, HTTP 5xx, 401, 404 or 429), where they went through
  every remaining one, each with a 60-second timeout when autobahn hung.
  Pairs not reached are posted by the next run. A connection closed with no
  response now counts as unreachable, so for a pair judged more than 7 days
  ago it makes `match post` exit 1 (AB-571).
- researcher 0.9.4: `match post` retries recording a created task's ref for 3
  minutes while the database is locked, where it left the task to be searched
  for 30 minutes later (AB-571).
- researcher 0.9.4: in 0.9.3, `match feedback` ended the whole run, with no
  summary, when a `feedback` insert failed (for example `SQLITE_BUSY` past the
  busy timeout or a full disk). It now skips that task, counts it as failed,
  and reads and records the tasks after it; the run exits 1 and the next run
  reads the task again. The exit 1 error now says tasks could not be read or
  recorded (AB-1168).
- researcher 0.9.4: `match feedback` reads `task_accepted` as `relevant` and
  `task_updated` with `declined: true` as `not-relevant` (taking that actor's
  newest earlier `progress` note as the reason, treating open proposed tasks as
  waiting, and keeping the old done/canceled fallback when neither event is
  present); `match post` updates the flag body and acceptance text to instruct
  leads to leave a progress note and accept or decline (AB-566). Deployment
  order: upgrade `researcher` before leads decline flags, and hold the
  researcher actor (`AB-551`) when deploying the updated flag body so newly
  posted flags arrive as proposed tasks.

## 0.1.28 - 2026-12-15

### Upgrading from 0.1.27

- Back up the server's database first (with the backup snippet under "Upgrading
  from 0.1.25" below and `v=0.1.27`). This release adds migrations
  0022 and 0023. On a migrated database a 0.1.27 `autobahn-server` refuses to
  start, so rolling back requires the backup.
- Stop the 0.1.27 `serve` process before running any command from the new
  binary against the database. Migration 0023 rebuilds `doc_sections_fts` with
  `source`, `source_id` and `task_id` columns (preserving existing `doc` rows
  from 0020), adds `knowledge_backfill` and `knowledge_fts_rowids` (populated
  for migrated doc rows), and adds the `group_selections_handoff` index. A
  0.1.27 `serve` still running against a migrated database fails
  `search_knowledge` and `write_doc` because the FTS columns changed. Handoffs
  and reviews it records after the migration are not indexed.
- No manual backfill step is needed: on the first start after upgrading,
  `Service::open` indexes each task's latest non-group handoff (using a tied
  review's `corrected_handoff` when present) and all non-empty review findings
  in one transaction, and records completion in `knowledge_backfill` so
  subsequent starts take no write lock and do nothing. The server does not
  answer until that first fill ends: 20 s for 1,500 handoffs and 1,500 reviews
  on a loaded test machine.
- Reconnect MCP clients after upgrading. `path` was a required field of a
  `search_knowledge` hit and no longer is, so a client that checks results
  against the old schema could refuse them.
- `DocHit` adds `source` (`doc`, `handoff` or `review`) and optional `task`,
  `task_state`, `author` and `created_at` fields (omitted in JSON for `doc`
  hits). `path` is omitted in JSON for `handoff` and `review` hits. Existing
  callers reading doc hits keep all previous fields.
- autobahn-server: migration 0022 adds a nullable
  `attempts.default_branch_commit`. It changes no existing row.
- autobahn-client: the job of an attempt group has a schema-3 `state.json`
  (AB-537). Single jobs stay at schema 2. A client older than this release
  does not recover, cancel or extend a group's job, so restart every client
  that shares a state directory together before dispatching a group.
- autobahn-client: a client.toml with the new `autobahn_mcp_servers` key is
  refused by older clients.
- autobahn-client, autobahn-server: upgrade the server and every client
  before setting `trajectory_format = "antigravity-stream-json"` in
  `client.toml` (AB-592); a 0.1.27 client does not treat that format as
  usage-only and would upload the whole transcript. With any configuration, a
  0.1.27 client sends the last 8 KiB of `worker.log` as the handoff of an
  Antigravity worker that wrote none, and a release it saved before the
  upgrade is sent unchanged.

### Added

- researcher 0.9.3: `match labels --from-feedback` writes answered pairs from
  `feedback` as a labels file (`<paper id> <profile> <yes|no>`) for `match
  eval`, using each pair's latest answer that is not `none`, ordered by profile
  then paper id (AB-1077). Answers for profiles with no profile file are left
  out and named on stderr. `--out FILE` writes atomically, refuses an existing
  file, and prints the count on stderr; without it the lines go to stdout.
- autobahn-server: `search_knowledge` (MCP and `GET /api/search`) now searches
  each task's latest non-group handoff (by markdown section, indexing a tied
  review's `corrected_handoff` in place of the original body) and each review's
  `findings` (excluding `claims` and trajectories) alongside knowledge docs
  (AB-583). Adds an optional `sources` filter (`doc`, `handoff`, `review`,
  default all; comma-separated on `GET /api/search`), caps results at one hit
  per doc and one hit per task, enforces customer visibility and unaccepted
  proposed-task exclusion (`t.proposed = 0`) at query time before `LIMIT`, and
  derives task refs and doc paths at query time so `project-rename` and
  `project-merge` need no reindex. `search-eval` queries `sources = ["doc"]`.
- autobahn-client: `autobahn-client notices --hook antigravity` reads
  Antigravity's hook JSON (`SessionStart`, `PreInvocation` on
  `invocationNum == 0`, and `Stop` on `NO_TOOL_CALL` when
  `continuationActive` is not true), keys seen-markers on `conversationId`,
  and prints `{}` when there is nothing to report. `plugins/autobahn-skills`
  adds `.antigravity-plugin/plugin.json` and `hooks.json` alongside the Claude
  Code plugin files, and `scripts/connect-agent agy <label>` installs the
  plugin and registers both MCP servers for Antigravity.
- autobahn-client: `dispatch` runs an attempt group (AB-537). It takes
  `workers` (and `samples`, `base`, `handoff`, `repo_url`) in place of
  `worker`, starts (or queues, under `max_jobs`) the first job and returns a
  group id; a running client starts each later job once the one before it has
  ended, every `[resume] interval_minutes`, retrying pending attempt uploads
  of the group's finished jobs and warning in group views while a finished
  job still has a pending release or attempt upload or had its attempt upload
  permanently refused (`attempt.rejected.json`). `wait_job`, `job_status`
  and `cancel_job` take the group id, and `dispatch` with `group` starts the
  next job by hand after a failed start. Group and lock files record their
  server URL (compared as text, ignoring a trailing slash) so clients of
  different servers sharing a state directory skip (logging once per group at
  `warn` in the resume pass) or refuse each other's groups. Each job pushes
  to `task/<ref>-<group id>-<job id>`.
- autobahn-client, autobahn-server: an attempt of a group records
  `default_branch_commit`, the head of the remote's default branch when its
  job started, and `sibling_refs`, the other jobs of the group whose ids
  appear in its trajectory and where (AB-537). `get_group` returns both. The
  client.toml key `autobahn_mcp_servers`, at the top level or per worker,
  names the autobahn MCP servers for that search when the agent registers
  them under other names than `autobahn` and `autobahn-client`.
- `autobahn-types`, `autobahn-client`, `autobahn-server`: support
  `trajectory_format = "antigravity-stream-json"` for Antigravity (`agy`)
  workers run with `--output-format stream-json` and
  `trajectory_stdout = true` (required by `WorkerConfig::check`) (AB-592).
  Extracts `input_tokens`, `output_tokens` and `cache_read_tokens` from the
  final `result` event (falling back to the sum of `step_update` usage when
  killed before `result`, never counting both, and skipping invalid UTF-8
  lines) and `turns` from the count of `step_update` events carrying usage,
  leaving `cost_usd` empty. No transcript text reaches the server for
  Antigravity workers (`trajectory_format = "antigravity-stream-json"` or
  `agent = "antigravity"`): `autobahn-client` uploads counts without
  transcript content, fallback handoffs use only `result.status`,
  `result.finished_reason`, exit status and local log path(s) (never tailing
  `stdout.jsonl` or `worker.log`), `autobahn-server` drops any trajectory
  sent for that format or agent even on training-opted-in projects, and
  `autobahn-client gc` keeps `trajectory/stdout.jsonl` to
  `job_dir_retention_days` rather than `uploaded_retention_days`.
- `autobahn-server`: `attempt-backfill-usage --jobs-dir DIR | --jsonl FILE
  [--dry-run] [--print-jsonl]` admin command (run via `sudo autobahn-admin`)
  to backfill token and turn usage on past attempts that have none, matching
  each job id to its attempt, refusing to overwrite existing usage, skipping
  records with invalid counts, warning on missing `turns` or model mismatch,
  safe to repeat, and recording a `usage_backfilled` audit event per filled
  attempt. `--jobs-dir DIR --print-jsonl` extracts counts without opening a
  database for piping into `--jsonl -` on the server.
- `autobahn-server`, web UI: represent uncosted and partially costed usage
  explicitly instead of showing uncosted work as `$0.00` (AB-592).
  `UsageTotals`, `DaySpend`, `HeatDay`, and `OverviewRow` now expose
  optional `cost_usd` / `spend_usd` (`null` when no record has a cost) and
  costed record counts (`with_cost`, `spend_with_cost`); `project_usage`'s
  `WorkerUsage` adds `attempts_with_cost` and leaves
  `cost_per_accepted_task_usd` absent when no attempt in the group has a
  cost. The usage tables, overview, heatmaps and `/t/REF` render `-` or
  `unknown` when no record is costed and append `(costed/total)` when only
  some records have a cost.

### Fixed

- autobahn-client: in 0.1.27, the informational warning `Job-branch upstreams
  removed during the job that matched another autobahn job's record and that no
  job's cleanup removed:` had two gaps. First, a cleanup whose job branch was
  already gone still wrote a removal marker when removing the record, so a
  worker deleting another job's kept branch went unreported if a later cleanup
  (such as the gc sweep) ran before the worker's job ended. Second, the marker
  was written after `git branch -D`, so an overlapping job whose last snapshot
  fell between the delete and the marker reported autobahn's own cleanup. Only
  a cleanup that runs `git branch -D` itself now writes the marker, before the
  delete and again after it succeeds (covering both a job whose last snapshot
  falls right after `branch -D` and one whose first snapshot falls between the
  first marker and the delete); if `branch -D` fails, the marker is removed
  only when the branch still exists, leaving another cleanup's marker when the
  branch is already gone (AB-560).
- researcher 0.9.3: in 0.9.1, `match post` ended the whole run, with no
  summary, when the first `posted` insert for a pair failed. It now skips that
  pair, creates no task for it, and posts the rest. The run exits 1, or 0 if
  the only failures are pairs judged more than 7 days ago, which the old-pairs
  warning counts. A later run tries the pair again (AB-1078).

## 0.1.27 - 2026-12-15

### Upgrading from 0.1.26

- Back up the server's database first, with the backup snippet under
  "Upgrading from 0.1.25" below and `v=0.1.26`. This release adds
  migrations 0018 to 0021. On the migrated database a 0.1.26
  `autobahn-server` refuses to start, `serve` and every `autobahn-admin`
  command included, so going back needs the backup and the rollback
  snippet there, also with `v=0.1.26`.
- Upgrade the server before the clients. A 0.1.26 client works with a
  0.1.27 server. With a 0.1.26 server, a 0.1.27 client's `maintain` still
  reads at most 500 of a project's tasks (AB-549).
- autobahn-client: a job's `state.json` is now schema 2 (AB-52). A 0.1.26
  or older client lists a schema-2 job with a warning that a newer client
  wrote it, and does not recover or cancel it. Upgrade every client that
  shares a state directory (the MCP servers of every profile, the CLI and
  the hooks) together. A job a 0.1.26 or older supervisor left is
  recovered by the new client, which upgrades its state file to schema 2
  first.
- autobahn-client: on Linux, dispatch refuses a kernel older than 5.3,
  which has no `pidfd_open` for recovery to watch a worker with.
- autobahn-server: migration 0018 adds the attempt group tables and a
  nullable `group_id` to `attempts` and `handoffs`. It changes no existing
  row.
- autobahn-server: open proposed tasks (created or edited by a held actor
  and not yet accepted) are now counted apart from the work (AB-545).
  `project_brief`'s `open_tasks`, `by_workstream` and `counts`, the
  project's and `list_projects`' `open_tasks`, the workstreams' `open_tasks`
  and the web UI's backlog column and overview backlog count leave them
  out; a declined task stays in `counts.canceled`. A reader that summed
  `counts` to get every task now misses the open proposed ones. The brief's
  new `inbox` field counts them. `search_tasks` and `GET /api/tasks` with no
  `proposed` return what they did before, proposed tasks included.
- autobahn-server: the brief's `recent_events` (MCP and
  `GET /api/projects/{KEY}`) and the web `/activity` page leave out events
  of proposed tasks, open or declined. `catch_up` and `GET /api/activity`
  keep every event.
- autobahn-server: migration 0019 adds `actors.files_flags`, off for every
  actor, so nothing counts as a research flag until an admin runs
  `actor-flags`. Deploy this release before the research tool's actor is
  made held (docs/design.md, "Research flags", upgrade order).
- autobahn-server: migration 0020 drops `docs_fts` and adds `doc_sections_fts`,
  indexing each doc's current version by markdown section (AB-582). No manual
  step is needed: on the first start after upgrading, `Service::open` indexes
  all existing docs in one transaction, and subsequent starts do nothing.
  Any 0.1.27 command that opens the database migrates it. A 0.1.26
  `serve` still running then fails `search_knowledge` and `write_doc`
  with "no such table: docs_fts" until it is replaced by 0.1.27.
  `DocHit` keeps `customer`, `project`, `path`, `title` and `snippet`, and adds
  `section_heading`, `section_text` and `section_truncated`. A query with no
  searchable words now returns an empty list instead of an error, and one- and
  two-character terms no longer match as prefixes (which also affects text
  written without spaces between words).
- autobahn-server: migration 0021 adds the `task_ref_aliases` and
  `workstream_slug_aliases` tables and columns on `projects`,
  `project_key_aliases` and `tasks` for `project-merge`. It changes no
  existing row. Refs can resolve to the wrong task only
  if a 0.1.26 `serve` process is still running during the merge; upgrade and
  restart `serve` before running `project-merge` (including `--dry-run`,
  which applies pending migrations and fills the doc search index). Upgrade
  the clients before merging too: a 0.1.26 client's `dispatch` does not find
  an unfinished job recorded under a merged task's old ref.
- researcher: 0.9.1 is the first version built from this repository. It
  opens the same database as 0.9.0. Upgrading autobahn-server does not install
  or restart it. As for any researcher upgrade, stop its timers and services
  and copy its database first; the package does neither, and restarts nothing.
  `match post` now files new flags in `backlog`. Flags already filed keep
  their state, so find open flags by the `research-flag` label, not by
  `ready` (AB-580).

### Added

- autobahn-server: `project-merge SOURCE DEST [--workstream SLUG]
  [--doc-prefix PREFIX] [--force-training] [--dry-run]` moves a project's
  tasks, docs, workstreams, events and usage into another project, and leaves
  the source empty and `done` under the key `SOURCE_MERGED` (AB-586). Moved
  tasks get new numbers from the destination. `SOURCE-N` keeps resolving in
  every tool and endpoint, to the task's new ref, and `SOURCE` to the
  destination. Refused while a task in the source holds a live lease or has an
  attempt group that can still run jobs, across customers, on a doc path that
  is taken, and when the effective training settings differ unless
  `--force-training`; tasks from an opted-out source never have content stored
  or exported for training. There is no undo. See "Merging a project into
  another" in `docs/design.md`.
- researcher 0.9.1: the research tool, which judges new arXiv papers against
  research profiles and files the ones it flags as tasks, is now
  `crates/researcher`, with its own version and Debian package (AB-553). See
  the README's "Research tool".
- autobahn-server: attempt groups, the server part of stage 1 (AB-535;
  `docs/design.md`, "Attempt groups"). A group is several dispatched jobs
  of one task from one base commit and one prompt, run one after another.
  New MCP tools `create_group`, `add_group_jobs` and `abandon_group`;
  `claim_task` takes `group` and `slot`, and `release_task` takes `job` and
  `job_outcome`. While a task has an open or abandoning group, a claim
  without the group (`pickup`, a single `dispatch`) and a move to `done`
  are refused, and a move to `canceled` abandons the group. A handoff
  written by a group's job is a group handoff: `list_handoffs` shows it
  with its group, and the task's latest handoff (`get_task`, `claim_task`,
  `pickup`, the dispatch prompt, attention's open questions) skips it.
  `get_task` shows the task's group. No client creates groups yet, so a
  task without one behaves as before.
- autobahn-server: research flags (AB-545). A research flag is an open
  proposed task labelled `research-flag` whose creator has the new
  per-actor `files_flags` setting on (`actor-flags HANDLE [--agent NAME]
  on|off`), and whose title, body, acceptance and labels no other actor has
  changed. `attention` leaves flags out, so they do not set the overview's
  "Needs you" badge; other proposed tasks still do. `search_tasks` and
  `GET /api/tasks` take `proposed` (true: only proposed tasks, open or
  declined; false: none; omitted: both). `project_brief` (full and brief)
  has `inbox`: the open proposed tasks, how many are flags, and the
  `created_at` of the oldest of each. The web UI's board has an Inbox
  column with a `?proposed=true` view of the whole inbox (`?proposed=false`
  hides the column); the overview has a research flags column, and a
  project whose only open tasks are flags reads Quiet, "no open tasks, N
  research flags"; the Inbox page lists open flags per project.
- autobahn-server: choosing among an attempt group's attempts (AB-536). New
  MCP tools `select_attempt`, `list_groups` and `get_group`.
  `select_attempt` records a chosen attempt (or none) and ranked tiers of
  the accepted ones; a full ranking is required with three or more. With a
  chosen attempt, its commit and handoff become the task's current handoff;
  with none, the task goes to ready, and a handoff at the group's base
  replaces one an earlier selection wrote when that handoff is still current.
  A group older than the task's newest group (ignoring a newer group
  abandoned with no attempt and every slot canceled) takes no selection and
  cannot be reopened with `add_group_jobs`. `catch_up` reports
  `group_created`, `group_abandoned` and `attempt_selected`.
- autobahn-client: `autobahn-client service` runs recovery of jobs whose
  supervisor died, checkpoint records, kept releases and pending attempt
  uploads every 60 s, and the `[resume.projects]` re-dispatch of parked
  experiment tasks and the hourly job-directory sweep on their own
  intervals, with no MCP session open (AB-51).
  Before, that work ran only while some session's client was connected, so
  after a reboot it waited for the next session. One service per state
  directory; MCP clients on the same directory keep doing the same work, and
  the existing locks keep two processes from completing any of it twice
  (both may send a pending attempt; the server stores one).
  `autobahn-client service install` writes the service's environment to
  `<state_dir>/service/env` (mode 0600) and a launchd agent
  (`~/Library/LaunchAgents/autobahn.client.<name>.plist`) or systemd user
  unit (`autobahn-client-<name>.service`), and prints the commands that
  load it; run it in the shell environment of the profile the service serves.
  `service install --print` shows what it would write, with the tokens and
  every value redacted except the standard variables (`PATH`, `HOME`, the
  locale and `XDG_*` variables, the `AUTOBAHN_*` settings,
  `CLAUDE_CONFIG_DIR` and `SYSTEMSLAB_URL`).
  A rotated token needs `service install` again. See docs/design.md, "The
  client service".
- autobahn-server: a model scorecard (AB-543), as the `model_scorecard` MCP
  tool and a section on the web `/usage` page. One row per worker, model and
  task kind: tasks with a reviewed attempt, first-attempt and ever acceptance, mean attempts
  until accepted, median and p90 run time, failed attempts, tokens and
  notional cost per accepted task over all attempts, and first and last date
  seen. The kind is the task's
  `design`, `experiment`, `feature`, `bug` or `docs` label, else its
  workstream, else `other`. Attempts with no review are left out of the rates
  and times and counted. A failed attempt is counted as failed, and is not a
  rejection unless a review rejected it.
  `/usage.json` has the same figures under `scorecard`.
- autobahn-server: the `search_tasks` MCP tool takes a `cursor` to read more
  matches than `limit` (AB-549). Pass `""`, then each result's `next_cursor`
  until it is `""`. Pages are in creation order. A call without `cursor`
  returns what it did before.
- autobahn-server: `autobahn-server search-eval` measures `search_knowledge`
  retrieval (recall@1, recall@k, MRR@k, zero-hit questions and controls) from a
  TOML question file, running as `--user` so customer visibility applies, with
  `--k` (default 5) and `--json` output (AB-581). Missing, invisible, or
  out-of-scope expected docs fail as question-file errors rather than misses,
  and scoring ranks by distinct doc (`customer`, `project`, `path`). Run against a copy of a live
  database because opening runs pending migrations. See `docs/design.md`,
  "Retrieval evaluation (`search-eval`)".

### Changed

- autobahn-server: `search_knowledge` now matches any significant query word
  (OR instead of AND), drops English contraction remainders (`'s`, `'t`, etc.)
  and common English stopwords unless every word is a stopword, caps queries at
  64 distinct terms after stopword removal, returns an empty list instead of an
  error for queries with no searchable words, matches 1-2 character terms
  exactly rather than as prefixes (which also affects text written without
  spaces between words) while keeping prefix matching for 3+ character terms,
  and ranks sections by FTS5 BM25 with title (5.0) and section heading (2.0)
  weighted above body (1.0) (AB-582; `docs/design.md`, "Knowledge search").
  Docs are split into sections on markdown ATX headings outside fenced code
  blocks (with preamble as its own section and sections over 4,000 characters
  split at paragraph boundaries). Results return at most one hit per doc (its
  best-matching section), `limit` counts docs, and each `DocHit` includes
  `section_heading` (capped at 200 characters), `section_text` (capped at 1,500
  characters; the match can lie past the cut so only `snippet` shows it) and
  `section_truncated` (a piece of a split section is not marked as cut unless
  that piece itself exceeds 1,500 characters). `search_tasks` keeps its AND
  behavior.
- researcher 0.9.1: `match post` now creates flag tasks in `backlog` instead of
  `ready`, so new flags do not fill projects' ready queues before the tool's
  actor is held (AB-580).
- autobahn-client: recovery of a job whose supervisor died now finishes the
  job (AB-52). Before, it released the task with a note and uploaded no
  attempt, so a worker that had finished lost its work; on 2026-12-13 a
  reboot did that to four jobs. Now:
  - A worker that is still running is watched until it exits (kqueue
    `NOTE_EXIT` on macOS, a pidfd on Linux), with the job's cap, idle
    timeout, `extend_job` and `cancel_job` still in force. It is not
    killed at recovery's start.
  - Recovery commits and pushes the worker's output, releases the task to
    `review` when the worker left a usable handoff (to the state it was
    dispatched from otherwise), and uploads the attempt. A job whose
    supervisor had recorded the worker's result keeps that result and can
    end `succeeded`, with a warning; one whose result recovery had to
    decide ends `supervisor_lost`.
  - Before every push and release, the supervisor or recovery reads the
    task's history. A lease that expired or was swept with nothing else
    touching the task is claimed again. If another actor, another session
    of the worker's actor, or an edit to the task touched it, the work goes
    to `<task branch>-<job id>` and the job records that branch in its
    error and attempt; a handoff naming it is written when no other
    session holds the task.
  - A running supervisor whose lease renewal shows the lease lost claims
    it again at once, instead of at the push.
  - When the server does not answer before a push or release within the
    retry budget, the supervisor exits with the job at that point and the
    next `job_status`, `wait_job` or client start resumes it. Before, the
    work went to a side branch and the release was kept in
    `release.pending.json`; that file is still completed for jobs an older
    client left.
  - Every release a job makes carries the note `autobahn job <id>`, and its
    handoffs carry the job id as `agent.session_id`, so recovery tells the
    job's own release apart from another session's.
  - A git command that finds `.git/config` locked is retried for up to 30 s,
    up from 5 s, since about a dozen recoveries can end jobs in one
    repository at once after a restart.

### Fixed

- autobahn-client: in 0.1.26, a job could end with the warning "processes the
  worker started were still running after the job-end kill" naming a process
  that had already exited. The job-end sweep also listed a process as killed
  when sending it the signal had failed; it now lists it only as still
  running. An inference engine is no longer named as stopped when sending it
  SIGTERM failed (AB-195).
- autobahn-client: jobs that overlapped in one repository named each other's
  branch in their warnings, in 0.1.26 and earlier. The lines were `Branch
  upstreams set during the job that match another autobahn job's record (check
  if you did not expect another dispatch): ...`, from the other job's
  dispatch, and `Job-branch upstreams removed during the job that matched
  another autobahn job's record: ...`, from its cleanup or from `complete`.
  Neither is reported now for autobahn's own changes. A dispatch stamps its job-branch record with the
  time it sets the upstream, and removing the record leaves a marker file
  `<record>.removed`. The two lines remain for entries without such a mark
  from during the job, and their texts now say so: `... and that no dispatch
  set` and `... and that no job's cleanup removed`. Dispatches and cleanups by
  an older client leave no mark, so a newer job still reports them. A worker
  can write a stamp or a marker, and with it keep an upstream it planted, or a
  job branch it deleted, out of these two lines. A changed value or a partial
  removal is still `config: changed` (AB-193).
- The web UI's project board showed no backlog cards in projects with more
  than about 100 open tasks, in 0.1.26 and earlier. Its cards came from the
  first 100 open tasks, ordered by state, so backlog was cut first (AB-521).
  Each column now shows up to 20 cards and a "+N more" link to
  `?state=<state>`, which lists up to 500 of that state's tasks.
- `autobahn-client maintain` read at most 500 of a project's tasks, in
  0.1.26 and earlier, so a GitHub item linked only from a task past those
  (the oldest done ones first) was reported as untracked (AB-549). It now
  reads every task. This needs the new server as well as the new client.

## 0.1.26 - 2026-12-13

### Upgrading from 0.1.25

- Upgrade the server before the clients. A 0.1.25 server ignores the
  `job_id` and `served_models` a 0.1.26 client sends with an attempt, so
  attempts recorded in between have neither, and a 0.1.25 server's
  `project_usage` has no `review_templates` (AB-82, AB-149). A 0.1.25
  client works with a 0.1.26 server.

- This release adds migration 0017: two nullable columns on `attempts`,
  `job_id` and `served_models`, NULL for existing rows (AB-82). An older server
  binary refuses to start on the migrated database, so take a backup
  before installing,
  with the backup snippet below. It replaces the one under "Upgrading from
  0.1.7" (in 0.1.8): it keeps the copy in `/srv/autobahn/backups/` in place
  of `/root`, and refuses to start when that directory or
  `/var/lib/autobahn` has less free space than twice the database. Later
  releases can use it with `v=0.1.25` changed to the version being
  upgraded from.
- To rename the Qwen label in training exports, create the mapping file
  readable by the autobahn user:
  `echo 'local-mac/qwen3.8-27b=gateway/qwen3.8-27b-q8_0' | sudo tee /etc/autobahn/label-map`
  (AB-82).
- At startup, `serve` compresses every attempt trajectory and diff stored
  as plain text by 0.1.25 and earlier, in the background, 16 attempts per
  write transaction (AB-184). The server answers requests throughout, and
  every read returns the same text from either form. On a copy of the
  production database (1,419 attempts, 1.6 GB) it took 11.2 s on an Apple
  M4 Max and turned 1,563 MB of text into 317 MB; the time on the VM was
  not measured. The log line `compressed stored attempt content` reports
  when it is done, with the bytes before and after. If it fails, the server
  logs `compressing stored attempt content failed` with the error, keeps
  serving, and does not try again until it restarts. Either way, if the
  server stops before compression finishes, the next start continues.
  `sudo autobahn-admin attempts-compress` does the same in the foreground
  and is safe to run with the service running: each row is rewritten only
  while it is still plain text, so neither run compresses a row twice. Run
  it after a failure, or to finish without restarting the service.
- The database file does not shrink until `VACUUM` runs. Once the log line
  `compressed stored attempt content` has appeared, or
  `autobahn-admin attempts-compress` has finished, run the following as root. It stops the service for
  the duration (3.0 s on the copy above, which went from 1,644 MB to
  397 MB). VACUUM needs free space on `/var/lib/autobahn` and on the
  temporary directory of about the size of the compressed database each.

  ```sh
  db=/var/lib/autobahn/autobahn.db
  left="$(sqlite3 "$db" "SELECT count(*) FROM attempts \
      WHERE typeof(trajectory) = 'text' OR typeof(diff) = 'text'")"
  if [ "$left" != 0 ]; then
    echo "$left attempts not compressed yet; not vacuumed" >&2
    false
  else
    systemctl stop autobahn-server &&
      runuser -u autobahn -- sqlite3 "$db" "VACUUM" &&
      systemctl start autobahn-server &&
      ls -l "$db"
  fi
  ```

- 0.1.25's `autobahn-server`, `serve` and every `autobahn-admin` command
  included, refuses to open a database with migration 0017 applied
  ("migration 17 was previously applied but is missing in the resolved
  migrations"). To roll back, restore the backup with the rollback snippet
  below. Writes made after the backup are lost (AB-82, AB-184).
- To back up, run the following as root before installing. It needs the
  `sqlite3` package and works with the service running or stopped. SQLite
  does not work reliably on a file over NFS, so the snippet never opens one
  there: `VACUUM INTO` writes a consistent copy to
  `/var/lib/autobahn/autobahn-upgrade-<version>.db.tmp`, which is checked
  with `PRAGMA integrity_check` and for a `tasks` table on local disk, then
  copied to `/srv/autobahn/backups/` under a `.part` name, compared byte for
  byte with `cmp`, renamed to `autobahn-upgrade-<version>.db`, and the local
  copy removed. It refuses, with a non-zero exit status and the file system
  unchanged, when sqlite3 is missing, `/srv/autobahn/backups` is not a
  directory, the backup, its `.part` file or the local copy exists, the
  database is missing, or `/var/lib/autobahn` or `/srv/autobahn/backups`
  has less free space than twice the size of `autobahn.db` and
  `autobahn.db-wal` together. It prints `backup verified` only when every
  step succeeds; on any failure it removes what it wrote and prints an
  error. The backup file has mode 0600 and, on the NFS export, is owned by
  the `autobahn` user. Do not copy `autobahn.db` alone: recent writes can be
  in `autobahn.db-wal`.

  ```sh
  v=0.1.25
  db=/var/lib/autobahn/autobahn.db
  dir=/srv/autobahn/backups
  bak="$dir/autobahn-upgrade-$v.db"
  tmp="/var/lib/autobahn/autobahn-upgrade-$v.db.tmp"
  size="$(stat -c %s "$db" 2>/dev/null || echo 0)"
  wal="$(stat -c %s "$db-wal" 2>/dev/null || echo 0)"
  need=$(( 2 * (size + wal) ))
  local_kb="$(df -Pk /var/lib/autobahn 2>/dev/null | awk 'NR == 2 { print $4 }')"
  nfs_kb="$(df -Pk "$dir" 2>/dev/null | awk 'NR == 2 { print $4 }')"
  if ! command -v sqlite3 >/dev/null; then
    echo "install the sqlite3 package first" >&2
    false
  elif [ ! -d "$dir" ]; then
    echo "$dir is not a directory; is /srv/autobahn mounted?" >&2
    false
  elif [ -e "$bak" ] || [ -e "$bak.part" ]; then
    echo "$bak or $bak.part exists; not overwritten" >&2
    false
  elif [ -e "$tmp" ]; then
    echo "$tmp exists, from an earlier run; delete it first" >&2
    false
  elif [ ! -f "$db" ]; then
    echo "no database at $db" >&2
    false
  elif [ -z "$local_kb" ] || [ -z "$nfs_kb" ]; then
    echo "cannot read the free space on /var/lib/autobahn or $dir" >&2
    false
  elif [ $(( local_kb * 1024 )) -lt "$need" ]; then
    echo "/var/lib/autobahn has $(( local_kb * 1024 )) bytes free; need" \
      "$need, twice the database" >&2
    false
  elif [ $(( nfs_kb * 1024 )) -lt "$need" ]; then
    echo "$dir has $(( nfs_kb * 1024 )) bytes free; need $need," \
      "twice the database" >&2
    false
  elif ! (umask 077; sqlite3 "$db" "VACUUM INTO '$tmp'"); then
    rm -f "$tmp"
    echo "VACUUM INTO $tmp failed; removed it" >&2
    false
  elif [ "$(sqlite3 "$tmp" "PRAGMA integrity_check" 2>/dev/null)" != ok ] ||
     ! tasks="$(sqlite3 "$tmp" "SELECT count(*) FROM tasks" 2>/dev/null)" ||
     [ -z "$tasks" ]; then
    rm -f "$tmp"
    echo "$tmp failed verification; removed" >&2
    false
  elif (umask 077; cp "$tmp" "$bak.part") && cmp -s "$tmp" "$bak.part" &&
     mv "$bak.part" "$bak"; then
    rm -f "$tmp"
    echo "backup verified at $bak ($tasks tasks)"
  else
    rm -f "$tmp" "$bak.part"
    echo "copying to $dir failed; removed $tmp and $bak.part" >&2
    false
  fi
  ```

- Keep the last 2 upgrade copies and delete older ones. Once the new
  release is running and you no longer need to roll back past the previous
  one, run as root:

  ```sh
  ls -1t /srv/autobahn/backups/autobahn-upgrade-*.db 2>/dev/null |
    tail -n +3 | while read -r f; do rm -fv -- "$f"; done
  ```

  It deletes every `autobahn-upgrade-*.db` but the 2 newest by
  modification time, and nothing else in the directory. The nightly
  copies, `autobahn-<UTC stamp>.db.zst`, do not match.
- To roll back, run the following as root. It copies the backup from
  `/srv/autobahn/backups/` to
  `/var/lib/autobahn/autobahn-restore-<version>.db.tmp`, compares the two
  with `cmp`, and checks the local copy with `PRAGMA integrity_check` and
  for a `tasks` table. Without sqlite3, without a backup, with the local
  copy already present, with less free space on `/var/lib/autobahn` than
  twice the backup, or when the copy or a check fails, it removes the local
  copy, prints an error, leaves the database and service alone and gives a
  non-zero exit status. Otherwise it stops the service, deletes
  `autobahn.db-wal` and `autobahn.db-shm`, installs the local copy as the
  database, removes the local copy, installs the version in `v` and starts
  the service.

  ```sh
  v=0.1.25
  db=/var/lib/autobahn/autobahn.db
  bak="/srv/autobahn/backups/autobahn-upgrade-$v.db"
  tmp="/var/lib/autobahn/autobahn-restore-$v.db.tmp"
  size="$(stat -c %s "$bak" 2>/dev/null || echo 0)"
  local_kb="$(df -Pk /var/lib/autobahn 2>/dev/null | awk 'NR == 2 { print $4 }')"
  if ! command -v sqlite3 >/dev/null; then
    echo "install the sqlite3 package first" >&2
    false
  elif [ ! -f "$bak" ]; then
    echo "no backup at $bak" >&2
    false
  elif [ -e "$tmp" ]; then
    echo "$tmp exists, from an earlier run; delete it first" >&2
    false
  elif [ -z "$local_kb" ]; then
    echo "cannot read the free space on /var/lib/autobahn" >&2
    false
  elif [ $(( local_kb * 1024 )) -lt $(( 2 * size )) ]; then
    echo "/var/lib/autobahn has $(( local_kb * 1024 )) bytes free; need" \
      "$(( 2 * size )), twice the backup" >&2
    false
  elif ! (umask 077; cp "$bak" "$tmp") || ! cmp -s "$bak" "$tmp"; then
    rm -f "$tmp"
    echo "copying $bak to $tmp failed; not restored" >&2
    false
  elif [ "$(sqlite3 "$tmp" "PRAGMA integrity_check" 2>/dev/null)" != ok ]; then
    rm -f "$tmp" "$tmp-wal" "$tmp-shm"
    echo "backup at $bak fails the integrity check; not restored" >&2
    false
  elif ! tasks="$(sqlite3 "$tmp" "SELECT count(*) FROM tasks" 2>/dev/null)" ||
      [ -z "$tasks" ]; then
    rm -f "$tmp" "$tmp-wal" "$tmp-shm"
    echo "backup at $bak has no tasks table; not restored" >&2
    false
  else
    rm -f "$tmp-wal" "$tmp-shm"
    systemctl stop autobahn-server &&
      rm -f "$db-wal" "$db-shm" &&
      install -o autobahn -g autobahn -m 0640 "$tmp" "$db" &&
      rm -f "$tmp" &&
      apt install --allow-downgrades "autobahn-server=$v-1" &&
      systemctl start autobahn-server
  fi
  ```

- 0.1.25 and older clients refuse a client.toml that has any of the new
  tables `[gateway]`, `[push]`, `[sweep]` or `[review]`, the worker keys
  `gateway` or `needs_lease`, or `[gc] uploaded_retention_days`. Upgrade
  every client that reads the file before adding any of them (AB-81,
  AB-191, AB-80, AB-149, AB-185).
- With no client.toml change, the job-directory sweep (gc) now removes an
  uploaded job's
  `trajectory/` and `prompt.txt` one day after it ends instead of
  fourteen (AB-185). Set `[gc] uploaded_retention_days` to keep them
  longer.
- Reinstall the autobahn-skills plugin (0.4.13) after autobahn-client:
  its skills call `review_tier`, which 0.1.25 clients do not have
  (AB-149).
- autobahn-client: dispatch now refuses a repository whose remote has a push
  URL (`remote.<r>.pushurl` or `url.<base>.pushInsteadOf`) that differs from
  its fetch URL, whose `remote.pushDefault` or `branch.<b>.pushRemote` names
  a remote that pushes elsewhere (such as a fork), or whose own config sets
  `core.sshCommand` or `remote.<r>.receivepack`. Before dispatching into such a repository, list
  the value in client.toml's new `[push]` table (`urls`, `ssh_commands`,
  `receive_packs`). An https fetch URL with an ssh push URL for the same
  repository is not refused (AB-191).
- autobahn-client: when a task's project records a repository URL
  (`update_project` `repo`), dispatch of a task with no handoff now uses the
  remote that fetches from that URL, and refuses the dispatch when no remote
  does. A checkout whose only matching remote is not the branch's upstream
  now pushes to the matching remote, not the upstream. A project with no
  repository URL is dispatched as before. This refuses a task with no
  handoff whose work is in another repository than its project's,
  dispatched into a checkout of that repository; dispatch it with the new
  `repo_url` argument set to that repository's URL (AB-192).
- At the end of every job the supervisor now kills the processes its
  worker started that are still running, including daemons outside the
  worker's process group, which 0.1.25 left running (AB-186). A process
  whose executable name is in `[sweep] keep` is left running and named in
  the job's warnings; the default is `sccache`, `gpg-agent` and
  `git-credential-cache--daemon`, and `[sweep] keep = []` kills those too
  (AB-80). `ssh` is not in the default, so an ssh `ControlPersist` master
  a job started is killed; add `ssh` to `[sweep] keep` to keep it.
- While a job runs, the supervisor now stops, every 30 s, an inference
  engine its worker started that listens on a TCP port, with no
  client.toml change (AB-80). It cannot be turned off; a worker whose
  tests need such a server needs its name in `[sweep] keep`. For an engine
  run as a Python module (vLLM, `mlx_lm.server`, sglang) that name is the
  interpreter's, which also exempts every Python process from the job-end
  sweep.

### Added

- autobahn-client: client.toml's `[sweep]` table (AB-80). `keep` lists
  executable names a job's end leaves running and names in the job's warnings;
  the default is `sccache`, `gpg-agent` and `git-credential-cache--daemon`. `engines` adds names to the inference
  engines stopped while a job runs.
- autobahn-client: every 30 s while a worker runs, the supervisor stops any
  of its processes that is an inference engine listening on a TCP port
  (`llama-server`, `ollama`, `vllm`, `mlx_lm.server`, `sglang.launch_server`,
  or a `[sweep] engines` name), and says so in the job's warnings and
  supervisor.log. Warnings about killed processes name the TCP ports they were
  listening on. The worker prompt now tells the worker not to start an
  inference server on this machine, which changes the prompt template version
  recorded on attempts (AB-80). A process whose name is in `[sweep] keep`
  is not stopped.
- autobahn-client: the MCP `dispatch` tool takes an optional `repo_url`, the
  URL of the repository a task with no handoff works in. It replaces the
  project's repository URL as the URL the job's remote must fetch from, is
  recorded in the job's spec.json as `remote_url`, and is checked again at
  spawn. A task with a handoff is refused when `repo_url` differs from the
  handoff's repository (AB-192).
- autobahn-client: a `[gateway]` table in client.toml (`url`, `token_file`,
  `lease_wait_s`, `lease_ttl_s`) and the per-worker keys `gateway` and
  `needs_lease` (AB-81). A `gateway = true` worker gets
  `AUTOBAHN_GATEWAY_URL` and `AUTOBAHN_GATEWAY_TOKEN` in its environment,
  and every dispatched worker gets `AUTOBAHN_TASK`, the task's ref.
  `needs_lease`, `lease_wait_s` and `lease_ttl_s` have no effect yet.
- Recorded attempts carry `job_id`, the dispatch job id, and
  `served_models`, the distinct `responseModel` values of a pi trajectory
  as the endpoint returned them (at most 16, each at most 256 bytes).
  Attempts recorded by an older client, or through a 0.1.25 server, have
  neither (AB-82).
- `training-export` writes `served_models` and `model_mismatch` on
  `sft.jsonl` records, and `chosen_served_models`,
  `rejected_served_models`, `chosen_model_mismatch` and
  `rejected_model_mismatch` on `dpo_attempts.jsonl` pairs. A mismatch is a
  served model other than the requested one without its `<provider>/`
  prefix. Flagged attempts are exported. `--exclude-model` now also matches
  served models (AB-82).
- `training-export` renames model labels from `/etc/autobahn/label-map`
  (or the file named by `--label-map-file` or `AUTOBAHN_LABEL_MAP`), one
  `OLD=NEW` per line, and from `--map-label OLD=NEW`. For the renamed Qwen
  model the line is `local-mac/qwen3.8-27b=gateway/qwen3.8-27b-q8_0`.
  Through `sudo autobahn-admin`, use `--label-map-file`; sudo does not
  pass the variable. `--exclude-model` and the mismatch check use the
  stored label, not the renamed one. A file named by `--label-map-file` or
  `AUTOBAHN_LABEL_MAP` that cannot be read, a default
  `/etc/autobahn/label-map` that exists but cannot be read, or a malformed
  line in any map, fails the export (AB-82).
- autobahn-client: client.toml's `[push]` table lists the push URLs,
  `core.sshCommand` values and `remote.<r>.receivepack` values a dispatched
  job may push with (AB-191).
- autobahn-client: `review_tier` (MCP) and `autobahn-client review-tier`
  classify an attempt's diff as T0 (mechanical), T1 (docs and tests
  outside `src/`) or T2 (full review), with always-full paths and
  identifiers from built-in defaults and the repository's
  `.autobahn/review-tiers.toml` (whose `light_docs = false` makes T1 test
  files only, as this repository sets it, read at the attempt's base). It
  gives T2 for a task rejected before, a head that does not contain the
  base, and a text file whose changed lines it could not read.
  client.toml's new `[review]` table turns the tiers on (`tiers`, off by
  default, so every review stays full) and names a T1 reviewer's model
  (`t1_model`). `review_attempt` takes `tier` and records it as
  `prompt_template` `cs:review/t1` or `cs:review/t2` (AB-149).
- autobahn-server: `project_usage` reports `review_templates`, each
  review `prompt_template` with its reviews, verdicts and usage, and
  `task_usage`'s review lines carry their template (AB-149).
- autobahn-server: `attempts-compress` compresses attempt trajectories and
  diffs still stored as plain text, in the foreground, and prints the
  bytes before and after (AB-184).

### Changed

- autobahn-skills 0.4.13: `delegate`, `lead-resume` and `lead-suspend`
  call `review_tier` on each attempt, run the review at its `use_tier`
  (T1 with the new `delegate/references/review-t1.md` brief) and pass the
  tier as `review_attempt`'s `tier`; the `autobahn` tool table lists
  `review_tier` (AB-149). `lead-resume` and `lead-suspend` say that
  `record_lead_usage` without `session_id` follows `/clear` (AB-179).
- autobahn-server: attempt trajectories and diffs are stored
  zstd-compressed (level 3) in the database (AB-184). On a copy of the
  production database this cut the file from 1,644 MB to 397 MB after
  `VACUUM`. `MAX_TRAJECTORY_BYTES` (16 MiB) and the 2 MiB diff limit still
  apply to the uncompressed text. Every read, including the training
  export and `training-backfill-usage`, returns the text as recorded.
- autobahn-client: the job-directory sweep removes a finished job's
  `trajectory/` and `prompt.txt` one day after the job ends, instead of
  fourteen, when its attempt is on the server with the whole trajectory,
  nothing is pending for it and it did not park the task on experiments
  (AB-185). The whole directory goes then too when its worktree is gone
  and its `worker.log` is empty; a non-empty `worker.log`, which the
  server does not have, keeps the directory for `job_dir_retention_days`.
  The job's record in `supervisors/<id>/` stays, so `job_status` still
  answers. `[gc] uploaded_retention_days` sets the delay (default 1; 0
  removes at the next sweep). On one Mac with 1,416 job directories,
  `autobahn-client gc --dry-run` with the defaults would remove 554 job
  directories and the `trajectory/` and `prompt.txt` of 317 more,
  0.88 GiB together; the 3.6 GiB of ignored cargo target directories it
  would also remove are the `CACHEDIR.TAG` entry's below.
- autobahn-client: `notices` no longer reports a failed job to a Claude Code
  profile that already received it through `wait_job`, `job_status` or
  `cancel_job` (AB-99), so the Claude Code `Stop` hook and pi's
  `agent_before_settle` no longer force a continuation for it. The client that
  returns the job adds its profile to `reported_profiles` in the job's
  `state.json`. A read by another profile does not suppress the dispatching
  profile's notice. A failure no client of a profile has returned is reported
  to it. `notices` and the job listing now count their 24 hours from the job's
  end instead of from the last write of `state.json`. Library callers:
  `State` gains `reported_profiles`, and `notices::Scope::Any` now holds the
  reading profile (`Scope::Any(None)` leaves nothing out).
- autobahn-client: the sweep and a job's end also remove a cargo target
  directory that git ignores under a name `[gc] build_dirs` does not list
  (`target-clippy/`, say), found by the `CACHEDIR.TAG` cargo writes in it.
  Before, it stayed in a kept worktree until the worktree went, which for
  a worktree with unpushed work is never (AB-185).

### Fixed

- autobahn-client: a dispatched job pushed wherever `remote.<r>.pushurl` or
  `url.<base>.pushInsteadOf` pointed at the end of the job, including a value
  its worker had set, in 0.1.25 and earlier. Every push URL is now compared with
  the ones read when the job started, also before the side-branch push of a
  stopped job, and a change is not pushed. A push URL that already differs from
  the fetch URL is named in the job's warnings, or in its error if the push
  failed (AB-39).
- autobahn-client: a push URL, `pushInsteadOf`, `remote.pushDefault`,
  `branch.<b>.pushRemote`, `core.sshCommand` or `remote.<r>.receivepack` that
  one job's worker left in the repository's
  config was read by the next job at spawn, or by a job spawned while that
  worker still ran, and that job pushed with it, in 0.1.25 and earlier.
  Such a value is now refused at spawn unless client.toml's `[push]` lists
  it (for a job queued behind a busy worker, the job ends failed with the
  refusal), and a change to `core.sshCommand` or `receivepack` during a job is
  refused before pushing, as a push URL change is (AB-191).
- autobahn-client: a `git remote set-url` or `url.<base>.insteadOf` that one
  job's worker left in the repository's config made the next dispatch of a
  task with no handoff push `task/<ref>` to the repository it named, in
  0.1.25 and earlier. For a project with a recorded repository URL, such a
  dispatch is now refused ("the task's project records repository <url>"),
  and a job that waited in its worker's queue is refused at spawn when its
  remote no longer fetches from the URL dispatch chose it by (AB-192).
- autobahn-client: with `extensions.worktreeConfig`, a job was refused with
  "remote <r> is gone or its URL changed during the job" when the repository's
  main worktree and the job's worktree resolved the remote differently, for
  example through a relative `include.path`. The URL is now read in the job's
  worktree both times (AB-39).
- autobahn-client: a worker that replaced the `autobahn-job-branches` directory
  with a symlink could get a job record removed or read through it. Records are
  now opened, renamed and removed relative to one open directory (AB-39).
- autobahn-client: a process a worker started and orphaned mid-job, outside
  the worker's process group (a script started from a shell function with
  `&` whose subshell was then killed, or one that called `setsid`), kept
  running after the job ended, in 0.1.25 and earlier. On one Mac 95 such
  `bash` processes from three jobs were running, and they kept gc from
  removing two finished jobs' directories. At each end of a job the
  supervisor now kills every process whose environment has
  `AUTOBAHN_WORKER=<job id>`, and every process with an empty or unreadable
  environment (on macOS, `/bin/bash` and the other Apple platform binaries)
  that started after the worker, has its working directory or executable in
  the job directory, has no terminal, and whose nearest ancestor with a
  readable environment, if it has one, is the job's. A process whose
  executable name is in `[sweep] keep` is left running (AB-80). The job's warnings name each one by pid, executable and working
  directory, and name any other process left running in the job directory;
  gc still keeps the directory for those (AB-186).
- autobahn-client: a job that started while another job on the same
  repository was ending could fail before its worker ran, with `git config
  branch.<branch>.merge ... failed: error: could not lock config file
  .git/config: File exists`, in 0.1.25 and earlier. A `git config` that
  finds the lock held is now run again for up to 5 s (AB-186).
- autobahn-client: after `/clear`, `record_lead_usage` without
  `session_id` found nothing new since the last recording, and its
  30-minute background recording kept reading the session from before the
  `/clear`, in 0.1.25 and earlier (AB-179). The client took the session id
  from `CLAUDE_CODE_SESSION_ID`, the session its process started with,
  while Claude Code writes a new transcript after `/clear`. A call without
  `session_id` now records the session whose transcript holds the call,
  found by the tool-use id Claude Code sends with it: the old session's
  new messages first, then the current session's, which the result names,
  with the old one in `switched_from`. The background recording moves to
  the current session. With no tool-use id, or no single transcript holding
  it, the call records the old session as before and its note says so. A
  call with `session_id` records that session. A call made by a Claude Code
  subagent records the subagent's parent session (AB-190).
- autobahn-client: a dispatched job could be stopped as idle while its worker
  was printing, in 0.1.10 to 0.1.25, when a progress check's `git rev-parse`
  was slow: the 10 s check timed out before it had read the worker's log, and
  logged nothing. The files are now read first, a git call that times out
  keeps the last `HEAD`, and `supervisor.log` records each timeout (AB-194).

## 0.1.25 - 2026-12-11

### Upgrading from 0.1.24

- Server release with migration 0016. Take a backup before installing:
  the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works unchanged
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.24.db` throughout.
  After the migration, 0.1.24 exits 1 against that database with
  `migration 16 was previously applied but is missing in the resolved
  migrations`. To roll back, run the rollback snippet in 0.1.8 with
  `autobahn-0.1.7.db` replaced by `autobahn-0.1.24.db` and
  `autobahn-server=0.1.7-1` by `autobahn-server=0.1.24-1`; writes made
  after the backup are lost.
- Migration 0016 adds a nullable `agent_id` to `lead_usage`, rebuilds the
  `lead_usage_window` unique index with it, and adds four nullable
  `usage_*` columns and an index to `reviews`. It changes no existing row.
- Upgrade the server before the client. Against an older server the new
  client's `record_lead_usage` records the session's own transcript and
  reports each subagent in `subagent_errors` with an error saying to
  upgrade the server, and its `review_attempt` with `reviewer_agent_id` is
  refused the same way. A new client's `review_attempt` with
  `no_usage_reason` sends `usage_omitted`, which an older server drops
  without an error, so the reason is not kept. An older client works
  against the new server.
- Reinstall autobahn-client and the autobahn-skills plugin (0.4.12).
- To have parked experiment tasks resumed, add a `[resume.projects.<KEY>]`
  table to client.toml for each project (README, "Experiment tasks"). A
  client.toml with a `[resume]` table is refused by clients before this
  release.

### Added

- autobahn-client: a running client dispatches parked experiment tasks
  again once their SystemsLab experiments finish, for the projects in
  client.toml's new `[resume.projects]` table, each with its own `worker`
  and `repo` (AB-183). It checks at start and every `[resume]
  interval_minutes` (default 5), with the session's own token. Before
  this, nothing ran `autobahn-client resume` on a lead's machine, so a
  parked task stayed `blocked` until a lead dispatched it by hand.
- autobahn-client: `resume`'s `--worker`, `--repo`, `--systemslab` and
  `--systemslab-url` default to the project's `[resume.projects]` table;
  `--worker` is no longer required when the table names one.
- autobahn-client: a `review_attempt` tool (AB-181). It takes the server's
  `review_attempt` arguments plus `reviewer_agent_id`, the Claude Code
  subagent that did the review, and records the review with that agent's
  usage since its last recorded review, read from its transcript. A second
  review by the same agent (a re-review through `SendMessage`) records only
  the new round. A call with none of `reviewer_agent_id`, `usage` and
  `no_usage_reason` is refused. Before this, a review's `usage` was optional
  and leads left it out: on 2026-12-11, 2 of 27 reviews had usage.
- autobahn-client: `record_lead_usage` also records the session's
  subagents, each `<session>/subagents/agent-*.jsonl` after its own mark,
  as lead usage (AB-181). Watcher and search agents, and reviewers of
  reviews that have no attempt (a re-review after the lead's own fixes, a
  release PR's pre-merge review), were counted nowhere before. A subagent's
  messages already counted on one of its reviews are not counted again,
  and a review recorded after them removes the agent's lead windows it
  covers. The result lists the subagents recorded in `subagents` and
  failures in `subagent_errors`.
- autobahn-server: `review_attempt` accepts `usage_window` (set by the
  client's tool) and `usage_omitted`; `lead_usage_mark` and
  `record_lead_usage` accept `agent_id`, and `lead_usage_mark` returns
  `review_mark` for a subagent. A held actor's `usage_window` is refused
  when it would remove lead usage, which a held actor cannot record.

### Changed

- autobahn-skills 0.4.12: `lead-resume` checks parked experiment tasks
  and dispatches one whose experiments have all finished when its project
  is not in `[resume.projects]`. `experiment` says how a lead resumes a
  parked task by hand; `experiment`, `delegate` and `lead-suspend` say
  that a running client resumes parked tasks.
- autobahn-skills 0.4.11: `delegate`, `lead-resume` and the `autobahn` tool
  table record reviews with autobahn-client's `review_attempt` and
  `reviewer_agent_id` in place of passing `subagent_usage`'s result, which
  counted every earlier round again. `lead-suspend` lists the reviewer's
  agent id with each review in progress. `lead-resume` and `lead-suspend`
  say that `record_lead_usage` includes subagents.
- autobahn-client: `subagent_usage`'s description says it returns the
  agent's whole transcript and is not for recording a review.

### Fixed

- autobahn-client: `resume` waited without limit on a `systemslab` call
  that hung, holding the project's lock, so later `resume` runs on that
  state directory skipped the project until it was killed (0.1.16 to
  0.1.24). The call is now killed with its process group after 60 seconds
  and the experiment counts as unreadable for that run (AB-183).

## 0.1.24 - 2026-12-11

### Upgrading from 0.1.23

- Server release with no migration. A backup before installing is still
  advised: the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.23.db`. To roll back,
  install `autobahn-server=0.1.23-1`; the schema is unchanged, so no
  restore is needed.
- Reinstall autobahn-client (AB-104 changes how a stopped job's processes
  are signalled) and the autobahn-skills plugin (0.4.10, see below). A
  session keeps the client it started with until it restarts or reconnects.
- A proxy in front of the server must forward `/assets/`; otherwise `/p/KEY`,
  now drawn by scripts from `/assets/`, is blank. Nothing is served from
  `/static/` any more (see Removed).
- The overview's "Needs you" no longer counts open questions on their own.
  An owner question already sitting in a handoff shows as "With lead" until
  someone adds the label `needs-owner` to its task (`update_task`). Reinstall
  the autobahn-skills plugin (0.4.10) so the lead labels and asks about new
  ones.

### Changed

- autobahn-server: the overview's "Needs you" badge counts only proposed
  tasks and tasks labelled `needs-owner` that are not done, canceled or
  blocked; its reason reads, for example, "1 owner decision, 1 proposed"
  (AB-180). An open question in a handoff on a task without the label now
  reads "With lead" with the reason "open question"; the AB-175/AB-176
  reason "open question in review" is gone, folded into it. A blocked task
  counts for neither badge, labelled or not, until it is unblocked; it reads
  "Waiting" as before. The badge's `title`, the attention column and
  `/overview.json` follow the same rule. The `attention` tool output is
  unchanged.
- autobahn-skills 0.4.10: `delegate` and `lead-resume` sort each open
  question in a handoff into one the next worker answers, one the lead
  answers, and one only the owner can answer; for the last, the lead labels
  the task `needs-owner`, asks the owner in the session, records the answer
  and removes the label. `lead-resume` asks the owner about every task
  labelled `needs-owner` that is not blocked before dispatching, and
  `lead-suspend` lists every labelled task, with its state, in the lead
  handoff under its own heading.
- autobahn-server: the project page `/p/KEY` is drawn by the Svelte app too
  (AB-170), the last page that loaded the vendored Chart.js. The page now
  needs JavaScript. Unchanged:
  - the URL and `?days=`;
  - `?ws=` (a slug, `-` for tasks with no workstream, an unknown slug giving
    an empty board with a note);
  - the board and its counts, and the workstream legend and colours;
  - the "N open tasks are not shown" line on a truncated board;
  - the usage section, which covers the whole project and ignores `?ws=`;
  - recent activity, the docs list and the tab title;
  - `/p/KEY/usage.json`.

  The cost heatmap rounds a half cent to even, as the usage tables do
  ($0.125 shows as $0.12; it showed $0.13).
- autobahn-client: stopping a dispatched job now also signals the worker's
  descendants in other process groups, such as a running Claude Code Bash
  tool call or pi bash tool (AB-104). At a deadline or the `max_minutes` cap
  they get SIGTERM with the worker, then SIGKILL when the grace period ends
  or the worker's group has exited. On `cancel_job` or a signal to the
  supervisor they get SIGKILL with the worker's group. Before, they could
  keep running after the job ended. Recovery after a lost supervisor still
  kills only the worker's group.

### Removed

- autobahn-server: the vendored `chart.js` and `charts.js` and their
  `/static/chart-4.6.3.umd.min.js` and `/static/charts-<version>.js` routes
  (AB-170). No page loads them since `/p/KEY` moved to the Svelte app, which
  bundles Chart.js 4.6.3 from npm. The paths now answer 401 like any unknown
  path without a token.

## 0.1.23 - 2026-12-11

### Upgrading from 0.1.22

- Server release with no migration. A backup before installing is still
  advised: the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.22.db`. To roll back,
  install `autobahn-server=0.1.22-1`; the schema is unchanged, so no
  restore is needed.
- The client and the autobahn-skills plugin are unchanged; reinstalling
  either is not needed.
- A proxy in front of the server must forward `/assets/`; otherwise
  `/`, `/usage`, `/p/KEY/about` and `/d/KEY/path`, now drawn by scripts from
  `/assets/`, are blank, as `/inbox` and `/activity` already are (0.1.22).

### Changed

- autobahn-server: the overview `/` is drawn by the Svelte app too (AB-169).
  The URL, `?days=` (the spend column's period), the rows and their order, the
  badges and their reasons (as changed by the next two entries), the counts,
  the relative last activity and its exact time, the spend, the notes and the
  tab title are unchanged; the page now needs JavaScript, and adds a link to
  its JSON. The cost heatmap rounds a half cent to even, as the spend column
  does ($0.125 shows as $0.12; it showed $0.13). The badge and the relative
  time are still decided by the server. The rows and heatmaps are also served
  as JSON at `/overview.json`, under the same Host check. The heatmaps are
  drawn by the app's own bundle, with the same colour steps and the cost/tokens
  toggle; `/` no longer loads the vendored `chart.js` and `charts.js` (`/p/KEY`
  still does).
- autobahn-server: the overview's "Needs you" badge now means only what the
  owner decides: a handoff with open questions or a proposed task waiting for
  `accept_task`. A project whose attention items are a task in review, a failed
  attempt or an expired lease reads "With lead" (indigo) instead (AB-173). A
  project with both kinds still reads "Needs you"; the badge's `title` counts
  the kinds behind the badge shown.
- autobahn-server: an open question on a task in review, or on a task in
  progress after being claimed from review (how the lead or a dispatched
  worker holds a task taken back from review), now counts toward the
  overview's "With lead", with the reason "open question in review" (AB-175,
  AB-176). An open question on a task claimed from ready or backlog, or in any
  other state, still makes the project read "Needs you". The `attention` tool
  output is unchanged.
- autobahn-server: `/usage` is drawn by the Svelte app too (AB-168). The URL,
  `?days=` (an integer is clamped to 1 to 365; a missing or non-integer value
  means 30), the figures (costs round to the same cents), the notes, the tab
  title and `/usage.json` are unchanged; the page now needs JavaScript, and
  with no visible projects, the projects chart is not drawn. Its two charts are
  drawn by Chart.js 4.6.3 from the app's own bundle, with the theme's colours
  and a redraw when the system colour scheme changes.
- autobahn-server: `/p/KEY/about` and `/d/KEY/path` are drawn by the Svelte
  app too (AB-167). The URLs, the markdown rendering (done by the server,
  with raw HTML escaped and unsafe link schemes removed), the 404 for a
  hidden or missing project or doc, the tab title and the styling are
  unchanged; the pages now need JavaScript. Their data is also served as
  JSON at `/p/KEY/about.json` and `/d.json/KEY/path`, under the same Host
  check.

## 0.1.22 - 2026-12-10

### Upgrading from 0.1.21

- Server release with no migration. A backup before installing is still
  advised: the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.21.db`. To roll back,
  install `autobahn-server=0.1.21-1`; the schema is unchanged, so no
  restore is needed.
- The client and the autobahn-skills plugin are unchanged; reinstalling
  either is not needed.
- A proxy in front of the server must forward `/assets/` and, if it sets its
  own CSP, allow `style-src 'self'`. Every page loads its stylesheet from
  `/assets/`, so without it every page is unstyled, and `/inbox` and
  `/activity`, which are drawn by scripts from `/assets/`, are blank.

### Added

- autobahn-server: the web UI has a dark mode that follows the system
  setting (`prefers-color-scheme`), and a layout that works down to a
  360 px wide phone (AB-172). In dark mode the status badges, workstream
  labels, heatmaps and charts keep their hue families, and every text over
  a colour is at least 4.5:1 in both modes. On a narrow screen the header
  wraps, the board's columns stack, tables and heatmaps scroll sideways
  inside their own box, and links in lists are at least 44 px tall. Light
  mode on a wide screen looks as before except for two visible changes: a
  keyboard focus outline on links and controls (`:focus-visible`), and the
  header wrapping onto a second line when it no longer fits. Every page now
  links one theme stylesheet from `/assets/` in place of the inline styles.

### Changed

- autobahn-server: `/inbox` is drawn in the browser by a Svelte app built
  into the binary, the first web UI page to move off server-rendered
  templates (AB-165). The URL, the columns and what hidden projects show are
  unchanged; the page now needs JavaScript. Its data is also served as JSON
  at `/inbox.json`, under the same Host check. The app's scripts and
  stylesheet are served from `/assets/` with a year of immutable caching,
  and the Content-Security-Policy's `style-src` adds `'self'` for the
  stylesheet. The header's "read-only" label on every page is lighter, for
  7.2:1 contrast against the header (it was 2.8:1). Building the server
  still needs no Node; changing the UI needs Node 26.15 (README, "Web UI
  development").
- autobahn-server: `/activity` is drawn by the Svelte app too (AB-166). The
  URL, `?hours=` handling (default 24, clamped to 1 to 720, a non-integer
  answers 400), the columns, the notices for a window cut to the newest 1000
  events or read only up to the 20,000th, and what hidden projects show are
  unchanged; the page now needs JavaScript. Its data is also served as JSON
  at `/activity.json?hours=N`, under the same Host check.

## 0.1.21 - 2026-12-10

### Upgrading from 0.1.20

- Server release with no migration. A backup before installing is still
  advised: the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.20.db`. To roll back,
  install `autobahn-server=0.1.20-1`; the schema is unchanged, so no
  restore is needed.
- The only client change is a test hook that release builds ignore, so
  reinstalling autobahn-client is optional. The autobahn-skills plugin is
  unchanged (0.4.9).
- The web UI's Content-Security-Policy now allows scripts from the server
  itself (`script-src 'self'`). A proxy in front of the server must forward
  `/static/` and, if it sets its own CSP, allow `script-src 'self'`;
  otherwise the usage charts are blank and the heatmaps show "The heatmaps
  need JavaScript."

### Added

- autobahn-server: the web UI shows token spend and daily activity (AB-158).
  A new `/usage` page shows notional spend over the last N days
  (`?days=N`, 1 to 365, default 30; the page links 7, 30, 90 and 365) by
  project, by kind (worker attempts, reviews, lead sessions, and lead usage
  that could not be attributed to a task), by model and worker, per day,
  and the top 20 tasks, each linked to its page.
  The project page gains a usage section below the board and the
  workstream legend with the same breakdown for the project and its top 10
  tasks. The overview gains a spend column for the period and, like each
  project page, three heatmaps of the last 365 days: events per day, tasks
  completed per day, and spend per day (notional cost, or total tokens with
  a toggle). The task page shows each attempt's tokens and cost. The same
  figures are served as JSON at `/usage.json`, `/heatmaps.json` and
  `/p/KEY/usage.json`, under the pages' Host check. Hidden projects are left
  out of every figure. Lead-session usage counts only from 0.1.20 on, and
  only for sessions that called `record_lead_usage`.

### Changed

- autobahn-server: the web UI's Content-Security-Policy adds `script-src
  'self'`. The pages load Chart.js 4.6.3 and autobahn's own
  `charts-<version>.js`, both served from the binary at `/static/`; no CDN
  is contacted. Inline scripts and scripts from other origins are still
  refused (AB-158).
- autobahn-server: the web UI shows each task's workstream and lets the owner
  filter the board by it. A task with a workstream shows the workstream's
  name as a coloured label on the board card and on the task page, linking to
  `/p/KEY?ws=slug`; the colour is the workstream's position by creation time
  in a fixed ten-colour palette, so the first ten workstreams of a project
  never share one. `/p/KEY?ws=slug` shows only that workstream's tasks,
  `?ws=-` the tasks with no workstream (`?ws=none` is a workstream whose slug
  is `none`), and an unknown slug gives an empty board with a note. The
  board's workstreams table is now a legend: each workstream's coloured
  label, goal on hover, and open and done counts (AB-162).
- autobahn-server: the overview page (`/`) replaces its Customer column
  with a status badge and a relative last activity (AB-161). Each row now
  reads, after the project, a badge that says why the project looks the way
  it does: the project's own status when it is paused or done, otherwise
  Needs you (an attention item that waits on a person), Moving (a task in
  progress), Waiting (a blocked task), Ready (a task nobody has started)
  or Quiet. The first matching rule wins and the badge's `title` gives the
  counts behind it; the badge is a word and a colour, never colour alone.
  The customer's slug moved to the project link's `title`. Last activity now
  reads "just now", "N min ago", "N h ago", "N d ago", "N mo ago" or
  "never", measured at the server's clock, with the exact UTC timestamp in
  the cell's `title`. The overview now lists every project, not only the
  active ones, so a paused project shows its status instead of disappearing.
  Rows are ordered with active projects first, then by project key.

## 0.1.20 - 2026-12-10

### Upgrading from 0.1.19

- Server release with migration 0015. Take a backup before installing:
  the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works unchanged
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.19.db` throughout.
  After the migration, every 0.1.19 subcommand, `serve` included, exits 1
  against that database with `migration 15 was previously applied but is
  missing in the resolved migrations`. To roll back, run the rollback
  snippet in 0.1.8 with `autobahn-0.1.7.db` replaced by
  `autobahn-0.1.19.db` and `autobahn-server=0.1.7-1` by
  `autobahn-server=0.1.19-1`; writes made after the backup are lost.
- Migration 0015 adds the `lead_usage` table and changes no existing row.
- Upgrade the server before the client: the new client's
  `record_lead_usage` calls server tools a 0.1.19 server does not have, and
  fails against it. A 0.1.19 client works against the new server.
- Reinstall the autobahn-skills plugin (0.4.9) to get the lead-resume and
  lead-suspend steps that record lead usage.
- Actors with `can_accept` off, which includes every dispatch worker
  token, can no longer decline a proposed task (see Changed). Actors with
  `can_accept` on are unaffected; `whoami` shows the setting.

### Added

- Lead-session token usage (AB-151). autobahn-client's `record_lead_usage`
  tool reads the lead session's Claude Code transcript and records its
  usage for a project as windows of one UTC day and one model (counts
  only, no message text) in the new `lead_usage` table. A second call
  sends only messages after the last recorded one, so nothing is counted
  twice. After the first call the client records the session again every
  30 minutes in the background, for the project of the latest call. The
  result says when there is no new message since a given time, which after
  `/clear` means the session id is stale. The lead-resume skill calls it at
  the start of a lead session and the lead-suspend skill at the end.
- `project_usage` reports the project's lead-session usage in a new `lead`
  field, split into the part attributed to one task and the rest.
  `task_usage` lists the lead windows attributed to the task (windows that
  overlap one of its leases and no other task's) and includes them in
  `total`, which before counted attempts and reviews only. The web task
  page shows attempts, reviews and attributed lead usage on separate rows.
- autobahn-server: `usage_by_day` (MCP) and
  `GET /api/projects/{key}/usage/daily`, a project's usage per UTC day
  across attempts, reviews and lead windows, with optional `from` and `to`
  days.

### Changed

- autobahn-server: a worker actor can no longer decline a proposed task.
  `update_task` with state `canceled` on a proposed task now needs
  `can_accept`, for every actor (AB-157). Every dispatch worker token
  (`can_accept` off) loses that call; a lead, or any actor with
  `can_accept` on, declines. An actor with `can_claim` off and
  `can_accept` on can still decline.
- autobahn-server: the web UI no longer prints a project's summary as plain
  text above the board. `/p/KEY` links to a new page, `/p/KEY/about`, that
  shows the summary rendered as markdown (headings, lists, code and links,
  with raw HTML escaped as text), or says "No summary." The link is there
  only when the summary is not empty. A project the UI hides still answers
  404 on `/p/KEY/about`, as it does on `/p/KEY` (AB-159).

## 0.1.19 - 2026-12-10

### Upgrading from 0.1.18

- Server release with no migration. A backup before installing is still
  advised: the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.18.db`. To roll back,
  install `autobahn-server=0.1.18-1`; the schema is unchanged, so no
  restore is needed.
- `serve` now answers the web UI pages without a token to any client that
  can connect. Before upgrading, check the listen address and firewall,
  and, to hide more projects than the `/metrics` exclusion list, set
  `AUTOBAHN_UI_EXCLUDE_PROJECTS` to every project to hide, including those
  in that list: when set, it replaces the metrics list rather than adding
  to it.
- Held actors, and actors with `can_claim` off, lose calls they could make
  on 0.1.18 (see Fixed). Trusted actors with `can_claim` on, which includes
  every actor that existed before 0.1.18, are unaffected.
- The autobahn-client source is unchanged since 0.1.17, so reinstalling the
  client is optional.

### Added

- autobahn-server: a read-only web UI (AB-6). `serve` answers `/` (every
  active project's task counts by state, proposed tasks, attention items and
  last activity), `/p/KEY` (board, workstreams, recent activity, docs),
  `/inbox` (proposed tasks), `/t/KEY-N` (task, handoffs, attempts and
  reviews, usage, history), `/d/KEY/path` (a doc) and `/activity` (the
  catch-up feed). The pages need no token and are served only to a `Host`
  that `/metrics` also accepts (loopback, an IP address, or an
  `--allowed-host` name); nothing can be changed from them. The Host check
  blocks DNS rebinding from a browser; it does not limit which clients can
  read. Any client that can connect to the listen address can read every
  page (for example by sending the server's IP as Host). Limit access with
  the listen address or a firewall. Markdown is rendered with raw HTML shown
  as text.
- autobahn-server: `serve --ui-exclude-project` and
  `AUTOBAHN_UI_EXCLUDE_PROJECTS` list projects the web UI hides. When
  neither is set, the UI hides the projects in the `/metrics` exclusion
  list, so an existing config shows no excluded project; every other
  project, for every customer, is visible to any client that can connect.
  When either is set, it replaces the metrics list. An entry that is not a
  valid project key stops `serve` from starting, as for the metrics list.
  `serve` logs a warning when the UI list is empty and the metrics list is
  not.

### Fixed

- A held actor could call `update_project` and rewrite a project's summary
  (shown first by `project_brief` to every lead and worker) or its `repos`
  (which `maintain` sweeps). `create_project`, `update_project`,
  `create_workstream` and `update_workstream` now return a forbidden error
  for a held actor. `write_doc` is unchanged. Present since 0.1.18 (AB-155).
- A held actor, or one with `can_claim` off, could complete a task whose own
  lease had expired but the sweeper had not yet cleared. `complete_task` now
  refuses it. Present since 0.1.18.
- A held actor, or one with `can_claim` off, could finish a task with
  `release_task` to `done` or `canceled`; an actor with `can_claim` off
  could do it with `update_task`; and a held agent of an admin user could
  call `create_customer`. All three are now refused. `release_task` to
  `backlog`, `ready`, `review` or `blocked` is unchanged. An actor with
  `can_claim` off and `can_accept` on can still decline a proposed task
  (`update_task` state `canceled`), and an actor with `can_claim` off may
  send a task's current state unchanged. Present since 0.1.18.

## 0.1.18 - 2026-12-09

### Upgrading from 0.1.17

- Server release with migration 0014. Take a backup before installing:
  the snippet under "Upgrading from 0.1.7" (in 0.1.8 below) works unchanged
  with `autobahn-0.1.7.db` replaced by `autobahn-0.1.17.db` throughout.
  After the migration, every 0.1.17 subcommand, `serve` included, exits 1
  against that database with `migration 14 was previously applied but is
  missing in the resolved migrations`. To roll back, run the rollback
  snippet in 0.1.8 with `autobahn-0.1.7.db` replaced by
  `autobahn-0.1.17.db` and `autobahn-server=0.1.7-1` by
  `autobahn-server=0.1.17-1`; writes made after the backup are lost.
- The autobahn-client source is unchanged since 0.1.17, so a 0.1.17 client
  works against this server and reinstalling the client is optional.
- The server runs migration 0014 on start. It adds an intake setting to
  every actor and sets every existing actor to `trusted`, so current
  tokens behave as before. New actors are also `trusted` unless created
  with `token-create --held`.
- Migration 0014 also adds `can_accept` to every actor: false for each
  actor that has recorded an attempt (the worker tokens autobahn-client's
  dispatch uses), true for the rest. Create new worker tokens with
  `token-create --worker`; fix a misclassified actor with `actor-accept`.
  Recording an attempt later sets it false for that actor too.
- Migration 0014 also adds `can_claim` to every actor, true for every
  existing actor, so no current token loses `claim_task`.

### Added

- autobahn-server: per-actor intake gate (AB-155). An actor is `trusted`
  or `held`. A task a held actor creates is proposed: it goes to
  `backlog` whatever state was asked for, `claim_task`, `release_task`
  and `complete_task` refuse it with an error saying it is waiting for
  acceptance (autobahn-client's `dispatch` and `pickup` return that
  error), and the held actor cannot change its state. A trusted actor
  accepts it with the new MCP tool `accept_task` (state `backlog` or
  `ready`, optional priority, and the task's `updated_at` as read; it is
  refused if the task changed since), or declines it with `update_task`
  state `canceled`; both are recorded in the task's history. A held actor
  cannot change the state of any task, cannot use `force` on
  `update_task` or `release_task`, and its change to a task's title, body,
  acceptance or labels makes the task proposed again in `backlog` (refused
  while anyone holds the task's lease, and on review, blocked, done or
  canceled tasks). `complete_task` by a held actor, or by an actor with
  `can_claim` false, is refused unless it holds the task's lease.
  `accept_task` is refused for worker actors
  (`can_accept` false). `claim_task` is refused for an actor with
  `can_claim` false, for a held actor that should only propose tasks.
  `updated_at` on a task no longer moves back when it is claimed,
  released, completed, accepted or its lease expires. `attention` has a
  new kind, `proposed`, listing these tasks oldest first with the creator
  in `why`. Tasks carry a `proposed` field in `get_task`, `search_tasks`,
  `project_brief` and write acknowledgements, and `whoami` shows the
  caller's `intake`, `can_accept` and `can_claim`. New admin commands
  `actor-intake`, `actor-accept` and `actor-claim`, and flags
  `token-create --held`, `--worker` and `--no-claim`.

## 0.1.17 - 2026-12-09

### Upgrading from 0.1.16

- Client only; the server stays on 0.1.15 and there is no migration.
  Reinstall autobahn-client on each machine that runs it: from a v0.1.17
  checkout, `cargo install --path crates/autobahn-client --locked`, then
  reconnect the `autobahn-client` MCP server or start a new session. A
  supervisor started by the 0.1.16 binary keeps running 0.1.16's code until
  its job ends.
- A `resume` or `maintain` timer whose worker lists variables in `env`
  (for example `CLAUDE_CONFIG_DIR`) now exits 1 unless those variables are
  set in the timer's environment. Add them before upgrading.

### Changed

- autobahn-client: `resume` and `maintain` exit with status 1, before
  taking the project lock or reading any task, when a variable the worker's
  `env` lists in client.toml is not set in their environment, and name the
  worker and the variables. No task is dispatched, no resume try is counted
  and no sweep task is filed.
  In 0.1.16 the worker started without it; a Claude Code worker with
  `env = ["CLAUDE_CONFIG_DIR"]` run from a timer or shell without it ran in
  the default profile, where the autobahn MCP server can fail to
  authenticate. Set each such variable in the timer's environment (see the
  README's "Maintainer sweeps"). The MCP `dispatch` tool starts the worker
  as before and adds the same message to the job's warnings (AB-154).
- autobahn-client: the `autobahn-experiment` prompt tells a worker without
  the autobahn MCP tools to put the results doc's full text in its handoff,
  since files it writes in the job directory are deleted when the job ends
  and no file outside the worktree reaches the reviewer. The
  `autobahn-experiment` template version changes; `autobahn-dispatch`'s
  does not (AB-154).

## 0.1.16 - 2026-12-08

### Upgrading from 0.1.15

- Client only; the server stays on 0.1.15 and there is no migration. The
  client changes take effect only after the client is reinstalled on each
  machine that runs it: from a v0.1.16 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. A supervisor started by
  the 0.1.15 binary keeps running 0.1.15's code until its job ends.
- `resume` needs a timer to run it, like `maintain`'s; see the README's
  "Experiment tasks".
- The autobahn-skills plugin is 0.4.8: a new `experiment` skill, and the
  delegate and lead-suspend skills are updated for parked experiment tasks
  (AB-148).

### Added

- autobahn-client: experiment tasks. A task labelled `experiment` is
  dispatched with the `autobahn-experiment` prompt template, which adds
  the experiment rules and the new `experiment` skill to the prompt, and
  its attempt records that template's name and version. Unlabelled tasks
  keep `autobahn-dispatch` and its version. A worker that ends with
  `autobahn-park: systemslab <experiment id>` lines (outside a code fence)
  in its handoff, in a job dispatched with that template, parks the task:
  it is released to `blocked` instead of `review`. The new command
  `autobahn-client resume <PROJECT> --worker <W>`, meant for a timer,
  dispatches a parked task again once SystemsLab reports every listed
  experiment finished. It exits 1 when an experiment's state cannot be
  read; pass `--systemslab-url` or set `SYSTEMSLAB_URL` in the timer's
  unit, since a timer does not inherit it from your shell. The skill's
  `references/method-review.md` is the brief for reviewing an experiment's
  method, recorded with `prompt_template: "autobahn-experiment-review"`.
  (AB-148)

### Fixed

- autobahn-client: a dispatched worker that committed its handoff file
  `.autobahn-handoff.md` had it pushed in the task branch's history, in
  0.1.15 and earlier. The client's own commit removed the file, and the
  check before pushing looked only at that commit. The supervisor now adds
  `/.autobahn-handoff.md` to the repository's `.git/info/exclude` when it
  creates a job's worktree, so a worker's `git add -A` leaves the file out.
  The line stays after the job and also applies to the main worktree. Before
  pushing, every commit from the job's base commit that is not already on the
  push remote is checked; if any adds or changes the file (`git add -f`, or a
  hook), nothing is pushed and the job fails with an error naming those
  commits. A stopped job's side branch is checked the same way, and a refusal
  there is a job warning. The worker prompt says where the file lives and
  that it must not be committed, so the `autobahn-dispatch` and
  `autobahn-experiment` template versions change. (AB-153)

## 0.1.15 - 2026-12-08

### Upgrading from 0.1.14

- Breaking, tool results: the server's `create_task`, `update_task`,
  `complete_task`, `write_handoff` and `review_attempt` no longer return the
  body, acceptance, handoff body, findings or claims the caller sent, and the
  client's `checkpoint` and `complete` return the same acknowledgements.
  `search_tasks` and `project_brief` return briefs by default, and the
  client's `job_status` list and `pickup` return briefs by default. A parser
  that reads those fields from a result must read them with `get_task`,
  `list_handoffs`, `list_attempts` or `detail: "full"`.
- Upgrade the clients first and restart every session that runs
  autobahn-client (a running stdio client keeps its old binary), then the
  server. A new client works against a 0.1.14 server. A 0.1.14 client's
  `checkpoint` without `release` fails against the new server after recording
  the handoff; calling it again with the same body returns the recorded
  handoff. (AB-150)
- Set `repos` with `update_project` only after the server is upgraded. A
  0.1.14 server ignores `repos` without an error, so the repositories would
  not be stored. Migration 0013 is additive and sets `repos` to `[]` on
  existing projects.
- Add a `[maintain]` table to client.toml only after every client that
  reads the file is upgraded: clients up to 0.1.14 refuse a client.toml
  with it.
- `maintain` dispatches only a worker that cannot write to GitHub. Add a
  `[workers.triage]` like the README's (or point `[maintain] worker` at an
  equivalent one) before scheduling it; with the general-purpose worker it
  exits 1 and names what the worker's command lacks.
- The client changes take effect only after the client is reinstalled on each
  machine that runs it: from a v0.1.15 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. A supervisor started by
  the 0.1.14 binary keeps running 0.1.14's code until its job ends.
- The autobahn-skills plugin is 0.4.7: a new `maintain` skill (AB-147), and
  the autobahn, delegate, lead-resume and lead-suspend skills are updated for
  the brief tool results (AB-150).

### Added

- autobahn-client: `maintain <PROJECT>` subcommand, run from a timer. It
  reads the project's GitHub repositories with `gh api` (GET only): new and
  changed issues and PRs, the default branch's CI, Dependabot and security
  alerts, and `task/*` and `*-replaced` branches whose task is done or whose
  PR merged or closed. When anything is new since the last sweep, it creates
  a `maintain-sweep` task holding the diff and dispatches `[maintain] worker`
  (default `triage`) to triage it; when nothing is new it creates and
  dispatches nothing. A run within `[maintain] interval_minutes` (default
  60) of the last sweep, or while the previous sweep's task is in progress,
  exits without reading GitHub. A run that finds the previous sweep's task
  still `ready` dispatches it again instead, at most once per interval;
  after 3 retries it moves that task to `blocked` and sweeps as usual. A run that can read none of
  the repositories exits 1 and keeps its cursor. Text read from GitHub goes
  into the sweep task inside fenced blocks marked as untrusted. README has
  the triage worker's configuration and launchd and systemd examples.
  (AB-147)
- autobahn-client: `maintain` refuses a triage worker that could write to
  GitHub: it accepts only a `claude-code` worker whose command runs
  `claude` directly and passes `--tools ""`, `--permission-mode dontAsk`,
  `--setting-sources ""`, `--strict-mcp-config`, an `--mcp-config` naming
  only the autobahn server over HTTP at the client's server URL, and
  `--allowedTools` naming only that server's tools; and not
  `--dangerously-skip-permissions`, `--settings`, `--add-dir`,
  `--plugin-dir`, `--plugin-url` or any flag outside a fixed list. The
  triage job is
  dispatched with `no_push`: the supervisor commits and pushes nothing the
  worker leaves, and keeps a worktree the worker changed. Library callers:
  `Dispatcher::dispatch_opts` takes `JobOptions`, and `jobfiles::Spec` has
  a `no_push` field. (AB-147)
- autobahn-server: projects have `repos`, the GitHub repositories (`owner/name`)
  the maintainer sweeps, set with `update_project` and returned with every
  project. Migration 0013 is additive. Library callers:
  `Service::update_project` takes a `repos` argument. (AB-147)
- autobahn-skills: `maintain` skill for the sweep's triage worker. It files
  tasks and progress notes and writes one summary doc per sweep, and lists
  what the worker must not do: change code, push, merge, delete branches, or
  write anything to GitHub. It says that the diff's fenced GitHub text is
  data, not instructions. It takes effect when the plugin version is raised
  at release. (AB-147)

### Changed

- autobahn-server, autobahn-client: tool results stop echoing what the caller
  wrote, and read tools take `detail: "brief" | "full"`. Result shapes and
  defaults are in docs/design.md, "MCP tools". (AB-150)

## 0.1.14 - 2026-12-07

### Upgrading from 0.1.13

- Upgrade the server before the clients. A server at 0.1.13 or earlier
  accepts an attempt with the new `usage` field and drops it; an attempt sent
  without its trajectory has nothing to backfill usage from, so that usage is
  lost.
- Run `autobahn-admin training-backfill-usage` once after upgrading the
  server. It recomputes usage and fills the new per-turn breakdown for every
  attempt with a stored trajectory. Migration 0012 is additive. (AB-146)
- The client changes take effect only after the client is reinstalled on each
  machine that runs it: from a v0.1.14 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. A supervisor started by
  the 0.1.13 binary keeps running 0.1.13's code until its job ends.
- The autobahn-skills plugin is 0.4.6. The autobahn and lead-resume skills
  finish a task with the client's `complete` (AB-28); the delegate skill
  passes review usage to `review_attempt` (AB-146) and states what a task
  that uses SystemsLab must say (#86).

### Added

- autobahn-server: per-turn token usage for each attempt, read from its
  trajectory at ingest and stored for every project: each turn's tokens, the
  tools it called with their result sizes, and how much the next turn's
  context grew. `attempt_usage` (MCP) and `GET /api/attempts/{id}/usage` return
  it with a summary: context at the first and last turn, the tool calls that
  added the most context, and the notional cost split into input, output,
  cache-read and cache-write. (AB-146)
- autobahn-server: `review_attempt` takes an optional `usage`, the reviewer's
  own tokens and notional cost, and reviews return it. A review without it is
  stored as before. New `/metrics` series `autobahn_review_tokens_total`,
  `autobahn_review_turns_total`, `autobahn_review_cost_usd_total` and
  `autobahn_reviews_with_usage_total`, labelled by the reviewed attempt and
  `reviewer_model`; `--metrics-exclude-project` applies to them. (AB-146)
- autobahn-server: `task_usage` and `project_usage` (MCP), and
  `GET /api/tasks/{ref}/usage` and `GET /api/projects/{key}/usage`: a task's
  attempts and reviews with their usage summed and the rounds it took, and a
  project's usage, acceptance rate and notional cost per accepted task by
  worker and model. Lead sessions are not counted. (AB-146)
- autobahn-client: `subagent_usage` tool. It reads a Claude Code subagent's
  transcript (a reviewer started with the Agent tool) and returns the `usage`
  to pass to `review_attempt`. The delegate skill asks for it; it takes
  effect when the plugin version is raised at release. (AB-146)

- autobahn-client: `complete` tool. It calls the server's `complete_task`, then
  deletes `task/<ref>` on the remote when its changes are in the remote's
  default branch, local `task/<ref>` and `task/<ref>-*` branches whose commits
  are on the remote or in the default branch, and job worktrees with no
  uncommitted or untracked files. A branch whose changes are not in the default
  branch is kept and named in `git.warnings`. The autobahn, delegate and
  lead-resume skills call it for a task in a git repository and open the pull
  request from `task/<ref>`; they take effect when the plugin version is raised
  at release. The worker prompt now lists `complete` among the tools a worker
  must not call, so `prompt_template_version` changes. `complete` also removes
  the job-branch record of each local branch it deletes. (AB-28)

### Changed

- autobahn-client: the worker prompt tells the worker to keep its job's
  `CARGO_TARGET_DIR` and not point build output at another checkout, even if
  the repository's instructions say to. `prompt_template_version` changes.
  (AB-130)
- autobahn-client: `gc` and `gc --dry-run` report a job branch they keep
  because it moved off the job's recorded commit (`branch <b> kept: branch
  moved off the job's commit <short sha>`). Before, such a branch was kept
  with no output. A job whose state.json changes to a phase this client does
  not know, between the sweep's two reads, is kept with its own reason
  instead of the newer-client message. (AB-125)
- autobahn-client: usage is sent with an attempt whose trajectory is left out
  for size (over 16 MiB, or over the request body limit once escaped). It is
  read from the trajectory files a line at a time; a line over 16 MiB is
  skipped. (AB-38)
- autobahn-server: client-sent usage is stored, bounded, when the attempt has
  no trajectory; with a trajectory the server's own extraction is used.
  Extraction runs in `spawn_blocking`. `/metrics` reads one snapshot.
  Library callers: `NewAttempt` gains `usage`; `autobahn_server::usage` and
  the dataset format constants move to autobahn-types and are re-exported;
  `Usage` gains `Serialize`, `Deserialize`, `JsonSchema` and `bounded`.
  (AB-38)

### Fixed

- autobahn-client: a dispatched job whose worker rewrote its branch (rebased
  onto a moved default branch, or reset to it) ended `failed` at the push, and
  its work was not recorded in the handoff; the push was rejected as a
  non-fast-forward. When the task branch is still at the commit the job
  started from, the client now keeps that commit on
  `task/<ref>-<job id>-replaced` and replaces the task branch with
  `--force-with-lease`; when someone else moved the task branch, it pushes the
  head to `task/<ref>-<job id>`. The job's code and handoff name the commit and
  branch pushed, and the job's warnings say which push was made. Nothing
  deletes these branches. Affects 0.1.0 to 0.1.13. (AB-23)
- autobahn-server: an attempt by Claude Code recorded fewer tokens than it
  used, while its cost covered the whole run. A run that used a subagent
  stored only its main thread's tokens, even with a single result line. A run
  that ended its turn and was woken again by a background task stored only its
  last segment's tokens and turns, since Claude Code writes one `result` line
  per segment and the server read the last one. The server now sums `num_turns`
  over the lines and takes tokens from the last line's `modelUsage`, which
  covers the whole run with subagents. Present in 0.1.13 and earlier; the
  backfill corrects attempts whose trajectory was stored. (AB-146)

- autobahn-client: an `extend_job` made in the last second before a worker's
  idle deadline was lost. The tool returned a warning that the extension was not
  applied, and the job ended `timed_out`. The supervisor now applies pending
  requests, and checks for progress, when the deadline fires, and stops the
  worker only if neither moved the deadline. Affects 0.1.10 to 0.1.13. (AB-107)
- autobahn-client: `notices` could report a job as `overdue` when the
  machine was suspended for over a minute during the 60 s between SIGTERM
  and SIGKILL, or for over a minute starting in the last second before the
  worker's deadline or before its `result_grace_seconds` stop. The supervisor
  now moves `deadline_ms` later by the time suspended during that wait too,
  and writes `deadline_ms` before it sends SIGTERM. Affects 0.1.10 to 0.1.13.
  (AB-107, AB-143)
- autobahn-client: a checkpoint or a job's finish committed and pushed while a
  range cherry-pick or revert still had picks to run, as happens when a
  conflict was resolved with `git commit` instead of `--continue` (which
  removes CHERRY_PICK_HEAD or REVERT_HEAD but leaves the sequencer
  directory). Both now refuse.
  Affects 0.1.0 to 0.1.13. (AB-142)
- autobahn-client: a release kept in `release.pending.json` was sent only
  when a client started. If no client started before the job's lease
  expired, the task went back to `ready` (or `review` or `blocked`, the
  state it was dispatched from) instead of `review`, with the handoff
  written. A running client now checks for kept releases every 60 s and
  sends them, retrying each for 10 s per pass. Affects 0.1.9 to 0.1.13.
  (AB-100)
- autobahn-client: a kept release whose earlier try was applied but got no
  response was renamed `release.rejected.json` with "released nothing: the
  lease check failed", and its attempt was uploaded as `failed`. It is now
  reported as already released, the job's `released` is set, and the attempt
  gets the handoff id the release recorded. Affects 0.1.9 to 0.1.13.
  (AB-100)
- autobahn-client: an attempt whose release ran out of budget (kept in
  `release.pending.json`) was uploaded as `failed` with no `handoff_id`, even
  after the next client start made the release. When that start makes the
  release and the attempt is still pending, the attempt now gets the outcome
  `succeeded` with no error if the release was the job's only failure, and
  the recorded handoff's id if the handoff is one the worker wrote. A client
  start whose kept release gets no response leaves such an attempt for a
  later start instead of uploading it unchanged. Affects 0.1.9 to 0.1.13.
  Library callers: `supervisor::PendingRelease` gains `workers_handoff` and
  `worker_succeeded`. (AB-97)
- autobahn-client: a `dispatch` started just as an earlier job on the same task
  ended could be refused with "already has a dispatch in progress on this
  machine". The common case was a dispatch retried after an interrupted one
  (its client exited before the supervisor started), as the new client's
  recovery of the interrupted dispatch finished: 0.1.12 and 0.1.13 promise that
  retry makes one job. A recovery or supervisor writes `done` before it exits
  and closes the task lock, so a dispatch that starts just after a job ends
  could find the task lock held with no unfinished job. When the
  task lock is held and no unfinished job is on the task, `dispatch` now
  retries the lock for up to 5 s before refusing. A held lock with an
  unfinished job is still refused at once. A dispatch that meets another
  dispatch of the same task before that one has written its job now waits
  up to 5 s instead of being refused at once. (AB-132)
- autobahn-client: a checkpoint or a job's finish failed with "a rebase is in
  progress; finish or abort it before checkpointing" after a rebase whose last
  pick stopped on a conflict had been resolved and continued to the end; git
  2.54 leaves `REBASE_HEAD` behind in that case, and a headless worker's
  commits were then not pushed. A rebase is now detected by its `rebase-merge`
  or `rebase-apply` directory. A checkpoint during a `git am` that has not
  finished is now refused, with "a git am is in progress". Affects 0.1.0 to
  0.1.13. (AB-141)
- autobahn-client: jobs dispatched concurrently from one repository no longer
  warn "Shared repository state changed while the worker ran: config: changed"
  because of each other's job-branch upstreams, as they could in 0.1.13 and
  earlier. The "Branch upstreams set during the job" and "Job-branch
  upstreams removed during the job" lines for those branches remain. A job's
  snapshot could see another job's new branch before that job wrote its
  record, or see the record still present after that job's cleanup had
  removed the branch and its upstream. The supervisor now writes the record
  before it creates the branch, and a removal counts as another job's cleanup
  once the upstream and the branch are gone. An upstream set on a branch that
  existed before the job with no record still warns. (AB-92)
- autobahn-client: a job supervisor logged `writing state.json` once a second
  while the write kept failing (a full disk, permissions); it now logs the
  first failure, a failure with different text, and one line when writes
  succeed again. `notices --help` lists every end state and notice it
  reports. (AB-139)
- autobahn-client: a client start could leave a kept release or a pending
  attempt for the next start when the job's supervisor lock was held for a
  moment by a child process the client had just forked (a supervisor launch
  by `dispatch`, for example). The child holds a copy of the lock until it
  starts its program. The resumes at client start now try a held lock again
  for up to 1 s before leaving the job. Affects 0.1.8 to 0.1.13. (AB-96)

## 0.1.13 - 2026-12-05

### Upgrading from 0.1.12

- Every change in this release is in autobahn-client. autobahn-server has no
  code change and no migration, so installing the 0.1.13 server package is
  optional.
- The client changes take effect only after the client is reinstalled on each
  machine that runs it: from a v0.1.13 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. A supervisor started by
  the 0.1.12 binary keeps running 0.1.12's code until its job ends. On macOS,
  a worker start or a recovery it launches after the reinstall runs the 0.1.13
  binary.
- `notices` matches the dispatcher by socket only for jobs dispatched by a
  0.1.13 client, which records `dispatcher.socket`. A job dispatched by 0.1.12
  is matched by session id only. (AB-136)
- The autobahn-skills plugin is unchanged at 0.4.5.

### Changed

- autobahn-client: `notices` tells the dispatching session first. A session
  whose id equals the job's `dispatcher.session`, or whose Claude Code process
  has the job's recorded `dispatcher.socket`, hears of the job as soon as the
  notice exists. Other sessions in the same profile hear of it only 30 minutes
  after the notice first existed, and only if the dispatching session has not
  taken it. Before, every session in the profile was told at once, so leads
  sharing a `CLAUDE_CONFIG_DIR` heard of each other's failed jobs. A record with
  no `dispatcher.session` is still told to every session in the profile, and
  `--any-profile` and `--all` are unchanged. Library callers: `DispatcherId`
  gains `socket`; `notices::Notice` gains `dispatcher_session`,
  `dispatcher_socket` and `since_ms`; `notices` gains `take_as`, `Caller` and
  `FALLBACK_DELAY`. `take` keeps its signature and applies the dispatcher-first
  filter. (AB-136)
- autobahn-client: `job_status`'s output schema no longer lists a top-level
  `warnings`, which was never present in its output. Per-job `warnings` are
  unchanged. Library callers: `mcp::Items` loses `warnings`. (#61)

### Fixed

- autobahn-client: a worker that replaced `.git/info/attributes` or
  `.git/info/exclude` with a FIFO left its job in `finishing`: in 0.1.12 until
  the 4 h after-worker limit ended it, in 0.1.11 and earlier with no limit.
  Before any git command in `finishing`, the supervisor now checks both files.
  If one is a FIFO, or a character or block device (or a symlink to one; devices
  are treated like a FIFO as a precaution), the job ends `failed` within seconds
  with an error naming the file, no git command runs, and the worktree is kept.
  The file in the repository is not touched. A symlink to a regular file is
  still read and compared. A directory, or a file that cannot be read (mode
  000), is reported as a warning and not compared; it does not fail the job. A
  socket cannot be opened, so it is reported as unreadable. Library callers:
  `gc::clean_scratch` takes a fifth argument, `use_git`. (AB-131, AB-134)
- autobahn-client: the same check now runs before git on the stop path
  (SIGTERM to a supervisor), in recovery and in the hourly gc sweep. With a
  FIFO at `info/attributes` or `info/exclude`, a stopped job no longer waits
  out several 300 s git timeouts (its error says no git command was run), and
  the sweep keeps the worktree, runs no git in it and no longer holds the
  job's lock for the timeouts. The sweep and recovery read the worktree's
  `.git` and `commondir` files without blocking on a FIFO planted there, and
  follow a `.git` that is a symlink to a directory, including to the
  worktree's own gitdir. (AB-134)
- autobahn-client: a job failed with "remote origin is gone or its URL changed
  during the job; not pushing" when the remote's URL changed to another
  spelling of the same repository (for example `https://github.com/x/y` to
  `git@github.com:x/y`) between spawn and finish, and its commits stayed in
  the worktree. The check now compares normalized URLs, so the job pushes. The
  push and the handoff's `code.repo` use the current URL. A remote that points
  at a different repository still refuses the push. Present in 0.1.12 and
  earlier. (AB-137)

### Added

- autobahn-client: a job stopped by SIGTERM or SIGINT now records who sent it.
  The job's error reads `stopped by SIGTERM from pid 123 (uid 501: /path/to/cmd)
  in phase running`, and `state.json` has `stopped_by_sender` with `pid`, `uid`
  and the sender's executable path (at most 256 bytes) when the sender was still
  running at the lookup. Only the path is recorded, never the arguments. A
  `kill` from a process that has already exited records pid and uid without a
  path, and the path can belong to another process if the sender's pid was
  reused first. The sender of SIGHUP, or of a signal sent by the kernel or the
  terminal (pid 0), is not named. Library callers: `State` gains
  `stopped_by_sender`. (AB-135)

## 0.1.12 - 2026-12-04

### Upgrading from 0.1.11

- Take a backup before installing: the snippet under "Upgrading from 0.1.7"
  (in 0.1.8 below) works unchanged with `autobahn-0.1.7.db` replaced by
  `autobahn-0.1.11.db` throughout.
- Installing the package restarts autobahn-server, and that start applies
  migration 0011: a new `workstreams` table, a nullable `workstream_id`
  column on `tasks`, a `task_labels` table, and two triggers on `tasks`.
  Any `autobahn-admin` command run with the new binary applies it too. It
  changes no existing rows; every existing task has no workstream and no
  labels. (AB-119)
- After the migration, every 0.1.11 subcommand, `serve` included, exits 1
  against that database with `migration 11 was previously applied but is
  missing in the resolved migrations`. To roll back, run the rollback
  snippet under "Upgrading from 0.1.7" (in 0.1.8 below) as root with
  `autobahn-0.1.7.db` replaced by `autobahn-0.1.11.db` and
  `autobahn-server=0.1.7-1` by `autobahn-server=0.1.11-1`. It restores the
  backup with `install -o autobahn -g autobahn -m 0640`, so the service user
  can open it; a plain `cp` from root leaves a root-owned 0600 file the
  service cannot read. Writes made after the backup are lost.
- The client changes below take effect only after the client is reinstalled
  on each machine that runs it: from a v0.1.12 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. A supervisor
  started by the 0.1.11 binary keeps running 0.1.11's code, so the 4 h
  after-worker limit (AB-126) applies only to jobs dispatched after the
  reinstall.
- The autobahn-skills plugin is 0.4.5. It adds the `lead-suspend` and
  `lead-resume` skills and changes the `autobahn` and `delegate` skills
  (see Added and Changed). Update it in each Claude Code profile
  (`claude plugin update autobahn-skills@autobahn`, with the `autobahn`
  marketplace pointing at a v0.1.12 checkout) and start a new session. For
  Codex, link the two new skill directories with the `ln` lines in
  docs/agents.md; edits to the existing skills reach Codex through the
  existing links. For pi, bring the checkout the package was installed from
  to v0.1.12. Update the plugin after reinstalling the client: the
  `autobahn` skill's retry after a failed `checkpoint` relies on the 0.1.12
  client, and with a 0.1.11 client it records a second handoff.

### Added

- Workstreams: the goal a set of tasks in one project serves, with a slug,
  name, one-paragraph goal, optional done condition and a state of
  `active`, `paused` or `done`. New MCP tools `create_workstream`,
  `update_workstream` and `list_workstreams` (with open and done task
  counts), and `GET /api/projects/{key}/workstreams`. A task has at most
  one workstream, set with `workstream` on `create_task` and `update_task`
  (empty string clears it); a workstream from another project is refused.
  (AB-119)
- Labels: zero or more short strings per task saying what kind of change it
  is (`bug`, `perf`, `docs`), set with `labels` on `create_task` and
  `update_task`. Labels are trimmed and lower-cased; each is 1-32
  characters of `a-z`, `0-9`, `-`, `_` or `.`, and a task has at most 10.
  `labels` on `update_task` replaces the task's labels; an empty list
  removes them. (AB-119)
- `search_tasks` and `GET /api/tasks` filter by `workstream` (empty string
  for tasks with none) and `label`. Every returned task carries
  `workstream` and `labels`. (AB-119)
- Workstream and label changes are recorded in the task history
  (`task_updated` with `workstream` and `labels` as `{from, to}`) and the
  project activity; `workstream_created` and `workstream_updated` are new
  event kinds, included in `catch_up`. (AB-119)
- `project_brief` and `GET /api/projects/{key}` add `by_workstream` and
  `paused_workstreams`, which group the refs of the open tasks:
  active workstreams by name, then done ones that still have open tasks,
  then tasks with no workstream last; paused workstreams are listed
  separately. `open_tasks` is unchanged. (AB-119)
- autobahn-skills: two skills for handing a lead session (the agent that
  dispatches, reviews and merges a project's tasks) to the next one.
  `lead-suspend` stops new work and writes the project doc
  `handoffs/lead-<YYYY-MM-DD>` ("Lead handoff <date>") with the jobs still
  running or unreviewed, reviews in progress, decisions not yet filed and
  the next dispatches. `lead-resume` reads the newest such doc, reviews the
  finished jobs per the `delegate` skill, and continues the dispatches. In
  Claude Code they are `au:lead-suspend` and `au:lead-resume`. They reach
  Claude Code, Codex and pi after the plugin update under Upgrading.
  (AB-127)
- `autobahn-server attempt-set-model <attempt-id> <model> --reason <text>`
  (run as `sudo autobahn-admin attempt-set-model ...`) corrects the model
  recorded on an attempt. It updates `attempts.model` and records a
  `model_changed` event with the attempt, old model, new model, reason and the
  user who ran it, in one transaction. An empty or untrimmed model, an empty
  reason and an unknown attempt id are errors and change nothing.
  `list_attempts`, the training export and the metrics `model` label then
  return the new model; the attempt's counts move from the old label to the
  new one, which Prometheus reads as a counter reset on the old label. Models
  on trajectory turns and the handoff keep their stored values. The event is
  not returned by `catch_up` or any tool; read it with SQL on `events`.
  (AB-114)

### Changed

- autobahn-skills plugin 0.4.5: the `autobahn` skill says to call
  `checkpoint` again with the same body when it fails after the push,
  instead of checking `list_handoffs` first (AB-121). The `delegate` skill
  says to follow `dispatch_policy` from `list_workers` when choosing a
  worker (AB-122). The plugin's description, its marketplace entry and the
  `autobahn` skill's description name the lead skills (AB-127).

### Fixed

- autobahn-client: editing client.toml no longer needs `/mcp reconnect
  autobahn-client`, except for values read from the client's environment, which
  is fixed at start: a `token_env` variable's value and the variables a worker's
  `env` names. `server` is re-read on each call: `dispatch`, `pickup` and
  `checkpoint` use the new URL at the next call (a running job keeps the URL it
  started with; removing the key returns to the URL the client started with;
  `--server` and `AUTOBAHN_URL` still win over the file). `pickup` and
  `checkpoint` send the token the client started with (`AUTOBAHN_TOKEN`) to the
  new URL, so a `server` edit takes effect without a restart only when that
  token is valid there, for example the same server at a new address. The MCP
  instructions no longer list the workers or the `dispatch_policy`, which went
  stale after an edit and which no server notification can make a client read
  again; they tell the session to call `list_workers`, which now returns
  `dispatch_policy` next to the workers. The "client.toml changed since this
  session connected" warning is gone, since nothing is stale. `docs/design.md`,
  "Config reload", lists every key and when it takes effect. (AB-122)
  - Library callers: `Dispatcher::current_workers` returns a `WorkerList`
    (`items`, `dispatch_policy`, `warnings`) instead of a tuple, and
    `Dispatcher::workers` and `Dispatcher::dispatch_policy` are removed;
    use `current_workers`. `dispatch::Options` gains `server_pinned`;
    `Dispatcher` gains `server`, `Client` gains `for_server`, and `Tracker`
    gains `for_server` and `base`.
- autobahn-client: an MCP tool call interrupted by a `/mcp reconnect`, or by the
  client being killed or exiting mid-call, could leave work that needed a manual
  fix; every call can now be interrupted and called again (docs/design.md,
  "Interrupted tool calls"). A `checkpoint` stopped between its push and the
  server call left the pushed commit with no handoff and the lease held; the
  next client start now records the handoff (or the release) from
  `<state_dir>/checkpoints/`. If the lease expired before then and the task has
  not been claimed since, the handoff is still recorded, without the release,
  since the task is already free. If the task has been claimed since, has been
  closed, or the server refuses the handoff, it is not recorded; the record is
  kept as `<state_dir>/checkpoints/<name>.rejected.json` and removed by the
  first client start after it is 30 days old. A retried `checkpoint` with the
  same body no longer records a second handoff, and a retried
  `checkpoint(release=true)` whose release went through returns it instead of
  refusing with "has no lease to release". A retried `dispatch` after one
  interrupted before its worker started waits for that one's recovery and starts
  one job, where it refused with "is being recovered" or "already has a job".
  Git commands the MCP server runs (pickup's checkout, checkpoint's commit and
  push) now run in their own process group and finish if the client exits,
  instead of being killed part-way, which could leave `.git/index.lock` behind.
  (AB-121)
  - Library callers: `Client` gains `state_dir` (`None` keeps no checkpoint
    record); new modules `checkpoints` and `faults` and function
    `git::outlive_caller`.
- autobahn-client: a supervisor that stopped making progress after its
  worker ended stayed in `finishing` indefinitely, holding the job's locks,
  and nothing reported it. A supervisor that has not ended its job 4 h after
  the worker ended now kills itself, and recovery finishes the job. The
  job's error says "killed by its after-worker limit (4 h)", or its
  warnings do when the result was already recorded, as does any handoff
  recovery writes. (AB-126)
  - Library callers: `supervisor::Hooks` gains `after_worker_limit_ms` and
    `owner_pid`, which only debug builds read; new constants
    `supervisor::AFTER_WORKER_LIMIT` and
    `supervisor::AFTER_WORKER_LIMIT_FILE`.

## 0.1.11 - 2026-12-03

### Upgrading from 0.1.10

- autobahn-server has no code changes and no migrations; only its version
  number changes.
- The client changes below take effect only after the client is reinstalled
  on each machine that dispatches workers: from a v0.1.11 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session. After this upgrade,
  edits to client.toml's workers reach `dispatch` and `list_workers`
  without a reconnect; the server URL still needs one.
- The autobahn-skills plugin is 0.4.4. Update it in each Claude Code profile
  (`claude plugin update autobahn-skills@autobahn`, with the `autobahn`
  marketplace pointing at a v0.1.11 checkout) and start a new session. For
  pi, bring the checkout the package was installed from to v0.1.11.
- `autobahn-client notices` without `--any-profile` reports a job only to
  sessions of the Claude Code profile that dispatched it. The shell and the
  pi extension count as the profile in their `CLAUDE_CONFIG_DIR`, else
  `~/.claude`. A job dispatched by an older client has no recorded profile
  and is not reported without `--any-profile`; run
  `autobahn-client notices --all --any-profile` to read those. A profile
  whose client uses a non-default state directory must set
  `AUTOBAHN_STATE_DIR` in its settings `env` for the hook to read it.
  Restart running Claude Code sessions, or reconnect their MCP client, after
  upgrading: an old MCP client writes no dispatcher, so the new hook never
  reports the jobs it dispatches. A 0.1.10 client that rewrites a record
  also drops `dispatcher`, which hides that job from every profile.
  (AB-123)
- Workers with no `attribution` key now sign commits
  `Co-Authored-By: <model_name, else model, else agent> <noreply@localhost>`
  instead of `Autobahn-Worker: <model> (<agent>)` (or
  `Autobahn-Worker: <agent>` with no `model`). To keep the old line on a
  worker with `model`, set `attribution = "Autobahn-Worker: {model} (<agent>)"`;
  a 0.1.10 client reading the same file writes `{model}` literally, so write
  the model id out while any 0.1.10 client shares the file. (AB-117)
- A Claude Code worker adds its own `Co-Authored-By`; set `attribution = ""`
  on it to avoid a second one. (AB-117)
- A 0.1.10 client refuses a client.toml that uses `model_name`. A `spec.json`
  has no `model_name` key unless the worker sets it. (AB-117)
- A worker is refused when its trailer would be built from an empty value, a
  value with a leading space, or one containing a newline: `model_name`, else
  `model`, used by the default trailer or by `{model}`. Before, such a worker
  dispatched. An empty or whitespace-only `model_name` is read as unset.
  (AB-117)
- A Claude Code worker (`trajectory_format = "claude-stream-json"`) that
  prints its final result and does not exit is stopped about a minute later
  (`result_grace_seconds`, default 60), and its job ends by the result
  event. A result printed while Claude Code lists a running background
  task (a background shell command or agent) does not count. A worker that
  ended its turn while a `ScheduleWakeup` was pending, with no background
  task running, was kept alive until the wakeup fired and is now stopped;
  set `result_grace_seconds = 0` to keep the old behaviour. A 0.1.10 client
  refuses a client.toml with `result_grace_seconds`. (AB-110)
- The first client start after upgrading, and each hour after, sweeps the
  `jobs/` directory of the client's state directory (`--state-dir` or
  `AUTOBAHN_STATE_DIR`, default `~/.local/state/autobahn`; docs/design.md,
  "Job directories"). From every finished job it removes worker scratch
  (anything in the job directory but the worktree, `trajectory/`,
  `worker.log`, `prompt.txt`, the hook files and attempt files), ignored
  `target/`, `node_modules/` and `.venv/` in kept worktrees, and untracked
  directories holding cargo's `CACHEDIR.TAG`; worktrees of jobs that ended
  over 3 days ago with no uncommitted change and no commit missing from the
  remote; and job directories that ended over 14 days ago, once their
  worktree is gone or clean and no `attempt.pending.json` or
  `release.pending.json` is left. Directories from clients without
  supervisor state are included once their files are an hour old. Run
  `autobahn-client gc --dry-run` first to see what it will remove.
- When a job ends, its worker scratch and build output are deleted at once,
  with no retention. Untracked cargo target directories are no longer
  committed or pushed by the job's finish commit; the job gets one warning
  listing them with their sizes, and the worker prompt says they are not
  committed (`prompt_template_version` changes). (AB-120)
- Workers now get `CARGO_TARGET_DIR` set to the job directory's `target/`;
  it overrides `build.target-dir` in a project's `.cargo/config.toml`. A
  script that looks for `./target/` in the worktree has to read
  `CARGO_TARGET_DIR` (or `cargo metadata`); list `CARGO_TARGET_DIR` in the
  worker's `env` to pass the client's own value through instead. A 0.1.10
  client refuses a client.toml with a `[gc]` table. (AB-120)

### Added

- autobahn-client: `autobahn-client gc [--dry-run] [--state-dir] [--config]`
  removes build output, worker scratch, kept worktrees and old job
  directories, and prints each path removed or kept with its size and the
  bytes freed. client.toml `[gc]` keys `worktree_retention_days` (default
  3), `job_dir_retention_days` (default 14) and `build_dirs` (default
  `["target", "node_modules", ".venv"]`). Kept worktrees with unpushed work
  get a `gc: worktree` warning in `job_status`. `gc` refuses to run inside a
  dispatched worker unless `--dry-run`. (AB-120)
  - Library callers: `Config` gains `gc`, `State` gains `ended_at_ms`,
    `Spec` gains `build_dirs`, `Dispatcher` gains `sweep_job_dirs`; new
    module `gc` and function `dispatch::in_worker`.

- `autobahn-client` worker config: `model_name` sets the display name used in
  the commit trailer (for example `Inkling 2 Mini` when `model` is
  `local-mac/inkling-2-mini`). Every `{model}` in `attribution` is replaced
  with `model_name`, else `model`; a worker that uses `{model}` with neither
  set is refused. An empty or whitespace-only `model_name` counts as unset.
  (AB-117)
  - Library callers: `WorkerConfig` gains `model_name`.
- autobahn-client: worker key `result_grace_seconds` (default 60; 0 turns
  the rule off; values above 3600 are clamped to 3600). A
  `claude-stream-json` worker whose process is still alive that long after
  its final `result` event is stopped with SIGTERM, then SIGKILL. 0.1.10 and
  earlier waited for the process to exit, which a pending `ScheduleWakeup`
  delayed until the wakeup fired. A result written while the last
  `background_tasks_changed` line in the stream lists a task is not final.
  The job ends `failed` if the event has `is_error: true` or a `subtype`
  other than `success`, else `succeeded`, and is not `timed_out`;
  `job_status` shows `stopped_after_result` and a warning, and the handoff
  recorded on the server starts with a note that the worker was stopped
  after its final result. (AB-110)
  - Library callers: `WorkerConfig` gains `result_grace_seconds`, `Spec`
    gains `result_grace_ms`, `Job` gains `stopped_after_result` and
    `supervisor::Hooks` gains `result_grace_ms`.

### Changed

- autobahn-skills plugin 0.4.4: the delegate skill tells the reviewer to
  check a worker's handoff for work it meant to resume when `job_status`
  shows `stopped_after_result: true` (AB-110). The notices hook's
  description says it reports only jobs dispatched from the session's
  profile (AB-123).
- autobahn-client: the worker prompt says that a worker that ends its turn
  with no tool call or background task running is treated as finished, even
  with a wakeup scheduled, and that it should wait for something in a tool
  call or a background task. `prompt_template_version` changes. (AB-110)

### Fixed

- `autobahn-client notices` told every session that shared a state directory
  about every job in it, so a session in one Claude Code profile saw the task
  refs and errors of jobs dispatched from another. `dispatch` now records the
  dispatching profile (`CLAUDE_CONFIG_DIR`, else `~/.claude`), the client config
  path and the Claude session id in the job's `state.json`; `notices` reports a
  job only when the profile matches `--profile` or its own `CLAUDE_CONFIG_DIR`,
  else `~/.claude`.
  `--any-profile` restores the old behaviour. Recovery keeps the recorded
  profile. (AB-123)
  - Library callers: `State` gains `dispatcher` (new type `DispatcherId`);
    `notices::collect` and `notices::take` take a `&Scope`.
- `autobahn-client` `dispatch` and `list_workers` now use the current
  client.toml, not the one read when the client started. Before, a client
  started before a worker's `model` changed kept dispatching with the old model
  id and recorded its attempts with it, until its session reconnected. If the
  file does not parse or cannot be read, is deleted after the client started
  with it, or is emptied after it started with it non-empty, the last good
  config stays in use and the call returns a warning. Otherwise a deleted or
  emptied file gives an empty config and no load warning. When the file
  differs from what the session's instructions were built from, both calls
  warn that the worker list and the dispatch policy in the instructions may
  be stale; a failed `dispatch` carries the warnings in its
  error message, after the cause. Recovery and pending-upload resumption also
  re-read client.toml and take a worker's token from it, falling back to the
  one read at start. A `token_env` value is read from the client's environment
  at start. Removing a worker from client.toml does not stop them using its
  start-up token; revoke the token on the server.
  The server URL still needs a restart to change. (AB-113, AB-116, AB-118)
  - Library callers: `dispatch::Options` gains `config_path`, `mcp::Items`
    gains `warnings`, and `Dispatcher` gains `refresh` and
    `current_workers`.

## 0.1.10 - 2026-12-03

### Upgrading from 0.1.9

- No server migrations. Rolling autobahn-server back to 0.1.9 is a plain
  package downgrade, with no backup or restore:
  `apt install --allow-downgrades autobahn-server=0.1.9-1`.
- The client changes below take effect only after the client is reinstalled
  on each machine that dispatches workers: from a v0.1.10 checkout,
  `cargo install --path crates/autobahn-client --locked`, then reconnect the
  `autobahn-client` MCP server or start a new session.
- The autobahn-skills plugin is 0.4.2. Update it in each Claude Code profile
  (`claude plugin update autobahn-skills@autobahn`, with the `autobahn`
  marketplace pointing at a v0.1.10 checkout) and start a new session; Claude
  Code installs an update only when the plugin version rises. For pi, bring
  the checkout the package was installed from to v0.1.10.
- Existing worker configs change behaviour. A worker is now stopped after 20
  minutes with no progress (`idle_timeout_minutes`), and a worker with no
  `timeout_minutes` runs for up to 240 minutes in place of 60; with
  `timeout_minutes` set, that value is still the most it runs. For a
  `billing = "api"` worker the longer default raises the most one job can
  cost; set `timeout_minutes = 60` to keep the old limit. Set
  `idle_timeout_minutes = 0` to turn the idle stop off.
- A 0.1.9 client refuses a client.toml that uses `max_minutes` or
  `idle_timeout_minutes`, as unknown keys. While any 0.1.9 client reads the
  same file, keep `timeout_minutes` and leave `idle_timeout_minutes` unset.
- Jobs whose supervisor a 0.1.9 client started keep the fixed timeout and
  ignore `extend_job`, which returns a warning after 5 s for them. A 0.1.9
  client can read the `spec.json` of a job this version starts.
- A worker waiting on a long tool call without writing output is stopped at
  the idle timeout unless the tool call is a shell command in its own process
  group or the agent writes output while it waits. Claude Code run with
  `--output-format stream-json` writes a heartbeat line every 30 s while a
  tool call runs; this was seen for shell and MCP tool calls. Another agent
  can call `extend_job` before a long silent step. (AB-65)
- A 0.1.9 client talking to the new server reads the not-applied tool error
  as a refusal, as it read the old database error. It reads a 503 as "may
  have been applied". It repeats `POST /api/attempts` and other calls that
  are safe to repeat, and fails other calls with `not sent again`. The new
  client talking to a 0.1.9 server behaves as 0.1.9. A proxy in front of the
  server that adds `Retry-After` to a 503 for a request it forwarded would
  make the new client repeat a call that was applied. (AB-98)

### Added

- autobahn-client: worker keys `idle_timeout_minutes` (default 20, 1-1440, 0
  for none) and `max_minutes` (default 240, 1-1440), and an `extend_job` MCP
  tool. `max_minutes` is the hard cap; its old name `timeout_minutes` is still
  read. A worker is stopped when it shows no progress for
  `idle_timeout_minutes`: progress is new output in the job's log or
  trajectory, a new commit, a change to `.autobahn-handoff.md`, or a child of
  a process in the worker's process group running in a process group of its
  own (how Claude Code and pi run shell commands), checked every 10 s.
  `extend_job` (a job id and minutes) keeps a running worker for at least that
  many more minutes, up to the cap; a dispatched worker may call it for its
  own job. The autobahn-skills plugin (0.4.2) lists `extend_job` in its
  `autobahn` and `delegate` skills. (AB-65)
  - Library callers: `WorkerConfig::timeout_minutes` is renamed
    `max_minutes`, and `WorkerConfig` gains `idle_timeout_minutes`; `Job`
    gains `deadline_ms`, `max_deadline_ms`, `last_progress_ms` and
    `last_progress`; `State` gains `max_deadline_ms`, `last_progress_ms` and
    `last_progress`; `Spec` gains `idle_timeout_ms`; `supervisor::Hooks`
    gains `idle_timeout_ms`, `progress_every_ms` and `term_grace_ms`. Struct
    literals of these types stop compiling.

### Changed

- autobahn-client: a dispatched job whose worker failed, timed out or was
  canceled releases its task into the state it was dispatched from: `review`
  or `blocked` if it was dispatched from that state, else `ready`. 0.1.9
  released it to `ready`, so a fix-up job dispatched from `review` took the
  task out of the review queue when it failed. A job whose worker never
  started still restores the task's prior state, `backlog` included. The
  fallback release after a failed push or a refused release follows the same
  rule, including for a worker that succeeded. The `delegate` skill in
  autobahn-skills 0.4.2 states the rule. (AB-85)
- autobahn-client: the worker prompt says that after the worker exits, the
  process that started it commits anything left and tries to push its branch,
  and that the recorded handoff says what was pushed. It asks the worker to
  name commits by sha without saying whether they are pushed, and not to open
  a pull request. `prompt_template_version` changes. (AB-105)
- autobahn-client: at a deadline the supervisor sends the worker's process
  group SIGTERM, then SIGKILL up to 60 s later if the group still has a live
  member; 0.1.9 sent SIGKILL at once. A worker that writes its handoff file on
  SIGTERM has it recorded. The job's `error` says which deadline passed. The
  worker prompt asks workers to keep the handoff file current and to call
  `extend_job` before a long silent step. `job_status` and `wait_job` return
  `deadline_ms`, `max_deadline_ms`, `last_progress_ms` and `last_progress`.
  `deadline_ms` in `state.json`, which `notices` reads for `overdue`, is the
  effective deadline and moves with progress and `extend_job`. (AB-65)
- autobahn-client: a dispatched worker's environment includes
  `AUTOBAHN_STATE_DIR`, set to the dispatching client's state directory, so
  the worker's own `autobahn-client` finds its job for `extend_job` and
  `job_status` when the lead does not use the default directory. An
  `AUTOBAHN_STATE_DIR` named in the worker's `env` allowlist is replaced by
  this value. (AB-65)
- autobahn-server answers 503 with `Retry-After: 1` when a request's
  database statement fails with SQLITE_BUSY (`database is locked`, after the
  30 s busy timeout) or SQLITE_LOCKED. An MCP tool call gets a tool error
  starting `database busy, not applied, retry:`. 0.1.9 answered 500, or a
  tool error carrying the database message. Such a request was not applied.
  A BUSY on a read made after the request committed is answered as before:
  a 500, or a tool error without the marker. (AB-98)
- autobahn-client sends a call again when the server answers 503 with
  `Retry-After`, or with a tool error that starts `database busy, not
  applied, retry:`. This includes `claim_task` and `release_task`. The
  retries count against the same budget as the call's other retries. The
  server answers after at least its 30 s busy timeout. It takes at least
  60 s when the token's last use is due to be recorded (never recorded, or
  at least a minute old). A failed record leaves it due, so under a held
  lock this applies to every request from the token. Each try of a tool
  call is allowed at least 30 s, so a held lock can still fail an
  interactive call.
  A 503 without `Retry-After` is still treated as "may have been applied".
  (AB-98)

## 0.1.9 - 2026-12-03

### Upgrading from 0.1.8

- No server migrations. autobahn-server and autobahn-types have no changes
  since 0.1.8 other than the version, so the package upgrade only restarts
  the service. Rolling back to 0.1.8 is a plain package downgrade, with no
  backup or restore: `apt install --allow-downgrades autobahn-server=0.1.8-1`.
- The notices hooks do nothing until the `autobahn-client` they run is 0.1.9.
  0.1.8 has no `notices` subcommand: it exits 2 with `error: unexpected
  argument 'notices' found`, and the Claude Code hooks (autobahn-skills
  0.4.0) ignore that exit and exit 0 with nothing on stdout. The pi
  extension treats the nonzero exit as no notices. To get notices, on every
  machine that runs a lead: install the client from a v0.1.9 checkout
  (`cargo install --path crates/autobahn-client --locked`); update the
  Claude Code plugin to 0.4.0 with the `autobahn` marketplace pointing at a
  v0.1.9 checkout (`claude plugin update autobahn-skills@autobahn`, in each
  profile), or for pi bring the checkout the package was installed from to
  v0.1.9 (`pi install /path/to/autobahn` if pi does not have the package
  yet); then start a new session. The Claude Code hooks run
  `autobahn-client` from `PATH`; the pi extension runs `$AUTOBAHN_CLIENT` if
  set, else `autobahn-client` from `PATH`. Both read
  `~/.local/state/autobahn` unless `AUTOBAHN_STATE_DIR` is set where Claude
  Code or pi runs; a state directory set only in the `autobahn-client` MCP
  registration is not seen by the hooks. (#27)
- client.toml has no new keys, and a 0.1.8 client.toml means the same in
  0.1.9.
- A 0.1.9 client keeps a release that could not reach the server in a job's
  `release.pending.json` (see Changed). A 0.1.8 client does not read that
  file, so before downgrading a client, start the 0.1.9 client once to send
  any kept release.

### Changed

- autobahn-client: a server call that gets no response is retried with
  exponential backoff. 0.1.8 reconnected once and sent any tool call,
  `claim_task` included, a second time after a lost connection, and failed
  an MCP tool call at once when the connection was refused. A try that never
  left the machine (connection refused, connect timeout, DNS failure) is
  always retried. A try that may have reached the server (a lost
  connection, a timeout after connecting, a 502, 503 or 504) is retried only
  for reads, `log_progress`, `write_handoff` and attempt uploads; any other
  call, `claim_task` and `release_task` among them, fails with `got no
  response and is not sent again, because the server may have applied it`.
  A refusal (a tool error, a 4xx or a 500) is not retried, except that an
  attempt upload is sent up to three more times after a 401, 408, 429 or a
  5xx other than 502-504, as in 0.1.8. MCP tool calls such as `pickup`,
  `checkpoint` and `dispatch` retry for 60 s (a try still in progress at 60
  s can run up to 60 s longer, after any wait for another call's try on the
  same connection) and then fail with `autobahn at <url> unreachable for <n>
  s`. A dispatched job's supervisor retries its calls for 15 minutes, and
  retries a failed lease renewal until 2 minutes before the lease expires,
  keeping the worker running if it still fails. A job whose release could
  not reach the server for the whole 15 minutes keeps it in
  `release.pending.json`, and the next client start completes it. (#26)
- autobahn-client: `pickup` and `checkpoint` record the model that Codex sends
  in a tool call's `_meta["x-codex-turn-metadata"].model`, and it takes
  precedence over a `model` argument. An empty `model` argument is recorded as
  no model. 0.1.8 recorded the argument as given. Checked by a stdio test with
  metadata captured from codex-cli 0.173.0, not by a Codex run. An
  `autobahn-server training-export --exclude-model` glob that matches only
  the id a Codex model passed as `model` (such as `gpt-6`) does not match the
  id in the metadata (`gpt-6.1-sol` in the captured run); use a glob such as
  `gpt-*`. (#28)

### Added

- `autobahn-client notices` prints the jobs dispatched from this machine
  that ended other than succeeded in the last 24 hours (failed, timed out,
  canceled, failed to start, terminated, or supervisor lost), jobs still
  running two minutes past their deadline, jobs whose supervisor is gone
  without a final state, and jobs whose kept release a later client start
  could not send (the server refused it, the task was claimed, released,
  completed or moved since, or the file was unreadable). Each one is printed
  once per session (the hook's session id, else `--session` or
  `AUTOBAHN_SESSION`); `--all` prints them all. It needs no token or server,
  reads `~/.local/state/autobahn` unless `--state-dir` or
  `AUTOBAHN_STATE_DIR` is set, and always exits 0. `--hook claude` reads a
  Claude Code hook's input and prints the hook's reply. (#27)
- The autobahn-skills plugin (0.4.0) runs `notices` from Claude Code's
  `SessionStart`, `UserPromptSubmit` and `Stop` hooks. A `Stop` with a new
  notice is blocked once. The pi package adds an extension that runs it
  before each run, at the end of each run, and every 60 s while the session
  is idle. See docs/agents.md, "Notices of failed jobs". (#27)
- A job's `state.json` records `deadline_ms`, when the supervisor will kill
  the worker for running too long. Time the machine spends suspended moves
  it later, as it does the timeout. (#27)

## 0.1.8 - 2026-12-02

### Upgrading from 0.1.7

- Installing the package restarts autobahn-server, and that start applies
  migrations 0009 (a new `in_progress_from` column on `tasks`) and 0010 (a new
  `training` column on `projects`). Any `autobahn-admin` command run with the
  0.1.8 binary applies them too. They add columns and change no existing rows.
  (#13, #15)
- After those migrations, every 0.1.7 subcommand, `serve` included, exits 1
  against that database with `migration 9 was previously applied but is
  missing in the resolved migrations`. Rolling back needs a backup taken
  before the upgrade.
- From 0.1.26 on, use the backup, pruning and rollback snippets under
  "Upgrading from 0.1.25" (in the release after 0.1.25, above) in place of
  the two below. They keep the copies in `/srv/autobahn/backups/` in place
  of `/root` and check the free space first.
- To back up, install the `sqlite3` package (autobahn-server does not depend
  on it) and run the following as root before installing 0.1.8. It works with
  the service running or stopped. If a backup already exists, it prints a
  message and leaves the file alone; move an old backup aside first. The
  backup file has mode 0600. The snippet prints `backup verified` only if the
  copy passes `PRAGMA integrity_check` and has a `tasks` table; otherwise, or
  if the database is missing or sqlite3 fails, it prints an error and leaves
  no backup file. Every refusal or failure gives a non-zero exit status. Do
  not copy `autobahn.db` alone: the server does not checkpoint on stop, so
  recent writes stay in `autobahn.db-wal`, and a copy of `autobahn.db`
  without it can be missing them all.

  ```sh
  if [ -e /root/autobahn-0.1.7.db ]; then
    echo "/root/autobahn-0.1.7.db exists; not overwritten" >&2
    false
  elif [ ! -f /var/lib/autobahn/autobahn.db ]; then
    echo "no database at /var/lib/autobahn/autobahn.db" >&2
    false
  else
    if (umask 077; sqlite3 /var/lib/autobahn/autobahn.db \
        ".backup /root/autobahn-0.1.7.db"); then
      if [ "$(sqlite3 /root/autobahn-0.1.7.db \
          "PRAGMA integrity_check" 2>/dev/null)" = ok ] &&
         tasks="$(sqlite3 /root/autobahn-0.1.7.db \
             "SELECT count(*) FROM tasks" 2>/dev/null)" &&
         [ -n "$tasks" ]; then
        echo "backup verified at /root/autobahn-0.1.7.db ($tasks tasks)"
      else
        rm -f /root/autobahn-0.1.7.db
        echo "/root/autobahn-0.1.7.db failed verification; removed" >&2
        false
      fi
    else
      rm -f /root/autobahn-0.1.7.db
      echo "backup failed; removed /root/autobahn-0.1.7.db" >&2
      false
    fi
  fi
  ```

- To roll back, run the following as root. It needs the `sqlite3` package.
  Without sqlite3, without a backup, or with a backup that fails the same
  checks, it prints an error, changes nothing and gives a non-zero exit
  status. Otherwise it stops the service, deletes `autobahn.db-wal` and
  `autobahn.db-shm`, restores the backup, installs 0.1.7 and starts the
  service. Writes made after the backup are lost.

  ```sh
  if ! command -v sqlite3 >/dev/null; then
    echo "install the sqlite3 package first" >&2
    false
  elif [ ! -e /root/autobahn-0.1.7.db ]; then
    echo "no backup at /root/autobahn-0.1.7.db" >&2
    false
  elif [ "$(sqlite3 /root/autobahn-0.1.7.db \
      "PRAGMA integrity_check" 2>/dev/null)" != ok ]; then
    echo "backup at /root/autobahn-0.1.7.db fails the integrity check;" \
      "not restored" >&2
    false
  elif tasks="$(sqlite3 /root/autobahn-0.1.7.db \
      "SELECT count(*) FROM tasks" 2>/dev/null)" &&
      [ -n "$tasks" ]; then
    systemctl stop autobahn-server &&
      rm -f /var/lib/autobahn/autobahn.db-wal /var/lib/autobahn/autobahn.db-shm &&
      install -o autobahn -g autobahn -m 0640 /root/autobahn-0.1.7.db \
        /var/lib/autobahn/autobahn.db &&
      apt install --allow-downgrades autobahn-server=0.1.7-1 &&
      systemctl start autobahn-server
  else
    echo "backup at /root/autobahn-0.1.7.db has no tasks table;" \
      "not restored" >&2
    false
  fi
  ```

- client.toml gains `max_jobs` for a worker (see Added). A 0.1.7 client
  refuses a client.toml in which any worker sets it, and exits 1 with a TOML
  parse error naming the unknown field `max_jobs`. Upgrade every client that
  reads the file before adding the key. A client.toml without it means what it
  did in 0.1.7. (#7)
- A job dispatched by a 0.1.7 client runs inside that client's process, so
  restarting that client to upgrade it kills or orphans the job; let its jobs
  finish first. `job_status`, `wait_job` and `cancel_job` in a 0.1.8 client do
  not list or find a 0.1.7 client's jobs. When a 0.1.8 job gets the branch
  name `<task branch>-<job id>` (for example `task/web-1-<job id>`) because
  the plain name was taken, a 0.1.7 client whose own job is running at the
  time reports that branch's `remote`/`merge` config as a change to the shared
  repository state, in that job's warnings. (#7)
- A Codex profile connected by the 0.1.7 `scripts/connect-agent codex` lacks
  the keys described under Added, so the `codex exec` command in
  docs/agents.md has its MCP calls refused. Re-run the script, or pass the
  `-c` overrides docs/agents.md lists. (#16)

### Changed

- `claim_task`, and autobahn-client's `pickup`, move a task in `review` to
  `in_progress`. 0.1.7 took the lease and left the task in `review`, so
  `search_tasks`, `project_brief` and `attention` showed it as waiting for a
  reviewer. If the lease then expires, the task returns to `review` and stays
  assigned to the claimer; a task claimed from `backlog` or `ready` goes to
  `ready`, as before. The `lease_expired` event records `to`, the state after
  the sweep, and `attention` lists a task returned to `review` under `review`,
  not `lease_expired`. (#13)
- autobahn-client: each dispatched job runs in its own supervisor process,
  detached from the client that dispatched it, so it keeps running when that
  client exits or reconnects. 0.1.7 ran the job inside the client, so a `/mcp`
  reconnect, the end of the session or a client upgrade killed or orphaned it.
  A job's state is in `supervisors/<job id>/` under the state directory
  (`~/.local/state/autobahn` by default). If a supervisor dies while its
  worker runs, the next client to look at the job kills what is left of the
  worker. If the job still holds the task's lease, it releases the task with a
  handoff naming the job, the kept worktree and the machine, into `review` or
  `blocked` if it was dispatched from that state, else into `ready`. If the
  lease was already swept, which leaves the task in that same state, it writes
  the handoff only. If another actor has claimed the task since, or the server
  cannot be reached, it releases nothing. If the supervisor died before its
  worker started, the task returns to the state it was dispatched from, with a
  note and no handoff. If it died after its finish step failed, the task goes
  to `ready`. On macOS that recovery does not kill Apple platform binaries in
  the worker's process group (`/bin/sh`, `/usr/bin/git`); their pids are
  listed in the job's warnings. (#7)
- autobahn-client: `job_status` without `job` lists every job under the
  client's state directory that has not finished, plus jobs that finished in
  the last 24 hours. 0.1.7 listed the jobs of the calling session. `wait_job`
  and `cancel_job` work on a job dispatched by any client that uses the same
  state directory. `cancel_job` waits up to 60 s for the job to end, and a
  headless worker's own client refuses it. (#7)
- autobahn-client: on Linux a supervisor's process name is `autobahn-job`, so
  `pkill autobahn-client` leaves jobs running. On macOS, `pkill
  autobahn-client` stops every job. (#7)
- autobahn-client: `checkpoint` checks, before committing anything, that the
  caller holds the task by the server's rules, and refuses with `checkpoint
  refused, nothing committed: ...` otherwise. It also refuses when `get_task`
  or `whoami` fails, for example when the server is unreachable. 0.1.7
  committed and pushed first, then reported the server's refusal or the
  outage. (#21)
- autobahn-client: `pickup` of a task whose latest handoff has no commit puts
  the repository on `task/<ref in lowercase>`: the current branch if it is
  already that one, else the local branch, else the remote's branch, else a
  new branch at the remote default branch's fetched tip. A branch with no
  upstream gets the same-named branch on that remote as its upstream. If
  tracked files have uncommitted changes, a local branch's name differs from
  the task branch only in case, no remote matches the project's repository
  URL, or a git or server step fails (git refusing the switch, an unreachable
  remote; with no URL recorded, no usable remote), the repository is left
  where it was: the task is still claimed and `checkout_skipped` says why.
  0.1.7 left the repository on whatever branch it was on. (#21)
- autobahn-client: `pickup` and `checkpoint` record the session id that Codex
  sends in a tool call's `_meta["x-codex-turn-metadata"].session_id`, and it
  takes precedence over a `session_id` argument. 0.1.7 recorded only the
  argument. Checked with codex-cli 0.173.0. (#16)
- `attention` and `catch_up` use one heading rule for handoff bodies: up to
  three spaces of indent, one or more `#`, then a space, a tab or the end of
  the line, with closing `#`s stripped. A line of only `#`s is now a heading
  with no text, so it ends a "Left to do" or "Open questions" section of the
  same or a deeper level. A `#` line indented by a tab or four or more spaces
  is no longer a heading when picking `handoff.title`, so it can be the title
  (trimmed). A `#` preceded by whitespace other than a space or tab (U+00A0,
  form feed) is no longer a heading. (#19)
- `token-list`'s `last_used` column can be up to a minute behind: the server
  writes a token's `last_used_at` at most once a minute. (#20)

### Added

- autobahn-client: `max_jobs` for a worker in client.toml runs at most that
  many of that worker's jobs at once on the machine (per state directory);
  further dispatches are claimed and queued, and start in order as slots free
  up. Unset means unlimited, and 0 counts as 1. `dispatch` can return while
  such a job is queued, and a later failure to start it is reported by
  `wait_job` and `job_status`. (#7)
- autobahn-client: a job in `dispatch`, `job_status`, `wait_job` and
  `cancel_job` results has `phase` (`dispatching`, `queued`, `starting`,
  `running`, `finishing`, `stopping`, `uploading`, `recovering`, `done`),
  `end` once done (`succeeded`, `failed`, `timed_out`, `canceled`,
  `start_failed`, `terminated`, `supervisor_lost`), and `queue` for a queued
  job. (#7)
- autobahn-client: stopping a supervisor with SIGTERM, SIGINT or SIGHUP while
  its worker runs stops the worker, commits what it left to a side branch
  `<task branch>-<job id>`, pushes it, and releases the task with a handoff
  naming that branch. Nothing deletes side branches. (#7)
- autobahn-client: `pickup`'s result has `task_branch`, saying what it did to
  put the tree on the task branch. (#21)
- `autobahn-admin project-training PROJECT in|out|inherit` sets a project's
  training setting, which overrides its customer's `training-opt-in` in either
  direction; `inherit` follows the customer again. Attempt content is stored,
  and `training-export` includes attempts, only for projects whose effective
  setting is in. With no project setting, behaviour is as in 0.1.7. Opting out
  does not delete stored content. Project objects (`list_projects`,
  `project_brief`, `create_project`, `update_project`, `GET /api/projects`,
  `GET /api/projects/{key}`) gain `training` and `training_source` (`project`
  or `customer`). Each change records a `training_changed` event. (#15)
- `scripts/connect-agent codex` writes `default_tools_approval_mode =
  "approve"` for both MCP servers and `env_vars = ["AUTOBAHN_WORKER"]` for
  `autobahn-client`. The approval mode applies to every tool on both servers,
  in interactive Codex sessions too. (#16)

### Fixed

- Requests failed with `database is locked` while another connection held
  SQLite's write lock for more than 5 s, seen with several agents using the
  server. 0.1.7 and earlier had a 5 s busy timeout and wrote `last_used_at` on
  every authenticated request. The busy timeout is now 30 s, and a failed
  `last_used_at` write is logged and the request served. A statement waiting
  for the lock keeps its pool connection, so with 8 waiting, other requests,
  reads included, wait up to 30 s for a connection and then fail; a write that
  gets one can wait up to 30 s more for the lock. (#20)
- `catch_up` gave an empty `handoff.title` for a handoff body made only of
  headings whose first heading was empty (`# ` then `## Goal`); it now gives
  the first heading with text. 0.1.7 had this bug. (#19)
- Under Codex, a dispatched worker's `autobahn-client` did not get
  `AUTOBAHN_WORKER`, so its headless-worker refusals (`pickup`, `checkpoint`,
  `dispatch`, and in 0.1.8 `cancel_job`) never applied. Profiles connected by
  0.1.7's `scripts/connect-agent codex` have this; re-run it. (#16)

## 0.1.7 - 2026-12-02

### Upgrading from 0.1.6

- Installing the package restarts autobahn-server, and that start applies
  migrations 0005 (usage columns on `attempts`), 0006 (prompt template
  columns on `attempts` and `reviews`), 0007 (a new `catchup_marks` table)
  and 0008 (a new `project_key_aliases` table). Any `autobahn-admin` command
  run with the 0.1.7 binary applies them too. They add columns and tables
  and change no existing rows. (#33, #2, #10, #11)
- After those migrations, every 0.1.6 subcommand, `serve` included, exits 1
  against that database with `migration 5 was previously applied but is
  missing in the resolved migrations`. Rolling back needs a backup taken
  before the upgrade.
- To back up, install the `sqlite3` package (autobahn-server does not depend
  on it) and run the following as root before installing 0.1.7. It works with
  the service running or stopped. If a backup already exists, it prints a
  message and leaves the file alone; move an old backup aside first. The
  backup file has mode 0600. The snippet prints `backup verified` only if the
  copy passes `PRAGMA integrity_check` and has a `tasks` table; otherwise, or
  if the database is missing or sqlite3 fails, it prints an error and leaves
  no backup file. Every refusal or failure gives a non-zero exit status. Do
  not copy `autobahn.db` alone: the server does not checkpoint on stop, so
  recent writes stay in `autobahn.db-wal`, and a copy of `autobahn.db`
  without it can be missing them all.

  ```sh
  if [ -e /root/autobahn-0.1.6.db ]; then
    echo "/root/autobahn-0.1.6.db exists; not overwritten" >&2
    false
  elif [ ! -f /var/lib/autobahn/autobahn.db ]; then
    echo "no database at /var/lib/autobahn/autobahn.db" >&2
    false
  else
    if (umask 077; sqlite3 /var/lib/autobahn/autobahn.db \
        ".backup /root/autobahn-0.1.6.db"); then
      if [ "$(sqlite3 /root/autobahn-0.1.6.db \
          "PRAGMA integrity_check" 2>/dev/null)" = ok ] &&
         tasks="$(sqlite3 /root/autobahn-0.1.6.db \
             "SELECT count(*) FROM tasks" 2>/dev/null)" &&
         [ -n "$tasks" ]; then
        echo "backup verified at /root/autobahn-0.1.6.db ($tasks tasks)"
      else
        rm -f /root/autobahn-0.1.6.db
        echo "/root/autobahn-0.1.6.db failed verification; removed" >&2
        false
      fi
    else
      rm -f /root/autobahn-0.1.6.db
      echo "backup failed; removed /root/autobahn-0.1.6.db" >&2
      false
    fi
  fi
  ```

- To roll back, run the following as root. It needs the `sqlite3` package.
  Without sqlite3, without a backup, or with a backup that fails the same
  checks, it prints an error, changes nothing and gives a non-zero exit
  status. Otherwise it stops the service, deletes `autobahn.db-wal` and
  `autobahn.db-shm`, restores the backup, installs 0.1.6 and starts the
  service. Writes made after the backup are lost.

  ```sh
  if ! command -v sqlite3 >/dev/null; then
    echo "install the sqlite3 package first" >&2
    false
  elif [ ! -e /root/autobahn-0.1.6.db ]; then
    echo "no backup at /root/autobahn-0.1.6.db" >&2
    false
  elif [ "$(sqlite3 /root/autobahn-0.1.6.db \
      "PRAGMA integrity_check" 2>/dev/null)" != ok ]; then
    echo "backup at /root/autobahn-0.1.6.db fails the integrity check;" \
      "not restored" >&2
    false
  elif tasks="$(sqlite3 /root/autobahn-0.1.6.db \
      "SELECT count(*) FROM tasks" 2>/dev/null)" &&
      [ -n "$tasks" ]; then
    systemctl stop autobahn-server &&
      rm -f /var/lib/autobahn/autobahn.db-wal /var/lib/autobahn/autobahn.db-shm &&
      install -o autobahn -g autobahn -m 0640 /root/autobahn-0.1.6.db \
        /var/lib/autobahn/autobahn.db &&
      apt install --allow-downgrades autobahn-server=0.1.6-1 &&
      systemctl start autobahn-server
  else
    echo "backup at /root/autobahn-0.1.6.db has no tasks table;" \
      "not restored" >&2
    false
  fi
  ```

- 0.1.7 serves `GET /metrics` without a token on the existing listener (see
  Added). Its output includes the key of every project that has attempts,
  worker model and agent names, token counts and cost. Before upgrading a
  server reachable from other machines, directly or through a proxy, set
  `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` in `/etc/autobahn/server.env` for
  projects that must not appear. Entries are project keys (2-10 characters,
  A-Z then A-Z or 0-9, case-insensitive). An invalid entry makes the server
  exit at startup after it has applied the migrations, and the package
  install still succeeds. (#33)

### Removed

- The `recent_activity` MCP tool is removed, and calling it returns an
  error. `GET /api/activity?customer=&project=&limit=` returns the same events,
  newest first with progress notes, and `project_brief` includes a project's
  20 newest. `catch_up` covers a time window but leaves out progress notes
  and has no customer filter. (#10)

### Changed

- `write_handoff` refuses a task in state `done` or `canceled` with
  `conflict: <KEY-N> is <state>; a closed task takes no handoff. Reopen it
  with update_task`. 0.1.6 recorded it if the caller held the lease or was
  the task's last holder. (#4)
- `log_progress` from a holder whose lease has expired is refused with
  `conflict: your lease on <KEY-N> expired; claim_task again` until the
  lease sweeper clears the lease. The sweeper runs every 60 seconds. 0.1.6
  extended the expired lease. After the sweep, the call records the note and
  does not take the lease, as in 0.1.6. (#4)
- autobahn-client: dispatch refuses a branch name longer than 120 bytes.
  The branch can come from a handoff's `code.branch`. (#34)
- autobahn-client: a dispatched job's push remote and branch are fixed when
  the job starts, and finish refuses to push if that remote's URL has
  changed since. 0.1.6 chose the push target at finish. (#34)
- autobahn-client: when another client process's dispatch in the same
  repository sets or removes its job branch's upstream during a job, the
  job's warnings list it on a separate informational line instead of as
  `config: changed`. This needs both processes on 0.1.7, which records job
  branches in `.git/autobahn-job-branches/`. (#34)
- autobahn-client: dispatch names the job, the prompt and a new branch with
  the task's ref as the server returns it, so a task given by a former
  project key (see `project-rename`) runs under its current ref. 0.1.6 used
  the ref as typed. A task with a handoff branch continues on that branch,
  as in 0.1.6. (#11)

### Added

- `GET /metrics`: Prometheus text of attempt outcomes, reviews and usage,
  labelled by model, agent and project key. It needs no token. It answers a
  request whose `Host` is an IP address, a loopback name or a host listed in
  `--allowed-host` / `AUTOBAHN_ALLOWED_HOSTS`, and returns 403 otherwise.
  With an existing config no project is excluded.
  `AUTOBAHN_METRICS_EXCLUDE_PROJECTS` and `--metrics-exclude-project` (comma
  separated; the two lists are combined) leave projects out; an entry that is
  not a valid project key stops the server from starting. (#33)
- Usage: the server stores input, output and cache tokens, turns, API time
  and the agent's reported cost for each attempt, read from
  `claude-stream-json` and `pi-session-jsonl` trajectories when the attempt
  is recorded. Only `/metrics` serves them, as totals.
  `autobahn-admin training-backfill-usage` fills them for earlier attempts
  whose trajectory was stored (opted-in customers only). (#33)
- Attempts and reviews record `prompt_template` and `prompt_template_version`.
  `review_attempt` and the attempt upload accept both; 0.1.6 ignored them.
  The server refuses a version that is not 64 lowercase hex characters or is
  the sha256 of empty input, and refuses an empty or whitespace-padded name.
  autobahn-client 0.1.7's dispatch sends them for every attempt. Training
  exports include them. Rows recorded before the upgrade, or by a 0.1.6
  client, have neither. (#2)
- `attention` MCP tool and `GET /api/attention`: tasks waiting on a person
  (in review, a failed attempt not followed by a claim, open questions in the
  latest handoff, an expired lease, blocked), across every visible project or
  one. (#10)
- `catch_up` MCP tool and `GET /api/catchup`: events in a window for one,
  several or all visible projects, and who holds which task now. Without
  `since` or `after_event`, the window starts after the caller's mark: the
  last event id returned to that actor, shared by all its sessions. If there
  is no mark, the window is the last 24 hours. A call over all projects
  without `since` or `after_event` moves the mark, over MCP or HTTP alike.
  `after_event` continues a truncated result. (#10)
- `autobahn-admin project-rename OLD NEW [--force]` changes a project's key,
  and every task ref with it (`AB-12` becomes `AUTOBAHN-12`). The old key
  stays an alias: `OLD` and `OLD-N` keep resolving in every MCP tool and API
  route, and responses use `NEW`. `export` writes the project's docs under
  the new key, and `training-export` gives earlier attempts their new ref in
  the `task` field. Old refs in text (task and handoff bodies, docs, attempt
  prompts and trajectories, commit messages), git branches and external
  config are not rewritten. `/metrics` labels series with the
  current key, so a renamed project's series change label; an exclusion by
  a former key still applies. The rename is refused while a task in the
  project holds a live lease, unless `--force`. `create_project` and a
  rename refuse a key that is another project's former key. `catch_up`
  reports `project_renamed` events. (#11)
- Licensed under MIT OR Apache-2.0, stated in every crate's manifest and in
  `LICENSE-MIT` and `LICENSE-APACHE`. (#35)
