// The usage charts' data mapping and colours, as functions of a report and a
// palette so the tests can call them without a canvas. UsageChart.svelte
// draws them. The mapping is the one static/charts.js (still used by `/` and
// `/p/KEY`) makes, from the same JSON.
import type { Report } from "./types/api";
import type { ChartConfiguration } from "chart.js";

const DAY = 86_400_000;

/** The theme's chart colours, read from the CSS variables in src/theme.css. */
export interface Palette {
  attempts: string;
  reviews: string;
  lead: string;
  tokens: string;
  text: string;
  grid: string;
}

/** Reads the palette from `el`'s computed style, now, so a redraw after the
 * colour scheme changes picks up the other set. */
export function palette(el: Element = document.documentElement): Palette {
  const css = getComputedStyle(el);
  const v = (name: string) => css.getPropertyValue(name).trim();
  return {
    attempts: v("--chart-attempts"),
    reviews: v("--chart-reviews"),
    lead: v("--chart-lead"),
    tokens: v("--chart-tokens"),
    text: v("--chart-text"),
    grid: v("--chart-grid"),
  };
}

/** Every day from `from` to `to` (YYYY-MM-DD, UTC), inclusive. */
export function dayRange(from: string, to: string): string[] {
  const out: string[] = [];
  const end = Date.parse(`${to}T00:00:00Z`);
  for (let t = Date.parse(`${from}T00:00:00Z`); t <= end; t += DAY) {
    out.push(new Date(t).toISOString().slice(0, 10));
  }
  return out;
}

const base = {
  animation: false,
  maintainAspectRatio: false,
  responsive: true,
} as const;

/** Notional cost by project and kind: stacked horizontal bars. */
export function projectsConfig(r: Report, c: Palette): ChartConfiguration {
  return {
    type: "bar",
    data: {
      labels: r.projects.map((p) => p.key),
      datasets: [
        {
          label: "Worker attempts",
          data: r.projects.map((p) => p.attempts.cost_usd),
          backgroundColor: c.attempts,
        },
        {
          label: "Reviews",
          data: r.projects.map((p) => p.reviews.cost_usd),
          backgroundColor: c.reviews,
        },
        {
          label: "Lead sessions",
          data: r.projects.map((p) => p.lead.cost_usd),
          backgroundColor: c.lead,
        },
      ],
    },
    options: {
      ...base,
      indexAxis: "y",
      scales: {
        x: {
          stacked: true,
          title: { display: true, text: "Notional cost (USD)" },
        },
        y: { stacked: true },
      },
    },
  };
}

/** Notional cost per day by kind (stacked bars) and tokens (a line on the
 * right axis), for every day of the period, zero where there was no usage. */
export function dailyConfig(r: Report, c: Palette): ChartConfiguration {
  const byDay = new Map(r.daily.map((d) => [d.day, d]));
  const days = dayRange(r.from, r.to);
  const pick = (
    f: "attempts_cost_usd" | "reviews_cost_usd" | "lead_cost_usd" | "tokens",
  ) => days.map((s) => byDay.get(s)?.[f] ?? 0);
  const bar = (label: string, data: number[], colour: string) => ({
    type: "bar" as const,
    label,
    data,
    backgroundColor: colour,
    stack: "cost",
    yAxisID: "cost",
  });
  return {
    type: "bar",
    data: {
      labels: days,
      datasets: [
        bar("Worker attempts", pick("attempts_cost_usd"), c.attempts),
        bar("Reviews", pick("reviews_cost_usd"), c.reviews),
        bar("Lead sessions", pick("lead_cost_usd"), c.lead),
        {
          type: "line",
          label: "Total tokens",
          data: pick("tokens"),
          borderColor: c.tokens,
          backgroundColor: c.tokens,
          pointRadius: 0,
          borderWidth: 1.5,
          yAxisID: "tokens",
        },
      ],
    },
    options: {
      ...base,
      scales: {
        x: { stacked: true },
        cost: {
          type: "linear",
          position: "left",
          stacked: true,
          beginAtZero: true,
          title: { display: true, text: "Notional cost (USD)" },
        },
        tokens: {
          type: "linear",
          position: "right",
          beginAtZero: true,
          grid: { drawOnChartArea: false },
          title: { display: true, text: "Tokens" },
        },
      },
    },
  };
}
