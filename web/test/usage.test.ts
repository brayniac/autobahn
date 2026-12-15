import { render, screen } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import Usage from "../src/pages/Usage.svelte";
import {
  dailyConfig,
  dayRange,
  palette,
  projectsConfig,
} from "../src/lib/usageChart";
import type {
  Report,
  ScorecardRow,
  Spend,
  UsageData,
} from "../src/lib/types/api";

const spend = (
  cost: number | null,
  tokens: number,
  records = 2,
  withCost = cost === null ? 0 : records,
): Spend => ({
  records,
  with_usage: tokens > 0 || cost !== null ? records : 0,
  with_cost: withCost,
  input_tokens: tokens,
  output_tokens: 0,
  cache_read_tokens: 0,
  cache_write_tokens: 0,
  turns: 1,
  cost_usd: cost,
  tokens,
});

const NONE = spend(null, 0, 0, 0);

const ROW: ScorecardRow = {
  kind: "bug",
  kind_source: "label",
  worker: "pi",
  model: "m",
  tasks: 12,
  small_sample: false,
  attempts: 14,
  unreviewed: 2,
  failed: 4,
  first_accepted: 6,
  first_acceptance_rate: 0.5,
  ever_accepted: 9,
  ever_acceptance_rate: 0.75,
  mean_attempts_to_accept: 1.25,
  timed_attempts: 14,
  median_ms: 45_000,
  p90_ms: 960_000,
  attempts_with_tokens: 16,
  attempts_with_cost: 3,
  tokens_per_accepted_task: 1234.6,
  cost_per_accepted_task_usd: 0.5,
  first_seen: "2026-12-08",
  last_seen: "2026-12-10",
};

const REPORT: Report = {
  days: 3,
  from: "2026-12-08",
  to: "2026-12-10",
  projects: [
    {
      key: "WEB",
      name: "Web <b>site</b>",
      attempts: spend(1.25, 1200),
      reviews: NONE,
      lead: spend(0.5, 500),
      lead_unattributed: NONE,
      total: spend(1.75, 1700),
    },
  ],
  kinds: {
    attempts: spend(1.25, 1200),
    reviews: NONE,
    lead: spend(0.5, 500),
    lead_unattributed: NONE,
    total: spend(1.75, 1700),
  },
  by_model: [
    { kind: "attempt", worker: "pi", model: null, ...spend(1.25, 1200) },
    { kind: "lead", worker: null, model: "m", ...spend(0.125, 500) },
  ],
  top_tasks: [
    { task: "WEB-1", title: "T", project: "WEB", ...spend(1.75, 1700) },
  ],
  daily: [
    {
      day: "2026-12-10",
      attempts_cost_usd: 1.25,
      reviews_cost_usd: null,
      lead_cost_usd: 0.5,
      cost_usd: 1.75,
      records: 4,
      with_cost: 4,
      tokens: 1700,
    },
  ],
  note: "Cost is notional.",
  not_covered: "Not counted: nothing.",
};

const COLOURS = {
  attempts: "#a1",
  reviews: "#b2",
  lead: "#c3",
  tokens: "#d4",
  text: "#e5",
  grid: "#f6",
};

afterEach(() => {
  document.documentElement.removeAttribute("style");
});

const DATA: UsageData = {
  ...REPORT,
  scorecard: {
    from: "2026-12-08",
    rows: [
      ROW,
      {
        ...ROW,
        kind: "web-ui",
        kind_source: "workstream",
        model: null,
        tasks: 0,
        small_sample: true,
        first_accepted: 0,
        first_acceptance_rate: null,
        ever_accepted: 0,
        ever_acceptance_rate: null,
        mean_attempts_to_accept: null,
        median_ms: null,
        p90_ms: null,
        tokens_per_accepted_task: null,
        cost_per_accepted_task_usd: null,
      },
    ],
    reviewed_attempts: 14,
    unreviewed_attempts: 2,
    min_tasks: 10,
    note: "How it is counted.",
  },
};

describe("chart data mapping", () => {
  it("lists every day of the period, zero where there is no usage", () => {
    expect(dayRange("2026-12-08", "2026-12-10")).toEqual([
      "2026-12-08",
      "2026-12-09",
      "2026-12-10",
    ]);
    const c = dailyConfig(REPORT, COLOURS);
    expect(c.data.labels).toEqual(["2026-12-08", "2026-12-09", "2026-12-10"]);
    const by = Object.fromEntries(
      c.data.datasets.map((d) => [d.label, d.data]),
    );
    expect(by["Worker attempts"]).toEqual([0, 0, 1.25]);
    expect(by["Reviews"]).toEqual([0, 0, 0]);
    expect(by["Lead sessions"]).toEqual([0, 0, 0.5]);
    expect(by["Total tokens"]).toEqual([0, 0, 1700]);
  });

  it("stacks the cost bars on one axis and puts tokens on the other", () => {
    const sets = dailyConfig(REPORT, COLOURS).data.datasets;
    expect(sets.map((d) => d.type)).toEqual(["bar", "bar", "bar", "line"]);
    expect(sets.map((d) => (d as { yAxisID: string }).yAxisID)).toEqual([
      "cost",
      "cost",
      "cost",
      "tokens",
    ]);
  });

  it("maps projects to stacked cost by kind", () => {
    const c = projectsConfig(REPORT, COLOURS);
    expect(c.data.labels).toEqual(["WEB"]);
    expect(c.data.datasets.map((d) => d.data)).toEqual([[1.25], [0], [0.5]]);
  });

  it("takes every colour from the palette it is given", () => {
    const sets = dailyConfig(REPORT, COLOURS).data
      .datasets as unknown as Record<string, string>[];
    expect(sets[0].backgroundColor).toBe("#a1");
    expect(sets[1].backgroundColor).toBe("#b2");
    expect(sets[2].backgroundColor).toBe("#c3");
    expect(sets[3].borderColor).toBe("#d4");
    const p = projectsConfig(REPORT, COLOURS).data
      .datasets as unknown as Record<string, string>[];
    expect(p.map((d) => d.backgroundColor)).toEqual(["#a1", "#b2", "#c3"]);
  });
});

