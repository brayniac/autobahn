//! `missing`: the days `scripts/daily.sh` fetches after its RSS fetch.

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

fn d(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 12, day).unwrap()
}

fn at(day: u32, h: u32) -> chrono::DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 12, day, h, 0, 0).unwrap()
}

#[test]
fn missing_prints_days_without_a_completed_harvest() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("researcher.db");
    {
        let db = Db::open(&db_path).unwrap();
        // cs: 7 and 8 final (OAI), 10 fetched from RSS only (unrefreshed),
        // 11 failed. 9 has no row.
        for day in [7, 8] {
            db.put_harvest(
                Slot::Set("cs"),
                d(day),
                100,
                0,
                Some(at(day + 4, 0)),
                None,
                at(day + 4, 1),
            )
            .unwrap();
        }
        db.put_harvest(
            Slot::Set("cs"),
            d(10),
            100,
            0,
            Some(at(10, 6)),
            None,
            at(10, 6),
        )
        .unwrap();
        db.put_harvest(
            Slot::Set("cs"),
            d(11),
            0,
            0,
            None,
            Some("HTTP 503"),
            at(11, 6),
        )
        .unwrap();
        // stat has every day from 7 through 11 except 8.
        for day in [7, 9, 10, 11] {
            db.put_harvest(
                Slot::Set("stat"),
                d(day),
                5,
                0,
                Some(at(day, 6)),
                None,
                at(day, 6),
            )
            .unwrap();
        }
    }

    let o = run(
        &db_path,
        &["missing", "--from", "2026-12-07", "--until", "2026-12-11"],
    );
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "2026-12-09\n2026-12-11\n"
    );

    let o = run(
        &db_path,
        &[
            "missing",
            "--from",
            "2026-12-07",
            "--until",
            "2026-12-11",
            "--set",
            "cs",
            "--set",
            "stat",
        ],
    );
    assert!(o.status.success(), "{o:?}");
    assert_eq!(
        String::from_utf8_lossy(&o.stdout),
        "2026-12-08\n2026-12-09\n2026-12-11\n"
    );

    // Nothing missing: no output, exit 0.
    let o = run(
        &db_path,
        &["missing", "--from", "2026-12-07", "--until", "2026-12-08"],
    );
    assert!(o.status.success(), "{o:?}");
    assert_eq!(String::from_utf8_lossy(&o.stdout), "");

    let o = run(
        &db_path,
        &["missing", "--from", "2026-12-08", "--until", "2026-12-07"],
    );
    assert!(!o.status.success(), "{o:?}");
}

/// Without --until, the range ends yesterday (UTC): today, which the RSS
/// fetch covers, is not listed.
#[test]
fn missing_defaults_until_to_yesterday() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("researcher.db");
    Db::open(&db_path).unwrap();
    loop {
        let today = Utc::now().date_naive();
        let from = today - chrono::Days::new(2);
        let o = run(&db_path, &["missing", "--from", &from.to_string()]);
        if Utc::now().date_naive() != today {
            // The run straddled midnight UTC; try again.
            continue;
        }
        assert!(o.status.success(), "{o:?}");
        assert_eq!(
            String::from_utf8_lossy(&o.stdout),
            format!("{from}\n{}\n", today - chrono::Days::new(1))
        );
        break;
    }
}
