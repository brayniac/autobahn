// Generated from crates/autobahn-server/src/web/app.rs by ts-rs. Do not edit.
// Regenerate: UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib ts_bindings

export type InboxData = { 
/**
 * Open owner questions (ask_owner) of kind `decision`, newest first.
 */
questions: Array<InboxQuestion>, 
/**
 * Open owner questions of kind `action` (AB-3986), newest first: the
 * owner's own to-dos, answered (done / not doing this) through the
 * same path as a question.
 */
waiting: Array<InboxWaiting>, 
/**
 * Open tasks labelled `needs-owner` with no open question: lead
 * hygiene debt (AB-3986), counted, not listed. A lead converts each
 * into an `ask_owner` question or removes the label.
 */
needs_conversion: number, items: Array<InboxItem>, 
/**
 * Projects with open research flags, by key.
 */
flags: Array<InboxFlags>, 
/**
 * Push notifications that failed their last retry in the last
 * [`super::FAILED_NOTIFICATION_DAYS`] days, newest first.
 */
notifications: Array<InboxNotification>, 
/**
 * One row per project the UI shows: who holds its lead lease and what
 * demand waits. Projects that need a lead and have none first, then
 * held leases, then expired ones, then projects whose demand
 * `lead.enabled = false` suppresses, then quiet projects.
 */
leads: Array<LeadRow>, 
/**
 * Open no-capable-client alerts (AB-2531), newest first: a project
 * that needs a lead and has no client alive that can lead it.
 */
alerts: Array<InboxAlert>, 
/**
 * The signed-in state; `None` when web sign-in is not configured
 * (AB-3948).
 */
auth: SignedIn | null, };

export type SignedIn = { 
/**
 * The signed-in person's actor handle, e.g. `alice`; `None` when the
 * browser is not signed in.
 */
actor: string | null, 
/**
 * Whether the signed-in actor may accept and decline proposed tasks
 * (`can_accept`, not held), so the inbox shows it Accept and Decline
 * (AB-5906). False when not signed in.
 */
can_accept: boolean, };

export type InboxQuestion = { 
/**
 * The question's id, `KEY-N#qM`.
 */
id: string, 
/**
 * The card's element id and URL fragment, `KEY-N-qM`.
 */
anchor: string, 
/**
 * The task's reference, `KEY-N`.
 */
task: string, 
/**
 * The project key.
 */
project: string, 
/**
 * The task's title.
 */
title: string, 
/**
 * The question, rendered from markdown by `markdown::render`, which
 * escapes raw HTML; the page inserts it with `{@html}`.
 */
question_html: string, 
/**
 * The context, rendered the same way, if any.
 */
context_html: string | null, options: Array<InboxOption>, 
/**
 * The recommended option's id.
 */
recommendation: string, 
/**
 * Whether "other" with a note is accepted.
 */
allow_other: boolean, 
/**
 * The asking actor, `user/agent`.
 */
asked_by: string, 
/**
 * When it was asked, formatted by `ts::fmt` (UTC).
 */
asked: string, 
/**
 * `rel_age` of `asked`.
 */
asked_age: string, 
/**
 * True when the asking client, not a lead, applies the answer.
 */
client_applied: boolean, };

export type InboxOption = { id: string, label: string, 
/**
 * The detail, rendered like `question_html`, if any.
 */
detail_html: string | null, 
/**
 * Whether this is the question's recommendation.
 */
recommended: boolean, };

export type InboxWaiting = { 
/**
 * The question's id, `KEY-N#qM`.
 */
id: string, 
/**
 * The row's element id and URL fragment, `KEY-N-qM`.
 */
anchor: string, 
/**
 * The task's reference, `KEY-N`.
 */
reference: string, 
/**
 * The project key.
 */
project: string, title: string, 
/**
 * The one-line action, plain text (the question of the `action`).
 */
action: string, 
/**
 * The context (the steps), rendered like `question_html`, if any.
 */
context_html: string | null, 
/**
 * The answers, usually done ("Done") and wont ("Not doing this").
 */
options: Array<InboxOption>, 
/**
 * The recommended option's id.
 */
recommendation: string, 
/**
 * Whether "other" with a note is accepted.
 */
allow_other: boolean, 
/**
 * The asking actor, `user/agent`.
 */
asked_by: string, 
/**
 * When it was asked, formatted by `ts::fmt` (UTC).
 */
asked: string, 
/**
 * `rel_age` of `asked`.
 */
asked_age: string, 
/**
 * True when the asking client, not a lead, applies the answer.
 */
client_applied: boolean, };

export type InboxNotification = { 
/**
 * The notification's id.
 */
id: string, 
/**
 * `owner_question` or `lead_alert`.
 */
kind: string, 
/**
 * The project key.
 */
project: string, 
/**
 * The task's reference, `KEY-N`, if any.
 */
task: string | null, 
/**
 * The question ids it carried, `KEY-N#qM`, or the alert's text.
 */
about: string, 
/**
 * Delivery attempts made.
 */
attempts: number, 
/**
 * The last attempt's error.
 */
error: string, 
/**
 * When it failed, formatted by `ts::fmt` (UTC).
 */
failed: string, 
/**
 * `rel_age` of `failed`.
 */
failed_age: string, };

export type InboxTokenData = { 
/**
 * The signed-in state; `None` when web sign-in is not configured
 * (AB-3948).
 */
auth: SignedIn | null, };

export type InboxItem = { 
/**
 * The task's reference, `KEY-N`.
 */
reference: string, 
/**
 * The project key.
 */
project: string, title: string, 
/**
 * The creating actor, `user/agent`.
 */
creator: string, 
/**
 * Creation time, formatted by `ts::fmt` (UTC).
 */
created: string, 
/**
 * `rel_age` of `created`.
 */
created_age: string, 
/**
 * The task's updated_at (RFC 3339), which Accept and Decline send
 * back so the server refuses them if the task changed since.
 */
updated_at: string, 
/**
 * Whether the task carries the research-flag label: an open flag is
 * not listed here, but one someone edited is. It gets no Accept and
 * Decline; a lead answers it with the research skill (AB-5906).
 */
research_flag: boolean, 
/**
 * The body's first characters, trimmed (`EXCERPT_CHARS`).
 */
excerpt: string, };