describe("palette", () => {
  it("reads the --chart-* variables when called, so a new scheme shows", () => {
    const root = document.documentElement;
    root.style.setProperty("--chart-attempts", " #111 ");
    root.style.setProperty("--chart-text", "#222");
    root.style.setProperty("--chart-grid", "#333");
    expect(palette().attempts).toBe("#111");
    expect(palette().text).toBe("#222");
    expect(palette().grid).toBe("#333");
    root.style.setProperty("--chart-attempts", "#999");
    expect(palette().attempts).toBe("#999");
  });
});

describe("Usage page", () => {
  it("shows the notes, links the other periods and lists the tables", () => {
    // jsdom has no canvas or matchMedia; the chart is not under test here.
    vi.stubGlobal("matchMedia", () => ({
      addEventListener() {},
      removeEventListener() {},
    }));
    HTMLCanvasElement.prototype.getContext = (() =>
      null) as unknown as typeof HTMLCanvasElement.prototype.getContext;
    const { container } = render(Usage, { data: DATA });
    expect(screen.getByText("Cost is notional.")).toBeTruthy();
    expect(screen.getByText("Not counted: nothing.")).toBeTruthy();
    expect(
      screen.getByRole("link", { name: "7 days" }).getAttribute("href"),
    ).toBe("/usage?days=7");
    expect(screen.queryByRole("link", { name: "3 days" })).toBeNull();
    expect(container.querySelectorAll(".scroll-x > table").length).toBe(
      container.querySelectorAll("table").length,
    );
    expect(
      screen.getByRole("link", { name: "WEB-1" }).getAttribute("href"),
    ).toBe("/t/WEB-1");
    expect(container.innerHTML).not.toContain("<b>site</b>");
    // 0.125 is an exact tie: Rust's {:.2} gives 0.12, toFixed(2) 0.13.
    expect(container.textContent).toContain("0.12");
    expect(container.textContent).not.toContain("0.13");
    vi.unstubAllGlobals();
  });

  it("shows the model scorecard with a sample beside every rate", () => {
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    const { container } = render(Usage, { data: DATA });
    const rows = [...container.querySelectorAll("tr")]
      .map((tr) => tr.textContent!.replace(/\s+/g, " ").trim())
      .filter((t) => t.startsWith("bug") || t.startsWith("web-ui"));
    expect(rows).toHaveLength(2);
    expect(rows[0]).toContain("50% (6/12)");
    expect(rows[0]).toContain("75% (9/12)");
    expect(rows[0]).toContain("1.3 (n=9)");
    expect(rows[0]).toContain("45 s (n=14)");
    expect(rows[0]).toContain("16 min (n=14)");
    expect(rows[0]).toContain("1,235 (n=9)");
    expect(rows[0]).toContain("0.50 (n=9, 3/16 attempts counted)");
    expect(rows[0]).toContain("2026-12-08 to 2026-12-10");
    const cells = [...container.querySelectorAll("tbody tr")]
      .find((tr) => tr.textContent!.trim().startsWith("bug"))!
      .querySelectorAll("td");
    // Unreviewed, then Failed, then Seen.
    expect([...cells].slice(-3, -1).map((td) => td.textContent)).toEqual([
      "2",
      "4",
    ]);
    expect(rows[0]).not.toContain("few");
    expect(rows[1]).toContain("web-ui (workstream)");
    expect(rows[1]).toContain("unknown");
    expect(rows[1]).toContain("few");
    expect(container.textContent).toContain("How it is counted.");
    vi.unstubAllGlobals();
  });

  it("shows - for uncosted models and costed counts for partially costed rows", () => {
    vi.stubGlobal("matchMedia", () => ({
      matches: false,
      addEventListener: () => {},
      removeEventListener: () => {},
    }));
    HTMLCanvasElement.prototype.getContext = (() =>
      null) as unknown as typeof HTMLCanvasElement.prototype.getContext;
    const partialData: UsageData = {
      ...DATA,
      by_model: [
        {
          kind: "attempt",
          worker: "agy",
          model: "gemini-uncosted",
          ...spend(null, 13500, 1, 0),
        },
        {
          kind: "attempt",
          worker: "mixed",
          model: "mixed-model",
          ...spend(4.0, 5000, 2, 1),
        },
        {
          kind: "attempt",
          worker: "claude",
          model: "claude-all",
          ...spend(6.0, 3000, 2, 2),
        },
      ],
    };
    const { container } = render(Usage, { data: partialData });
    const textOf = (needle: string) =>
      [...container.querySelectorAll("tbody tr")]
        .find((tr) => tr.textContent?.includes(needle))!
        .textContent!.replace(/\s+/g, " ")
        .trim();
    const uncosted = textOf("gemini-uncosted");
    expect(uncosted).toContain("13500");
    expect(uncosted).toMatch(/\b-\s*$/);
    expect(uncosted).not.toContain("0.00");
    expect(textOf("mixed-model")).toContain("4.00 (1/2)");
    expect(textOf("claude-all")).toMatch(/6\.00$/);
    vi.unstubAllGlobals();
  });
});
