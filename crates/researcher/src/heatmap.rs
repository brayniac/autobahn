//! The geometry of a calendar heatmap, ported from autobahn's
//! `web/src/lib/heatmap.ts` (`grid` and `level`). One column per week,
//! Sunday first; one 10 px square per UTC day from `from` to `to` with a
//! 2 px gap; month labels over the first week column that starts in each
//! month; Mon, Wed and Fri row labels; and a square's level from 0 (empty)
//! to 4, scaled to the busiest day. [`crate::portal`] draws it as SVG.

use chrono::{Datelike, Duration, NaiveDate};
use std::collections::BTreeMap;

/// The number of levels, empty first: 0 to 4.
pub const LEVELS: i64 = 5;
/// The side of a square.
pub const SIZE: i64 = 10;
const GAP: i64 = 2;
/// The distance from one square to the next.
pub const STEP: i64 = SIZE + GAP;
const LEFT: i64 = 26;
const TOP: i64 = 14;

pub const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// One day's square.
#[derive(Debug, Clone, PartialEq)]
pub struct Cell {
    pub day: NaiveDate,
    pub x: i64,
    pub y: i64,
    pub value: i64,
    pub level: i64,
}

/// A text label and where it goes.
#[derive(Debug, Clone, PartialEq)]
pub struct Label {
    pub x: i64,
    pub y: i64,
    pub text: &'static str,
}

