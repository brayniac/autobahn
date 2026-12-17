// The calendar heatmap's geometry, as a function of the data so the tests can
// call it without a DOM. Heatmap.svelte and Research.svelte draw it. One column
// per week (Sunday first), one square per UTC day from `from` to `to`; a
// square's level is 0 (empty) to 4, and the theme fills the class `l<level>`
// (src/theme.css, --heat-0 to --heat-4).

const DAY = 86_400_000;
export const LEVELS = 5;
/** The levels, empty first: 0 to 4. */
export const STEPS = [0, 1, 2, 3, 4];
export const MONTHS = [
  "Jan",
  "Feb",
  "Mar",
  "Apr",
  "May",
  "Jun",
  "Jul",
  "Aug",
  "Sep",
  "Oct",
  "Nov",
  "Dec",
];

const CELL = 10;
const GAP = 2;
const LEFT = 26;
const TOP = 14;
export const STEP = CELL + GAP;
export const SIZE = CELL;

export interface Cell {
  day: string;
  x: number;
  y: number;
  value: number;
  level: number;
}

export interface Label {
  x: number;
  y: number;
  text: string;
}

export interface Grid {
  width: number;
  height: number;
  cells: Cell[];
  months: Label[];
  weekdays: Label[];
  /** Where the "Less" label, the legend squares and "More" go. */
  legend: { y: number; lessX: number; squaresX: number; moreX: number };
  total: number;
  active: number;
  max: number;
  busiestDay: string | null;
}

function parseDay(s: string): number {
  return Date.UTC(+s.slice(0, 4), +s.slice(5, 7) - 1, +s.slice(8, 10));
}

/** The level of `v` against the busiest day: 0 for none, else 1 to 4. */
export function level(v: number, max: number): number {
  if (!v || max <= 0) return 0;
  return Math.min(4, Math.max(1, Math.ceil((4 * v) / max)));
}

/** The grid for `days` between `from` and `to` (YYYY-MM-DD), taking each
 * day's value from `metric`. A day missing from `days` is 0. */
export function grid<T extends { day: string }>(
  from: string,
  to: string,
  days: T[],
  metric: (d: T) => number,
): Grid {
  const byDay = new Map(days.map((d) => [d.day, d]));
  const first = parseDay(from);
  const last = parseDay(to);
  const start = first - new Date(first).getUTCDay() * DAY;
  const weeks = Math.floor((last - start) / DAY / 7) + 1;
  const width = LEFT + weeks * STEP + 16;
  const height = TOP + 7 * STEP + 18;

  const values: { day: string; t: number; value: number }[] = [];
  let max = 0;
  let busiestDay: string | null = null;
  let total = 0;
  let active = 0;
  for (let t = first; t <= last; t += DAY) {
    const day = new Date(t).toISOString().slice(0, 10);
    const d = byDay.get(day);
    const value = d ? metric(d) : 0;
    if (value > max) {
      max = value;
      busiestDay = day;
    }
    total += value;
    if (value > 0) active += 1;
    values.push({ day, t, value });
  }

  const cells: Cell[] = [];
  const months: Label[] = [];
  let lastMonth = -1;
  for (const { day, t, value } of values) {
    const date = new Date(t);
    const col = Math.floor((t - start) / DAY / 7);
    const row = date.getUTCDay();
    // A month's label sits over the first week column that starts in it.
    if ((row === 0 || t === first) && date.getUTCMonth() !== lastMonth) {
      months.push({
        x: LEFT + col * STEP,
        y: 9,
        text: MONTHS[date.getUTCMonth()],
      });
      lastMonth = date.getUTCMonth();
    }
    cells.push({
      day,
      x: LEFT + col * STEP,
      y: TOP + row * STEP,
      value,
      level: level(value, max),
    });
  }
  const legendY = TOP + 7 * STEP + 6;
  return {
    width,
    height,
    cells,
    months,
    weekdays: ["Mon", "Wed", "Fri"].map((text, i) => ({
      x: 0,
      y: TOP + (2 * i + 1) * STEP + CELL - 1,
      text,
    })),
    legend: {
      y: legendY,
      lessX: LEFT,
      squaresX: LEFT + 26,
      moreX: LEFT + 30 + LEVELS * STEP,
    },
    total,
    active,
    max,
    busiestDay,
  };
}