export type InboxFlags = { 
/**
 * The project key.
 */
project: string, 
/**
 * Open research flags.
 */
count: number, 
/**
 * The oldest flag's creation time, formatted by `ts::fmt` (UTC).
 */
oldest: string, 
/**
 * `rel_age` of `oldest`.
 */
oldest_age: string, 
/**
 * The project's board with only its Inbox column, `/p/KEY?proposed=true`.
 */
href: string, };

export type LeadRow = { 
/**
 * The project key.
 */
project: string, 
/**
 * The project page, `/p/KEY`.
 */
href: string, 
/**
 * `needed`: demand and no live lease (highlighted). `held`: a live
 * lease or launch reservation. `off`: demand that `lead.enabled =
 * false` suppresses (AB-3708), so no client launches for it. `expired`:
 * a lease past its expiry that the sweep has not cleared, and no
 * demand. `quiet`: none of these.
 */
status: string, 
/**
 * The live lease or launch reservation.
 */
lease: LeadLeaseView | null, 
/**
 * A lease past its expiry, not yet swept: not held.
 */
expired_lease: LeadLeaseView | null, 
/**
 * How the last session ended, shown when no lease is held.
 */
last_end: LeadEndView | null, 
/**
 * The demand reasons counted by kind, in `lead_demand`'s kind order.
 */
demand: Array<LeadDemandCount>, 
/**
 * The counts as one line, e.g. "2 reviews, 1 ready dispatch"; empty
 * without demand.
 */
demand_text: string, 
/**
 * The oldest reason's `since`, formatted by `ts::fmt` (UTC).
 */
oldest: string | null, 
/**
 * `rel_age` of `oldest`.
 */
oldest_age: string | null, };

export type LeadLeaseView = { 
/**
 * The holder's actor, `user/agent`.
 */
holder: string, 
/**
 * The lead session's id.
 */
session: string, 
/**
 * The launching autobahn-client's id, for an automatic lead.
 */
client: string | null, 
/**
 * True for a launch reservation, not yet the lease.
 */
reserved: boolean, 
/**
 * When the session claimed it, formatted by `ts::fmt` (UTC).
 */
claimed: string, 
/**
 * `rel_age` of `claimed`.
 */
claimed_age: string, 
/**
 * The last claim or renewal: the expiry less the lease length.
 */
renewed: string, 
/**
 * `rel_age` of `renewed`.
 */
renewed_age: string, 
/**
 * The expiry, formatted by `ts::fmt` (UTC).
 */
expires: string, 
/**
 * "in 12 min", or for an expired lease "12 min ago".
 */
expires_in: string, };

export type LeadEndView = { 
/**
 * `released` (a clean release) or `expired` (the session died).
 */
kind: string, 
/**
 * The session's actor, `user/agent`.
 */
by: string, session: string, 
/**
 * When, formatted by `ts::fmt` (UTC).
 */
at: string, 
/**
 * `rel_age` of `at`.
 */
at_age: string, };

export type LeadDemandCount = { 
/**
 * review, group_decision, ready_dispatch, ready_aged, research_flag,
 * owner_answered or experiment_returned.
 */
kind: string, count: number, 
/**
 * "2 reviews", "1 answered question".
 */
label: string, };

export type InboxAlert = { 
/**
 * The project key.
 */
project: string, 
/**
 * The project page, `/p/KEY`.
 */
href: string, 
/**
 * "no client can lead AB: needs os:macos; capable clients: none
 * registered".
 */
text: string, 
/**
 * When it was raised, formatted by `ts::fmt` (UTC).
 */
raised: string, 
/**
 * `rel_age` of `raised`.
 */
raised_age: string, };

export type ClientRowView = { 
/**
 * The client's id.
 */
id: string, 
/**
 * The machine's name.
 */
display: string, 
/**
 * The actor that registered it, `user/agent`.
 */
owner: string, version: string, 
/**
 * Capability tags, sorted.
 */
tags: Array<string>, 
/**
 * The display-only facts as `key: value` items, e.g. "cores: 24".
 */
facts: Array<string>, 
/**
 * Whether it has every tag the project's `lead.requires` lists.
 */
capable: boolean, 
/**
 * The required tags it lacks.
 */
missing: Array<string>, 
/**
 * Seen within 5 minutes.
 */
alive: boolean, 
/**
 * When it was last seen, formatted by `ts::fmt` (UTC).
 */
last_seen: string, 
/**
 * `rel_age` of `last_seen`.
 */
last_seen_age: string, };

export type LeadsData = { 
/**
 * One row per project, as the inbox's `leads`: projects that need a
 * lead first, then held leases, expired ones, projects whose demand
 * `lead.enabled = false` suppresses, then quiet projects.
 */
leads: Array<LeadRow>, 
/**
 * Every client that lists one of those projects in its lead projects,
 * by display.
 */
clients: Array<LeadsClient>, 
/**
 * A client is alive while seen within this many minutes
 * (`CLIENT_ALIVE_MINUTES`); otherwise it reads as stale.
 */
alive_minutes: number, 
/**
 * A client unseen this many days is deleted
 * (`CLIENT_RETENTION_DAYS`).
 */
retention_days: number, };

export type LeadsClient = { 
/**
 * The client's id.
 */
id: string, 
/**
 * The machine's name.
 */
display: string, 
/**
 * The actor that registered it, `user/agent`.
 */
owner: string, version: string, 
/**
 * Capability tags, sorted.
 */
tags: Array<string>, 
/**
 * The display-only facts as `key: value` items, e.g. "cores: 24".
 */
facts: Array<string>, 
/**
 * The projects it may lead that the UI shows, by key.
 */
projects: Array<LeadsClientProject>, 
/**
 * Seen within `alive_minutes`.
 */
alive: boolean, 
/**
 * When it was last seen, formatted by `ts::fmt` (UTC).
 */
last_seen: string, 
/**
 * `rel_age` of `last_seen`.
 */
last_seen_age: string, };

