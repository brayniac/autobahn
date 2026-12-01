-- When each actor last ran a catch-up without an explicit start time. The
-- next such catch-up starts here.
CREATE TABLE catchup_marks (
    actor_id TEXT PRIMARY KEY REFERENCES actors(id),
    at       INTEGER NOT NULL
);
