//! SQLite storage for harvested papers and the harvest log.

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::Path;

use crate::oai::Record;
use crate::plan::{HarvestRow, alias};
use crate::write::{PaperRow, RecordRow};

pub const SCHEMA_VERSION: i64 = 13;

const SCHEMA: &str = r#"
CREATE TABLE papers (
    id                TEXT PRIMARY KEY,
    -- OAI datestamp: the day the record last changed (includes revisions).
    datestamp         TEXT NOT NULL,
    -- v1 posting time, RFC 3339 UTC. NULL for deleted records.
    submitted         TEXT,
    latest_version    TEXT,
    latest_posted     TEXT,
    primary_category  TEXT,
    title             TEXT,
    authors           TEXT,
    abstract          TEXT,
    comments          TEXT,
    license           TEXT,
    deleted           INTEGER NOT NULL DEFAULT 0,
    harvested_at      TEXT NOT NULL
);
CREATE INDEX papers_submitted ON papers (submitted);

CREATE TABLE paper_categories (
    paper_id   TEXT NOT NULL REFERENCES papers (id) ON DELETE CASCADE,
    category   TEXT NOT NULL,
    is_primary INTEGER NOT NULL,
    PRIMARY KEY (paper_id, category)
);
CREATE INDEX paper_categories_category ON paper_categories (category);

-- One row per (set, datestamp day) attempted, or recorded with attempts = 0
-- by a run that aborted before finishing a request for it
-- (Db::record_not_attempted). as_of is set only when the
-- last attempt reached the last page with every record parsed (or skipped
-- records were accepted).
CREATE TABLE harvests (
    set_spec     TEXT NOT NULL,
    day          TEXT NOT NULL,
    records      INTEGER NOT NULL,
    -- Oldest OAI-PMH responseDate among the pages of the last complete
    -- attempt: the time the stored data is current as of. Can be well before
    -- attempted_at, because the endpoint's CDN serves cached responses.
    as_of        TEXT,
    skipped      INTEGER NOT NULL DEFAULT 0,
    error        TEXT,
    -- Attempts so far. Each attempt varies the form of its request URLs
    -- (Harvester::token_url, first_page_query) to get past the CDN's cache.
    -- A run that retries a cached empty first page adds one per request.
    attempts     INTEGER NOT NULL DEFAULT 0,
    attempted_at TEXT NOT NULL,
    PRIMARY KEY (set_spec, day)
);
"#;

/// Tables added in schema version 4, for the PDF mirror. A version 3
/// database gets them in place.
const MIRROR_SCHEMA: &str = r#"
-- Paper PDFs listed in the GCS bucket (gcs.rs), every version, every
-- category: a month folder is listed whole.
CREATE TABLE IF NOT EXISTS gcs_objects (
    paper_id    TEXT NOT NULL,
    version     INTEGER NOT NULL,
    name        TEXT NOT NULL,
    size        INTEGER NOT NULL,
    md5         BLOB,
    generation  INTEGER NOT NULL,
    listed_at   TEXT NOT NULL,
    PRIMARY KEY (paper_id, version)
);
-- Range deletes of the objects under a listed prefix.
CREATE INDEX IF NOT EXISTS gcs_objects_name ON gcs_objects (name);

-- Bucket folders listed to the last page, and when.
CREATE TABLE IF NOT EXISTS gcs_prefixes (
    prefix     TEXT PRIMARY KEY,
    objects    INTEGER NOT NULL,
    listed_at  TEXT NOT NULL
);

-- PDFs stored in the mirror. path is relative to the mirror root.
CREATE TABLE IF NOT EXISTS pdfs (
    paper_id    TEXT NOT NULL,
    version     INTEGER NOT NULL,
    path        TEXT NOT NULL,
    size        INTEGER NOT NULL,
    md5         BLOB,
    generation  INTEGER NOT NULL,
    fetched_at  TEXT NOT NULL,
    PRIMARY KEY (paper_id, version)
);
"#;

/// Tables added in schema version 5, for text extracted from mirrored PDFs
/// (extract.rs). A version 3 or 4 database gets them in place.
const TEXT_SCHEMA: &str = r#"
-- One row per mirrored PDF version an extraction was attempted on, for the
-- generation of the PDF in pdfs at the time. status is 'ok' (path holds the
-- text), 'empty' (path holds the text, under 200 non-whitespace characters
-- per page) or 'failed' (error holds why; no file). path is relative to
-- the mirror root.
CREATE TABLE IF NOT EXISTS texts (
    paper_id      TEXT NOT NULL,
    version       INTEGER NOT NULL,
    generation    INTEGER NOT NULL,
    status        TEXT NOT NULL,
    path          TEXT,
    bytes         INTEGER,
    pages         INTEGER,
    error         TEXT,
    extractor     TEXT NOT NULL,
    extracted_at  TEXT NOT NULL,
    PRIMARY KEY (paper_id, version)
);
"#;

/// Tables added in schema version 6, for the matcher (judge.rs). Older
/// databases get them in place.
const JUDGE_SCHEMA: &str = r#"
-- One row per (paper, profile) verdict from one model and one prompt.
-- prompt is a hash of the request template (system prompt, reply schema,
-- user-message template, sampling settings), so an edited profile gets new
-- rows. matches is a JSON array of the profile's problem and implementation
-- names; secs is the request time.
CREATE TABLE IF NOT EXISTS judgements (
    paper_id   TEXT NOT NULL,
    profile    TEXT NOT NULL,
    model      TEXT NOT NULL,
    prompt     TEXT NOT NULL,
    verdict    TEXT NOT NULL,
    matches    TEXT NOT NULL,
    reason     TEXT NOT NULL,
    secs       REAL NOT NULL,
    judged_at  TEXT NOT NULL,
    PRIMARY KEY (paper_id, profile, model, prompt)
);
"#;

/// Table added in schema version 7, for the digest (digest.rs). Older
/// databases get it in place.
const DIGEST_SCHEMA: &str = r#"
-- One row per (paper, profile) pair a digest has reported: the verdict it
-- was reported at and the digest's name (its UTC date).
CREATE TABLE IF NOT EXISTS digested (
    paper_id  TEXT NOT NULL,
    profile   TEXT NOT NULL,
    verdict   TEXT NOT NULL,
    digest    TEXT NOT NULL,
    PRIMARY KEY (paper_id, profile)
);
"#;

/// Column added in schema version 8: the judge's one-sentence account of
/// what a paper does and where its mechanism acts. NULL for verdicts stored
/// before it was asked for.
const MECHANISM_SCHEMA: &str = "ALTER TABLE judgements ADD COLUMN mechanism TEXT;";

/// Added in schema version 9, for the metadata stream (stream.rs).
///
/// `papers.seq` orders rows by when this database last wrote them: every
/// insert into `papers`, and every update that does not itself set `seq`,
/// gives the row the next value of the counter in `papers_seq`. Triggers
/// assign it, so every write path does, including the stream consumer's.
/// Rows that exist when the migration runs are numbered 1, 2, ... in `id`
/// order. `papers` rows are never deleted (a deleted paper is a row with
/// `deleted = 1`); the counter keeps the sequence increasing even if one
/// were. SQLite runs one write transaction at a time, so every `seq` a
/// transaction assigns is greater than those of every transaction committed
/// before it: a reader that has seen `seq` N has seen every row committed
/// with a smaller `seq`.
///
/// `papers_seq.producer` is a random id made when the table is created. A
/// stream consumer stores it beside its cursor and refuses to continue if
/// it changes, which happens when the producer's database is created again
/// from nothing.
///
/// `stream_cursors` holds, per producer base URL, the producer's id and the
/// last `seq` of that producer's stream that this database has applied.
const SEQ_SCHEMA: &str = r#"
ALTER TABLE papers ADD COLUMN seq INTEGER;
WITH numbered AS (SELECT id, row_number() OVER (ORDER BY id) AS n FROM papers)
UPDATE papers SET seq = numbered.n FROM numbered WHERE papers.id = numbered.id;
CREATE UNIQUE INDEX papers_seq_index ON papers (seq);
CREATE TABLE papers_seq (value INTEGER NOT NULL, producer TEXT NOT NULL);
INSERT INTO papers_seq (value, producer) SELECT count(*), lower(hex(randomblob(16))) FROM papers;
CREATE TRIGGER papers_seq_insert AFTER INSERT ON papers
BEGIN
    UPDATE papers_seq SET value = value + 1;
    UPDATE papers SET seq = (SELECT value FROM papers_seq) WHERE id = NEW.id;
END;
CREATE TRIGGER papers_seq_update AFTER UPDATE ON papers WHEN NEW.seq IS OLD.seq
BEGIN
    UPDATE papers_seq SET value = value + 1;
    UPDATE papers SET seq = (SELECT value FROM papers_seq) WHERE id = NEW.id;
