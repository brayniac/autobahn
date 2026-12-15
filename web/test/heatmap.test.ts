import { fireEvent, render, screen } from "@testing-library/svelte";
import { readFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, describe, expect, it, vi } from "vitest";
import Heatmap from "../src/lib/Heatmap.svelte";
import { grid, level } from "../src/lib/heatmap";
import type { Heatmaps } from "../src/lib/types/api";

// 2026-12-06 is a Sunday; 2026-12-10 a Thursday.
const DATA: Heatmaps = {
  from: "2026-12-06",
  to: "2026-12-12",
  days: [
    {
      day: "2026-12-06",
      events: 1,
      completed: 0,
      cost_usd: 0.125,
      records: 1,
      with_cost: 1,
      tokens: 10,
    },
    {
      day: "2026-12-07",
      events: 2,
      completed: 1,
      cost_usd: 0.5,
      records: 1,
      with_cost: 1,
      tokens: 1500,
    },
    {
      day: "2026-12-09",
      events: 4,
      completed: 2,
      cost_usd: 1.0,
      records: 1,
      with_cost: 1,
      tokens: 3000,
    },
    {
      day: "2026-12-10",
      events: 8,
      completed: 0,
      cost_usd: 2.0,
      records: 1,
      with_cost: 1,
      tokens: 40,
    },
  ],
  note: "note",
  not_covered: "not covered",
};

afterEach(() => vi.restoreAllMocks());

/** The class of each square, in day order, of the nth heatmap. */
function levels(container: Element, n: number): string[] {
  const svg = container.querySelectorAll(".heatmap")[n].querySelector("svg")!;
  return [...svg.querySelectorAll("rect")]
    .filter((r) => r.querySelector("title"))
    .map((r) => r.getAttribute("class")!);
}

describe("level", () => {
  it.each([
    [0, 8, 0],
    [1, 8, 1],
    [2, 8, 1],
    [3, 8, 2],
    [4, 8, 2],
    [5, 8, 3],
    [8, 8, 4],
    [5, 0, 0],
  ])("%s of %s is level %s", (v, max, want) =>
    expect(level(v, max)).toBe(want),
  );
});

describe("grid", () => {
  it("puts a day in its week column and weekday row", () => {
    const g = grid(DATA.from, DATA.to, DATA.days, (d) => d.events);
    expect(g.cells).toHaveLength(7);
    // Sunday is the first row of the first column; the next day is a row down.
    expect([g.cells[0].x, g.cells[0].y]).toEqual([26, 14]);
    expect([g.cells[1].x, g.cells[1].y]).toEqual([26, 26]);
    expect(g.months.map((m) => m.text)).toEqual(["Dec"]);
    expect([g.total, g.active, g.max]).toEqual([15, 4, 8]);
  });

  it("starts the first column on the Sunday before `from`", () => {
    const g = grid("2026-12-09", "2026-12-13", [], () => 0);
    // Wednesday is row 3; Sunday the 13th starts a second column.
    expect([g.cells[0].x, g.cells[0].y]).toEqual([26, 14 + 3 * 12]);
    expect(g.cells[4].x).toBe(26 + 12);
    expect(g.cells.every((c) => c.level === 0)).toBe(true);
  });

  it("labels the month of a part week at the start", () => {
    // 2026-11-30 is a Monday and the next Sunday is in December, so only
    // the part week at the start can carry the November label.
    const g = grid("2026-11-30", "2026-12-12", [], () => 0);
    expect(g.months.map((m) => m.text)).toEqual(["Nov", "Dec"]);
  });
});

