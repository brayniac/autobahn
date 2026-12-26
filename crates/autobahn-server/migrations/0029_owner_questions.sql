-- Owner questions (AB-2529; design doc design/lead-sessions-in-tmux,
-- section 6). An unattended lead cannot ask the owner in its session, so it
-- files a structured question on a task with ask_owner; the owner answers it
-- in the web inbox or over MCP, and an answered, unapplied question is
-- lead_demand's owner_answered reason.
--
-- A question's public id is "<task ref>#q<number>", built from the task's
-- current reference when read, so a project rename or merge does not leave a
-- stale id behind. id here is an internal uuid.
--
-- state: open (asked), answered (answer set), applied (the lead or the
-- asking client acted on it), withdrawn (no longer matters). options is a
-- JSON array of {"id", "label", "detail"?}; recommendation and answer name
-- an option id, and answer may also be 'other', with answer_note.
-- applied_by is 'client' for a question the asking client applies itself;
-- client_id is the asking client's registry id.
CREATE TABLE owner_questions (
    id              TEXT PRIMARY KEY,
    task_id         TEXT NOT NULL REFERENCES tasks(id),
    number          INTEGER NOT NULL,
    asked_by        TEXT NOT NULL REFERENCES actors(id),
    asked_session   TEXT,
    question        TEXT NOT NULL,
    context         TEXT,
    options         TEXT NOT NULL,
    recommendation  TEXT NOT NULL,
    allow_other     INTEGER NOT NULL DEFAULT 1,
    applied_by      TEXT CHECK (applied_by IN ('client')),
    client_id       TEXT,
    state           TEXT NOT NULL DEFAULT 'open'
        CHECK (state IN ('open', 'answered', 'applied', 'withdrawn')),
    answer          TEXT,
    answer_note     TEXT,
    answered_by     TEXT REFERENCES actors(id),
    answered_at     INTEGER,
    applied_note    TEXT,
    applied_at      INTEGER,
    withdrawn_by    TEXT REFERENCES actors(id),
    withdrawn_note  TEXT,
    withdrawn_at    INTEGER,
    created_at      INTEGER NOT NULL,
    UNIQUE (task_id, number),
    CHECK (applied_by IS NULL OR client_id IS NOT NULL),
    CHECK ((state = 'open') = (answer IS NULL) OR state = 'withdrawn')
);
CREATE INDEX owner_questions_state ON owner_questions (state, task_id);

-- An answer token (kind 'answer') is a human user's token that the server
-- accepts only for answer_question and the reads the inbox needs. NULL for
-- every other token.
ALTER TABLE tokens ADD COLUMN kind TEXT CHECK (kind IN ('answer'));

-- Rollback without restoring a backup: stop autobahn-server, delete the
-- answer tokens, which the previous version would accept as full tokens,
-- drop the column, the index and the table, delete this migration's row
-- from _sqlx_migrations (version 29), then start the previous version. The
-- owner_* events stay. The statements are in CHANGELOG.md.
