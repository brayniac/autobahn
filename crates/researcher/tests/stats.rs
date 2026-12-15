//! `stats`'s default `--until`, taken from the harvest log.

use chrono::{NaiveDate, TimeZone, Utc};
use researcher::db::{Db, Slot};
use std::path::Path;
use std::process::{Command, Output};

/// Run the binary with `--db <db>` and `args`, with none of its environment
/// variables set.
fn run(db: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_researcher"))
        .current_dir(db.parent().unwrap())
        .arg("--db")
        .arg(db)
        .args(args)
        .env_remove("RESEARCHER_INSTANCE")
        .env_remove("RESEARCHER_DB")
        .output()
        .unwrap()
}

fn stdout(o: &Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stdout.clone()).unwrap()
}

fn stderr(o: &Output) -> String {
    assert!(
        o.status.success(),
        "failed: {}",
        String::from_utf8_lossy(&o.stderr)
    );
    String::from_utf8(o.stderr.clone()).unwrap()
}

fn d(y: i32, m: u32, day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(y, m, day).unwrap()
}

fn at(y: i32, m: u32, day: u32, h: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, day, h, 0, 0).unwrap()
}

/// `stats` takes its default `--until` from the last day a request was made
/// for, not from the last row it has: a row an aborted run recorded for a day
/// it never reached counts for nothing, and would otherwise move the default
/// 19 days out.
#[test]
fn the_default_until_is_the_last_day_a_request_was_made_for() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("researcher.db");
    {
        let mut db = Db::open(&db_path).unwrap();
        // One day of `cs` harvested and refreshed: no day has four refreshed
        // datestamp days after it, so `stats` falls back.
        db.put_harvest(
            Slot::Set("cs"),
            d(2026, 11, 1),
            120,
            0,
            Some(at(2026, 11, 5, 0)),
            None,
            at(2026, 11, 5, 1),
        )
        .unwrap();
        // An aborted run stopped on 2026-11-20 and recorded the days from
        // there back to 2026-11-02 as not attempted.
        let untried = (2..=20).map(|day| d(2026, 11, day)).collect::<Vec<_>>();
        db.record_not_attempted(
            &["cs".to_string()],
            &untried,
            "not attempted: run stopped at 2026-11-20",
            at(2026, 11, 20, 1),
        )
        .unwrap();
    }

    let o = run(&db_path, &["stats", "--from", "2026-10-28"]);
    // 2026-11-01 less the four days a submission needs to be datestamped.
    // The reverted fallback would use the last row's day, 2026-11-20, less
    // four days: 2026-11-16.
    assert!(
        stdout(&o).contains("new submissions per day by v1 date, 2026-10-28 to 2026-10-28 "),
        "{o:?}"
    );
    assert!(
        stderr(&o).contains("using --until 2026-10-28"),
        "{}",
        stderr(&o)
    );
}