END;
CREATE TABLE stream_cursors (
    source     TEXT PRIMARY KEY,
    producer   TEXT NOT NULL,
    after      INTEGER NOT NULL,
    pulled_at  TEXT NOT NULL
);
"#;

/// Added in schema version 10, for harvesting a set as its subsets
/// (harvest.rs, `run_fetch`).
///
/// `harvest_subsets` has one row per (set, subset, datestamp day) attempted,
/// with the same columns and meaning as `harvests`. The set's own row in
/// `harvests` is written from them after each attempt at the day
/// (`plan::derive_set_day`): complete only when every subset is, with the
/// oldest subset `as_of`. `harvests` rows written before version 10, from
/// harvesting the set whole, are kept and read as before.
///
/// `oai_sets` holds the endpoint's last `ListSets` answer, per base URL.
const SUBSET_SCHEMA: &str = r#"
CREATE TABLE harvest_subsets (
    set_spec     TEXT NOT NULL,
    subset       TEXT NOT NULL,
    day          TEXT NOT NULL,
    records      INTEGER NOT NULL,
    as_of        TEXT,
    skipped      INTEGER NOT NULL DEFAULT 0,
    error        TEXT,
    attempts     INTEGER NOT NULL DEFAULT 0,
    attempted_at TEXT NOT NULL,
    PRIMARY KEY (set_spec, subset, day)
);
CREATE TABLE oai_sets (
    base_url   TEXT NOT NULL,
    set_spec   TEXT NOT NULL,
    listed_at  TEXT NOT NULL,
    PRIMARY KEY (base_url, set_spec)
);
"#;

/// Added in schema version 11, for posting flags as autobahn tasks and
/// reading the answers back (post.rs).
///
/// `posted` has one row per (paper, profile) pair posted as a task. `kind`
/// is `flag` (a posted flag), `sample` (a recall sample, not posted yet) or
/// `link:<profile>` (a flag whose task is `<profile>`'s row's task for the
/// same paper in the same project; its own `task_ref` stays NULL, and its
/// `verdict` is the pair's, written `weak` while a raise of the shared task
/// for it is pending). `verdict` is the verdict the task's priority was set
/// for: the verdict the task was created for (on recovery by search,
/// `strong` if the found task's priority is 2 or lower, else `weak`), and
/// `strong` once a weak flag that turned strong has had its raise done or
/// found not needed (the task already at 2 or lower, or not found).
/// `prompt` is the prompt hash of the judgement the task was created from,
/// by the instance's model under the profile's prompt at the time; a raise
/// does not change it. Rows written by 0.5.0 and earlier have the hash of the
/// pair's latest judgement, by any model, at the digested verdict. The row
/// is inserted with `task_ref` NULL before `create_task` and `task_ref` is
/// filled in after it, so a NULL `task_ref` on a `flag` row is a pair
/// whose task may or may not exist. It is also the row of a pair that
/// waits for another profile's `create_task` to show, and was not sent one
/// of its own.
///
/// `feedback` has one row per answer: from a task (`task_ref` set, `source`
/// the actor that accepted, declined, revised, completed or canceled it, or
/// `missing` for a task autobahn reports `not found`, `client` NULL; a
/// revision replaces the row's answer in place) or from the web
/// form (`source` = `web`, `task_ref` NULL, `client` the client address).
/// `answer` is `relevant`, `not-relevant` or `none`. A pair can have several
/// answers; a task has at most one.
const FEEDBACK_SCHEMA: &str = r#"
CREATE TABLE posted (
    paper_id   TEXT NOT NULL,
    profile    TEXT NOT NULL,
    task_ref   TEXT,
    kind       TEXT NOT NULL,
    verdict    TEXT NOT NULL,
    prompt     TEXT NOT NULL,
    posted_at  TEXT NOT NULL,
    PRIMARY KEY (paper_id, profile)
);
CREATE UNIQUE INDEX posted_task ON posted (task_ref);
CREATE TABLE feedback (
    paper_id     TEXT NOT NULL,
    profile      TEXT NOT NULL,
    source       TEXT NOT NULL,
    answer       TEXT NOT NULL,
    reason       TEXT,
    task_ref     TEXT,
    client       TEXT,
    answered_at  TEXT NOT NULL
);
CREATE INDEX feedback_pair ON feedback (paper_id, profile);
CREATE UNIQUE INDEX feedback_task ON feedback (task_ref);
"#;

/// Added in schema version 12, for tracking `judge`, `daily`, and `mirror`
/// runs and surfacing run progress and mirror targets in `GET /api/v1/runs`
/// (`runs.rs`, `docs/research-portal.md` Section 2.3). Additive table only.
const RUNS_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS runs (
    id          INTEGER PRIMARY KEY,
    kind        TEXT NOT NULL,
    started_at  TEXT NOT NULL,
    finished_at TEXT,
    updated_at  TEXT NOT NULL,
    done        INTEGER,
    total       INTEGER,
    url         TEXT,
    status      TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS runs_kind_id ON runs (kind, id DESC);
"#;

/// Added in schema version 13, for abstract search (`search.rs`,
/// `GET /api/v1/papers/search`): an FTS5 index over `papers.title` and
/// `papers.abstract`, and the triggers that keep it in step with `papers`.
///
/// The index is external-content (`content='papers'`): it stores the index
/// only, and `snippet()` reads the text from `papers` by rowid. `papers` has
/// a TEXT primary key, so its rowid is implicit; that is safe here because
/// no write path deletes and re-inserts a paper (every upsert is `ON
/// CONFLICT DO UPDATE`, rows are never deleted) and nothing runs `VACUUM`,
/// the one statement documented to renumber such rowids. If either changes,
/// run `INSERT INTO papers_fts (papers_fts) VALUES ('rebuild')` afterwards.
///
/// The update trigger fires only when the title or abstract changes, so the
/// `seq` triggers' own `UPDATE papers SET seq` and a harvest that restores
/// the same text do not rewrite the index. The migration fills the index
/// from every stored row in its own transaction (see the journal entry
/// `2026-12-31-researcher-paper-search-and-text.md` for its time and size).
///
/// The tokenizer stems English (`porter`) over `unicode61` with diacritics
/// removed, so `caching` finds `cache` and `Erdős` finds `Erdos`.
const PAPERS_FTS_SCHEMA: &str = r#"
CREATE VIRTUAL TABLE papers_fts USING fts5 (
    title,
    abstract,
    content = 'papers',
    content_rowid = 'rowid',
    tokenize = 'porter unicode61 remove_diacritics 2'
);
CREATE TRIGGER papers_fts_insert AFTER INSERT ON papers
BEGIN
    INSERT INTO papers_fts (rowid, title, abstract)
    VALUES (NEW.rowid, NEW.title, NEW.abstract);
END;
CREATE TRIGGER papers_fts_update AFTER UPDATE OF title, abstract ON papers
WHEN OLD.title IS NOT NEW.title OR OLD.abstract IS NOT NEW.abstract
BEGIN
    INSERT INTO papers_fts (papers_fts, rowid, title, abstract)
    VALUES ('delete', OLD.rowid, OLD.title, OLD.abstract);
    INSERT INTO papers_fts (rowid, title, abstract)
    VALUES (NEW.rowid, NEW.title, NEW.abstract);
END;
CREATE TRIGGER papers_fts_delete AFTER DELETE ON papers
BEGIN
    INSERT INTO papers_fts (papers_fts, rowid, title, abstract)
    VALUES ('delete', OLD.rowid, OLD.title, OLD.abstract);
END;
INSERT INTO papers_fts (papers_fts) VALUES ('rebuild');
"#;

/// The partial index `match post`'s candidate query uses
/// (`post::CANDIDATES`): one lookup per mapped profile by model, profile
/// and current prompt hash, over flagged rows only. It is not part of the
/// versioned schema: every [`Db::open`] that can write runs this statement
/// after the schema is current, so an existing index costs no write lock.
/// Building it holds the write lock while it reads all of `judgements`,
/// well under the 30 s a judge's write waits. If the build fails, open logs
/// a warning and carries on, `match post` warns and the same query scans
/// `judgements`. A 0.5.0 binary opening a database that has it works.
///
/// Measured on 2026-12-14 on a copy of the VM's database taken that day
/// (schema 11, 3.36 GB, 243,154 judgements, 1,449 of them flagged), on an
/// Apple M4 Max with a warm page cache, 5 runs each:
/// - building the index: 37 to 77 ms;
/// - [`post::CANDIDATES`] for the 14 mapped profiles, timed in sqlite3:
///   4.6 to 7.6 ms with the index, 0.62 to 1.25 s without it;
/// - a whole `match post --dry-run` (debug build), which also runs the
///   other-model count per profile: 0.06 s with the index, 1.75 to
///   2.62 s without it (5.45 s on the first, cold run).
///
/// With the index, `EXPLAIN QUERY PLAN` shows `SEARCH j USING INDEX
/// judgements_flags (model=? AND profile=? AND prompt=?)`. It is not a
/// covering index for that query: `judged_at` and the paper are read for
/// each flagged row it returns, a few hundred rows at most.
///
/// The spelling of the filter matters: the query must say
/// `verdict IN ('strong', 'weak')`, or SQLite does not use the index.
///
/// [`post::CANDIDATES`]: crate::post::CANDIDATES
pub const FLAGS_INDEX: &str = "CREATE INDEX IF NOT EXISTS judgements_flags ON judgements \
     (model, profile, prompt, paper_id, verdict) WHERE verdict IN ('strong', 'weak')";

/// Checkpoint the WAL and truncate it after the version 13 migration, whose
/// one transaction writes the whole `papers_fts` index (hundreds of MB) to
/// the WAL. Without this, the file keeps that size for as long as a
/// connection stays open, and `serve` keeps one open. Waits up to the busy
/// timeout for readers; a failure or a partial checkpoint is logged, not
/// returned: the file is only larger than it need be.
fn shrink_wal(conn: &Connection) {
    match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
        r.get::<_, i64>(0)
    }) {
        Ok(0) => {}
        Ok(_) => tracing::warn!("the WAL was not truncated after migrating: a reader held it"),
        Err(e) => tracing::warn!("truncating the WAL after migrating: {e}"),
    }
}