export type LeadsClientProject = { 
/**
 * The project key.
 */
project: string, 
/**
 * The project page, `/p/KEY`.
 */
href: string, 
/**
 * Tags of the project's `lead.requires` the client lacks; empty when
 * it has them all.
 */
missing: Array<string>, };

export type AccountsData = { 
/**
 * By display.
 */
clients: Array<AccountsClient>, 
/**
 * A client is stale once unseen for this many minutes.
 */
alive_minutes: number, 
/**
 * A reading is stale once this many minutes old.
 */
reading_stale_minutes: number, 
/**
 * Web sign-in is configured and nobody is signed in: no budget shows.
 */
sign_in_needed: boolean, };

export type AccountsClient = { id: string, 
/**
 * The machine's name.
 */
display: string, 
/**
 * The actor that registered it, `user/agent`.
 */
owner: string, 
/**
 * Seen within `alive_minutes`.
 */
alive: boolean, 
/**
 * When it was last seen, formatted by `ts::fmt` (UTC).
 */
last_seen: string, 
/**
 * `rel_age` of `last_seen`.
 */
last_seen_age: string, 
/**
 * One per subscription, by name.
 */
subscriptions: Array<AccountRow>, 
/**
 * A summary is stored that this server cannot read: no rows.
 */
budget_unreadable: boolean, 
/**
 * Subscriptions the client left out of its summary (past the limit,
 * or a name too long), and worker or project names left out of the
 * rows' routes.
 */
left_out_subscriptions: number, left_out_routes: number, };

export type AccountRow = { 
/**
 * The client.toml `[subscriptions.<name>]` key.
 */
name: string, vendor: string, 
/**
 * "running", "paused", "unlimited" or "unknown".
 */
badge: string, 
/**
 * Why, in a few words: "ahead of pace", "share spent", "share is 0",
 * "usage unread: login expired".
 */
reason: string, 
/**
 * The reading or the client is stale; `stale_reason` says which, and
 * why the last read failed when it did: "reading older than 15 min:
 * login expired".
 */
stale: boolean, stale_reason: string | null, 
/**
 * The budget's state as the client sent it, e.g. "over_paced".
 */
state: string, 
/**
 * `automatic_share` as a percentage.
 */
share_percent: number, 
/**
 * "linear" or "none".
 */
pacing: string, burn_window_hours: number, 
/**
 * `burn_share` as a percentage.
 */
burn_share_percent: number, 
/**
 * "flat", "paced" or "burn", when a reading is in.
 */
phase: string | null, used_percent: number | null, allowed_percent: number | null, 
/**
 * When the weekly window resets (RFC 3339), and `rel_age` of it.
 */
resets_at: string | null, resets_in: string | null, 
/**
 * When the reading was taken (RFC 3339), and `rel_age` of it.
 */
read_at: string | null, read_age: string | null, 
/**
 * The workers whose jobs bill it.
 */
workers: Array<string>, 
/**
 * Whether lead launches may run under it.
 */
leads: boolean, 
/**
 * The lead projects it may serve that the UI shows.
 */
lead_projects: Array<string>, };

export type ActivityData = { 
/**
 * The window, after `?hours=` is defaulted and clamped.
 */
hours: number, 
/**
 * The offered windows, keeping a known `?project=`.
 */
window_links: Array<WindowLink>, 
/**
 * `?project=` as shown: the project's current key, or the value as given
 * when no visible project has it. `None` without `?project=`.
 */
project_filter: string | null, 
/**
 * Set when `?project=` names no visible project; the page then lists no
 * event.
 */
project_note: string | null, 
/**
 * The page without `?project=`, keeping the window.
 */
project_clear_href: string, 
/**
 * Every visible project's key, for the filter form's select.
 */
project_keys: Array<string>, 
/**
 * Older events in the window were dropped to keep the newest `limit`.
 */
dropped_older: boolean, 
/**
 * The read stopped before the end of the window: the time of the last
 * event read, which is the newest event shown.
 */
stopped_at: string | null, 
/**
 * The most events the page reads from the window.
 */
events_read_max: number, 
/**
 * The most events the page lists.
 */
limit: number, items: Array<ActivityItem>, 
/**
 * Recent activations of `owner` and `user`-scoped memories (last 14
 * days), newest first, as on `/`; under `?project=`, only those of
 * that project's scope.
 */
memory_activations: Array<MemoryActivationRow>, };

export type ActivityItem = { 
/**
 * Event time, formatted by `ts::fmt` (UTC).
 */
at: string, 
/**
 * `rel_age` of `at`.
 */
at_age: string, 
/**
 * The UTC day heading the event goes under: `Today`, `Yesterday` or
 * the date, `YYYY-MM-DD`.
 */
day: string, 
/**
 * The actor, or `server` when the event has none.
 */
actor: string, kind: string, project: string | null, 
/**
 * The task's reference, `KEY-N`.
 */
task: string | null, task_title: string | null, 
/**
 * The event in one line of words (`event_summary`).
 */
summary: string, 
/**
 * The event's data as JSON text, clipped; empty when it has none.
 */
data: string, 
/**
 * Set when the event is a handoff.
 */
handoff_title: string | null, left_to_do: string | null, };

export type WindowLink = { hours: number, 
/**
 * `6 h`, `24 h`, `3 d`, `7 d` or `30 d`.
 */
label: string, href: string, current: boolean, };

export type AboutData = { key: string, name: string, 
/**
 * The summary through `markdown::render` (raw HTML escaped, unsafe link
 * schemes removed), or `None` when the summary is empty. The page puts
 * it in the DOM with `{@html}`.
 */
summary_html: string | null, };

