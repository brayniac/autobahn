-- Per actor, the event id where its last catch-up over all visible projects
-- without since or after_event stopped: the newest id it read, or its last
-- returned id if truncated. The next such catch-up returns larger ids.
CREATE TABLE catchup_marks (
    actor_id TEXT PRIMARY KEY REFERENCES actors(id),
    event_id INTEGER NOT NULL
);