/// Where the "Less" label, the legend squares and "More" go.
#[derive(Debug, Clone, PartialEq)]
pub struct Legend {
    pub y: i64,
    pub less_x: i64,
    pub squares_x: i64,
    pub more_x: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Grid {
    pub width: i64,
    pub height: i64,
    pub cells: Vec<Cell>,
    pub months: Vec<Label>,
    pub weekdays: Vec<Label>,
    pub legend: Legend,
    /// The sum of the values.
    pub total: i64,
    /// Days with a value above 0.
    pub active: i64,
    /// The largest value.
    pub max: i64,
    /// The earliest day with the largest value, if any value is above 0.
    pub busiest: Option<NaiveDate>,
}

/// The level of `v` against the busiest day's `max`: 0 for none, else 1
/// to 4, `ceil(4 v / max)`.
pub fn level(v: i64, max: i64) -> i64 {
    if v <= 0 || max <= 0 {
        return 0;
    }
    ((4 * v + max - 1) / max).clamp(1, 4)
}

/// The grid for the days from `from` to `to`, taking each day's value from
/// `values`. A day missing from `values` is 0. Empty if `to` is before
/// `from`.
pub fn grid(from: NaiveDate, to: NaiveDate, values: &BTreeMap<NaiveDate, i64>) -> Grid {
    let start = from - Duration::days(from.weekday().num_days_from_sunday() as i64);
    let weeks = if to < from {
        0
    } else {
        (to - start).num_days() / 7 + 1
    };
    let mut g = Grid {
        width: LEFT + weeks * STEP + 16,
        height: TOP + 7 * STEP + 18,
        cells: Vec::new(),
        months: Vec::new(),
        weekdays: ["Mon", "Wed", "Fri"]
            .iter()
            .enumerate()
            .map(|(i, text)| Label {
                x: 0,
                y: TOP + (2 * i as i64 + 1) * STEP + SIZE - 1,
                text,
            })
            .collect(),
        legend: Legend {
            y: TOP + 7 * STEP + 6,
            less_x: LEFT,
            squares_x: LEFT + 26,
            more_x: LEFT + 30 + LEVELS * STEP,
        },
        total: 0,
        active: 0,
        max: 0,
        busiest: None,
    };
    let days: Vec<NaiveDate> = from.iter_days().take_while(|d| *d <= to).collect();
    for d in &days {
        let v = values.get(d).copied().unwrap_or(0);
        if v > g.max {
            g.max = v;
            g.busiest = Some(*d);
        }
        g.total += v;
        if v > 0 {
            g.active += 1;
        }
    }
    let mut last_month = None;
    for d in days {
        let col = (d - start).num_days() / 7;
        let row = d.weekday().num_days_from_sunday() as i64;
        // A month's label sits over the first week column that starts in
        // it, or over the first column if the range starts mid-week.
        if (row == 0 || d == from) && last_month != Some(d.month0()) {
            g.months.push(Label {
                x: LEFT + col * STEP,
                y: 9,
                text: MONTHS[d.month0() as usize],
            });
            last_month = Some(d.month0());
        }
        let value = values.get(&d).copied().unwrap_or(0);
        g.cells.push(Cell {
            day: d,
            x: LEFT + col * STEP,
            y: TOP + row * STEP,
            value,
            level: level(value, g.max),
        });
    }
    g
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> NaiveDate {
        s.parse().unwrap()
    }

    /// autobahn's `level` cases.
    #[test]
    fn levels() {
        for (v, max, want) in [
            (0, 8, 0),
            (1, 8, 1),
            (2, 8, 1),
            (3, 8, 2),
            (4, 8, 2),
            (5, 8, 3),
            (6, 8, 3),
            (7, 8, 4),
            (8, 8, 4),
            (5, 0, 0),
            (-1, 8, 0),
            (1, 1000, 1),
        ] {
            assert_eq!(level(v, max), want, "{v} of {max}");
        }
    }

    /// autobahn's first grid case: 2026-12-06 is a Sunday.
    #[test]
    fn puts_a_day_in_its_week_column_and_weekday_row() {
        let values: BTreeMap<NaiveDate, i64> = [
            (d("2026-12-06"), 1),
            (d("2026-12-07"), 2),
            (d("2026-12-09"), 4),
            (d("2026-12-10"), 8),
        ]
        .into_iter()
        .collect();
        let g = grid(d("2026-12-06"), d("2026-12-12"), &values);
        assert_eq!(g.cells.len(), 7);
        // Sunday is the first row of the first column; the next day is a
        // row down; Saturday is the last row of the same column.
        assert_eq!((g.cells[0].x, g.cells[0].y), (26, 14));
        assert_eq!((g.cells[1].x, g.cells[1].y), (26, 26));
        assert_eq!((g.cells[6].x, g.cells[6].y), (26, 14 + 6 * 12));
        let months: Vec<&str> = g.months.iter().map(|m| m.text).collect();
        assert_eq!(months, ["Dec"]);
        assert_eq!((g.total, g.active, g.max), (15, 4, 8));
        assert_eq!(g.busiest, Some(d("2026-12-10")));
        let levels: Vec<i64> = g.cells.iter().map(|c| c.level).collect();
        assert_eq!(levels, [1, 1, 0, 2, 4, 0, 0]);
        assert_eq!(g.width, 26 + 12 + 16);
        assert_eq!(g.height, 14 + 7 * 12 + 18);
    }

    /// autobahn's second grid case.
    #[test]
    fn starts_the_first_column_on_the_sunday_before_from() {
        let g = grid(d("2026-12-09"), d("2026-12-13"), &BTreeMap::new());
        // Wednesday is row 3; Sunday the 13th starts a second column.
        assert_eq!((g.cells[0].x, g.cells[0].y), (26, 14 + 3 * 12));
        // Saturday the 12th is the last row of the first column.
        assert_eq!((g.cells[3].x, g.cells[3].y), (26, 14 + 6 * 12));
        assert_eq!((g.cells[4].x, g.cells[4].y), (26 + 12, 14));
        assert!(g.cells.iter().all(|c| c.level == 0));
        assert_eq!(g.busiest, None);
    }

    /// autobahn's third grid case: 2026-11-30 is a Monday and the next
    /// Sunday is in December, so only the part week at the start can carry
    /// the November label.
    #[test]
    fn labels_the_month_of_a_part_week_at_the_start() {
        let g = grid(d("2026-11-30"), d("2026-12-12"), &BTreeMap::new());
        let months: Vec<&str> = g.months.iter().map(|m| m.text).collect();
        assert_eq!(months, ["Nov", "Dec"]);
        assert_eq!(g.months[0].x, 26);
        assert_eq!(g.months[1].x, 26 + 12);
    }

    /// Over half a year, each month's label sits over the column of the
    /// first Sunday in that month.
    #[test]
    fn labels_each_month_at_its_first_week() {
        // 2026-06-14 is a Sunday; 2026-12-14 a Monday.
        let g = grid(d("2026-06-14"), d("2026-12-14"), &BTreeMap::new());
        let got: Vec<(&str, i64)> = g.months.iter().map(|m| (m.text, m.x)).collect();
        // First Sundays: Jul 5, Aug 2, Sep 6, Oct 4, Nov 1, Dec 6; columns
        // counted in weeks from Jun 14.
        let col = |s: &str| 26 + (d(s) - d("2026-06-14")).num_days() / 7 * 12;
        assert_eq!(
            got,
            [
                ("Jun", 26),
                ("Jul", col("2026-07-05")),
                ("Aug", col("2026-08-02")),
                ("Sep", col("2026-09-06")),
                ("Oct", col("2026-10-04")),
                ("Nov", col("2026-11-01")),
                ("Dec", col("2026-12-06")),
            ]
        );
        assert_eq!(g.cells.len(), 184);
        assert_eq!(g.cells.last().unwrap().x, col("2026-12-13"));
    }

    #[test]
    fn an_empty_range_has_no_cells() {
        let g = grid(d("2026-12-09"), d("2026-12-08"), &BTreeMap::new());
        assert!(g.cells.is_empty() && g.months.is_empty());
        assert_eq!(g.width, 26 + 16);
    }

    #[test]
    fn a_one_day_range_has_one_column() {
        // 2026-12-12 is a Saturday: the last row of its column.
        let g = grid(d("2026-12-12"), d("2026-12-12"), &BTreeMap::new());
        assert_eq!(g.cells.len(), 1);
        assert_eq!((g.cells[0].x, g.cells[0].y), (26, 14 + 6 * 12));
        assert_eq!(g.width, 26 + 12 + 16);
    }

    /// 2027-03-01 is a Monday, so the column holding it starts on Sunday
    /// 2027-02-28, in February; March's label goes over the next column,
    /// which starts on Sunday 2027-03-07.
    #[test]
    fn a_month_starting_mid_week_is_labelled_at_its_first_sunday() {
        let g = grid(d("2027-02-21"), d("2027-03-20"), &BTreeMap::new());
        let got: Vec<(&str, i64)> = g.months.iter().map(|m| (m.text, m.x)).collect();
        assert_eq!(got, [("Feb", 26), ("Mar", 26 + 2 * 12)]);
    }

    #[test]
    fn row_labels_and_legend() {
        let g = grid(d("2026-12-06"), d("2026-12-12"), &BTreeMap::new());
        let rows: Vec<(&str, i64)> = g.weekdays.iter().map(|w| (w.text, w.y)).collect();
        // Monday is row 1: its label's baseline is at the bottom of the
        // square.
        assert_eq!(
            rows,
            [
                ("Mon", 14 + 12 + 9),
                ("Wed", 14 + 36 + 9),
                ("Fri", 14 + 60 + 9)
            ]
        );
        assert_eq!(
            g.legend,
            Legend {
                y: 14 + 84 + 6,
                less_x: 26,
                squares_x: 52,
                more_x: 26 + 30 + 60
            }
        );
    }
}
