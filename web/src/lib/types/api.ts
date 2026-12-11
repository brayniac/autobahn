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
