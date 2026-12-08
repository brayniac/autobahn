-- Token accounting (AB-146).
--
-- One row per attempt whose trajectory had turns: the per-turn breakdown
-- (autobahn_types::turns::Breakdown) as JSON. It holds counts, tool names
-- and tool-result byte sizes, no trajectory content, so it is kept for every
-- project, opted in to training or not, like the usage columns of
-- `attempts`. About 200 bytes per turn.
CREATE TABLE attempt_turns (
    attempt_id TEXT PRIMARY KEY REFERENCES attempts(id),
    breakdown  TEXT NOT NULL
);

-- The reviewer's own usage, in the same shape as `attempts`. NULL when the
-- review was recorded without it.
ALTER TABLE reviews ADD COLUMN input_tokens       INTEGER;
ALTER TABLE reviews ADD COLUMN output_tokens      INTEGER;
ALTER TABLE reviews ADD COLUMN cache_read_tokens  INTEGER;
ALTER TABLE reviews ADD COLUMN cache_write_tokens INTEGER;
ALTER TABLE reviews ADD COLUMN turns              INTEGER;
ALTER TABLE reviews ADD COLUMN api_ms             INTEGER;
-- Notional cost in USD; not a charge for subscription use.
ALTER TABLE reviews ADD COLUMN cost_usd           REAL;
