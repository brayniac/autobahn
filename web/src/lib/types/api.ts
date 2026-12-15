// Generated from crates/autobahn-server/src/web/app.rs by ts-rs. Do not edit.
// Regenerate: UPDATE_TS_BINDINGS=1 cargo test -p autobahn-server --lib ts_bindings

export type InboxData = { items: Array<InboxItem>, };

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
 * The body's first characters, trimmed (`EXCERPT_CHARS`).
 */
excerpt: string, };

export type ActivityData = { 
/**
 * The window, after `?hours=` is defaulted and clamped.
 */
hours: number, 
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
limit: number, items: Array<ActivityItem>, };

export type ActivityItem = { 
/**
 * Event time, formatted by `ts::fmt` (UTC).
 */
at: string, 
/**
 * The actor, or `server` when the event has none.
 */
actor: string, kind: string, project: string | null, 
/**
 * The task's reference, `KEY-N`.
 */
task: string | null, task_title: string | null, 
/**
 * The event's data as JSON text, clipped; empty when it has none.
 */
data: string, 
/**
 * Set when the event is a handoff.
 */
handoff_title: string | null, left_to_do: string | null, };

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

export type UsageTotals = { records: number, with_usage: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number, };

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
tokens: number, records: number, with_usage: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number, };

export type Kinds = { attempts: Spend, reviews: Spend, lead: Spend, lead_unattributed: Spend, total: Spend, };

export type ProjectSpend = { key: string, name: string, attempts: Spend, reviews: Spend, lead: Spend, lead_unattributed: Spend, total: Spend, };

export type ModelRow = { kind: SpendKind, worker: string | null, model: string | null, 
/**
 * Input, output, cache read and cache write tokens together.
 */
tokens: number, records: number, with_usage: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number, };

export type TaskRow = { task: string, title: string, project: string, 
/**
 * Input, output, cache read and cache write tokens together.
 */
tokens: number, records: number, with_usage: number, input_tokens: number, output_tokens: number, cache_read_tokens: number, cache_write_tokens: number, turns: number, cost_usd: number, };

export type DaySpend = { day: string, attempts_cost_usd: number, reviews_cost_usd: number, lead_cost_usd: number, cost_usd: number, tokens: number, };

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

export type HeatDay = { day: string, events: number, completed: number, cost_usd: number, tokens: number, };

export type Heatmaps = { from: string, to: string, days: Array<HeatDay>, note: string, not_covered: string, };

export type OverviewData = { 
/**
 * The spend column's period, after `?days=` is defaulted and clamped.
 */
period: Period, 
/**
 * Active projects first, then paused and done ones, each group by key.
 */
projects: Array<OverviewRow>, heatmaps: Heatmaps, };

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
customer: string, badge: OverviewBadge, backlog: number, ready: number, in_progress: number, review: number, blocked: number, proposed: number, attention: number, 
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
 * Notional cost over the period.
 */
spend_usd: number, };

export type PeriodLink = { days: number, href: string, current: boolean, };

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
 * The heading above the board when it is filtered: a workstream's name,
 * "(none)" or an unknown slug. `None` when the board is unfiltered.
 */
ws_filter: string | null, 
/**
 * Set when `?ws=` names no workstream in the project; the board is empty.
 */
ws_note: string | null, 
/**
 * The state the board is narrowed to by `?state=`, else `None`.
 */
state_filter: string | null, 
/**
 * The board with `?state=` removed and a known `?ws=` kept: the target of
 * the chip that clears the state filter.
 */
state_href: string | null, 
/**
 * Set when `?state=` names no column of the board; the board is empty.
 */
state_note: string | null, 
/**
 * A `?state=` board whose state has more tasks than it shows (the
 * `BOARD_STATE_CAP` of them).
 */
board_capped: boolean, columns: Array<BoardColumn>, 
/**
 * The workstream legend, in creation order.
 */
workstreams: Array<WsRow>, 
/**
 * The usage section's report over the whole project.
 */
usage: Report, heatmaps: Heatmaps, 
/**
 * The offered periods as links that keep a known `?ws=`.
 */
period_links: Array<PeriodLink>, events: Array<EventRow>, docs: Array<DocRow>, };

export type BoardColumn = { title: string, 
/**
 * Open tasks in this state: the project's, or the workstream's under
 * `?ws=`. More than `cards.len()` when the column is capped.
 */
count: number, 
/**
 * Tasks the column does not show, so it can end with "N more". Zero on a
 * board already narrowed to one column, which shows its state up to the
 * cap and says so itself.
 */
more: number, 
/**
 * The board narrowed to this column (`?state=`), keeping a known `?ws=`.
 * Empty when there is nothing more to show.
 */
more_href: string, cards: Array<BoardCard>, };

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
 * The actor, or `server` when the event has none.
 */
actor: string, kind: string, 
/**
 * The task's reference, `KEY-N`.
 */
task: string | null, doc: DocRef | null, 
/**
 * The event's data as JSON text, clipped; empty when it has none.
 */
data: string, };

export type DocRef = { project: string, path: string, };

export type DocRow = { path: string, title: string, version: number, updated_by: string, };
