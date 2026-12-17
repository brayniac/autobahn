//! Pure decisions about which days to harvest and which to report: no I/O.

use chrono::{DateTime, Duration, NaiveDate, Utc};
use std::collections::BTreeMap;

/// Datestamp days after submission day D that `stats` waits for before it
/// treats D as counted. Of the cs papers submitted 2026-11-02 to 2026-11-06
/// that still had only a v1, 96.6% had a datestamp by D+4.
pub const ANNOUNCE_DAYS: i64 = 4;

/// The stored state of one `(set, datestamp day)` harvest.
#[derive(Debug, Clone, PartialEq)]
pub struct HarvestRow {
    pub day: NaiveDate,
    pub records: i64,
    /// Oldest OAI-PMH `responseDate` among the pages. `None` when the last
    /// attempt did not complete.
    pub as_of: Option<DateTime<Utc>>,
    /// Records that failed to parse in the last attempt.
    pub skipped: i64,
    /// Why the last attempt did not complete.
    pub error: Option<String>,
    /// Attempts so far. Zero for a set and day that an aborted run recorded
    /// without finishing a request for it.
    pub attempts: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DayState {
    /// Never attempted.
    Missing,
    /// Attempted and did not complete.
    Incomplete,
    /// Complete, with data current as of less than `refresh_days` after the
    /// day. A later harvest may find more records.
    Unrefreshed,
    /// Complete, with data current as of at least `refresh_days` after the day.
    Final,
}

impl DayState {
    pub fn needs_harvest(self) -> bool {
        self != DayState::Final
    }
}

pub fn day_state(row: Option<&HarvestRow>, refresh_days: i64) -> DayState {
    match row {
        None
        | Some(HarvestRow {
            as_of: None,
            attempts: 0,
            ..
        }) => DayState::Missing,
        Some(HarvestRow { as_of: None, .. }) => DayState::Incomplete,
        Some(HarvestRow {
            as_of: Some(t),
            day,
            ..
        }) => {
            if (t.date_naive() - *day).num_days() < refresh_days {
                DayState::Unrefreshed
            } else {
                DayState::Final
            }
        }
    }
}

/// The sets `fetch` harvests in place of `set`: every set in `listed` (a
/// `ListSets` answer) under `set` that has no set under it in turn. For
/// `cs` these are the 40 `cs:cs:XX` category sets; `cs:cs`, which has sets
/// under it, is left out. Empty when `set` has no set under it (`cs:cs:PF`,
/// `physics:gr-qc`), or is not listed: `set` is then harvested whole.
pub fn leaf_subsets(listed: &[String], set: &str) -> Vec<String> {
    let under = |parent: &str, s: &str| {
        s.len() > parent.len() + 1 && s.starts_with(parent) && s.as_bytes()[parent.len()] == b':'
    };
    let mut out: Vec<String> = listed
        .iter()
        .filter(|s| under(set, s))
        .filter(|s| !listed.iter().any(|t| under(s, t)))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The state of a set's day harvested as subsets, derived from the subset
/// rows.
#[derive(Debug, Clone, PartialEq)]
pub enum SetDay {
    /// Every subset is complete. `as_of` is the oldest of theirs.
    Complete {
        records: i64,
        skipped: i64,
        as_of: DateTime<Utc>,
    },
    /// At least one subset is incomplete or was never attempted.
    Incomplete {
        records: i64,
        skipped: i64,
        error: String,
    },
}

/// Derive a set's day from its subsets' rows. `records` and `skipped` are
/// sums over the subsets: a paper listed in n subsets counts n times. Rows
/// of subsets not in `subsets` (no longer listed) take no part.
pub fn derive_set_day(subsets: &[String], rows: &BTreeMap<String, HarvestRow>) -> SetDay {
    let mut records = 0;
    let mut skipped = 0;
    let mut as_of: Option<DateTime<Utc>> = None;
    let mut missing = Vec::new();
    for s in subsets {
        match rows.get(s) {
            Some(r) => {
                records += r.records;
                skipped += r.skipped;
                match r.as_of {
                    Some(t) => as_of = Some(as_of.map_or(t, |o| o.min(t))),
                    None => missing.push(s.as_str()),
                }
            }
            None => missing.push(s.as_str()),
        }
    }
    match as_of {
        Some(as_of) if missing.is_empty() => SetDay::Complete {
            records,
            skipped,
            as_of,
        },
        _ => {
            const SHOWN: usize = 5;
            let mut names = missing[..missing.len().min(SHOWN)].join(", ");
            if missing.len() > SHOWN {
                names.push_str(&format!(" and {} more", missing.len() - SHOWN));
            }
            SetDay::Incomplete {
                records,
                skipped,
                error: format!(
                    "{} of {} subsets incomplete or not harvested: {names}",
                    missing.len(),
                    subsets.len()
                ),
            }
        }
    }
}

/// The datestamp days from `from` to `until`, newest first. A backfill walks
/// the days backwards, so that a run stopped early leaves the newest days done:
/// those are the ones the judge window looks at. A run that aborts records the
/// older days it did not try, so that the next run's default `--from` reaches
/// them (see [`fetch_from`]). A process killed outright records nothing for
/// them. Empty when `from` is after `until`.
pub fn days_newest_first(from: NaiveDate, until: NaiveDate) -> Vec<NaiveDate> {
    let span = (until - from).num_days();
    if span < 0 {
        return Vec::new();
    }
    (0..=span)
        .rev()
        .map(|i| from + chrono::Duration::days(i))
        .collect()
}

/// Default first day for `fetch`: 7 days before `until`, or the earliest
/// stored day of any set that still needs a harvest (incomplete or
/// unrefreshed), if that is earlier. A day with no stored row is reached only
/// if it falls on or after the returned day; pass `--from` to fill a gap or
/// backfill. Days an aborted run did not try have rows, so they are reached.
pub fn fetch_from(sets: &[Vec<HarvestRow>], until: NaiveDate, refresh_days: i64) -> NaiveDate {
    let mut from = until - Duration::days(7);
    for rows in sets {
        if let Some(r) = rows
            .iter()
            .find(|r| day_state(Some(r), refresh_days).needs_harvest())
        {
            from = from.min(r.day);
        }
    }
    from
}

/// Default last day for `stats`: the latest submission day D for which
/// every given set has final harvests of datestamp days D+1 through
/// D+`ANNOUNCE_DAYS`. `None` if there is no such day, or if a set has no
/// final harvest at all.
pub fn stats_until(sets: &[Vec<HarvestRow>], refresh_days: i64) -> Option<NaiveDate> {
    let finals: Vec<BTreeMap<NaiveDate, ()>> = sets
        .iter()
        .map(|rows| {
            rows.iter()
                .filter(|r| day_state(Some(r), refresh_days) == DayState::Final)
                .map(|r| (r.day, ()))
                .collect()
        })
        .collect();
    if finals.is_empty() || finals.iter().any(|f| f.is_empty()) {
        return None;
    }
    let last = finals.iter().filter_map(|f| f.keys().next_back()).min()?;
    let first = finals.iter().filter_map(|f| f.keys().next()).max()?;
    let mut d = *last - Duration::days(ANNOUNCE_DAYS);
    while d >= *first - Duration::days(1) {
        let covered = finals
            .iter()
            .all(|f| (1..=ANNOUNCE_DAYS).all(|k| f.contains_key(&(d + Duration::days(k)))));
        if covered {
            return Some(d);
        }
        d -= Duration::days(1);
    }
    None
}

/// Days in `[from, until]`, oldest first, on which at least one of `sets`
/// has no successful harvest: no row, a row an aborted run wrote without
/// trying the day, or an attempt that did not complete. A completed day is
/// left out whether or not it is final, so a day fetched only from RSS or a
/// weekend harvested once is not listed again.
pub fn unharvested(sets: &[Vec<HarvestRow>], from: NaiveDate, until: NaiveDate) -> Vec<NaiveDate> {
    from.iter_days()
        .take_while(|d| *d <= until)
        .filter(|d| {
            sets.iter().any(|rows| {
                let row = rows.iter().find(|r| r.day == *d);
                // refresh_days does not decide Missing or Incomplete.
                matches!(day_state(row, 0), DayState::Missing | DayState::Incomplete)
            })
        })
        .collect()
}

/// Days in `[from, until]` of one set that are not `Final`, grouped by state.
pub fn gaps(
    rows: &[HarvestRow],
    from: NaiveDate,
    until: NaiveDate,
    refresh_days: i64,
) -> BTreeMap<&'static str, Vec<NaiveDate>> {
    let by_day: BTreeMap<NaiveDate, &HarvestRow> = rows.iter().map(|r| (r.day, r)).collect();
    let mut out: BTreeMap<&'static str, Vec<NaiveDate>> = BTreeMap::new();
    for d in from.iter_days().take_while(|d| *d <= until) {
        let label = match day_state(by_day.get(&d).copied(), refresh_days) {
            DayState::Missing => "not harvested",
            DayState::Incomplete => "incomplete",
            DayState::Unrefreshed => "not yet refreshed",
            DayState::Final => continue,
        };
        out.entry(label).or_default().push(d);
    }
    out
}

/// Sorted days as comma-separated ranges: `2026-11-01..2026-11-03, 2026-11-07`.
pub fn ranges(days: &[NaiveDate]) -> String {
    let mut parts = Vec::new();
    let mut i = 0;
    while i < days.len() {
        let start = days[i];
        let mut end = start;
        while i + 1 < days.len() && days[i + 1] == end + Duration::days(1) {
            i += 1;
            end = days[i];
        }
        parts.push(if start == end {
            start.to_string()
        } else {
            format!("{start}..{end}")
        });
        i += 1;
    }
    parts.join(", ")
}

/// Archives in arXiv's `physics` group. Their categories do not start with
/// `physics.`.
const PHYSICS_ARCHIVES: &[&str] = &[
    "astro-ph", "cond-mat", "gr-qc", "hep-ex", "hep-lat", "hep-ph", "hep-th", "math-ph", "nlin",
    "nucl-ex", "nucl-th", "physics", "quant-ph",
];

/// Whether category `cat` (e.g. `cs.DC`) belongs to OAI-PMH set `set`.
/// Sets are `group` (`cs`), `group:archive` (`physics:astro-ph`) or
/// `group:archive:CAT` (`cs:cs:DC`).
pub fn set_contains(set: &str, cat: &str) -> bool {
    let in_archive = |a: &str| cat == a || cat.starts_with(&format!("{a}."));
    let parts: Vec<&str> = set.split(':').collect();
    match parts.as_slice() {
        ["physics"] => PHYSICS_ARCHIVES.iter().any(|a| in_archive(a)),
        [g] => in_archive(g),
        [_, a] => in_archive(a),
        [_, a, c] => cat == format!("{a}.{c}"),
        _ => false,
    }
}

/// arXiv category aliases: each pair names one category. A paper listed
/// under either is stored under both, so counts by either name agree.
const ALIASES: &[(&str, &str)] = &[
    ("cs.IT", "math.IT"),
    ("cs.NA", "math.NA"),
    ("cs.SY", "eess.SY"),
    ("math.MP", "math-ph"),
    ("math.ST", "stat.TH"),
    ("q-fin.EC", "econ.GN"),
];

pub fn alias(cat: &str) -> Option<&'static str> {
    ALIASES.iter().find_map(|(a, b)| {
        if *a == cat {
            Some(*b)
        } else if *b == cat {
            Some(*a)
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn d(day: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, day).unwrap()
    }

    /// A complete row with data current as of `as_of_day` (November).
    fn row(day: u32, as_of_day: u32) -> HarvestRow {
        HarvestRow {
            day: d(day),
            records: 1,
            as_of: Some(Utc.with_ymd_and_hms(2026, 11, as_of_day, 12, 0, 0).unwrap()),
            skipped: 0,
            error: None,
            attempts: 1,
        }
    }

    fn failed(day: u32) -> HarvestRow {
        HarvestRow {
            as_of: None,
            error: Some("x".into()),
            ..row(day, day)
        }
    }

    #[test]
    fn states() {
        assert_eq!(day_state(None, 3), DayState::Missing);
        assert_eq!(day_state(Some(&failed(5)), 3), DayState::Incomplete);
        let not_attempted = HarvestRow {
            attempts: 0,
            ..failed(5)
        };
        assert_eq!(day_state(Some(&not_attempted), 3), DayState::Missing);
        assert_eq!(day_state(Some(&row(5, 7)), 3), DayState::Unrefreshed);
        assert_eq!(day_state(Some(&row(5, 8)), 3), DayState::Final);
    }

    #[test]
    fn days_walk_newest_first() {
        assert_eq!(days_newest_first(d(1), d(3)), vec![d(3), d(2), d(1)]);
        assert_eq!(days_newest_first(d(5), d(5)), vec![d(5)]);
        assert!(days_newest_first(d(4), d(3)).is_empty());
    }

    #[test]
    fn fetch_from_reaches_old_incomplete_day() {
        let rows: Vec<HarvestRow> = (1..=30)
            .map(|i| if i == 5 { failed(5) } else { row(i, 30) })
            .collect();
        assert_eq!(fetch_from(&[rows], d(30), 3), d(5));
    }

    #[test]
    fn fetch_from_defaults_to_a_week() {
        let rows: Vec<HarvestRow> = (1..=20).map(|i| row(i, 30)).collect();
        assert_eq!(fetch_from(&[rows], d(30), 3), d(23));
    }

    #[test]
    fn stats_until_needs_four_final_days_after() {
        // Harvested daily through the 30th: days up to 27 are final.
        let rows: Vec<HarvestRow> = (1..=30).map(|i| row(i, (i + 3).min(30))).collect();
        assert_eq!(stats_until(std::slice::from_ref(&rows), 3), Some(d(23)));
        // A gap at 25 means D+1..D+4 must end before it: D = 20.
        let gapped: Vec<HarvestRow> = rows.into_iter().filter(|r| r.day != d(25)).collect();
        assert_eq!(stats_until(&[gapped], 3), Some(d(20)));
        assert_eq!(stats_until(&[vec![row(1, 30)]], 3), None);
        // A set with no final harvest gives no default.
        let all: Vec<HarvestRow> = (1..=30).map(|i| row(i, 30)).collect();
        assert_eq!(stats_until(&[all, vec![failed(3)]], 3), None);
    }

    #[test]
    fn unharvested_lists_missing_and_incomplete_days_of_any_set() {
        let not_attempted = HarvestRow {
            attempts: 0,
            ..failed(6)
        };
        // Day 2 failed, 3 has no row, 4 is unrefreshed (an RSS-only day),
        // 5 is final, 6 was recorded by an aborted run without an attempt.
        let a = vec![row(1, 30), failed(2), row(4, 5), row(5, 30), not_attempted];
        // The second set lacks day 1 and has every other day.
        let b: Vec<HarvestRow> = (2..=7).map(|i| row(i, 30)).collect();
        assert_eq!(
            unharvested(&[a.clone(), b], d(1), d(7)),
            vec![d(1), d(2), d(3), d(6), d(7)]
        );
        assert_eq!(unharvested(std::slice::from_ref(&a), d(4), d(5)), vec![]);
        assert_eq!(unharvested(&[a], d(5), d(4)), vec![]);
    }

    #[test]
    fn gaps_by_state() {
        let rows = vec![row(1, 30), failed(2), row(4, 5)];
        let g = gaps(&rows, d(1), d(4), 3);
        assert_eq!(g["incomplete"], vec![d(2)]);
        assert_eq!(g["not harvested"], vec![d(3)]);
        assert_eq!(g["not yet refreshed"], vec![d(4)]);
    }

    #[test]
    fn ranges_compress() {
        assert_eq!(
            ranges(&[d(1), d(2), d(3), d(7), d(9), d(10)]),
            "2026-11-01..2026-11-03, 2026-11-07, 2026-11-09..2026-11-10"
        );
        assert_eq!(ranges(&[]), "");
    }

    #[test]
    fn categories_in_sets() {
        assert!(set_contains("cs", "cs.DC"));
        assert!(!set_contains("cs", "math.OC"));
        assert!(!set_contains("cs", "csx.DC"));
        assert!(set_contains("cs:cs:DC", "cs.DC"));
        assert!(!set_contains("cs:cs:DC", "cs.DB"));
        assert!(set_contains("physics:astro-ph", "astro-ph.CO"));
        assert!(set_contains("physics:quant-ph", "quant-ph"));
        assert!(set_contains("physics", "astro-ph.CO"));
        assert!(set_contains("physics", "physics.optics"));
        assert!(!set_contains("physics", "math.OC"));
        assert!(set_contains("q-bio:q-bio:NC", "q-bio.NC"));
        assert!(set_contains("eess:eess:SY", "eess.SY"));
    }

    #[test]
    fn leaf_subsets_of_a_set() {
        let listed: Vec<String> = [
            "cs",
            "cs:cs",
            "cs:cs:AI",
            "cs:cs:PF",
            "csx",
            "csx:csx:AA",
            "physics",
            "physics:gr-qc",
            "physics:astro-ph",
            "physics:astro-ph:CO",
            "physics:gr-qc",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(leaf_subsets(&listed, "cs"), ["cs:cs:AI", "cs:cs:PF"]);
        assert_eq!(leaf_subsets(&listed, "cs:cs"), ["cs:cs:AI", "cs:cs:PF"]);
        assert!(leaf_subsets(&listed, "cs:cs:PF").is_empty());
        assert!(leaf_subsets(&listed, "math").is_empty());
        assert_eq!(
            leaf_subsets(&listed, "physics"),
            ["physics:astro-ph:CO", "physics:gr-qc"]
        );
    }

    #[test]
    fn set_day_is_complete_only_when_every_subset_is() {
        let subsets: Vec<String> = ["a", "b", "c"].iter().map(|s| s.to_string()).collect();
        let mut rows: BTreeMap<String, HarvestRow> = BTreeMap::new();
        rows.insert("a".into(), row(5, 9));
        rows.insert("b".into(), row(5, 8));
        match derive_set_day(&subsets, &rows) {
            SetDay::Incomplete { error, records, .. } => {
                assert_eq!(records, 2);
                assert!(error.starts_with("1 of 3 subsets"), "{error}");
                assert!(error.ends_with(": c"), "{error}");
            }
            other => panic!("{other:?}"),
        }
        rows.insert("c".into(), failed(5));
        assert!(matches!(
            derive_set_day(&subsets, &rows),
            SetDay::Incomplete { .. }
        ));
        rows.insert("c".into(), row(5, 7));
        // A row of a subset no longer listed takes no part.
        rows.insert("gone".into(), failed(5));
        assert_eq!(
            derive_set_day(&subsets, &rows),
            SetDay::Complete {
                records: 3,
                skipped: 0,
                as_of: Utc.with_ymd_and_hms(2026, 11, 7, 12, 0, 0).unwrap(),
            }
        );
    }

    #[test]
    fn aliases_are_symmetric() {
        assert_eq!(alias("cs.SY"), Some("eess.SY"));
        assert_eq!(alias("eess.SY"), Some("cs.SY"));
        assert_eq!(alias("cs.DC"), None);
    }
}