describe("Heatmap", () => {
  it("draws the three heatmaps with their steps", () => {
    const { container } = render(Heatmap, { data: DATA });
    expect(
      [...container.querySelectorAll(".heatmap h3")].map((h) => h.textContent),
    ).toEqual(["Activity", "Completed", "Spend"]);
    // Events 1,2,0,4,8 against a busiest day of 8: levels 1,1,0,2,4.
    expect(levels(container, 0)).toEqual([
      "l1",
      "l1",
      "l0",
      "l2",
      "l4",
      "l0",
      "l0",
    ]);
    // Completed 0,1,0,2 against 2: levels 0,2,0,4.
    expect(levels(container, 1)).toEqual([
      "l0",
      "l2",
      "l0",
      "l4",
      "l0",
      "l0",
      "l0",
    ]);
  });

  it("draws the legend with all five steps, empty first", () => {
    const { container } = render(Heatmap, { data: DATA });
    const svg = container.querySelector(".heatmap svg")!;
    const legend = [...svg.querySelectorAll("rect")]
      .filter((r) => !r.querySelector("title"))
      .map((r) => r.getAttribute("class"));
    expect(legend).toEqual(["l0", "l1", "l2", "l3", "l4"]);
    const labels = [...svg.querySelectorAll("text")].map((t) => t.textContent);
    expect(labels).toContain("Less");
    expect(labels).toContain("More");
  });

  it("describes each square and the total as text", () => {
    const { container } = render(Heatmap, { data: DATA });
    const titles = [
      ...container.querySelectorAll(".heatmap")[0].querySelectorAll("title"),
    ].map((t) => t.textContent);
    expect(titles[0]).toBe("Events: 15 events over 4 active days");
    expect(titles).toContain("2026-12-10: 8 events");
    expect(
      screen.getByText(
        "Events: 15 events in total, 4 active days, busiest day 8 events",
      ),
    ).toBeTruthy();
  });

  it("shows notional cost first, to the cent, and switches to tokens", async () => {
    const { container } = render(Heatmap, { data: DATA });
    const cost = screen.getByRole("button", { name: "Notional cost" });
    const tokens = screen.getByRole("button", { name: "Total tokens" });
    expect(cost.getAttribute("aria-pressed")).toBe("true");
    expect(tokens.getAttribute("aria-pressed")).toBe("false");
    // 0.125 rounds as Rust's {:.2} does, to even.
    expect(
      screen.getByText(
        /^Notional cost: \$3\.62 in total, 4 active days, busiest day \$2\.00$/,
      ),
    ).toBeTruthy();
    // Cost .125,.5,0,1,2 against 2.
    expect(levels(container, 2)).toEqual([
      "l1",
      "l1",
      "l0",
      "l2",
      "l4",
      "l0",
      "l0",
    ]);

    await fireEvent.click(tokens);
    expect(cost.getAttribute("aria-pressed")).toBe("false");
    expect(tokens.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByText(/^Tokens: 4,550 tokens in total/)).toBeTruthy();
    expect(container.textContent).not.toContain("Notional cost: ");
    // Tokens 10,1500,0,3000,40 against 3000.
    expect(levels(container, 2)).toEqual([
      "l1",
      "l2",
      "l0",
      "l4",
      "l1",
      "l0",
      "l0",
    ]);
    // One spend heatmap shows at a time.
    expect(container.querySelectorAll(".heatmap svg")).toHaveLength(3);

    await fireEvent.click(cost);
    expect(cost.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByText(/^Notional cost: \$3\.62 in total/)).toBeTruthy();
  });

  it("shows unknown cost for uncosted days and costed counts for mixed days", () => {
    render(Heatmap, {
      data: {
        ...DATA,
        days: [
          {
            day: "2026-12-10",
            events: 1,
            completed: 1,
            cost_usd: null,
            records: 2,
            with_cost: 0,
            tokens: 13500,
          },
        ],
      },
    });
    expect(
      screen.getByText("Notional cost: unknown (0/2 records costed)"),
    ).toBeTruthy();

    render(Heatmap, {
      data: {
        ...DATA,
        days: [
          {
            day: "2026-12-10",
            events: 2,
            completed: 2,
            cost_usd: 4.0,
            records: 2,
            with_cost: 1,
            tokens: 15000,
          },
        ],
      },
    });
    expect(
      screen.getByText(
        /^Notional cost: \$4\.00 \(1\/2 records costed\) in total, 1 active days, busiest day \$4\.00$/,
      ),
    ).toBeTruthy();
  });

  it("an empty period has no busiest day and all squares empty", () => {
    const { container } = render(Heatmap, {
      data: { ...DATA, days: [] },
    });
    expect(levels(container, 0).every((c) => c === "l0")).toBe(true);
    expect(
      screen.getAllByText("Events: 0 events in total, 0 active days"),
    ).toHaveLength(1);
  });

  it("renders label text, not markup", () => {
    const { container } = render(Heatmap, { data: DATA });
    expect(container.querySelector("script")).toBeNull();
  });

  // The steps are classes the theme fills from variables, so a change of
  // colour scheme needs no redraw: the component listens for nothing and
  // sets no fill of its own. The next test checks the stylesheet half.
  it("draws with classes only and does not watch the colour scheme", () => {
    const src = readFileSync(
      join(import.meta.dirname, "../src/lib/Heatmap.svelte"),
      "utf8",
    );
    expect(src).not.toMatch(/matchMedia/);
    const { container } = render(Heatmap, { data: DATA });
    expect(container.querySelector("[fill]")).toBeNull();
    expect(container.querySelector("[style*='fill']")).toBeNull();
  });

  it("the theme fills each step from its own variable in both schemes", () => {
    const css = readFileSync(
      join(import.meta.dirname, "../src/theme.css"),
      "utf8",
    );
    for (let i = 0; i < 5; i++) {
      expect(css).toMatch(
        new RegExp(
          `\\.heatmap svg \\.l${i}\\s*\\{\\s*fill:\\s*var\\(--heat-${i}\\);`,
        ),
      );
    }
    const dark = css.slice(css.indexOf("@media (prefers-color-scheme: dark)"));
    for (let i = 0; i < 5; i++) {
      expect(dark).toMatch(new RegExp(`--heat-${i}:\\s*#`));
    }
  });
});
