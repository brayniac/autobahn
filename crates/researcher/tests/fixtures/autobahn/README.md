# autobahn `/mcp` captures

Raw response bodies from a scratch autobahn server (autobahn-server 0.1.26),
captured 2026-12-15 by `capture.py` in this directory:

```sh
python3 tests/fixtures/autobahn/capture.py [path/to/autobahn-server]
```

It starts the server on a temporary database, creates the user `alice`, the
customer `example` and the project NET, and sends `initialize`
(`protocolVersion` 2025-06-18), `notifications/initialized` and then
`tools/call` requests carrying the `Mcp-Session-Id` the `initialize`
response set. The actor is `alice/agent`, trusted. NET-1 and NET-2 are the
scratch tasks; NET-1 is labelled `relevant`, claimed and completed, NET-2
canceled. Every name in them is made up.
A new capture has new timestamps; the `post.rs` unit tests assert the
completion time of `get_task_done_relevant.sse` and `get_task_canceled.sse`,
so update them with it.

| File | Request |
|---|---|
| `initialize.sse` | `initialize`. Sets the `mcp-session-id` response header (not in the file). |
| `create_task.sse` | `create_task` in NET, state `ready`, priority 3, labels `research-flag`, `research-test`. |
| `get_task_ready.sse` | `get_task NET-1` right after it was created. |
| `search_tasks.sse` | `search_tasks` with `project`, `query: "2612.99901"` (the arXiv id in the body), `label: "research-flag"`, `open_only: false`, `detail: "full"`. |
| `update_labels.sse` | `update_task NET-1` replacing the labels. |
| `get_task_done_relevant.sse` | `get_task NET-1` after the label, `claim_task` and `complete_task`. |
| `get_task_canceled.sse` | `get_task NET-2` after `update_task` with state `canceled`. |
| `get_task_missing.sse` | `get_task NET-99999`. |

## What the captures show

Every response, `initialize` included, is `text/event-stream`. The body
starts with a priming event (`data:` empty, an `id:` and `retry: 3000`),
then one `data:` line holding the JSON-RPC response, then an empty event.
The stream closes after the response. `notifications/initialized` returns
202 with an empty body.

A tool's result is in `result.structuredContent`, and the same JSON as a
string in `result.content[0].text`. A tool error is HTTP 200 with
`result.isError: true` and only `content[0].text`, e.g. `not found: task
"NET-99999"`; there is no `structuredContent` and no JSON-RPC `error`.

`create_task` returns the ack (`ref`, `state`, `priority`, `labels`,
`proposed`, ...), not the body. A trusted actor's task has the state asked
for and `proposed: false`. For a held actor the server's tool description
says the task is created with `proposed: true` in `backlog` whatever state
was asked for; that response is not captured (no held token existed). The
tests make it from `create_task.sse` by changing those two fields.

`get_task` returns `{task, latest_handoff, history}`. Labels in `task.labels`
are sorted. Completion is a `task_completed` event in `history` whose
`data` has `state` (`done`, or `review` if completed to review) and
`summary`; the event's `actor` is who completed it. Cancelling through
`update_task` records a `task_updated` event with `data.state.to:
"canceled"` and no summary.

The tests make the not-relevant and unlabelled completions from
`get_task_done_relevant.sse` by changing `task.labels` and the summary.