export type DocData = { title: string, project: string, path: string, version: number, updated_by: string, 
/**
 * Update time, formatted by `ts::fmt` (UTC).
 */
updated_at: string, 
/**
 * The body through `markdown::render`, as for `AboutData::summary_html`.
 */
html: string, };

export type UsageTotals = { records: number, with_usage: number, 
/**
 * Records in the group with a recorded `cost_usd`. When less than
 * `records`, `cost_usd` omits the uncosted records.
 */
with_cost: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number | null, };

export type SpendKind = "attempt" | "review" | "lead";

export type Period = { days: number, 
/**
 * First and last day, `YYYY-MM-DD`.
 */
from: string, to: string, };

export type Spend = { 
/**
 * Input, output, cache read and cache write tokens together.
 */
tokens: number, records: number, with_usage: number, 
/**
 * Records in the group with a recorded `cost_usd`. When less than
 * `records`, `cost_usd` omits the uncosted records.
 */
with_cost: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number | null, };

export type Kinds = { attempts: Spend, reviews: Spend, lead: Spend, lead_unattributed: Spend, total: Spend, };

export type ProjectSpend = { key: string, name: string, attempts: Spend, reviews: Spend, lead: Spend, lead_unattributed: Spend, total: Spend, };

export type ModelRow = { kind: SpendKind, worker: string | null, model: string | null, 
/**
 * Input, output, cache read and cache write tokens together.
 */
tokens: number, records: number, with_usage: number, 
/**
 * Records in the group with a recorded `cost_usd`. When less than
 * `records`, `cost_usd` omits the uncosted records.
 */
with_cost: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number | null, };

export type TaskRow = { task: string, title: string, project: string, 
/**
 * Input, output, cache read and cache write tokens together.
 */
tokens: number, records: number, with_usage: number, 
/**
 * Records in the group with a recorded `cost_usd`. When less than
 * `records`, `cost_usd` omits the uncosted records.
 */
with_cost: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number | null, };

export type DaySpend = { day: string, attempts_cost_usd: number | null, reviews_cost_usd: number | null, lead_cost_usd: number | null, cost_usd: number | null, records: number, with_cost: number, tokens: number, };

export type Report = { 
/**
 * Per project, most spend first; on a project page, the one project.
 */
projects: Array<ProjectSpend>, 
/**
 * Across `projects`.
 */
kinds: Kinds, by_model: Array<ModelRow>, top_tasks: Array<TaskRow>, 
/**
 * Days with any usage, oldest first.
 */
daily: Array<DaySpend>, note: string, not_covered: string, days: number, 
/**
 * First and last day, `YYYY-MM-DD`.
 */
from: string, to: string, };

export type KindSource = "label" | "workstream" | "none";

export type ScorecardRow = { kind: string, kind_source: KindSource, worker: string | null, model: string | null, 
/**
 * Tasks with a reviewed attempt: the denominator of both rates. 0 when
 * every attempt is unreviewed.
 */
tasks: number, 
/**
 * `tasks` is under [`SCORECARD_MIN_TASKS`].
 */
small_sample: boolean, 
/**
 * Reviewed attempts.
 */
attempts: number, 
/**
 * Attempts with no review, left out of the rates and times. `attempts +
 * unreviewed` is all attempts.
 */
unreviewed: number, 
/**
 * Failed attempts, reviewed or not: a subset of all attempts, not a
 * count of rejections.
 */
failed: number, 
/**
 * Tasks whose first attempt was accepted.
 */
first_accepted: number, 
/**
 * `first_accepted / tasks`; absent with no task.
 */
first_acceptance_rate: number | null, 
/**
 * Tasks with any accepted attempt.
 */
ever_accepted: number, 
/**
 * `ever_accepted / tasks`; absent with no task.
 */
ever_acceptance_rate: number | null, 
/**
 * Over the `ever_accepted` tasks, the mean number of attempts up to and
 * including the first accepted one.
 */
mean_attempts_to_accept: number | null, 
/**
 * Reviewed attempts with a duration: the sample of the two times.
 */
timed_attempts: number, median_ms: number | null, p90_ms: number | null, 
/**
 * Of all attempts, those with a token count. With fewer than
 * `attempts + unreviewed`, `tokens_per_accepted_task` is an undercount.
 */
attempts_with_tokens: number, 
/**
 * The same for cost.
 */
attempts_with_cost: number, 
/**
 * Input, output, cache read and cache write tokens of all attempts,
 * reviewed or not, per accepted task. Absent with no accepted task or no
 * attempt with a token count.
 */
tokens_per_accepted_task: number | null, 
/**
 * Notional cost of all attempts per accepted task, absent the same way.
 */
cost_per_accepted_task_usd: number | null, 
/**
 * The UTC days, `YYYY-MM-DD`, of the first and last attempt, reviewed or
 * not.
 */
first_seen: string, last_seen: string, };

export type Scorecard = { 
/**
 * First day counted, `YYYY-MM-DD` (UTC); absent for all time.
 */
from: string | null, 
/**
 * Ordered by kind source, kind, worker, then model.
 */
rows: Array<ScorecardRow>, 
/**
 * Attempts with and without a review, over all rows.
 */
reviewed_attempts: number, unreviewed_attempts: number, 
/**
 * Rows with fewer tasks than this have `small_sample` set.
 */
min_tasks: number, note: string, };

export type UsageData = { heatmaps: Heatmaps, scorecard: Scorecard, 
/**
 * `?project=` as shown: the project's current key, or the value as given
 * when no visible project has it. `None` without `?project=`.
 */
project_filter: string | null, 
/**
 * Set when `?project=` names no visible project; the page then lists no
 * project.
 */
project_note: string | null, 
/**
 * The page without `?project=`, keeping the period.
 */
project_clear_href: string, 
/**
 * Every visible project's key, for the filter form's select.
 */
project_keys: Array<string>, 
/**
 * The offered periods, keeping a known `?project=`.
 */
period_links: Array<PeriodLink>, 
/**
 * This data as JSON, with the same query.
 */
json_href: string, 
/**
 * Per project, most spend first; on a project page, the one project.
 */
projects: Array<ProjectSpend>, 
/**
 * Across `projects`.
 */
kinds: Kinds, by_model: Array<ModelRow>, top_tasks: Array<TaskRow>, 
/**
 * Days with any usage, oldest first.
 */
daily: Array<DaySpend>, note: string, not_covered: string, days: number, 
/**
 * First and last day, `YYYY-MM-DD`.
 */
from: string, to: string, };

