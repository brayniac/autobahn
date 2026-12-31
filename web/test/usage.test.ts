import { fireEvent, render, screen, within } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import Usage from "../src/pages/Usage.svelte";
import { coverage } from "../src/lib/format";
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

// The real COST_NOTE (service/accounting.rs).
const COST_NOTE =
  "cost_usd is notional (the agent's figure at list prices), not a " +
  "charge for subscription use. Lead-session usage counts only windows " +
  "recorded with record_lead_usage; a task's lead usage counts only " +
  "windows during which no other task's lease interval overlaps.";

const SCORECARD_NOTE =
  "Kind: the first, in the order design, experiment, feature, bug, " +
  "docs, of the kind labels the task has (kind_source label); else " +
  "its workstream (kind_source workstream); else other. Labels and " +
  "workstream are the task's current ones. Attempts with no review " +
  "are left out of the rates and times and counted as unreviewed; an " +
  "attempt's verdict is its latest review's. Failed attempts are " +
  "counted and shown as failed, reviewed or not, and are not treated " +
  "as rejections. First attempt: the first reviewed attempt by that " +
  "worker and model on the task. Times are nearest-rank percentiles " +
  "over reviewed attempts with a duration. Tokens and cost per " +
  "accepted task sum all attempts by the worker and model on the " +
  "row's tasks (reviewed, unreviewed and failed, including tasks with " +
  "no reviewed attempt) and divide by the tasks ever accepted; review " +
  "and lead-session usage are not counted. Cost is notional. With " +
  "from, a worker and model's task is counted, with all its attempts, " +
  "when its first attempt on the task was recorded on or after that " +
  "day.";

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
  note: COST_NOTE,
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
  heatmaps: {
    from: "2026-12-10",
    to: "2026-12-10",
    days: [
      {
        day: "2026-12-10",
        events: 1,
        completed: 0,
        cost_usd: 1.75,
        records: 4,
        with_cost: 4,
        tokens: 1700,
      },
    ],
    note: COST_NOTE,
    not_covered: "Not counted: nothing.",
  },
  project_filter: null,
  project_note: null,
  project_clear_href: "/usage?days=3",
  project_keys: ["OPS", "WEB"],
  period_links: [
    { days: 7, href: "/usage?days=7", current: false },
    { days: 30, href: "/usage?days=30", current: false },
  ],
  json_href: "/usage.json?days=3",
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
    // The real SCORECARD_NOTE (service/scorecard.rs), so a fixed sentence
    // of the page that repeats it fails the test below.
    note: SCORECARD_NOTE,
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

const stubChart = () => {
  // jsdom has no canvas or matchMedia; the chart is not under test here.
  vi.stubGlobal("matchMedia", () => ({
    matches: false,
    addEventListener() {},
    removeEventListener() {},
  }));
  HTMLCanvasElement.prototype.getContext = (() =>
    null) as unknown as typeof HTMLCanvasElement.prototype.getContext;
};

const FILTERED: UsageData = {
  ...DATA,
  project_filter: "WEB",
  project_clear_href: "/usage?days=3",
  period_links: [
    { days: 7, href: "/usage?project=WEB&days=7", current: false },
  ],
  json_href: "/usage.json?project=WEB&days=3",
};

