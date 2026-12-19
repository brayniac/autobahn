//! Run tracking (`runs` table) and fast mirror summary queries for `/api/v1/runs`.
//!
//! `judge::run_judge`, `mirror::run_index`, `mirror::run_fetch`, and scripted
//! `daily.sh` runs (`researcher run start|finish`) record start, periodic
//! progress, and finish rows in `runs`. Read queries in `researcher serve`
//! reclassify unfinished `running` rows whose `updated_at` exceeds the
//! per-kind staleness threshold as `abandoned` without mutating the read-only
//! database, and strip any userinfo from `url` both on write and on read.

use anyhow::{Context, Result, bail};
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use rusqlite::{Connection, OptionalExtension, params};

use crate::db::Db;

/// Staleness threshold for unfinished `judge` runs (30 minutes).
pub const JUDGE_STALE_SECS: i64 = 30 * 60;
/// Staleness threshold for unfinished `daily` runs (6 hours).
pub const DAILY_STALE_SECS: i64 = 6 * 60 * 60;
/// Staleness threshold for unfinished `mirror` (or other) runs (6 hours).
pub const MIRROR_STALE_SECS: i64 = 6 * 60 * 60;
/// Default number of rows returned in `recent` by `GET /api/v1/runs`.
pub const DEFAULT_RECENT_LIMIT: usize = 20;
/// Maximum number of rows returned in `recent` by `GET /api/v1/runs`.
pub const MAX_RECENT_LIMIT: usize = 100;

/// One row from the `runs` table (with userinfo stripped and staleness applied
/// when read through [`load_runs_data`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunRow {
    pub id: i64,
    pub kind: String,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub updated_at: String,
    pub done: Option<i64>,
    pub total: Option<i64>,
    pub url: Option<String>,
    pub status: String,
}

/// Active and most recent non-active run for one run kind (`judge` or `daily`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSlot {
    pub current: Option<RunRow>,
    pub last: Option<RunRow>,
}

/// Fast aggregate summary of the PDF mirror and text extraction tables, plus
/// the target wanted count and timestamp from the latest `kind = 'mirror'` row
/// in `runs`. Computed without touching `papers`, `paper_categories`, or
/// scanning `gcs_objects`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorSummary {
    pub pdfs_stored: i64,
    pub pdfs_bytes: i64,
    pub texts_ok: i64,
    pub texts_empty: i64,
    pub texts_failed: i64,
    pub last_target_wanted: Option<i64>,
    pub last_run_at: Option<String>,
}

/// Structured data backing `GET /api/v1/runs`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunsData {
    pub judge: RunSlot,
    pub daily: RunSlot,
    pub recent: Vec<RunRow>,
    pub mirror: Option<MirrorSummary>,
}

/// Strip any userinfo (`user[:pass]@`) from `raw` so credentials never reach
/// SQLite or `/api/v1/runs`. Preserves URLs without userinfo unchanged and
/// never alters `@` characters in the path, query, or fragment.
pub fn strip_url_userinfo(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Ok(mut parsed) = reqwest::Url::parse(trimmed)
        && parsed.has_authority()
    {
        let authority_has_at = trimmed
            .split_once("://")
            .map(|(_, rest)| {
                let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
                rest[..auth_end].contains('@')
            })
            .unwrap_or(false);
        if !parsed.username().is_empty() || parsed.password().is_some() || authority_has_at {
            let _ = parsed.set_username("");
            let _ = parsed.set_password(None);
            let mut out = parsed.to_string();
            // `Url::to_string` appends `/` to bare origins (`http://host:8090` -> `http://host:8090/`).
            if !trimmed.ends_with('/')
                && parsed.path() == "/"
                && parsed.query().is_none()
                && parsed.fragment().is_none()
                && out.ends_with('/')
            {
                out.pop();
            }
            return out;
        }
        return trimmed.to_string();
    }
    // Fallback for scheme-less, protocol-relative, or malformed URLs: strip
    // everything up to the last `@` inside the authority segment (before `/`,
    // `?`, or `#`).
    if let Some((scheme, rest)) = trimmed.split_once("://") {
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            return format!("{scheme}://{}{}", &auth[at + 1..], &rest[auth_end..]);
        }
        return trimmed.to_string();
    }
    if let Some(rest) = trimmed.strip_prefix("//") {
        let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let auth = &rest[..auth_end];
        if let Some(at) = auth.rfind('@') {
            return format!("//{}{}", &auth[at + 1..], &rest[auth_end..]);
        }
        return trimmed.to_string();
    }
    let auth_end = trimmed.find(['/', '?', '#']).unwrap_or(trimmed.len());
    let auth = &trimmed[..auth_end];
    if let Some(at) = auth.rfind('@') {
        return format!("{}{}", &auth[at + 1..], &trimmed[auth_end..]);
    }
    trimmed.to_string()
}