/// Create the `judgements_flags` index if the database lacks it and can be
/// written. A failure is logged, not returned: the index only affects speed.
fn create_flags_index(conn: &Connection) {
    let created = conn.is_readonly(rusqlite::MAIN_DB).and_then(|readonly| {
        if !readonly {
            conn.execute(FLAGS_INDEX, [])?;
        }
        Ok(())
    });
    if let Err(e) = created {
        tracing::warn!("creating the judgements_flags index: {e}");
    }
}

/// A live paper record to insert or update in `papers`, from RSS, Atom, or
/// another non-OAI source.
#[derive(Debug, Clone, PartialEq)]
pub struct PaperUpsert {
    pub id: String,
    pub datestamp: NaiveDate,
    pub submitted: Option<DateTime<Utc>>,
    /// When true, `submitted` is an approximation (such as an RSS `pubDate`
    /// used when Atom enrichment is unavailable). On conflict with an existing
    /// row, a non-null stored `submitted` is preserved instead of replaced.
    pub submitted_is_fallback: bool,
    pub latest_version: Option<String>,
    pub latest_posted: Option<DateTime<Utc>>,
    /// Categories in order; the first is stored as `primary_category` and
    /// marked `is_primary = 1` in `paper_categories`.
    pub categories: Vec<String>,
    pub title: String,
    pub authors: String,
    pub abstract_text: String,
    pub comments: Option<String>,
    pub license: Option<String>,
}

/// Where one harvest of a datestamp day is recorded: a set harvested whole
/// (a row in `harvests`), or one subset of a set harvested as its subsets
/// (a row in `harvest_subsets`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot<'a> {
    Set(&'a str),
    Subset { set: &'a str, subset: &'a str },
}

impl Slot<'_> {
    /// The OAI-PMH set requested.
    pub fn query_set(&self) -> &str {
        match self {
            Slot::Set(s) => s,
            Slot::Subset { subset, .. } => subset,
        }
    }
}

pub struct Db {
    pub(crate) conn: Connection,
}

