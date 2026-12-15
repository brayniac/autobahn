import { render, screen, within } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const made: { config: unknown; destroy: ReturnType<typeof vi.fn> }[] = [];

vi.mock("chart.js", () => {
  class Chart {
    static defaults: Record<string, unknown> = {};
    static register() {}
    destroy: ReturnType<typeof vi.fn>;
    constructor(_canvas: unknown, config: unknown) {
      this.destroy = vi.fn();
      made.push({ config, destroy: this.destroy });
    }
  }
  const stub = class {};
  return {
    Chart,
    BarController: stub,
    BarElement: stub,
    CategoryScale: stub,
    Legend: stub,
    LinearScale: stub,
    LineController: stub,
    LineElement: stub,
    PointElement: stub,
    Tooltip: stub,
  };
});

import Project from "../src/pages/Project.svelte";
import type { ProjectData, Spend } from "../src/lib/types/api";

const spend = (cost: number, tokens: number): Spend => ({
  records: 2,
  with_usage: 1,
  input_tokens: tokens,
  output_tokens: 0,
  cache_read_tokens: 0,
  cache_write_tokens: 0,
  turns: 1,
  cost_usd: cost,
  tokens,
});
const NONE = spend(0, 0);

const DATA: ProjectData = {
  key: "WEB",
  name: "Web <b>site</b>",
  customer: "acme",
  status: "active",
  repo: "https://example.com/web",
  has_summary: true,
  ws_filter: null,
  ws_note: null,
  state_filter: null,
  state_note: null,
  columns: [
    {
      title: "Backlog",
      count: 1,
      cards: [
        {
          reference: "WEB-1",
          title: "A <i>task</i>",
          priority: 1,
          labels: ["bug"],
          ws: { name: "Log in", slug: "log-in", color: 3 },
          who: "assignee: pi",
          proposed: true,
          held_creator: "bot",
        },
      ],
      more: null,
    },
    { title: "Ready", count: 4, cards: [], more: null },
  ],
  workstreams: [
    {
      name: "Log in",
      slug: "log-in",
      goal: "a login",
      state: "active",
      open_tasks: 2,
      done_tasks: 1,
      color: 3,
    },
  ],
  usage: {
    days: 30,
    from: "2026-11-11",
    to: "2026-12-10",
    projects: [],
    kinds: {
      attempts: spend(0.125, 10),
      reviews: NONE,
      lead: NONE,
      lead_unattributed: NONE,
      total: spend(0.125, 10),
    },
    by_model: [],
    top_tasks: [],
    daily: [],
    note: "Cost is notional.",
    not_covered: "Not counted: nothing.",
  },
  heatmaps: {
    from: "2026-12-10",
    to: "2026-12-10",
    days: [
      {
        day: "2026-12-10",
        events: 1,
        completed: 0,
        cost_usd: 0.125,
        tokens: 1,
      },
    ],
    note: "n",
    not_covered: "nc",
  },
  period_links: [
    { days: 7, href: "/p/WEB?ws=log-in&days=7", current: false },
    { days: 30, href: "/p/WEB?ws=log-in&days=30", current: true },
  ],
  events: [
    {
      at: "2026-12-10 10:00",
      actor: "pi",
      kind: "task_created",
      task: "WEB-1",
      doc: null,
      data: "{}",
    },
    {
      at: "2026-12-10 10:01",
      actor: "server",
      kind: "doc_written",
      task: null,
      doc: { project: "WEB", path: "notes/a b.md" },
      data: "",
    },
  ],
  docs: [{ path: "notes/a b.md", title: "Notes", version: 2, updated_by: "x" }],
};

let listeners: ((e?: unknown) => void)[] = [];

beforeEach(() => {
  made.length = 0;
  listeners = [];
  window.matchMedia = vi.fn().mockImplementation(() => ({
    matches: false,
    addEventListener: (_: string, f: () => void) => listeners.push(f),
    removeEventListener: () => {},
  })) as unknown as typeof window.matchMedia;
});

afterEach(() => {
  document.title = "";
});