export type HeatDay = { day: string, events: number, completed: number, cost_usd: number | null, records: number, with_cost: number, tokens: number, };

export type Heatmaps = { from: string, to: string, days: Array<HeatDay>, note: string, not_covered: string, };

export type OverviewData = { 
/**
 * The spend column's period, after `?days=` is defaulted and clamped.
 */
period: Period, 
/**
 * Active projects first, then paused and done ones, each group by key.
 */
projects: Array<OverviewRow>, heatmaps: Heatmaps, 
/**
 * Recent activations of `owner` and `user`-scoped memories (last 14
 * days), newest first. `user`-scoped activations omit their description.
 */
memory_activations: Array<MemoryActivationRow>, };

export type MemoryActivationRow = { 
/**
 * Activation time, formatted by `ts::fmt` (UTC).
 */
at: string, 
/**
 * `rel_age` of `at`.
 */
age: string, 
/**
 * `user`, `customer`, `project` or `repository`.
 */
scope: string, 
/**
 * Human-readable target (`project NW`, `customer northwind`,
 * `repository github.com/... (northwind)`, or `user`).
 */
target: string, 
/**
 * Project key when `scope == "project"`, for linking to `/p/KEY`.
 */
project: string | null, 
/**
 * Approving actor (`actor_names.display`).
 */
actor: string, 
/**
 * Approval route (`api` or `autobahn-admin`).
 */
route: string, 
/**
 * Activated memory id(s).
 */
memory_ids: Array<string>, 
/**
 * Set when activations came from an import batch.
 */
batch_id: string | null, 
/**
 * Number of memories in this activation item (1 for single, N for batch).
 */
count: number, 
/**
 * Description of a non-`user` single activation; `None` for
 * `user`-scoped activations and import batches.
 */
description: string | null, };

export type OverviewBadge = { label: string, 
/**
 * The CSS class: `needs-you`, `with-lead`, `moving`, `waiting`, `ready`
 * or `quiet`.
 */
class: string, reason: string, };

export type OverviewRow = { key: string, name: string, 
/**
 * The customer's slug, in the project link's `title`.
 */
customer: string, badge: OverviewBadge, backlog: number, ready: number, in_progress: number, review: number, blocked: number, 
/**
 * Open proposed tasks that are not research flags, from `attention`.
 */
proposed: number, 
/**
 * Open research flags, from the brief's `inbox`.
 */
research_flags: number, attention: number, 
/**
 * `rel_age` of the last event: "just now", "N min ago", ... or "never".
 */
last_activity: string, 
/**
 * The last event's time, formatted by `ts::fmt` (UTC); `None` when the
 * project has no events.
 */
last_activity_at: string | null, 
/**
 * Notional cost over the period; `None` when no record in the period had
 * a recorded cost.
 */
spend_usd: number | null, 
/**
 * Usage records in the period and how many of them had a recorded cost.
 */
spend_records: number, spend_with_cost: number, };

export type PeriodLink = { days: number, href: string, current: boolean, };

export type UsageLine = { days: number, total: Spend, 
/**
 * Worker attempts, reviews and lead windows recorded in the period.
 */
attempts: number, reviews: number, lead_windows: number, 
/**
 * `/usage?project=KEY&days=N`.
 */
href: string, };

export type ProjectData = { key: string, name: string, 
/**
 * The customer's slug.
 */
customer: string, status: string, repo: string | null, 
/**
 * The project has a summary, so the heading links to the about page.
 */
has_summary: boolean, 
/**
 * `pipeline`, `board`, or an unknown `?view=` value as given (then
 * neither is shown, and `view_note` says so).
 */
view: string, 
/**
 * The pipeline view, keeping a known `?ws=`.
 */
pipeline_href: string, 
/**
 * The board, keeping a known `?ws=`.
 */
board_href: string, 
/**
 * Set when `?view=` is unknown, or when the URL gives a parameter the
 * shown view does not read (`?state=` or `?proposed=` on the pipeline,
 * `?stage=` on the board).
 */
view_note: string | null, 
/**
 * The pipeline section; `None` unless the pipeline is shown.
 */
pipeline: Pipeline | null, 
/**
 * The heading above the board when it is filtered: a workstream's name,
 * "(none)" or an unknown slug. `None` when the board is unfiltered.
 */
ws_filter: string | null, 
/**
 * The shown view without `?ws=`: the board keeps a known `?state=` and
 * `?proposed=`, the pipeline a known `?stage=`.
 */
ws_clear_href: string, 
/**
 * Set when `?ws=` names no workstream in the project; the board is empty.
 */
ws_note: string | null, 
/**
 * The column `?state=` narrows the board to, by title, or an unknown
 * value as given. `None` without `?state=`.
 */
state_filter: string | null, 
/**
 * The board without `?state=`, keeping a known `?ws=` and `?proposed=`.
 */
state_clear_href: string, 
/**
 * Set when `?state=` names no column (the board is empty), or has more
 * tasks than the board lists.
 */
state_note: string | null, 
/**
 * `?proposed=` as shown above the board: "Inbox only" for `true`,
 * "Inbox hidden" for `false`, or an unknown value as given. `None`
 * without `?proposed=`.
 */
proposed_filter: string | null, 
/**
 * The board without `?proposed=`, keeping a known `?ws=` and `?state=`.
 */
proposed_clear_href: string, 
/**
 * Set when `?proposed=` is not `true` or `false` (the board is empty),
 * or the inbox has more tasks than the board lists.
 */
proposed_note: string | null, 
/**
 * The board's columns; empty unless the board is shown.
 */
columns: Array<BoardColumn>, 
/**
 * The workstream legend, in creation order.
 */
workstreams: Array<WsRow>, 
/**
 * The usage line over the whole project, linking to
 * `/usage?project=KEY`.
 */
usage: UsageLine, 
/**
 * The offered periods of the usage line and the pipeline's done count,
 * as links that keep the shown view and its known filters: `?ws=` and
 * `?stage=` on the pipeline; `?ws=`, `?state=` and `?proposed=` on the
 * board, with `view=board` when neither of the last two is set. The
 * page shows them beside the done count.
 */
period_links: Array<PeriodLink>, 
/**
 * The project's last 5 events, newest first.
 */
events: Array<EventRow>, 
/**
 * `/activity?project=KEY`, the project's full feed.
 */
activity_href: string, docs: Array<DocRow>, 
/**
 * The project's lead status, as on /leads.
 */
lead: LeadRow, 
/**
 * The project's lead settings: enabled, the required tags, and
 * whether an unattended lead may merge.
 */
lead_enabled: boolean, lead_requires: Array<string>, lead_allow_merge: boolean, 
/**
 * The clients that list the project in their lead projects, by
 * display.
 */
clients: Array<ClientRowView>, };

