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
