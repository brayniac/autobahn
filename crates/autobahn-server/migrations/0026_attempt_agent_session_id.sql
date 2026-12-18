-- AB-1394: the agent's own conversation id for an attempt, so a later session
-- can resume it (`agy --conversation <id>`). For an agy worker it is the
-- `conversation_id` of the stream-json `init` event. The id alone: no
-- transcript content, so it is kept for every project, like job_id.
-- It is a column on attempts, not the handoff's or claim's agent.session_id,
-- because those carry the dispatch job id, which supervisor recovery and
-- attempt groups match on, and because one job writes one attempt but may
-- write several handoffs. NULL for attempts from a worker that reports no
-- id, from an older client, and from before this column.
ALTER TABLE attempts ADD COLUMN agent_session_id TEXT;