export type Pipeline = { 
/**
 * The Waiting band: "Needs you" (tasks in `needs-you` and every task
 * with an open owner question, closed ones too, beside their own
 * stage), then "Blocked". Under `?stage=` only that stage's group, and
 * empty for a strip stage.
 */
waiting: Array<StageColumn>, 
/**
 * Open tasks labelled `needs-owner` with no open question, counted as
 * the inbox counts them ("needs conversion") and not listed: a lead
 * converts each into a question or removes the label. 0 under
 * `?stage=`.
 */
needs_conversion: number, 
/**
 * The strip: inbox, backlog, research, ready, development, measuring,
 * review, merge. Under `?stage=` only that stage, and empty for a
 * Waiting stage.
 */
strip: Array<StageColumn>, 
/**
 * Tasks done in the page's period (`?days=`, by their last change);
 * text, not a link: no list shows exactly them. `None` under
 * `?stage=`.
 */
done: number | null, 
/**
 * The period of `done`, in days.
 */
done_days: number, 
/**
 * The stage `?stage=` names, by title, or an unknown value as given.
 * `None` without `?stage=`.
 */
stage_filter: string | null, 
/**
 * The pipeline without `?stage=`, keeping a known `?ws=`.
 */
stage_clear_href: string, 
/**
 * Set when `?stage=` names no stage the pipeline lists (the section is
 * empty), or has more tasks than it lists.
 */
stage_note: string | null, };

export type StageColumn = { 
/**
 * The stage, as `stage` on a task read: `needs-you`, `merge`, ...
 */
stage: string, title: string, 
/**
 * Tasks in the stage (for "Needs you", with the open-question tasks of
 * other stages), which may exceed `rows.len()`.
 */
count: number, 
/**
 * `/p/KEY?stage=<stage>`, with `ws=` when the pipeline has one: the
 * list of exactly what `count` counts.
 */
href: string, rows: Array<StageRow>, 
/**
 * The link to the tasks the stage leaves out. `None` when it shows them
 * all, and under `?stage=`.
 */
more: MoreLink | null, };

export type FleetPipelineData = { 
/**
 * The count columns, in order: the Waiting band's stages, then the
 * strip's. Each row's `counts` follows this order.
 */
stages: Array<FleetStage>, projects: Array<FleetPipelineRow>, 
/**
 * The period of each row's `done`, in days (`?days=`, default 30).
 */
done_days: number, 
/**
 * The offered periods, as `/pipeline?days=N` links.
 */
period_links: Array<PeriodLink>, };

export type FleetStage = { 
/**
 * The stage, as `stage` on a task read.
 */
stage: string, title: string, };

export type FleetPipelineRow = { key: string, name: string, status: string, 
/**
 * The project is paused or done.
 */
inactive: boolean, 
/**
 * `/p/KEY`, the project's pipeline.
 */
href: string, 
/**
 * One count per stage of [`FleetPipelineData::stages`], in its order.
 */
counts: Array<FleetStageCount>, 
/**
 * Open tasks labelled `needs-owner` with no open question, as the
 * project pipeline counts them.
 */
needs_conversion: number, 
/**
 * Tasks done in the period, by their last change.
 */
done: number, 
/**
 * The stages needs-you, measuring, review, merge and development, in
 * that order, each with up to 20 rows and a "+N more" link to
 * `/p/KEY?stage=`; a stage with no task is left out.
 */
attention: Array<StageColumn>, };

export type FleetStageCount = { stage: string, 
/**
 * As the stage's count on `/p/KEY`: for "Needs you", with the tasks
 * that have an open owner question in another stage, closed ones too.
 */
count: number, 
/**
 * `/p/KEY?stage=<stage>`.
 */
href: string, };

export type StageRow = { reference: string, title: string, 
/**
 * The task's own stage. In the "Needs you" group it may differ from
 * the group's (a question on a task under development, or on a closed
 * one).
 */
stage: string, 
/**
 * `stage_detail`, or for a task listed for its open question in
 * another stage, the question ("question #q1 open 5 h: ...").
 */
detail: string, 
/**
 * The open owner question the row is listed for, if any.
 */
question: QuestionLink | null, ws: WsTag | null, };

export type QuestionLink = { 
/**
 * "<task ref>#q<n>".
 */
id: string, 
/**
 * `/inbox#<ref>-q<n>`.
 */
href: string, 
/**
 * `decision` (a card to answer) or `action` (a to-do to tick off).
 */
kind: string, };

