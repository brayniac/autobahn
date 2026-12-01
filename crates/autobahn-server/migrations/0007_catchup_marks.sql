-- The newest event id each actor has been shown by a catch-up over all its
-- visible projects without an explicit start time. The next such catch-up
-- returns events with a larger id.
CREATE TABLE catchup_marks (
    actor_id TEXT PRIMARY KEY REFERENCES actors(id),
    event_id INTEGER NOT NULL
);