fn rfc3339(t: DateTime<Utc>) -> String {
    t.to_rfc3339_opts(SecondsFormat::Secs, true)
}

/// Insert a new `status = 'running'` row in `runs` and return its row id.
pub fn start(
    db: &Db,
    kind: &str,
    done: Option<i64>,
    total: Option<i64>,
    url: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64> {
    start_on(&db.conn, kind, done, total, url, now)
}

/// [`start`] on `conn`, in whatever transaction the caller holds. `serve`
/// calls it for `runs.start` (`crate::write`). An error that is not a
/// [`rusqlite::Error`] is a refused argument.
pub(crate) fn start_on(
    conn: &Connection,
    kind: &str,
    done: Option<i64>,
    total: Option<i64>,
    url: Option<&str>,
    now: DateTime<Utc>,
) -> Result<i64> {
    if kind.trim().is_empty() {
        bail!("run kind must not be empty");
    }
    if done.is_some_and(|v| v < 0) || total.is_some_and(|v| v < 0) {
        bail!("run counts must be non-negative");
    }
    let ts = rfc3339(now);
    let clean_url = url.map(strip_url_userinfo);
    conn.execute(
        "INSERT INTO runs (kind, started_at, finished_at, updated_at, done, total, url, status)
         VALUES (?1, ?2, NULL, ?2, ?3, ?4, ?5, 'running')",
        params![kind, ts, done, total, clean_url],
    )?;
    Ok(conn.last_insert_rowid())
}

/// Update `done`, optional `total`, and `updated_at` on a running row.
pub fn update_progress(
    db: &Db,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    now: DateTime<Utc>,
) -> Result<()> {
    update_progress_on(&db.conn, id, done, total, now).map(|_| ())
}

/// [`update_progress`] on `conn`; the number of rows changed, 0 or 1.
/// `serve` calls it for `runs.progress`.
pub(crate) fn update_progress_on(
    conn: &Connection,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    now: DateTime<Utc>,
) -> Result<usize> {
    if done.is_some_and(|v| v < 0) || total.is_some_and(|v| v < 0) {
        bail!("run counts must be non-negative");
    }
    let ts = rfc3339(now);
    Ok(conn.execute(
        "UPDATE runs
         SET done = COALESCE(?1, done),
             total = COALESCE(?2, total),
             updated_at = ?3
         WHERE id = ?4",
        params![done, total, ts, id],
    )?)
}

/// Record `finished_at`, `updated_at`, optional `done`/`total`, and final
/// `status` on `id`. Fails if no row with `id` exists or `status` is blank.
pub fn finish(
    db: &Db,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    status: &str,
    now: DateTime<Utc>,
) -> Result<()> {
    finish_on(&db.conn, id, done, total, status, now).map(|_| ())
}

/// [`finish`] on `conn`; the number of rows changed, which is 1. `serve`
/// calls it for `runs.finish`.
pub(crate) fn finish_on(
    conn: &Connection,
    id: i64,
    done: Option<i64>,
    total: Option<i64>,
    status: &str,
    now: DateTime<Utc>,
) -> Result<usize> {
    let status = status.trim();
    if status.is_empty() {
        bail!("run status must not be empty");
    }
    if done.is_some_and(|v| v < 0) || total.is_some_and(|v| v < 0) {
        bail!("run counts must be non-negative");
    }
    let ts = rfc3339(now);
    let changed = conn.execute(
        "UPDATE runs
         SET finished_at = ?1,
             updated_at = ?1,
             done = COALESCE(?2, done),
             total = COALESCE(?3, total),
             status = ?4
         WHERE id = ?5",
        params![ts, done, total, status, id],
    )?;
    if changed == 0 {
        bail!("no run with id {id}");
    }
    Ok(changed)
}

/// Read one row by id directly from `runs` (raw stored fields, for tests and
/// diagnostics).
pub fn get_raw(db: &Db, id: i64) -> Result<Option<RunRow>> {
    db.conn
        .query_row(
            "SELECT id, kind, started_at, finished_at, updated_at, done, total, url, status
             FROM runs WHERE id = ?1",
            params![id],
            row_from_sql,
        )
        .optional()
        .context("reading run row")
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<RunRow> {
    Ok(RunRow {
        id: r.get(0)?,
        kind: r.get(1)?,
        started_at: r.get(2)?,
        finished_at: r.get(3)?,
        updated_at: r.get(4)?,
        done: r.get(5)?,
        total: r.get(6)?,
        url: r.get(7)?,
        status: r.get(8)?,
    })
}

/// Staleness threshold in seconds for a run kind.
pub fn stale_threshold(kind: &str) -> Duration {
    match kind {
        "judge" => Duration::seconds(JUDGE_STALE_SECS),
        "daily" => Duration::seconds(DAILY_STALE_SECS),
        _ => Duration::seconds(MIRROR_STALE_SECS),
    }
}

/// Whether an unfinished `running` row's `updated_at` is older than its kind's
/// staleness threshold (or unparseable).
fn is_stale(row: &RunRow, now: DateTime<Utc>) -> bool {
    let Ok(updated) = DateTime::parse_from_rfc3339(&row.updated_at) else {
        return true;
    };
    now.signed_duration_since(updated.with_timezone(&Utc)) > stale_threshold(&row.kind)
}

/// Normalize a raw row for API responses: strip URL userinfo and reclassify
/// stale unfinished `running` rows as `abandoned`. Returns `(row, is_active)`.
fn normalize_row(mut row: RunRow, now: DateTime<Utc>) -> (RunRow, bool) {
    row.url = row.url.map(|u| strip_url_userinfo(&u));
    let unfinished_running = row.finished_at.is_none() && row.status == "running";
    if unfinished_running {
        if is_stale(&row, now) {
            row.status = "abandoned".to_string();
            (row, false)
        } else {
            (row, true)
        }
    } else {
        (row, false)
    }
}

/// The newest active row of `kind`, however many newer rows have finished,
/// and the newest inactive one. Judges with claims run at once
/// (docs/design-serve-writes.md, "Judge claims"), so a backfill can finish
/// many days, a row each, while the daily judge runs.
fn load_slot(db: &Db, kind: &str, now: DateTime<Utc>) -> Result<RunSlot> {
    let newest = |unfinished: bool| -> Result<Vec<(RunRow, bool)>> {
        let mut stmt = db.conn.prepare(
            "SELECT id, kind, started_at, finished_at, updated_at, done, total, url, status
             FROM runs
             WHERE kind = ?1 AND (finished_at IS NULL OR NOT ?2)
             ORDER BY id DESC
             LIMIT 10",
        )?;
        let rows = stmt
            .query_map(params![kind, unfinished], row_from_sql)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows.into_iter().map(|r| normalize_row(r, now)).collect())
    };
    let pick = |rows: Vec<(RunRow, bool)>, active: bool| {
        rows.into_iter().find(|(_, a)| *a == active).map(|(r, _)| r)
    };
    Ok(RunSlot {
        current: pick(newest(true)?, true),
        last: pick(newest(false)?, false),
    })
}

fn load_recent(
    db: &Db,
    kind: Option<&str>,
    limit: usize,
    now: DateTime<Utc>,
) -> Result<Vec<RunRow>> {
    let limit = limit.clamp(1, MAX_RECENT_LIMIT) as i64;
    let rows = if let Some(kind) = kind {
        let mut stmt = db.conn.prepare(
            "SELECT id, kind, started_at, finished_at, updated_at, done, total, url, status
             FROM runs
             WHERE kind = ?1
             ORDER BY id DESC
             LIMIT ?2",
        )?;
        stmt.query_map(params![kind, limit], row_from_sql)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    } else {
        let mut stmt = db.conn.prepare(
            "SELECT id, kind, started_at, finished_at, updated_at, done, total, url, status
             FROM runs
             ORDER BY id DESC
             LIMIT ?1",
        )?;
        stmt.query_map(params![limit], row_from_sql)?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    Ok(rows.into_iter().map(|r| normalize_row(r, now).0).collect())
}

/// Fast SQLite aggregate summary of the PDF mirror (`pdfs`, `texts`, and
/// latest `kind = 'mirror'` row in `runs`). Returns `None` when both `pdfs`
/// and `gcs_objects` are empty. Never calls `mirror::wanted`.
pub fn load_mirror_summary(db: &Db) -> Result<Option<MirrorSummary>> {
    let (has_pdfs, has_gcs): (bool, bool) = db.conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pdfs), EXISTS(SELECT 1 FROM gcs_objects)",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    if !has_pdfs && !has_gcs {
        return Ok(None);
    }
    let (pdfs_stored, pdfs_bytes): (i64, i64) = db.conn.query_row(
        "SELECT count(*), coalesce(sum(size), 0) FROM pdfs",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    let mut texts_ok = 0i64;
    let mut texts_empty = 0i64;
    let mut texts_failed = 0i64;
    {
        let mut stmt = db
            .conn
            .prepare("SELECT status, count(*) FROM texts GROUP BY status")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (status, n) = row?;
            match status.as_str() {
                "ok" => texts_ok = n,
                "empty" => texts_empty = n,
                "failed" => texts_failed = n,
                _ => {}
            }
        }
    }
    let latest_mirror: Option<(Option<i64>, Option<String>, String)> = db
        .conn
        .query_row(
            "SELECT total, finished_at, updated_at
             FROM runs
             WHERE kind = 'mirror'
             ORDER BY id DESC
             LIMIT 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let (last_target_wanted, last_run_at) = match latest_mirror {
        Some((total, finished_at, updated_at)) => (total, Some(finished_at.unwrap_or(updated_at))),
        None => (None, None),
    };
    Ok(Some(MirrorSummary {
        pdfs_stored,
        pdfs_bytes,
        texts_ok,
        texts_empty,
        texts_failed,
        last_target_wanted,
        last_run_at,
    }))
}

/// Load the full `/api/v1/runs` payload from `db` at `now`.
pub fn load_runs_data(
    db: &Db,
    kind: Option<&str>,
    limit: usize,
    now: DateTime<Utc>,
) -> Result<RunsData> {
    let judge = load_slot(db, "judge", now)?;
    let daily = load_slot(db, "daily", now)?;
    let recent = load_recent(db, kind, limit, now)?;
    let mirror = load_mirror_summary(db)?;
    Ok(RunsData {
        judge,
        daily,
        recent,
        mirror,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ts(s: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(s).unwrap().with_timezone(&Utc)
    }

    #[test]
    fn strip_url_userinfo_removes_credentials_and_preserves_clean_urls() {
        assert_eq!(
            strip_url_userinfo("http://127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://user:secret@127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://user@127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://:secret@127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://@127.0.0.1:8090/v1"),
            "http://127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("https://u%40x:p%3As@example.com:8443/v1?k=v"),
            "https://example.com:8443/v1?k=v"
        );
        assert_eq!(
            strip_url_userinfo("http://user:pass@127.0.0.1:8090"),
            "http://127.0.0.1:8090"
        );
        assert_eq!(
            strip_url_userinfo("http://example.com/path/with@sign"),
            "http://example.com/path/with@sign"
        );
        assert_eq!(
            strip_url_userinfo("http://user:pass@example.com/path/with@sign"),
            "http://example.com/path/with@sign"
        );
        assert_eq!(
            strip_url_userinfo("custom://user:pass@bad host/v1"),
            "custom://bad host/v1"
        );
        assert_eq!(
            strip_url_userinfo("alice:hunter2@127.0.0.1:8090/v1"),
            "127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("//alice:hunter2@127.0.0.1:8090/v1"),
            "//127.0.0.1:8090/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://user:pass@[::1]:8080/v1"),
            "http://[::1]:8080/v1"
        );
        assert_eq!(
            strip_url_userinfo("http://example.com/v1?email=a@b.com#c@d"),
            "http://example.com/v1?email=a@b.com#c@d"
        );
    }

    #[test]
    fn start_update_and_finish_reject_negative_counts() {
        let db = Db::open_in_memory().unwrap();
        let t0 = ts("2026-12-16T02:00:00Z");
        assert!(start(&db, "judge", Some(-1), Some(10), None, t0).is_err());
        assert!(start(&db, "judge", Some(0), Some(-5), None, t0).is_err());
        let id = start(&db, "judge", Some(0), Some(10), None, t0).unwrap();
        assert!(update_progress(&db, id, Some(-1), None, t0).is_err());
        assert!(finish(&db, id, Some(-1), None, "ok", t0).is_err());
        assert!(finish(&db, id, None, Some(-1), "ok", t0).is_err());
    }

    #[test]
    fn two_active_running_rows_do_not_place_an_active_run_in_last() {
        let db = Db::open_in_memory().unwrap();
        let j1 = start(
            &db,
            "judge",
            Some(0),
            Some(10),
            None,
            ts("2026-12-16T08:00:00Z"),
        )
        .unwrap();
        finish(
            &db,
            j1,
            Some(10),
            Some(10),
            "ok",
            ts("2026-12-16T08:05:00Z"),
        )
        .unwrap();
        // Run #2 killed recently (within 30 min staleness window).
        let _j2 = start(
            &db,
            "judge",
            Some(3),
            Some(20),
            None,
            ts("2026-12-16T12:00:00Z"),
        )
        .unwrap();
        // Run #3 restarted one minute later.
        let j3 = start(
            &db,
            "judge",
            Some(1),
            Some(20),
            None,
            ts("2026-12-16T12:01:00Z"),
        )
        .unwrap();

        let data = load_runs_data(&db, None, 20, ts("2026-12-16T12:02:00Z")).unwrap();
        let cur = data.judge.current.unwrap();
        assert_eq!(cur.id, j3);
        assert_eq!(cur.status, "running");
        let last = data.judge.last.unwrap();
        assert_eq!(last.id, j1, "last must skip the older active running row");
        assert_eq!(last.status, "ok");
    }

    #[test]
    fn an_older_running_row_and_a_newer_finished_one_fill_both_slots() {
        let db = Db::open_in_memory().unwrap();
        // The daily judge starts, then a backfill day starts and finishes
        // while the daily judge runs.
        let daily = start(
            &db,
            "judge",
            Some(0),
            Some(100),
            None,
            ts("2026-12-18T12:00:00Z"),
        )
        .unwrap();
        // More newer rows than one query reads.
        for _ in 0..11 {
            let day = start(&db, "judge", None, None, None, ts("2026-12-18T12:05:00Z")).unwrap();
            finish(&db, day, None, None, "ok", ts("2026-12-18T12:05:01Z")).unwrap();
        }
        let backfill = start(
            &db,
            "judge",
            Some(0),
            Some(10),
            None,
            ts("2026-12-18T12:01:00Z"),
        )
        .unwrap();
        finish(
            &db,
            backfill,
            Some(10),
            Some(10),
            "ok",
            ts("2026-12-18T12:05:00Z"),
        )
        .unwrap();
        let data = load_runs_data(&db, None, 20, ts("2026-12-18T12:06:00Z")).unwrap();
        let cur = data.judge.current.expect("the daily judge is shown");
        assert_eq!((cur.id, cur.status.as_str()), (daily, "running"));
        let last = data.judge.last.unwrap();
        assert_eq!((last.id, last.status.as_str()), (backfill, "ok"));
    }

    #[test]
    fn start_update_and_finish_persist_clean_run_rows() {
        let db = Db::open_in_memory().unwrap();
        let t0 = ts("2026-12-16T02:00:00Z");
        let t1 = ts("2026-12-16T02:10:00Z");
        let t2 = ts("2026-12-16T02:20:00Z");

        let id = start(
            &db,
            "judge",
            Some(0),
            Some(250),
            Some("http://alice:hunter2@127.0.0.1:8090/v1"),
            t0,
        )
        .unwrap();
        let r = get_raw(&db, id).unwrap().unwrap();
        assert_eq!(r.kind, "judge");
        assert_eq!(r.started_at, "2026-12-16T02:00:00Z");
        assert_eq!(r.finished_at, None);
        assert_eq!(r.updated_at, "2026-12-16T02:00:00Z");
        assert_eq!(r.done, Some(0));
        assert_eq!(r.total, Some(250));
        assert_eq!(r.url.as_deref(), Some("http://127.0.0.1:8090/v1"));
        assert_eq!(r.status, "running");

        update_progress(&db, id, Some(100), None, t1).unwrap();
        let r = get_raw(&db, id).unwrap().unwrap();
        assert_eq!(r.done, Some(100));
        assert_eq!(r.total, Some(250));
        assert_eq!(r.updated_at, "2026-12-16T02:10:00Z");
        assert_eq!(r.finished_at, None);

        finish(&db, id, Some(250), Some(250), "ok", t2).unwrap();
        let r = get_raw(&db, id).unwrap().unwrap();
        assert_eq!(r.done, Some(250));
        assert_eq!(r.total, Some(250));
        assert_eq!(r.finished_at.as_deref(), Some("2026-12-16T02:20:00Z"));
        assert_eq!(r.updated_at, "2026-12-16T02:20:00Z");
        assert_eq!(r.status, "ok");

        assert!(finish(&db, 99999, None, None, "ok", t2).is_err());
    }

    #[test]
    fn stale_unfinished_runs_become_abandoned_and_leave_current_empty() {
        let db = Db::open_in_memory().unwrap();
        let now = ts("2026-12-16T12:00:00Z");

        // Finished judge run earlier.
        let j1 = start(
            &db,
            "judge",
            Some(0),
            Some(10),
            Some("http://127.0.0.1:8090/v1"),
            ts("2026-12-16T08:00:00Z"),
        )
        .unwrap();
        finish(
            &db,
            j1,
            Some(10),
            Some(10),
            "ok",
            ts("2026-12-16T08:05:00Z"),
        )
        .unwrap();

        // Judge run updated 31 min ago (> 30 min threshold) -> stale / abandoned.
        let j2 = start(
            &db,
            "judge",
            Some(5),
            Some(20),
            Some("http://127.0.0.1:8090/v1"),
            ts("2026-12-16T11:20:00Z"),
        )
        .unwrap();
        update_progress(&db, j2, Some(10), None, ts("2026-12-16T11:29:00Z")).unwrap();

        // Daily run updated 5 h ago (< 6 h threshold) -> still active current.
        let d1 = start(&db, "daily", None, None, None, ts("2026-12-16T07:00:00Z")).unwrap();

        let data = load_runs_data(&db, None, 20, now).unwrap();
        assert_eq!(
            data.judge.current, None,
            "stale judge run must not be current"
        );
        let last_judge = data.judge.last.unwrap();
        assert_eq!(last_judge.id, j2);
        assert_eq!(last_judge.status, "abandoned");

        let cur_daily = data.daily.current.unwrap();
        assert_eq!(cur_daily.id, d1);
        assert_eq!(cur_daily.status, "running");
        assert_eq!(data.daily.last, None);

        // Two hours later (7 h after daily start), daily is also abandoned.
        let later = ts("2026-12-16T14:00:01Z");
        let data2 = load_runs_data(&db, None, 20, later).unwrap();
        assert_eq!(data2.daily.current, None);
        assert_eq!(data2.daily.last.unwrap().status, "abandoned");
    }

    #[test]
    fn mirror_summary_is_null_when_empty_and_aggregates_without_wanted() {
        let db = Db::open_in_memory().unwrap();
        assert_eq!(load_mirror_summary(&db).unwrap(), None);

        db.conn
            .execute(
                "INSERT INTO pdfs (paper_id, version, path, size, generation, fetched_at)
                 VALUES ('2612.00001', 1, 'a.pdf', 1000, 1, '2026-12-16T01:00:00Z'),
                        ('2612.00002', 1, 'b.pdf', 2500, 1, '2026-12-16T01:01:00Z')",
                [],
            )
            .unwrap();
        db.conn
            .execute(
                "INSERT INTO texts (paper_id, version, generation, status, path, bytes, pages, extractor, extracted_at)
                 VALUES ('2612.00001', 1, 1, 'ok', 'a.txt', 100, 2, 'pdftotext', '2026-12-16T02:00:00Z'),
                        ('2612.00002', 1, 1, 'empty', 'b.txt', 5, 1, 'pdftotext', '2026-12-16T02:01:00Z'),
                        ('2612.00003', 1, 1, 'failed', NULL, NULL, NULL, 'pdftotext', '2026-12-16T02:02:00Z')",
                [],
            )
            .unwrap();
        let mid = start(
            &db,
            "mirror",
            Some(2),
            Some(50),
            None,
            ts("2026-12-16T03:00:00Z"),
        )
        .unwrap();
        finish(
            &db,
            mid,
            Some(2),
            Some(50),
            "ok",
            ts("2026-12-16T03:05:00Z"),
        )
        .unwrap();

        let s = load_mirror_summary(&db).unwrap().unwrap();
        assert_eq!(s.pdfs_stored, 2);
        assert_eq!(s.pdfs_bytes, 3500);
        assert_eq!(s.texts_ok, 1);
        assert_eq!(s.texts_empty, 1);
        assert_eq!(s.texts_failed, 1);
        assert_eq!(s.last_target_wanted, Some(50));
        assert_eq!(s.last_run_at.as_deref(), Some("2026-12-16T03:05:00Z"));
    }
}
