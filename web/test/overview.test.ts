import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Overview from "../src/pages/Overview.svelte";
import type { OverviewData, OverviewRow } from "../src/lib/types/api";

const row = (over: Partial<OverviewRow>): OverviewRow => ({
  key: "WEB",
  name: "Website",
  customer: "acme",
  badge: { label: "Quiet", class: "quiet", reason: "no open tasks" },
  backlog: 0,
  ready: 0,
  in_progress: 0,
  review: 0,
  blocked: 0,
  proposed: 0,
  research_flags: 0,
  attention: 0,
  last_activity: "never",
  last_activity_at: null,
  spend_usd: null,
  spend_records: 0,
  spend_with_cost: 0,
  ...over,
});

const DATA: OverviewData = {
  period: { days: 30, from: "2026-11-11", to: "2026-12-10" },
  projects: [
    row({
      key: "NEEDY",
      name: "Needs <u>you</u>",
      badge: {
        label: "Needs you",
        class: "needs-you",
        reason: "1 owner decision, 1 proposed",
      },
      backlog: 1,
      ready: 2,
      in_progress: 3,
      review: 4,
      blocked: 5,
      proposed: 6,
      research_flags: 7,
      attention: 8,
      last_activity: "2 min ago",
      last_activity_at: "2026-12-10 11:58",
      spend_usd: 0.125,
      spend_records: 1,
      spend_with_cost: 1,
    }),
    row({
      key: "DONE",
      name: "Done",
      badge: {
        label: "done",
        class: "quiet",
        reason: "the project is done",
      },
      spend_usd: 1234.5,
      spend_records: 2,
      spend_with_cost: 2,
    }),
  ],
  heatmaps: {
    from: "2026-12-10",
    to: "2026-12-10",
    days: [],
    note: "Cost is notional.",
    not_covered: "Not counted: x.",
  },
};

describe("Overview", () => {
  it("sets the tab title", () => {
    render(Overview, { data: DATA });
    expect(document.title).toBe("Projects · autobahn");
  });

  it("draws each row with the badge the server chose, in the order given", () => {
    const { container } = render(Overview, { data: DATA });
    const rows = [...container.querySelectorAll("tbody tr")];
    expect(rows).toHaveLength(2);
    const a = rows[0].querySelector("a")!;
    expect(a.getAttribute("href")).toBe("/p/NEEDY");
    expect(a.getAttribute("title")).toBe("acme");
    const badge = rows[0].querySelector(".badge")!;
    expect(badge.className).toBe("badge needs-you");
    expect(badge.getAttribute("title")).toBe("1 owner decision, 1 proposed");
    expect(badge.textContent?.trim()).toBe("Needs you");
    const done = rows[1].querySelector(".badge")!;
    expect(done.className).toBe("badge quiet");
    expect(done.textContent?.trim()).toBe("done");
    expect(done.getAttribute("title")).toBe("the project is done");
  });

  it.each([
    ["Needs you", "needs-you"],
    ["With lead", "with-lead"],
    ["Moving", "moving"],
    ["Waiting", "waiting"],
    ["Ready", "ready"],
    ["Quiet", "quiet"],
  ])("draws the %s badge with class %s", (label, cls) => {
    const { container } = render(Overview, {
      data: {
        ...DATA,
        projects: [row({ badge: { label, class: cls, reason: `why ${cls}` } })],
      },
    });
    const badge = container.querySelector(".badge")!;
    expect(badge.className).toBe(`badge ${cls}`);
    expect(badge.getAttribute("title")).toBe(`why ${cls}`);
    expect(badge.textContent?.trim()).toBe(label);
  });

  it("shows counts, last activity with its exact time, and spend", () => {
    const { container } = render(Overview, { data: DATA });
    const cells = [...container.querySelectorAll("tbody tr")[0].children].map(
      (c) => c.textContent?.trim(),
    );
    // Distinct counts, so a column showing another column's number fails.
    expect(cells.slice(2, 10)).toEqual([
      "1",
      "2",
      "3",
      "4",
      "5",
      "6",
      "7",
      "8",
    ]);
    expect(cells[10]).toBe("2 min ago");
    // 0.125 rounds to even, as Rust's {:.2} does.
    expect(cells[11]).toBe("0.12");
    const tds = container
      .querySelectorAll("tbody tr")[0]
      .querySelectorAll("td");
    expect(tds[10].getAttribute("title")).toBe("2026-12-10 11:58");
    const never = container
      .querySelectorAll("tbody tr")[1]
      .querySelectorAll("td");
    expect(never[10].hasAttribute("title")).toBe(false);
    expect(never[11].textContent?.trim()).toBe("1234.50");
  });

  it("shows - for uncosted projects and costed counts for partially costed projects", () => {
    const { container } = render(Overview, {
      data: {
        ...DATA,
        projects: [
          row({
            key: "AGY",
            spend_usd: null,
            spend_records: 2,
            spend_with_cost: 0,
          }),
          row({
            key: "MIX",
            spend_usd: 4.0,
            spend_records: 2,
            spend_with_cost: 1,
          }),
        ],
      },
    });
    const rows = [...container.querySelectorAll("tbody tr")];
    expect(rows[0].querySelector(".spend")!.textContent?.trim()).toBe("-");
    expect(rows[1].querySelector(".spend")!.textContent?.trim()).toBe(
      "4.00 (1/2)",
    );
  });

  it("renders names as text and wraps the table in a scroll box", () => {
    const { container } = render(Overview, { data: DATA });
    expect(container.querySelector("tbody u")).toBeNull();
    expect(screen.getByText(/Needs <u>you<\/u>/)).toBeTruthy();
    expect(container.querySelector(".scroll-x > table")).not.toBeNull();
  });

  it("titles the spend column with the period and links the others", () => {
    render(Overview, {
      data: { ...DATA, period: { ...DATA.period, days: 7 } },
    });
    expect(screen.getByText("Spend 7 d (USD)")).toBeTruthy();
    expect(screen.getByText(/2026-11-11 to 2026-12-10 \(UTC\)/)).toBeTruthy();
    expect(screen.getByText("7 days").tagName).toBe("STRONG");
    expect(
      screen.getByRole("link", { name: "30 days" }).getAttribute("href"),
    ).toBe("/?days=30");
    const links = screen.getAllByRole("link", { name: "Usage" });
    expect(links.map((l) => l.getAttribute("href"))).toContain("/usage?days=7");
  });

  it("says when there are no projects, and still draws the heatmaps", () => {
    const { container } = render(Overview, {
      data: { ...DATA, projects: [] },
    });
    expect(screen.getByText("No projects.")).toBeTruthy();
    expect(container.querySelector("table")).toBeNull();
    expect(container.querySelectorAll(".heatmap")).toHaveLength(3);
  });

  it("carries the cost note and what is not counted", () => {
    render(Overview, { data: DATA });
    expect(
      screen.getByText("Across every project listed above. Cost is notional."),
    ).toBeTruthy();
    expect(screen.getByText("Not counted: x.")).toBeTruthy();
  });
});