describe("Usage page layout", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("puts every method note once, in one closed details under the H1", () => {
    stubChart();
    const { container } = render(Usage, { data: DATA });
    const details = container.querySelectorAll("details");
    expect(details).toHaveLength(1);
    const method = details[0];
    expect(method.classList.contains("method")).toBe(true);
    expect(method.open).toBe(false);
    expect(method.querySelector("summary")!.textContent).toBe(
      "How these numbers are counted",
    );
    expect(method.previousElementSibling!.tagName).toBe("H1");
    const flat = (t: string | null) => t!.replace(/\s+/g, " ");
    const all = flat(container.textContent);
    for (const text of [
      "cost_usd is notional (the agent's figure at list prices)",
      "Not counted: nothing.",
      "Unattributed lead is part of lead sessions",
      "A task's spend is its attempts",
      "records with a recorded cost / all records",
      "each square is one UTC day",
      "Attempts with no review are left out of the rates and times",
      "left out of the rates",
      'a row marked "few" has under 10 tasks.',
    ]) {
      const n = all.split(text).length - 1;
      expect(n, text).toBe(1);
      expect(flat(method.textContent), text).toContain(text);
    }
  });

  it("orders the sections: projects, per day, heatmaps, breakdown, scorecard", () => {
    stubChart();
    const { container } = render(Usage, { data: DATA });
    expect(
      [...container.querySelectorAll("section > h2")].map((h) => h.textContent),
    ).toEqual([
      "By project",
      "Per day",
      "Activity, completions and spend",
      "Breakdown",
      "Model scorecard",
    ]);
  });

  it("renders the heatmaps with and without the project filter", () => {
    stubChart();
    for (const data of [DATA, FILTERED]) {
      const { container, unmount } = render(Usage, { data });
      expect(container.querySelectorAll(".heatmap")).toHaveLength(3);
      unmount();
    }
  });

  it("shows a partly costed cell's dollars, with the coverage as its title", () => {
    stubChart();
    const partial: UsageData = {
      ...DATA,
      projects: [{ ...DATA.projects[0], total: spend(1.75, 1700, 4, 3) }],
      top_tasks: [{ ...DATA.top_tasks[0], ...spend(1.75, 1700, 4, 3) }],
    };
    const { container } = render(Usage, { data: partial });
    const cells = [...container.querySelectorAll("td")].filter(
      (td) => td.getAttribute("title") === "3/4 records with a recorded cost",
    );
    expect(cells).toHaveLength(2);
    for (const td of cells) expect(td.textContent!.trim()).toBe("1.75");
  });

  it("gives a fully costed cell no coverage title", () => {
    stubChart();
    const { container } = render(Usage, { data: DATA });
    const titled = [...container.querySelectorAll("td[title]")];
    expect(titled).toHaveLength(0);
    expect(coverage(spend(1.75, 1700, 4, 4))).toBeUndefined();
    expect(coverage(spend(null, 0, 4))).toBeUndefined();
  });
});

describe("Usage page project filter", () => {
  afterEach(() => vi.unstubAllGlobals());

  it("offers every project and names no filter without one", () => {
    stubChart();
    const { container } = render(Usage, { data: DATA });
    const select = container.querySelector(
      "select[name=project]",
    ) as HTMLSelectElement;
    expect([...select.options].map((o) => o.value)).toEqual(["", "OPS", "WEB"]);
    expect(select.value).toBe("");
    expect(screen.queryByText(/project: /)).toBeNull();
    expect(container.querySelector(".project-note")).toBeNull();
  });

  it("names the filter with a link that clears it, and keeps it in links", () => {
    stubChart();
    const { container } = render(Usage, { data: FILTERED });
    const clear = screen.getByRole("link", { name: "project: WEB ✕" });
    expect(clear.getAttribute("href")).toBe("/usage?days=3");
    expect(
      (container.querySelector("select[name=project]") as HTMLSelectElement)
        .value,
    ).toBe("WEB");
    expect(
      screen.getByRole("link", { name: "7 days" }).getAttribute("href"),
    ).toBe("/usage?project=WEB&days=7");
    expect(
      screen
        .getByRole("link", { name: "/usage.json?project=WEB&days=3" })
        .getAttribute("href"),
    ).toBe("/usage.json?project=WEB&days=3");
  });

  it("notes an unknown key and links every project", () => {
    stubChart();
    const { container } = render(Usage, {
      data: {
        ...DATA,
        projects: [],
        project_filter: "NOPE",
        project_note: 'no project with key "NOPE"',
      },
    });
    const note = container.querySelector(".project-note")!;
    expect(note.textContent).toContain('no project with key "NOPE"');
    expect(
      within(note as HTMLElement)
        .getByRole("link", { name: "every project" })
        .getAttribute("href"),
    ).toBe("/usage?days=3");
    expect(screen.getByRole("link", { name: "project: NOPE ✕" })).toBeTruthy();
  });

  it("submits the select as a navigation that keeps the period", async () => {
    stubChart();
    const navigate = vi.fn();
    const { container } = render(Usage, { data: DATA, navigate });
    const select = container.querySelector(
      "select[name=project]",
    ) as HTMLSelectElement;
    select.value = "WEB";
    await fireEvent.submit(container.querySelector("form.filters")!);
    expect(navigate).toHaveBeenLastCalledWith("/usage?project=WEB&days=3");
    select.value = "";
    await fireEvent.submit(container.querySelector("form.filters")!);
    expect(navigate).toHaveBeenLastCalledWith("/usage?days=3");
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
    expect(screen.getByText(COST_NOTE)).toBeTruthy();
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
    expect(container.textContent).toContain(SCORECARD_NOTE);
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