impl Db {
    /// Whether the database has the `judgements_flags` index
    /// ([`FLAGS_INDEX`]).
    pub fn has_flags_index(&self) -> Result<bool> {
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master
                            WHERE type = 'index' AND name = 'judgements_flags')",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn open(path: &Path) -> Result<Self> {
        let conn = Connection::open(path).with_context(|| format!("opening {}", path.display()))?;
        Self::init(conn)
    }

    /// Wait up to `timeout` for a locked database, in place of the 30
    /// seconds [`Db::open`] sets. Tests of a held lock shorten it.
    pub fn set_busy_timeout(&self, timeout: std::time::Duration) -> Result<()> {
        Ok(self.conn.busy_timeout(timeout)?)
    }

    /// Wrap a connection opened read-only by `serve`, without the schema
    /// check and migration of [`Db::open`]; the caller has checked the
    /// version.
    pub(crate) fn from_read_only(conn: Connection) -> Self {
        Self { conn }
    }

    pub fn open_in_memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        let mut version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version == 0 {
            let tables: i64 = conn.query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table'",
                [],
                |r| r.get(0),
            )?;
            if tables > 0 {
                anyhow::bail!(
                    "database has tables but no researcher schema version; is it another program's file?"
                );
            }
        }
        // Another process may hold the write lock: a harvest during a mirror
        // run, or the reverse. Writers wait up to 30 s (rusqlite's default is
        // 5 s). Transactions that write start with BEGIN IMMEDIATE: SQLite
        // does not wait when a transaction that has read tries to start
        // writing, and returns "database is locked" at once.
        conn.busy_timeout(std::time::Duration::from_secs(30))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let migrating = matches!(version, 0 | 3..=12);
        if migrating {
            // Read the version again under the write lock: another process
            // may have migrated since the read above, and ALTER TABLE ADD
            // COLUMN fails if it runs twice. An error below drops the
            // connection, which rolls the transaction back.
            conn.execute_batch("BEGIN IMMEDIATE")?;
            version = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        }
        match version {
            0 => conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            3 => conn.execute_batch(&format!(
                "{MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            4 => conn.execute_batch(&format!(
                "{TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            5 => conn.execute_batch(&format!(
                "{JUDGE_SCHEMA} {DIGEST_SCHEMA} {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            6 => conn.execute_batch(&format!(
                "{DIGEST_SCHEMA} {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            7 => conn.execute_batch(&format!(
                "{MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} \
                 PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            8 => conn.execute_batch(&format!(
                "{SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            9 => conn.execute_batch(&format!(
                "{SUBSET_SCHEMA} {FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            10 => conn.execute_batch(&format!(
                "{FEEDBACK_SCHEMA} {RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            11 => conn.execute_batch(&format!(
                "{RUNS_SCHEMA} {PAPERS_FTS_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            12 => conn.execute_batch(&format!(
                "{PAPERS_FTS_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))?,
            SCHEMA_VERSION => {}
            v @ (1 | 2) => anyhow::bail!(
                "database schema version {v} is from an earlier build of researcher; \
                 delete the file and run fetch again"
            ),
            v => anyhow::bail!(
                "database schema version {v} is newer than this binary ({SCHEMA_VERSION})"
            ),
        }
        if migrating {
            conn.execute_batch("COMMIT")?;
        }
        if (3..=12).contains(&version) {
            shrink_wal(&conn);
        }
        create_flags_index(&conn);
        Ok(Self { conn })
    }

    /// Insert or replace a page of records in one transaction.
    ///
    /// A record whose datestamp is older than the stored one is ignored, so
    /// a stale cached page cannot overwrite newer metadata.
    pub fn upsert_records(&mut self, records: &[Record], now: DateTime<Utc>) -> Result<()> {
        let rows: Vec<RecordRow> = records.iter().map(RecordRow::from).collect();
        self.upsert_record_rows(&rows, now)
    }

    /// [`Db::upsert_records`] of rows already in their wire form: one
    /// transaction, as `papers.upsert_records` writes in `serve`.
    pub fn upsert_record_rows(&mut self, rows: &[RecordRow], now: DateTime<Utc>) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        upsert_record_rows(&tx, rows, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Insert or update non-OAI paper records (RSS, Atom) in one transaction.
    /// See [`upsert_paper_rows`].
    pub fn upsert_papers(&mut self, papers: &[PaperUpsert], now: DateTime<Utc>) -> Result<()> {
        let rows: Vec<PaperRow> = papers.iter().map(PaperRow::from).collect();
        self.upsert_paper_rows(&rows, now)
    }

    /// [`Db::upsert_papers`] of rows already in their wire form: one
    /// transaction, as `papers.upsert` writes in `serve`.
    pub fn upsert_paper_rows(&mut self, rows: &[PaperRow], now: DateTime<Utc>) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        upsert_paper_rows(&tx, rows, now)?;
        tx.commit()?;
        Ok(())
    }

    /// The stored harvest state of `(set_spec, day)`.
    pub fn harvest_row(&self, set_spec: &str, day: NaiveDate) -> Result<Option<HarvestRow>> {
        self.slot_row(Slot::Set(set_spec), day)
    }

    /// The stored harvest state of `slot` on `day`.
    pub fn slot_row(&self, slot: Slot, day: NaiveDate) -> Result<Option<HarvestRow>> {
        let rows = match slot {
            Slot::Set(set) => self.harvest_rows(
                "harvests WHERE set_spec = ?1 AND day = ?2",
                params![set, day.to_string()],
            )?,
            Slot::Subset { set, subset } => self.harvest_rows(
                "harvest_subsets WHERE set_spec = ?1 AND subset = ?2 AND day = ?3",
                params![set, subset, day.to_string()],
            )?,
        };
        Ok(rows.into_iter().next().map(|(_, r)| r))
    }

    /// Every stored harvest of `set_spec`, complete or not, by day.
    pub fn harvests(&self, set_spec: &str) -> Result<Vec<HarvestRow>> {
        Ok(self
            .harvest_rows(
                "harvests WHERE set_spec = ?1 ORDER BY day",
                params![set_spec],
            )?
            .into_iter()
            .map(|(_, r)| r)
            .collect())
    }

    /// The stored subset harvests of `set_spec` on `day`, by subset.
    pub fn subset_rows(
        &self,
        set_spec: &str,
        day: NaiveDate,
    ) -> Result<BTreeMap<String, HarvestRow>> {
        Ok(self
            .harvest_rows(
                "harvest_subsets WHERE set_spec = ?1 AND day = ?2",
                params![set_spec, day.to_string()],
            )?
            .into_iter()
            .collect())
    }

    /// Rows of `harvests` or `harvest_subsets` (`from` names the table and
    /// the filter), each with its `subset` (empty for `harvests`).
    fn harvest_rows(
        &self,
        from: &str,
        args: impl rusqlite::Params,
    ) -> Result<Vec<(String, HarvestRow)>> {
        let subset = if from.starts_with("harvest_subsets ") {
            "subset"
        } else {
            "''"
        };
        let mut stmt = self.conn.prepare(&format!(
            "SELECT day, records, as_of, skipped, error, attempts, {subset} FROM {from}"
        ))?;
        let raw = stmt
            .query_map(args, |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, i64>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.into_iter()
            .map(|(day, records, as_of, skipped, error, attempts, subset)| {
                Ok((
                    subset,
                    HarvestRow {
                        day: NaiveDate::parse_from_str(&day, "%Y-%m-%d")?,
                        records,
                        as_of: as_of.as_deref().map(parse_rfc3339).transpose()?,
                        skipped,
                        error,
                        attempts,
                    },
                ))
            })
            .collect()
    }

    /// Sets with at least one attempted day in `harvests`. Subsets of a set
    /// harvested as its subsets are not among them, and neither are rows
    /// written by [`Db::record_not_attempted`].
    pub fn harvested_sets(&self) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT DISTINCT set_spec FROM harvests WHERE attempts > 0 ORDER BY set_spec",
        )?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// For every one of `sets` on every one of `days` that has no row in
    /// `harvests`, write one with no records, `error`, and zero attempts.
    /// Existing rows are not changed. [`crate::plan::day_state`] reads such a
    /// row as a day never attempted; its only effect is that the next
    /// `fetch`'s default `--from` reaches the day.
    pub fn record_not_attempted(
        &mut self,
        sets: &[String],
        days: &[NaiveDate],
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        record_not_attempted(&tx, sets, days, error, now)?;
        tx.commit()?;
        Ok(())
    }

    /// Record a complete harvest of `(set_spec, day)`.
    pub fn record_harvest(
        &self,
        set_spec: &str,
        day: NaiveDate,
        records: usize,
        skipped: usize,
        as_of: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_harvest(
            Slot::Set(set_spec),
            day,
            records,
            skipped,
            Some(as_of),
            None,
            now,
        )
    }

    /// Record an attempt at `(set_spec, day)` that did not complete. Any
    /// earlier complete state of the day is replaced.
    pub fn record_incomplete(
        &self,
        set_spec: &str,
        day: NaiveDate,
        records: usize,
        skipped: usize,
        error: &str,
        now: DateTime<Utc>,
    ) -> Result<()> {
        self.put_harvest(
            Slot::Set(set_spec),
            day,
            records,
            skipped,
            None,
            Some(error),
            now,
        )
    }

    /// Record an attempt at `slot` on `day`: complete when `as_of` is set,
    /// otherwise incomplete with `error`. Adds one to the slot's attempts.
    #[allow(clippy::too_many_arguments)]
    pub fn put_harvest(
        &self,
        slot: Slot,
        day: NaiveDate,
        records: usize,
        skipped: usize,
        as_of: Option<DateTime<Utc>>,
        error: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        // An explicit transaction, so a failed commit is an error. In
        // autocommit, `INSERT ... RETURNING` read with `query_row` commits
        // when the statement is reset, and rusqlite drops that reset's error.
        let tx = self.conn.unchecked_transaction()?;
        put_harvest(&tx, slot, day, records, skipped, as_of, error, now)?;
        tx.commit()?;
        Ok(())
    }

    /// The sets `base_url` listed in its last stored `ListSets` answer, and
    /// when that answer was stored.
    pub fn listed_sets(&self, base_url: &str) -> Result<Option<(Vec<String>, DateTime<Utc>)>> {
        let mut stmt = self.conn.prepare(
            "SELECT set_spec, listed_at FROM oai_sets WHERE base_url = ?1 ORDER BY set_spec",
        )?;
        let rows = stmt
            .query_map([base_url], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let Some((_, listed_at)) = rows.first() else {
            return Ok(None);
        };
        let listed_at = parse_rfc3339(listed_at)?;
        Ok(Some((
            rows.into_iter().map(|(s, _)| s).collect(),
            listed_at,
        )))
    }

    /// Replace the stored `ListSets` answer of `base_url`.
    pub fn store_listed_sets(
        &mut self,
        base_url: &str,
        sets: &[String],
        now: DateTime<Utc>,
    ) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        replace_listed_sets(&tx, base_url, sets, now)?;
        tx.commit()?;
        Ok(())
    }

    /// New submissions per (v1 UTC day, category) in `[from, until]`.
    /// With `primary_only`, a paper counts only under its primary category;
    /// otherwise under every category it is listed in (cross-lists too).
    pub fn submissions_per_day(
        &self,
        from: NaiveDate,
        until: NaiveDate,
        categories: &[String],
        primary_only: bool,
    ) -> Result<Vec<(NaiveDate, String, i64)>> {
        let mut sql = String::from(
            "SELECT substr(p.submitted, 1, 10) AS day, c.category, count(*)
             FROM papers p JOIN paper_categories c ON c.paper_id = p.id
             WHERE p.deleted = 0 AND p.submitted IS NOT NULL
               AND substr(p.submitted, 1, 10) BETWEEN ?1 AND ?2",
        );
        if primary_only {
            sql.push_str(" AND c.is_primary = 1");
        }
        sql.push_str(" GROUP BY day, c.category ORDER BY day, c.category");
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![from.to_string(), until.to_string()], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .filter(|(_, c, _)| categories.is_empty() || categories.contains(c))
            .map(|(d, c, n)| Ok((NaiveDate::parse_from_str(&d, "%Y-%m-%d")?, c, n)))
            .collect()
    }

    /// Every category that has at least one paper.
    pub fn categories(&self) -> Result<Vec<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT category FROM paper_categories ORDER BY category")?;
        Ok(stmt
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn paper_count(&self) -> Result<i64> {
        Ok(self
            .conn
            .query_row("SELECT count(*) FROM papers WHERE deleted = 0", [], |r| {
                r.get(0)
            })?)
    }
}

/// Insert or replace `rows` on `conn`, in the caller's transaction: the
/// SQL of `papers.upsert_records`, for `serve` and the direct path. A row
/// whose datestamp is older than the stored one is ignored. A deleted row
/// keeps the stored metadata and is marked deleted.
pub(crate) fn upsert_record_rows(
    conn: &Connection,
    rows: &[RecordRow],
    now: DateTime<Utc>,
) -> Result<()> {
    let now = rfc3339(now);
    let mut put = conn.prepare_cached(
        "INSERT INTO papers (id, datestamp, submitted, latest_version, latest_posted,
             primary_category, title, authors, abstract, comments, license, deleted, harvested_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)
         ON CONFLICT (id) DO UPDATE SET
             datestamp = excluded.datestamp, submitted = excluded.submitted,
             latest_version = excluded.latest_version, latest_posted = excluded.latest_posted,
             primary_category = excluded.primary_category, title = excluded.title,
             authors = excluded.authors, abstract = excluded.abstract,
             comments = excluded.comments, license = excluded.license,
             deleted = excluded.deleted, harvested_at = excluded.harvested_at",
    )?;
    let mut stored = conn.prepare_cached("SELECT datestamp FROM papers WHERE id = ?1")?;
    let mut clear = conn.prepare_cached("DELETE FROM paper_categories WHERE paper_id = ?1")?;
    let mut cat = conn.prepare_cached(
        "INSERT OR IGNORE INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
    )?;
    for r in rows {
        let existing: Option<String> = stored
            .query_row(params![r.id], |row| row.get(0))
            .optional()?;
        if existing.is_some_and(|e| e > r.datestamp) {
            continue;
        }
        if r.deleted {
            // Deleted: keep whatever metadata we had, mark it.
            conn.execute(
                "INSERT INTO papers (id, datestamp, deleted, harvested_at) VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT (id) DO UPDATE SET datestamp = excluded.datestamp,
                     deleted = 1, harvested_at = excluded.harvested_at",
                params![r.id, r.datestamp, now],
            )?;
            continue;
        }
        put.execute(params![
            r.id,
            r.datestamp,
            r.submitted,
            r.latest_version,
            r.latest_posted,
            r.categories.first(),
            r.title,
            r.authors,
            r.abstract_text,
            r.comments,
            r.license,
            0,
            now,
        ])?;
        clear.execute(params![r.id])?;
        for (i, c) in r.categories.iter().enumerate() {
            cat.execute(params![r.id, c, i == 0])?;
            if let Some(a) = alias(c) {
                cat.execute(params![r.id, a, i == 0])?;
            }
        }
    }
    Ok(())
}