export type BoardColumn = { 
/**
 * The state's title, or "Inbox" for the open proposed tasks (first,
 * on a board with neither `?ws=` nor `?state=`).
 */
title: string, 
/**
 * Tasks in this state (and in the `?ws=` workstream), which may exceed
 * `cards.len()`. Open proposed tasks count only in the Inbox column.
 */
count: number, cards: Array<BoardCard>, 
/**
 * The link to the tasks the column leaves out. `None` when it shows them
 * all, and on a `?state=` board.
 */
more: MoreLink | null, };

export type MoreLink = { 
/**
 * Tasks in the column's state that have no card.
 */
count: number, 
/**
 * `/p/KEY?state=<state>`, with `ws=` when the board has one; for the
 * Inbox column, `/p/KEY?proposed=true`.
 */
href: string, };

export type WsTag = { name: string, slug: string, color: number, };

export type BoardCard = { reference: string, title: string, priority: number, labels: Array<string>, ws: WsTag | null, 
/**
 * "assignee: x" or "lease: y".
 */
who: string | null, proposed: boolean, 
/**
 * The creator, when that actor's intake is held.
 */
held_creator: string | null, };

export type WsRow = { name: string, slug: string, goal: string, state: string, open_tasks: number, done_tasks: number, 
/**
 * Palette index, as for [`WsTag`].
 */
color: number, };

export type EventRow = { 
/**
 * Event time, formatted by `ts::fmt` (UTC).
 */
at: string, 
/**
 * `rel_age` of `at`.
 */
at_age: string, 
/**
 * The actor, or `server` when the event has none.
 */
actor: string, kind: string, 
/**
 * The task's reference, `KEY-N`.
 */
task: string | null, doc: DocRef | null, 
/**
 * The event in one line of words (`event_summary`).
 */
summary: string, 
/**
 * The event's data as JSON text, clipped; empty when it has none.
 */
data: string, };

export type DocRef = { project: string, path: string, };

export type DocRow = { path: string, title: string, version: number, updated_by: string, };

export type ResearchProfile = { name: string, project: string | null, title: string, 
/**
 * Live open `research-flag` inbox count from `autobahn.db` when `project` is set.
 */
open_flags: number, };

export type ResearchPosting = { enabled: boolean, post_from: string | null, rule: string, };

export type ResearchActivity = { recent_minutes: number, recent_judged: number, rate_per_min: number, latest_judged_at: string | null, remaining_pairs_in_window: number, eta_seconds: number | null, };

export type ResearchWindowTotals = { papers: number, strong: number, weak: number, tasks: number, };

export type ResearchAllTimeTotals = { papers_stored: number, strong: number, weak: number, tasks: number, };

export type ResearchTotals = { days_7: ResearchWindowTotals, days_30: ResearchWindowTotals, all_time: ResearchAllTimeTotals, };

export type ResearchWindow = { from: string, until: string, weeks: number, };

export type ResearchDaySummary = { papers: number, judged_pairs: number, expected_pairs: number, strong: number, weak: number, harvest_state: string, harvest_final_days: number, harvest_required_days: number, };

export type ResearchDayCell = { day: string, papers: number, judged_pairs: number, expected_pairs: number, strong: number, weak: number, harvest_state: string, harvest_final_days: number, harvest_required_days: number, };

export type ResearchFeedback = { answer: string, source: string, reason: string | null, answered_at: string, };

export type ResearchLiveTask = { 
/**
 * "proposed", "accepted", "declined", "open", "closed", or "missing".
 */
status: string, 
/**
 * Canonical task reference (`KEY-N`) when found; raw `task_ref` when missing.
 */
canonical_ref: string, 
/**
 * Canonical project key when found; `None` when missing.
 */
project: string | null, 
/**
 * Project status (`active`, `paused`, `done`) when found.
 */
project_status: string | null, 
/**
 * Live workflow state when found.
 */
state: string | null, proposed: boolean, 
/**
 * `/t/{canonical_ref}` when found; `None` when missing.
 */
href: string | null, 
/**
 * `/p/{project}?proposed=true` when `status == "proposed"`; `None` otherwise.
 */
inbox_href: string | null, };

export type ResearchFlagRow = { day: string, paper_id: string, 
/**
 * Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
paper_href: string | null, 
/**
 * Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
arxiv_url: string | null, title: string, profile: string, project: string | null, verdict: string, matches: Array<string>, summary: string, judged_at: string, task_ref: string | null, task_status: string, live_task: ResearchLiveTask | null, feedback: ResearchFeedback | null, };

export type ResearchFlags = { total_matching: number, page: number, page_size: number, total_pages: number, sort: string, order: string, items: Array<ResearchFlagRow>, };

export type ResearchRunRow = { id: number, kind: string, started_at: string, finished_at: string | null, updated_at: string, done: number | null, total: number | null, url: string | null, status: string, };

export type ResearchRunSlot = { current: ResearchRunRow | null, last: ResearchRunRow | null, };

export type ResearchMirrorSummary = { pdfs_stored: number, pdfs_bytes: number, texts_ok: number, texts_empty: number, texts_failed: number, last_target_wanted: number | null, last_run_at: string | null, };

export type ResearchRunsData = { judge: ResearchRunSlot, daily: ResearchRunSlot, recent: Array<ResearchRunRow>, mirror: ResearchMirrorSummary | null, };

export type ResearchOverviewQuery = { weeks: number | null, until: string | null, project: string | null, verdict: string | null, task: string | null, q: string | null, sort: string, order: string, page: number, page_size: number | null, };

export type ResearchOverviewData = { generated_at: string, model: string, profiles: Array<ResearchProfile>, posting: ResearchPosting, activity: ResearchActivity, totals: ResearchTotals, window: ResearchWindow, days: Array<ResearchDayCell>, flags: ResearchFlags, runs: ResearchRunsData | null, runs_note: string | null, query: ResearchOverviewQuery, };

export type ResearchDayGroup = { profile: string, project: string | null, flags: Array<ResearchFlagRow>, };

export type ResearchDayData = { day: string, prev_day: string | null, next_day: string | null, model: string, profiles_count: number, activity: ResearchActivity, day_summary: ResearchDaySummary, groups: Array<ResearchDayGroup>, };

export type ResearchPaperProfile = { name: string, project: string | null, title: string, };

export type ResearchPaperVerdict = { profile: string, project: string | null, verdict: string, summary: string, task_ref: string | null, live_task: ResearchLiveTask | null, };

export type ResearchPaperRow = { id: string, 
/**
 * Validated `/research/papers/{id}` link constructed in Rust, or `None` if invalid.
 */
paper_href: string | null, 
/**
 * Validated `https://arxiv.org/abs/{id}` link constructed in Rust, or `None` if invalid.
 */
arxiv_url: string | null, submitted: string, submitted_day: string, title: string, authors: string, abstract_text: string, primary_category: string, other_categories: Array<string>, verdicts: Array<ResearchPaperVerdict>, none_profiles: Array<string>, unjudged_profiles: Array<string>, };

