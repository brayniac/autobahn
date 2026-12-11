-- Subagent usage (AB-181). A Claude Code lead session's subagents (a
-- reviewer, a watcher, an Explore search) each write their own transcript,
-- <session id>/subagents/agent-<agent id>.jsonl. Each is a stream of its
-- own with its own mark, keyed by (session_id, agent_id).
--
-- lead_usage.agent_id: the subagent a window was read from; NULL for the
-- lead session's own transcript.
ALTER TABLE lead_usage ADD COLUMN agent_id TEXT;
DROP INDEX lead_usage_window;
CREATE UNIQUE INDEX lead_usage_window
    ON lead_usage (session_id, COALESCE(agent_id, ''), started_at, COALESCE(model, ''));

-- The part of a subagent's transcript a review's usage was read from: the
-- Unix-ms times of the first and last message counted. A review takes the
-- agent's messages after its previous review's usage_ended_at; recording it
-- deletes the agent's lead_usage windows inside its window, so a message is
-- counted on the review or as lead usage, never both. NULL for a review
-- recorded without a window.
ALTER TABLE reviews ADD COLUMN usage_session_id TEXT;
ALTER TABLE reviews ADD COLUMN usage_agent_id TEXT;
ALTER TABLE reviews ADD COLUMN usage_started_at INTEGER;
ALTER TABLE reviews ADD COLUMN usage_ended_at INTEGER;
CREATE INDEX reviews_usage_agent ON reviews (usage_session_id, usage_agent_id, usage_ended_at)
    WHERE usage_agent_id IS NOT NULL;