impl From<&Record> for RecordRow {
    fn from(r: &Record) -> Self {
        let m = r.metadata.as_ref();
        let latest = m.and_then(|m| m.versions.last());
        RecordRow {
            id: r.id.clone(),
            datestamp: r.datestamp.to_string(),
            deleted: m.is_none(),
            submitted: m.and_then(|m| m.submitted()).map(rfc3339),
            latest_version: latest.map(|v| v.label.clone()),
            latest_posted: latest.map(|v| rfc3339(v.date)),
            title: m.map(|m| m.title.clone()),
            authors: m.map(|m| m.authors.clone()),
            abstract_text: m.map(|m| m.abstract_text.clone()),
            comments: m.and_then(|m| m.comments.clone()),
            license: m.and_then(|m| m.license.clone()),
            categories: m.map(|m| m.categories.clone()).unwrap_or_default(),
        }
    }
}

/// Insert or update non-OAI paper rows (RSS, Atom) on `conn`, in the
/// caller's transaction: the SQL of `papers.upsert`, for `serve` and the
/// direct path.
///
/// Non-destructive on conflict: existing non-null `license`, `submitted`,
/// `comments`, `latest_version`, `latest_posted`, and `primary_category`
/// values are preserved via `COALESCE` so a richer OAI-PMH row is never
/// downgraded to `NULL`. When `submitted_is_fallback` is set, an existing
/// non-null `submitted` or `latest_posted` wins over the fallback value so
/// an RSS-only fallback never clobbers an authoritative timestamp while
/// still populating `submitted` on a newly inserted paper.
///
/// A record whose datestamp is older than the stored one is ignored, so a
/// stale feed cannot overwrite newer metadata.
pub(crate) fn upsert_paper_rows(
    conn: &Connection,
    rows: &[PaperRow],
    now: DateTime<Utc>,
) -> Result<()> {
    let now = rfc3339(now);
    let mut put_authoritative = conn.prepare_cached(
        "INSERT INTO papers (id, datestamp, submitted, latest_version, latest_posted,
             primary_category, title, authors, abstract, comments, license, deleted, harvested_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12)
         ON CONFLICT (id) DO UPDATE SET
             datestamp = excluded.datestamp,
             submitted = COALESCE(excluded.submitted, papers.submitted),
             latest_version = COALESCE(excluded.latest_version, papers.latest_version),
             latest_posted = COALESCE(excluded.latest_posted, papers.latest_posted),
             primary_category = COALESCE(excluded.primary_category, papers.primary_category),
             title = excluded.title,
             authors = excluded.authors,
             abstract = excluded.abstract,
             comments = COALESCE(excluded.comments, papers.comments),
             license = COALESCE(excluded.license, papers.license),
             deleted = 0,
             harvested_at = excluded.harvested_at",
    )?;
    let mut put_fallback = conn.prepare_cached(
        "INSERT INTO papers (id, datestamp, submitted, latest_version, latest_posted,
             primary_category, title, authors, abstract, comments, license, deleted, harvested_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0, ?12)
         ON CONFLICT (id) DO UPDATE SET
             datestamp = excluded.datestamp,
             submitted = COALESCE(papers.submitted, excluded.submitted),
             latest_version = COALESCE(excluded.latest_version, papers.latest_version),
             latest_posted = COALESCE(papers.latest_posted, excluded.latest_posted),
             primary_category = COALESCE(excluded.primary_category, papers.primary_category),
             title = excluded.title,
             authors = excluded.authors,
             abstract = excluded.abstract,
             comments = COALESCE(excluded.comments, papers.comments),
             license = COALESCE(excluded.license, papers.license),
             deleted = 0,
             harvested_at = excluded.harvested_at",
    )?;
    let mut stored = conn.prepare_cached("SELECT datestamp FROM papers WHERE id = ?1")?;
    let mut clear = conn.prepare_cached("DELETE FROM paper_categories WHERE paper_id = ?1")?;
    let mut cat = conn.prepare_cached(
        "INSERT OR IGNORE INTO paper_categories (paper_id, category, is_primary) VALUES (?1, ?2, ?3)",
    )?;
    for p in rows {
        let existing: Option<String> = stored
            .query_row(params![p.id], |row| row.get(0))
            .optional()?;
        if existing.is_some_and(|e| e > p.datestamp) {
            continue;
        }
        let stmt = if p.submitted_is_fallback {
            &mut put_fallback
        } else {
            &mut put_authoritative
        };
        stmt.execute(params![
            p.id,
            p.datestamp,
            p.submitted,
            p.latest_version,
            p.latest_posted,
            p.categories.first(),
            p.title,
            p.authors,
            p.abstract_text,
            p.comments,
            p.license,
            now,
        ])?;
        if !p.categories.is_empty() {
            clear.execute(params![p.id])?;
            for (i, c) in p.categories.iter().enumerate() {
                cat.execute(params![p.id, c, i == 0])?;
                if let Some(a) = alias(c) {
                    cat.execute(params![p.id, a, i == 0])?;
                }
            }
        }
    }
    Ok(())
}

impl From<&PaperUpsert> for PaperRow {
    fn from(p: &PaperUpsert) -> Self {
        PaperRow {
            id: p.id.clone(),
            datestamp: p.datestamp.to_string(),
            submitted: p.submitted.map(rfc3339),
            submitted_is_fallback: p.submitted_is_fallback,
            latest_version: p.latest_version.clone(),
            latest_posted: p.latest_posted.map(rfc3339),
            categories: p.categories.clone(),
            title: p.title.clone(),
            authors: p.authors.clone(),
            abstract_text: p.abstract_text.clone(),
            comments: p.comments.clone(),
            license: p.license.clone(),
        }
    }
}