export type ResearchPapersQuery = { title: string | null, author: string | null, category: string | null, since: string | null, until: string | null, page: number, page_size: number | null, include_categories: boolean | null, };

export type ResearchPapersData = { model: string, profiles: Array<ResearchPaperProfile>, categories: Array<string>, category_matched: boolean, page: number, page_size: number, has_more: boolean, items: Array<ResearchPaperRow>, query: ResearchPapersQuery, };

export type ResearchPaperDetailMeta = { id: string, 
/**
 * Validated `/research/papers/{id}` link constructed in Rust, or `None` if invalid.
 */
paper_href: string | null, 
/**
 * Validated `https://arxiv.org/abs/{id}` link constructed in Rust, or `None` if invalid.
 */
arxiv_url: string | null, datestamp: string, submitted: string | null, submitted_day: string | null, latest_version: string | null, latest_posted: string | null, primary_category: string | null, categories: Array<string>, title: string | null, authors: string | null, abstract_text: string | null, comments: string | null, license: string | null, deleted: boolean, harvested_at: string, };

export type ResearchPaperMirrorVersion = { version: number, size: number, fetched_at: string, };

export type ResearchPaperMirror = { versions: Array<ResearchPaperMirrorVersion>, text_status: string | null, };

export type ResearchPaperDetailVerdict = { profile: string, project: string | null, model: string, prompt: string, is_current_prompt: boolean, verdict: string, matches: Array<string>, mechanism: string | null, reason: string, secs: number, judged_at: string, };

export type ResearchPaperPostedRow = { profile: string, project: string | null, task_ref: string | null, live_task: ResearchLiveTask | null, kind: string, verdict: string, prompt: string, posted_at: string, };

export type ResearchPaperFeedbackRow = { profile: string, project: string | null, source: string, answer: string, reason: string | null, task_ref: string | null, live_task: ResearchLiveTask | null, answered_at: string, };

export type ResearchPaperDetailData = { model: string, paper: ResearchPaperDetailMeta, mirror: ResearchPaperMirror, verdicts: Array<ResearchPaperDetailVerdict>, posted: Array<ResearchPaperPostedRow>, feedback: Array<ResearchPaperFeedbackRow>, };

export type ResearchDigestItem = { paper_id: string, 
/**
 * Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
paper_href: string | null, 
/**
 * Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
arxiv_url: string | null, title: string, authors: string, submitted_day: string, primary_category: string, profile: string, project: string | null, verdict: string, current_prompt: boolean, matches: Array<string>, mechanism: string | null, reason: string, digest_date: string | null, task_ref: string | null, live_task: ResearchLiveTask | null, feedback: ResearchFeedback | null, 
/**
 * Derived triage display state: "confirmed", "rejected", "open", or "not_posted".
 */
feedback_state: string, };

export type ResearchDigestQuery = { mode: string, date: string | null, project: string | null, };

export type ResearchDigestData = { model: string, mode: string, date: string | null, available_dates: Array<string>, profiles: Array<ResearchPaperProfile>, items: Array<ResearchDigestItem>, query: ResearchDigestQuery, };

export type ResearchFeedbackStats = { posted_flags: number, answered_relevant: number, answered_not_relevant: number, answered_none: number, awaiting_feedback: number, strong_relevant: number, strong_not_relevant: number, strong_precision: number | null, weak_relevant: number, weak_not_relevant: number, weak_precision: number | null, overall_precision: number | null, recall_samples_posted: number, recall_samples_relevant: number, recall_samples_not_relevant: number, };

export type ResearchProfileFeedbackStats = { profile: string, project: string | null, open_flags: number, 
/**
 * `/p/{project}?proposed=true` when the profile maps to an autobahn project.
 */
inbox_href: string | null, posted_flags: number, answered_relevant: number, answered_not_relevant: number, answered_none: number, awaiting_feedback: number, strong_relevant: number, strong_not_relevant: number, strong_precision: number | null, weak_relevant: number, weak_not_relevant: number, weak_precision: number | null, overall_precision: number | null, recall_samples_posted: number, recall_samples_relevant: number, recall_samples_not_relevant: number, };

export type ResearchNotRelevantReasonItem = { paper_id: string, 
/**
 * Validated `/research/papers/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
paper_href: string | null, 
/**
 * Validated `https://arxiv.org/abs/{paper_id}` link constructed in Rust, or `None` if invalid.
 */
arxiv_url: string | null, title: string, verdict: string, reason: string | null, source: string, task_ref: string | null, live_task: ResearchLiveTask | null, answered_at: string, };

export type ResearchNotRelevantReasonsGroup = { profile: string, project: string | null, total: number, items: Array<ResearchNotRelevantReasonItem>, };

export type ResearchFeedbackQuery = { since: string | null, until: string | null, project: string | null, reasons_limit: number | null, };

export type ResearchFeedbackData = { model: string | null, by_profile: Array<ResearchProfileFeedbackStats>, totals: ResearchFeedbackStats, total_open_flags: number, not_relevant_reasons: Array<ResearchNotRelevantReasonsGroup>, query: ResearchFeedbackQuery, };
