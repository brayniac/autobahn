-- AB-82 (docs/inference-gateway.md, A3): which dispatch job produced an
-- attempt, and which models actually served it.
-- job_id: the dispatch job id as the dispatching session named it. NULL for
-- attempts recorded outside dispatch, and for attempts from a client that
-- predates this column.
-- served_models: the distinct responseModel values of the attempt's
-- trajectory, as bare model ids (the part after `<provider>/`), as a JSON
-- array. NULL when the client did not record them: an older client, a
-- trajectory it left out, or a format that does not report them. An empty
-- array means the trajectory reported none, i.e. every response named the
-- requested model. Kept for every customer, like the usage columns: the
-- values are model ids and counts, not trajectory content.
ALTER TABLE attempts ADD COLUMN job_id TEXT;
ALTER TABLE attempts ADD COLUMN served_models TEXT;