/// Record an attempt at `slot` on `day` on `conn`: the SQL of
/// `harvests.put`, for `serve` and the direct path. Complete when `as_of`
/// is set, otherwise incomplete with `error`. Adds one to the slot's
/// attempts and returns the count after the write.
#[allow(clippy::too_many_arguments)]
pub(crate) fn put_harvest(
    conn: &Connection,
    slot: Slot,
    day: NaiveDate,
    records: usize,
    skipped: usize,
    as_of: Option<DateTime<Utc>>,
    error: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64> {
    let (set, subset) = match slot {
        Slot::Set(set) => (set, None),
        Slot::Subset { set, subset } => (set, Some(subset)),
    };
    let values = params![
        set,
        day.to_string(),
        records as i64,
        as_of.map(rfc3339),
        skipped as i64,
        error,
        rfc3339(now),
        subset
    ];
    let sql = if subset.is_some() {
        "INSERT INTO harvest_subsets (set_spec, day, records, as_of, skipped, error, attempts, attempted_at, subset)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8)
         ON CONFLICT (set_spec, subset, day) DO UPDATE SET records = excluded.records,
             as_of = excluded.as_of, skipped = excluded.skipped, error = excluded.error,
             attempts = harvest_subsets.attempts + 1, attempted_at = excluded.attempted_at
         RETURNING attempts"
    } else {
        "INSERT INTO harvests (set_spec, day, records, as_of, skipped, error, attempts, attempted_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7)
         ON CONFLICT (set_spec, day) DO UPDATE SET records = excluded.records,
             as_of = excluded.as_of, skipped = excluded.skipped, error = excluded.error,
             attempts = harvests.attempts + 1, attempted_at = excluded.attempted_at
         RETURNING attempts"
    };
    let attempts = if subset.is_some() {
        conn.query_row(sql, values, |r| r.get(0))?
    } else {
        conn.query_row(sql, &values[..7], |r| r.get(0))?
    };
    Ok(attempts)
}

/// For every one of `sets` on every one of `days` with no row in
/// `harvests`, write one with no records, `error` and zero attempts, on
/// `conn`: the SQL of `harvests.not_attempted`. Returns the rows inserted.
pub(crate) fn record_not_attempted(
    conn: &Connection,
    sets: &[String],
    days: &[NaiveDate],
    error: &str,
    now: DateTime<Utc>,
) -> Result<usize> {
    let mut stmt = conn.prepare(
        "INSERT INTO harvests (set_spec, day, records, error, attempts, attempted_at)
         VALUES (?1, ?2, 0, ?3, 0, ?4)
         ON CONFLICT (set_spec, day) DO NOTHING",
    )?;
    let mut inserted = 0;
    for day in days {
        for set in sets {
            inserted += stmt.execute(params![set, day.to_string(), error, rfc3339(now)])?;
        }
    }
    Ok(inserted)
}

/// Replace the stored `ListSets` answer of `base_url` on `conn`, in the
/// caller's transaction: the SQL of `oai_sets.replace`.
pub(crate) fn replace_listed_sets(
    conn: &Connection,
    base_url: &str,
    sets: &[String],
    now: DateTime<Utc>,
) -> Result<()> {
    conn.execute("DELETE FROM oai_sets WHERE base_url = ?1", [base_url])?;
    for s in sets {
        conn.execute(
            "INSERT OR IGNORE INTO oai_sets (base_url, set_spec, listed_at) VALUES (?1, ?2, ?3)",
            params![base_url, s, rfc3339(now)],
        )?;
    }
    Ok(())
}

fn parse_rfc3339(s: &str) -> Result<DateTime<Utc>> {
    Ok(DateTime::parse_from_rfc3339(s)?.with_timezone(&Utc))
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tables(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn has_mechanism_column(conn: &Connection) {
        let n: i64 = conn
            .query_row(
                "SELECT count(*) FROM pragma_table_info('judgements') WHERE name = 'mechanism'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1, "judgements has no mechanism column");
    }

    fn has_flags_index(conn: &Connection) -> bool {
        conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master
                            WHERE type = 'index' AND name = 'judgements_flags')",
            [],
            |r| r.get(0),
        )
        .unwrap()
    }

    /// Run `f` and return its result with what it logged on this thread.
    fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Log(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(move || writer.clone())
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        (out, text)
    }

    /// A database at the current schema with no `judgements_flags` index,
    /// as 0.5.0 wrote it.
    fn without_flags_index(path: &Path) {
        let db = Db::open(path).unwrap();
        db.conn.execute("DROP INDEX judgements_flags", []).unwrap();
        assert!(!has_flags_index(&db.conn));
    }

    #[test]
    fn a_fresh_database_has_the_flags_index() {
        let dir = tempfile::tempdir().unwrap();
        let db = Db::open(&dir.path().join("new.db")).unwrap();
        assert!(has_flags_index(&db.conn));
    }

    #[test]
    fn a_current_database_without_the_flags_index_gains_it_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.db");
        without_flags_index(&path);
        let db = Db::open(&path).unwrap();
        assert!(has_flags_index(&db.conn));
    }

    // With the index there, the statement must not wait for the write lock:
    // a judge or a harvest may hold it.
    #[test]
    fn open_with_the_flags_index_does_not_wait_for_a_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("busy.db");
        Db::open(&path).unwrap();
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let start = std::time::Instant::now();
        let (db, log) = logged(|| Db::open(&path));
        let db = db.unwrap();
        assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
        assert!(has_flags_index(&db.conn));
        assert_eq!(log, "");
    }

    #[test]
    fn a_read_only_database_is_not_given_the_flags_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ro.db");
        without_flags_index(&path);
        let conn =
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let (db, log) = logged(|| Db::init(conn));
        assert!(!has_flags_index(&db.unwrap().conn));
        assert_eq!(log, "", "no attempt, so nothing to warn about");
    }

    // `serve` wraps its connection with from_read_only.
    #[test]
    fn serve_does_not_try_to_create_the_flags_index() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("serve.db");
        without_flags_index(&path);
        let (db, log) =
            logged(|| Db::from_read_only(crate::stream::open_read_only(&path).unwrap()));
        assert!(!has_flags_index(&db.conn));
        assert_eq!(log, "");
    }

    // A table of the index's name makes the statement fail.
    #[test]
    fn a_failed_flags_index_build_does_not_fail_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fail.db");
        without_flags_index(&path);
        Connection::open(&path)
            .unwrap()
            .execute("CREATE TABLE judgements_flags (x)", [])
            .unwrap();
        let (db, log) = logged(|| Db::open(&path));
        assert!(!has_flags_index(&db.unwrap().conn));
        assert!(log.contains("creating the judgements_flags index"), "{log}");
    }

    #[test]
    fn version_3_gains_the_mirror_and_text_tables_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        {
            // A version 3 database: the base schema only, with a paper.
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!("{SCHEMA} PRAGMA user_version = 3;"))
                .unwrap();
            conn.execute(
                "INSERT INTO papers (id, datestamp, harvested_at) VALUES ('2611.00001', '2026-12-01', 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        has_mechanism_column(&db.conn);
        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let t = tables(&db.conn);
        for want in [
            "gcs_objects",
            "gcs_prefixes",
            "pdfs",
            "texts",
            "judgements",
            "digested",
            "papers",
        ] {
            assert!(t.iter().any(|n| n == want), "{want} missing from {t:?}");
        }
        assert_eq!(db.paper_count().unwrap(), 1, "existing data kept");
        drop(db);
        // Opening again is a no-op.
        Db::open(&path).unwrap();
    }

    #[test]
    fn version_4_gains_the_text_table_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v4.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} PRAGMA user_version = 4;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO pdfs VALUES ('2611.00001', 1, 'p', 1, NULL, 1, 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        has_mechanism_column(&db.conn);
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "texts"), "{t:?}");
        assert!(t.iter().any(|n| n == "judgements"), "{t:?}");
        let pdfs: i64 = db
            .conn
            .query_row("SELECT count(*) FROM pdfs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(pdfs, 1, "existing mirror data kept");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    #[test]
    fn version_5_gains_the_judgements_table_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v5.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} PRAGMA user_version = 5;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO texts VALUES ('2611.00001', 1, 1, 'ok', 'p', 1, 1, NULL, 'x', 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        has_mechanism_column(&db.conn);
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "judgements"), "{t:?}");
        let texts: i64 = db
            .conn
            .query_row("SELECT count(*) FROM texts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(texts, 1, "existing text rows kept");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    #[test]
    fn version_6_gains_the_digested_table_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v6.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} PRAGMA user_version = 6;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO judgements VALUES ('2611.00001', 'p', 'm', 'h', 'weak', '[]', 'r', 1, 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        has_mechanism_column(&db.conn);
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "digested"), "{t:?}");
        let judged: i64 = db
            .conn
            .query_row("SELECT count(*) FROM judgements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(judged, 1, "existing verdicts kept");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    #[test]
    fn version_7_gains_the_mechanism_column_in_place() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v7.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 PRAGMA user_version = 7;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO judgements VALUES ('2611.00001', 'p', 'm', 'h', 'weak', '[]', 'r', 1, 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let old: Option<String> = db
            .conn
            .query_row("SELECT mechanism FROM judgements", [], |r| r.get(0))
            .unwrap();
        assert_eq!(old, None, "existing verdict kept, with no mechanism");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    fn seqs(conn: &Connection) -> Vec<(String, Option<i64>)> {
        let mut stmt = conn
            .prepare("SELECT id, seq FROM papers ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// A version 9 database keeps its whole-set harvest rows unchanged and
    /// gains the subset tables.
    #[test]
    fn version_9_keeps_harvests_and_gains_subset_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v9.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 {MECHANISM_SCHEMA} {SEQ_SCHEMA} PRAGMA user_version = 9;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO harvests (set_spec, day, records, as_of, skipped, attempts, attempted_at)
                 VALUES ('cs', '2026-11-02', 1500, '2026-11-09T00:00:00Z', 0, 2, 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let day = NaiveDate::from_ymd_opt(2026, 11, 2).unwrap();
        let row = db.harvest_row("cs", day).unwrap().unwrap();
        assert_eq!((row.records, row.attempts), (1500, 2));
        assert_eq!(
            row.as_of,
            Some(parse_rfc3339("2026-11-09T00:00:00Z").unwrap())
        );
        assert!(db.subset_rows("cs", day).unwrap().is_empty());
        assert_eq!(db.harvested_sets().unwrap(), ["cs"]);
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "harvest_subsets"), "{t:?}");
        assert!(t.iter().any(|n| n == "oai_sets"), "{t:?}");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    /// A version 10 database keeps its rows and gains the posting tables.
    #[test]
    fn version_10_gains_the_posted_and_feedback_tables() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v10.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} PRAGMA user_version = 10;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO digested VALUES ('2612.00001', 'p', 'weak', '2026-12-10')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "posted"), "{t:?}");
        assert!(t.iter().any(|n| n == "feedback"), "{t:?}");
        let digested: i64 = db
            .conn
            .query_row("SELECT count(*) FROM digested", [], |r| r.get(0))
            .unwrap();
        assert_eq!(digested, 1, "existing rows kept");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    /// A version 11 database keeps its rows and gains the additive `runs` table.
    #[test]
    fn version_11_gains_the_runs_table() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v11.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} \
                 PRAGMA user_version = 11;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO posted VALUES ('2612.00001', 'p', 'NET-1', 'flag', 'strong', 'h', '2026-12-16T00:00:00Z')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let t = tables(&db.conn);
        assert!(t.iter().any(|n| n == "runs"), "{t:?}");
        let posted: i64 = db
            .conn
            .query_row("SELECT count(*) FROM posted", [], |r| r.get(0))
            .unwrap();
        assert_eq!(posted, 1, "existing v11 rows kept");
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        drop(db);
        Db::open(&path).unwrap();
    }

    /// The ids `papers_fts` matches for `query`, in id order.
    fn fts_ids(conn: &Connection, query: &str) -> Vec<String> {
        let mut stmt = conn
            .prepare(
                "SELECT p.id FROM papers_fts JOIN papers p ON p.rowid = papers_fts.rowid
                 WHERE papers_fts MATCH ?1 ORDER BY p.id",
            )
            .unwrap();
        stmt.query_map([query], |r| r.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    /// FTS5's own check that the external-content index matches `papers`.
    fn fts_consistent(conn: &Connection) {
        conn.execute(
            "INSERT INTO papers_fts (papers_fts, rank) VALUES ('integrity-check', 1)",
            [],
        )
        .expect("papers_fts matches papers");
    }

    /// A version 12 database gains `papers_fts` with its stored papers
    /// indexed.
    #[test]
    fn version_12_indexes_existing_papers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v12.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 {MECHANISM_SCHEMA} {SEQ_SCHEMA} {SUBSET_SCHEMA} {FEEDBACK_SCHEMA} \
                 {RUNS_SCHEMA} PRAGMA user_version = 12;"
            ))
            .unwrap();
            conn.execute(
                "INSERT INTO papers (id, datestamp, title, abstract, harvested_at)
                 VALUES ('2612.00001', '2026-12-01', 'Cache eviction', 'We evict lines.', 'x'),
                        ('2612.00002', '2026-12-01', NULL, NULL, 'x')",
                [],
            )
            .unwrap();
        }
        let db = Db::open(&path).unwrap();
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        assert_eq!(fts_ids(&db.conn, "eviction"), ["2612.00001"]);
        // Porter stemming: `evicting` and `evict` share a stem.
        assert_eq!(fts_ids(&db.conn, "evicting"), ["2612.00001"]);
        fts_consistent(&db.conn);
        drop(db);
        Db::open(&path).unwrap();
    }

    fn record_row(id: &str, datestamp: &str, title: &str, abstract_text: &str) -> RecordRow {
        RecordRow {
            id: id.into(),
            datestamp: datestamp.into(),
            deleted: false,
            submitted: Some("2026-12-01T00:00:00Z".into()),
            latest_version: Some("v1".into()),
            latest_posted: None,
            title: Some(title.into()),
            authors: Some("A. Author".into()),
            abstract_text: Some(abstract_text.into()),
            comments: None,
            license: None,
            categories: vec!["cs.OS".into()],
        }
    }

    /// Harvest inserts and updates keep `papers_fts` in step: an updated
    /// abstract is found by its new words and not by its old ones, and an
    /// update with the same text or a deletion leaves the index consistent.
    #[test]
    fn harvests_keep_the_search_index_in_sync() {
        let mut db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        db.upsert_record_rows(
            &[record_row(
                "2612.00001",
                "2026-12-01",
                "Paging",
                "Huge pages for databases.",
            )],
            now,
        )
        .unwrap();
        assert_eq!(fts_ids(&db.conn, "huge"), ["2612.00001"]);
        db.upsert_record_rows(
            &[record_row(
                "2612.00001",
                "2026-12-02",
                "Paging",
                "Transparent tiering.",
            )],
            now,
        )
        .unwrap();
        assert!(fts_ids(&db.conn, "huge").is_empty());
        assert_eq!(fts_ids(&db.conn, "tiering"), ["2612.00001"]);
        // The same text again: the trigger does not fire; still consistent.
        db.upsert_record_rows(
            &[record_row(
                "2612.00001",
                "2026-12-03",
                "Paging",
                "Transparent tiering.",
            )],
            now,
        )
        .unwrap();
        fts_consistent(&db.conn);
        // A deleted record keeps its metadata (and its index entry).
        let mut deleted = record_row("2612.00001", "2026-12-04", "", "");
        deleted.deleted = true;
        db.upsert_record_rows(&[deleted], now).unwrap();
        assert_eq!(fts_ids(&db.conn, "tiering"), ["2612.00001"]);
        // RSS and Atom rows go through the same triggers.
        db.upsert_papers(
            &[PaperUpsert {
                id: "2612.00002".into(),
                datestamp: NaiveDate::from_ymd_opt(2026, 12, 2).unwrap(),
                submitted: None,
                submitted_is_fallback: false,
                latest_version: None,
                latest_posted: None,
                categories: vec!["cs.DC".into()],
                title: "Consensus".into(),
                authors: "B".into(),
                abstract_text: "Raft under partitions.".into(),
                comments: None,
                license: None,
            }],
            now,
        )
        .unwrap();
        assert_eq!(fts_ids(&db.conn, "raft"), ["2612.00002"]);
        fts_consistent(&db.conn);
        db.conn
            .execute("DELETE FROM papers WHERE id = '2612.00002'", [])
            .unwrap();
        assert!(fts_ids(&db.conn, "raft").is_empty());
        fts_consistent(&db.conn);
    }

    #[test]
    fn version_8_numbers_existing_papers_in_id_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v8.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 {MECHANISM_SCHEMA} PRAGMA user_version = 8;"
            ))
            .unwrap();
            // Inserted out of id order, so rowid order differs from id order.
            for id in ["2611.00003", "cs/0701001", "2611.00001", "2611.00002"] {
                conn.execute(
                    "INSERT INTO papers (id, datestamp, harvested_at) VALUES (?1, '2026-12-01', 'x')",
                    [id],
                )
                .unwrap();
            }
        }
        let mut db = Db::open(&path).unwrap();
        assert_eq!(
            seqs(&db.conn),
            vec![
                ("2611.00001".to_string(), Some(1)),
                ("2611.00002".to_string(), Some(2)),
                ("2611.00003".to_string(), Some(3)),
                ("cs/0701001".to_string(), Some(4)),
            ]
        );
        let v: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        let producer: String = db
            .conn
            .query_row("SELECT producer FROM papers_seq", [], |r| r.get(0))
            .unwrap();
        assert!(
            producer.len() == 32 && producer.bytes().all(|b| b.is_ascii_hexdigit()),
            "producer id {producer:?}"
        );
        // The counter continues after the migrated rows.
        db.upsert_records(&[deleted_record("2611.00009", "2026-12-02")], Utc::now())
            .unwrap();
        assert_eq!(seq_of(&db, "2611.00009"), 5);
        drop(db);
        Db::open(&path).unwrap();
    }

    fn deleted_record(id: &str, day: &str) -> Record {
        Record {
            id: id.to_string(),
            datestamp: NaiveDate::parse_from_str(day, "%Y-%m-%d").unwrap(),
            sets: vec![],
            metadata: None,
        }
    }

    fn live_record(id: &str, day: &str, title: &str) -> Record {
        use crate::oai::{Metadata, Version};
        Record {
            id: id.to_string(),
            datestamp: NaiveDate::parse_from_str(day, "%Y-%m-%d").unwrap(),
            sets: vec![],
            metadata: Some(Metadata {
                title: title.to_string(),
                authors: "A".into(),
                abstract_text: "B".into(),
                categories: vec!["cs.DC".into()],
                comments: None,
                license: None,
                versions: vec![Version {
                    label: "v1".into(),
                    date: Utc::now(),
                }],
            }),
        }
    }

    // Each way upsert_records writes a papers row gives it a seq greater
    // than every earlier one; a stale record, which writes nothing, keeps
    // the stored seq.
    #[test]
    fn every_harvest_write_assigns_a_new_seq() {
        let mut db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let mut last = 0;
        let mut step = |db: &mut Db, r: Record, what: &str| {
            let id = r.id.clone();
            db.upsert_records(&[r], now).unwrap();
            let s = seq_of(db, &id);
            assert!(s > last, "{what}: seq {s} is not after {last}");
            last = s;
        };
        step(&mut db, live_record("a", "2026-12-01", "t1"), "insert");
        step(
            &mut db,
            live_record("b", "2026-12-01", "t1"),
            "second insert",
        );
        step(&mut db, live_record("a", "2026-12-02", "t2"), "update");
        step(
            &mut db,
            deleted_record("a", "2026-12-03"),
            "deletion of a stored paper",
        );
        step(
            &mut db,
            deleted_record("c", "2026-12-03"),
            "deletion of an unknown paper",
        );
        step(
            &mut db,
            live_record("c", "2026-12-04", "t"),
            "a deleted paper restored",
        );
        let before = seq_of(&db, "b");
        db.upsert_records(&[live_record("b", "2026-11-01", "old")], now)
            .unwrap();
        assert_eq!(seq_of(&db, "b"), before, "a stale record wrote the row");
        let n: i64 = db
            .conn
            .query_row("SELECT count(DISTINCT seq) FROM papers", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3, "seq values are unique");
    }

    fn seq_of(db: &Db, id: &str) -> i64 {
        db.conn
            .query_row("SELECT seq FROM papers WHERE id = ?1", [id], |r| r.get(0))
            .unwrap()
    }

    // Another process reads version 7 too, takes the write lock first and
    // migrates; this open must not run ALTER TABLE a second time.
    #[test]
    fn a_migration_finished_by_another_process_is_not_run_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v7.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute_batch(&format!(
                "{SCHEMA} {MIRROR_SCHEMA} {TEXT_SCHEMA} {JUDGE_SCHEMA} {DIGEST_SCHEMA} \
                 PRAGMA user_version = 7;"
            ))
            .unwrap();
        }
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch(&format!(
                "BEGIN IMMEDIATE; {MECHANISM_SCHEMA} {SEQ_SCHEMA} PRAGMA user_version = {SCHEMA_VERSION};"
            ))
            .unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            writer.execute_batch("COMMIT").unwrap();
        });
        let db = Db::open(&path);
        release.join().unwrap();
        let db = db.unwrap();
        has_mechanism_column(&db.conn);
    }

    // rusqlite already waits 5 s by default, so this passes without the
    // explicit busy_timeout too; it shows the migration does not fail
    // while a writer holds the lock briefly.
    #[test]
    fn migration_waits_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v3.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "journal_mode", "WAL").unwrap();
            conn.execute_batch(&format!("{SCHEMA} PRAGMA user_version = 3;"))
                .unwrap();
        }
        // Another process holds the write lock for 300 ms.
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            writer.execute_batch("COMMIT").unwrap();
        });
        let db = Db::open(&path).unwrap();
        release.join().unwrap();
        let version: i64 = db
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn upsert_papers_preserves_existing_non_null_license_submitted_and_comments() {
        use crate::oai::{Metadata, Version};
        use chrono::TimeZone;

        let mut db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let real_submitted = Utc.with_ymd_and_hms(2026, 12, 10, 14, 30, 0).unwrap();
        let oai = Record {
            id: "2612.10001".into(),
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            sets: vec!["cs:cs:DC".into()],
            metadata: Some(Metadata {
                title: "Original OAI Title".into(),
                authors: "Alice".into(),
                abstract_text: "Original abstract.".into(),
                categories: vec!["cs.DC".into()],
                comments: Some("14 pages, 6 figures".into()),
                license: Some("http://creativecommons.org/licenses/by/4.0/".into()),
                versions: vec![Version {
                    label: "v1".into(),
                    date: real_submitted,
                }],
            }),
        };
        db.upsert_records(&[oai], now).unwrap();
        let seq_after_oai = seq_of(&db, "2612.10001");

        // An Atom-enriched update with license=None and comments=None must not
        // downgrade the OAI row's license, submitted, or comments to NULL.
        let atom_update = PaperUpsert {
            id: "2612.10001".into(),
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
            submitted: None,
            submitted_is_fallback: false,
            latest_version: Some("v2".into()),
            latest_posted: Some(Utc.with_ymd_and_hms(2026, 12, 16, 9, 0, 0).unwrap()),
            categories: vec!["cs.DC".into(), "cs.SY".into()],
            title: "Updated Title".into(),
            authors: "Alice, Bob".into(),
            abstract_text: "Updated abstract.".into(),
            comments: None,
            license: None,
        };
        db.upsert_papers(&[atom_update], now).unwrap();

        let (submitted, latest_ver, comments, license, title): (
            Option<String>,
            Option<String>,
            Option<String>,
            Option<String>,
            String,
        ) = db
            .conn
            .query_row(
                "SELECT submitted, latest_version, comments, license, title FROM papers WHERE id = '2612.10001'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(submitted.as_deref(), Some("2026-12-10T14:30:00Z"));
        assert_eq!(latest_ver.as_deref(), Some("v2"));
        assert_eq!(comments.as_deref(), Some("14 pages, 6 figures"));
        assert_eq!(
            license.as_deref(),
            Some("http://creativecommons.org/licenses/by/4.0/")
        );
        assert_eq!(title, "Updated Title");
        assert!(seq_of(&db, "2612.10001") > seq_after_oai);

        // Aliased category cs.SY must also be stored under eess.SY.
        let mut cats: Vec<(String, i64)> = db
            .conn
            .prepare("SELECT category, is_primary FROM paper_categories WHERE paper_id = '2612.10001' ORDER BY category")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        cats.sort();
        assert_eq!(
            cats,
            vec![
                ("cs.DC".into(), 1),
                ("cs.SY".into(), 0),
                ("eess.SY".into(), 0),
            ]
        );
    }

    #[test]
    fn upsert_papers_fallback_submitted_populates_new_rows_without_clobbering_existing() {
        use chrono::TimeZone;

        let mut db = Db::open_in_memory().unwrap();
        let now = Utc::now();
        let approx = Utc.with_ymd_and_hms(2026, 12, 17, 5, 0, 0).unwrap();
        let exact = Utc.with_ymd_and_hms(2026, 12, 15, 22, 15, 26).unwrap();

        // New paper inserted under RSS-only fallback gets the fallback submitted
        // timestamp so daily judging can still pick it up.
        let fallback_new = PaperUpsert {
            id: "2612.25560".into(),
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 17).unwrap(),
            submitted: Some(approx),
            submitted_is_fallback: true,
            latest_version: Some("v1".into()),
            latest_posted: None,
            categories: vec!["cs.CE".into()],
            title: "T".into(),
            authors: "A".into(),
            abstract_text: "Abs".into(),
            comments: None,
            license: Some("http://arxiv.org/licenses/nonexclusive-distrib/1.0/".into()),
        };
        db.upsert_papers(std::slice::from_ref(&fallback_new), now)
            .unwrap();
        let sub1: Option<String> = db
            .conn
            .query_row(
                "SELECT submitted FROM papers WHERE id = '2612.25560'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sub1.as_deref(), Some("2026-12-17T05:00:00Z"));

        // Later authoritative Atom upsert upgrades submitted to the exact time.
        let authoritative = PaperUpsert {
            submitted: Some(exact),
            submitted_is_fallback: false,
            comments: Some("115 pages".into()),
            ..fallback_new.clone()
        };
        db.upsert_papers(&[authoritative], now).unwrap();
        let sub2: Option<String> = db
            .conn
            .query_row(
                "SELECT submitted FROM papers WHERE id = '2612.25560'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sub2.as_deref(), Some("2026-12-15T22:15:26Z"));

        // A subsequent RSS-only fallback on the same or later day does NOT
        // overwrite the authoritative submitted timestamp back to approx.
        let later_fallback = PaperUpsert {
            datestamp: NaiveDate::from_ymd_opt(2026, 12, 18).unwrap(),
            ..fallback_new
        };
        db.upsert_papers(&[later_fallback], now).unwrap();
        let (sub3, comments): (Option<String>, Option<String>) = db
            .conn
            .query_row(
                "SELECT submitted, comments FROM papers WHERE id = '2612.25560'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(sub3.as_deref(), Some("2026-12-15T22:15:26Z"));
        assert_eq!(comments.as_deref(), Some("115 pages"));
    }
}
