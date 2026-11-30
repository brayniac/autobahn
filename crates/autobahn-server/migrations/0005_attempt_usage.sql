-- Usage extracted from the attempt's trajectory when it is recorded
-- (claude-stream-json and pi-session-jsonl). NULL when the attempt has no
-- trajectory, its format is not one of those, or the usage did not parse.
-- Kept for every customer, opted in or not; the columns hold counts and no
-- trajectory content.
ALTER TABLE attempts ADD COLUMN input_tokens       INTEGER;
ALTER TABLE attempts ADD COLUMN output_tokens      INTEGER;
ALTER TABLE attempts ADD COLUMN cache_read_tokens  INTEGER;
ALTER TABLE attempts ADD COLUMN cache_write_tokens INTEGER;
ALTER TABLE attempts ADD COLUMN turns              INTEGER;
-- Time spent in model API calls. Claude Code only; pi does not report it.
ALTER TABLE attempts ADD COLUMN api_ms             INTEGER;
-- Notional cost in USD as reported by the agent; not a charge for
-- subscription use.
ALTER TABLE attempts ADD COLUMN cost_usd           REAL;
