# Finding the session id for `record_lead_usage`

Part of the `lead-resume` skill: what to do when a `record_lead_usage`
result note says the session it recorded looks wrong.

A call with no `session_id` records the session whose transcript holds
the call, found by the tool-use id Claude Code sends with it, so it follows
`/clear`; the result's `session_id` names the session recorded, and
`switched_from` names the one the client started with when they differ.
When the note says the call carried no tool-use id, or that no transcript
or several hold it, the client recorded the session it started with; if
the note also says nothing new and its `latest message at` time is before
this session's recent turns, that id is stale. Call it again with `session_id` set to the current
session's id. The id is the file name
(without `.jsonl`) of the transcript under
`<profile>/projects/<this directory's entry>/` that contains this call's
result note (grep the directory for the note's text), where `<profile>` is
`CLAUDE_CONFIG_DIR`, else `~/.claude`. Do not take the newest file: another
session open in the same directory may have written it. If no file or more
than one matches, ask the person for the session id.