describe("Project page", () => {
  it("lists the board, with escaped text and workstream palette classes", () => {
    const { container } = render(Project, { data: DATA });
    expect(screen.getByText("Backlog (1)")).toBeTruthy();
    expect(screen.getByText("Ready (4)")).toBeTruthy();
    expect(container.querySelector("a.ref")!.getAttribute("href")).toBe(
      "/t/WEB-1",
    );
    const card = container.querySelector(".card")!;
    const tag = card.querySelector("a.tag")!;
    expect(tag.className).toBe("tag ws3");
    expect(tag.getAttribute("href")).toBe("/p/WEB?ws=log-in");
    expect(card.querySelector(".tag.p1")!.textContent).toBe("P1");
    expect(card.querySelector(".tag.proposed")).not.toBeNull();
    expect(card.textContent).toContain("assignee: pi");
    expect(card.textContent).toContain("created by bot");
    expect(container.innerHTML).not.toContain("<b>site</b>");
    expect(container.innerHTML).not.toContain("<i>task</i>");
    expect(container.querySelector("h1 a.about")!.getAttribute("href")).toBe(
      "/p/WEB/about",
    );
  });

  it("shows no filter heading, note or `+N more` link when unfiltered", () => {
    const { container } = render(Project, { data: DATA });
    expect(container.textContent).not.toContain("Workstream: ");
    expect(container.textContent).not.toContain("State: ");
    expect(container.querySelectorAll(".col .more")).toHaveLength(0);
  });

  it("says which workstream filters the board and links back", () => {
    render(Project, { data: { ...DATA, ws_filter: "Log in" } });
    const a = screen.getByRole("link", { name: "Workstream: Log in ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB");
  });

  it("says which column ?state= narrowed the board to, and links back", () => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        state_filter: "Ready",
        columns: [DATA.columns[1]],
      },
    });
    const a = screen.getByRole("link", { name: "State: Ready ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB");
    expect(container.querySelectorAll(".col")).toHaveLength(1);
  });

  it("shows the note for an unknown slug", () => {
    render(Project, {
      data: {
        ...DATA,
        ws_filter: "nope",
        ws_note: 'no workstream "nope" in this project',
        columns: DATA.columns.map((c) => ({ ...c, count: 0, cards: [] })),
      },
    });
    expect(
      screen.getByText('no workstream "nope" in this project'),
    ).toBeTruthy();
  });

  it("shows the note for a state that names no column", () => {
    render(Project, {
      data: {
        ...DATA,
        state_filter: "done",
        state_note: 'no board column for state "done"',
        columns: DATA.columns.map((c) => ({ ...c, count: 0, cards: [] })),
      },
    });
    expect(screen.getByText('no board column for state "done"')).toBeTruthy();
  });

  it("links the rest of a column that shows only some of its tasks", () => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        columns: [
          {
            ...DATA.columns[0],
            count: 26,
            more: { href: "/p/WEB?ws=log-in&state=backlog", n: 25 },
          },
          DATA.columns[1],
        ],
      },
    });
    const cols = [...container.querySelectorAll(".col")];
    const link = within(cols[0] as HTMLElement).getByRole("link", {
      name: "+25 more",
    });
    expect(link.getAttribute("href")).toBe("/p/WEB?ws=log-in&state=backlog");
    // Only the column with more tasks than it shows gets the line.
    expect(container.querySelectorAll(".col .more")).toHaveLength(1);
    expect(within(cols[1] as HTMLElement).queryByText("+25 more")).toBeNull();
  });

  it("omits the About link without a summary and the repo without one", () => {
    const { container } = render(Project, {
      data: { ...DATA, has_summary: false, repo: null },
    });
    expect(container.querySelector("h1 a.about")).toBeNull();
    expect(container.querySelector("p.muted")!.textContent).toMatch(
      /^\s*acme · active\s*$/,
    );
  });

  it("reads customer, status and repo with separators when a repo is set", () => {
    const { container } = render(Project, { data: DATA });
    expect(
      container
        .querySelector("p.muted")!
        .textContent!.replace(/\s+/g, " ")
        .trim(),
    ).toBe("acme · active · https://example.com/web");
  });

  it("links the legend, the activity and the docs", () => {
    const { container } = render(Project, { data: DATA });
    const legend = container.querySelectorAll("section")[1];
    const a = legend.querySelector("a.tag.ws3")!;
    expect(a.getAttribute("href")).toBe("/p/WEB?ws=log-in");
    expect(a.getAttribute("title")).toBe("a login");
    const hrefs = [...container.querySelectorAll("a")].map((x) =>
      x.getAttribute("href"),
    );
    expect(hrefs).toContain("/d/WEB/notes/a%20b.md");
    expect(
      within(container.querySelectorAll("section")[3] as HTMLElement).getByText(
        "WEB-1",
      ),
    ).toBeTruthy();
  });

  it("keeps the usage section on the whole project: links, notes, tables", () => {
    const { container } = render(Project, { data: DATA });
    expect(
      screen.getByRole("link", { name: "7 days" }).getAttribute("href"),
    ).toBe("/p/WEB?ws=log-in&days=7");
    expect(screen.queryByRole("link", { name: "30 days" })).toBeNull();
    expect(screen.getByText("Cost is notional.")).toBeTruthy();
    expect(screen.getByText("Not counted: nothing.")).toBeTruthy();
    expect(
      screen.getByRole("link", { name: "/p/WEB/usage.json?days=30" }),
    ).toBeTruthy();
    expect(container.querySelectorAll(".heatmap").length).toBe(3);
    expect(container.querySelectorAll(".scroll-x > table").length).toBe(
      container.querySelectorAll("table").length,
    );
    // 0.125 is an exact tie: Rust's {:.2} gives 0.12, toFixed(2) 0.13. The
    // cost heatmap used to go through toFixed.
    expect(container.textContent).toContain("0.12");
    expect(container.textContent).not.toContain("0.13");
  });

  it("sets the tab title", () => {
    render(Project, { data: DATA });
    expect(document.title).toBe("WEB · Web <b>site</b> · autobahn");
  });
});

describe("Project page charts", () => {
  it("draws the daily chart once, redraws on a scheme change, destroys on unmount", () => {
    const { unmount } = render(Project, { data: DATA });
    expect(made).toHaveLength(1);
    expect(listeners).toHaveLength(1);
    listeners[0]();
    expect(made[0].destroy).toHaveBeenCalledTimes(1);
    expect(made).toHaveLength(2);
    unmount();
    expect(made[1].destroy).toHaveBeenCalledTimes(1);
  });
});
