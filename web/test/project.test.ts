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

const DATA: ProjectData = {
  key: "WEB",
  name: "Web <b>site</b>",
  customer: "acme",
  status: "active",
  repo: "https://example.com/web",
  has_summary: true,
  ws_filter: null,
  ws_clear_href: "/p/WEB",
  ws_note: null,
  state_filter: null,
  state_clear_href: "/p/WEB",
  state_note: null,
  proposed_filter: null,
  proposed_clear_href: "/p/WEB",
  proposed_note: null,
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
    {
      title: "Ready",
      count: 4,
      cards: [],
      more: { count: 4, href: "/p/WEB?state=ready" },
    },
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
        records: 1,
        with_cost: 1,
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
  lead: {
    project: "WEB",
    href: "/p/WEB",
    status: "held",
    lease: {
      holder: "alice/claude-code",
      session: "lead-1",
      client: null,
      reserved: false,
      claimed: "2026-12-10T09:00:00Z",
      claimed_age: "1 h ago",
      renewed: "2026-12-10T09:50:00Z",
      renewed_age: "10 min ago",
      expires: "2026-12-10T10:20:00Z",
      expires_in: "in 20 min",
    },
    expired_lease: null,
    last_end: null,
    demand: [{ kind: "review", count: 1, label: "1 review" }],
    demand_text: "1 review",
    oldest: "2026-12-10T08:00:00Z",
    oldest_age: "2 h ago",
  },
  lead_enabled: true,
  lead_requires: ["os:macos", "label:gpu"],
  lead_allow_merge: false,
  clients: [
    {
      id: "c1",
      display: "mac-studio",
      owner: "alice/autobahn-client",
      version: "0.1.36",
      tags: ["label:gpu", "os:macos"],
      facts: ["cores: 24", "mem_gb: 128"],
      capable: true,
      missing: [],
      alive: true,
      last_seen: "2026-12-10T09:59:00Z",
      last_seen_age: "1 min ago",
    },
    {
      id: "c2",
      display: "linux-box",
      owner: "alice/autobahn-client",
      version: "0.1.36",
      tags: ["os:linux"],
      facts: [],
      capable: false,
      missing: ["os:macos", "label:gpu"],
      alive: false,
      last_seen: "2026-12-09T09:00:00Z",
      last_seen_age: "1 d ago",
    },
  ],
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

  it("shows the lead settings and the clients with facts, alive or stale", () => {
    const { container } = render(Project, { data: DATA });
    const settings = container.querySelector("section.lead .lead-settings")!;
    expect(settings.textContent).toContain("requires os:macos, label:gpu");
    expect(settings.textContent).toContain("unattended merge not allowed");
    const rows = container.querySelectorAll("table.clients tbody tr");
    expect(rows).toHaveLength(2);
    expect(rows[0].textContent).toContain("mac-studio");
    expect(rows[0].textContent).toContain("cores: 24, mem_gb: 128");
    expect(rows[0].textContent).toContain("alive");
    expect(rows[1].textContent).toContain("stale");
    expect(rows[1].textContent).toContain("missing os:macos, label:gpu");
  });

  it("shows the project's lead lease and demand", () => {
    const { container } = render(Project, { data: DATA });
    const row = container.querySelector("section.lead .lead-row")!;
    expect(row.classList.contains("lead-held")).toBe(true);
    expect(row.textContent).toContain("alice/claude-code");
    expect(row.textContent).toContain("in 20 min");
    expect(row.textContent).toContain("1 review");
    expect(row.querySelector("a.lead-project")).toBeNull();
  });

  it("shows no filter heading or note when unfiltered", () => {
    const { container } = render(Project, { data: DATA });
    expect(container.textContent).not.toContain("Workstream: ");
    expect(container.textContent).not.toContain("State: ");
  });

  it("says which workstream filters the board and links back", () => {
    render(Project, { data: { ...DATA, ws_filter: "Log in" } });
    const a = screen.getByRole("link", { name: "Workstream: Log in ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB");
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

  it("links a column with tasks it leaves out to all of them", () => {
    const { container } = render(Project, { data: DATA });
    const [backlog, ready] = container.querySelectorAll(".col");
    expect(
      within(ready as HTMLElement)
        .getByRole("link", { name: "+4 more" })
        .getAttribute("href"),
    ).toBe("/p/WEB?state=ready");
    expect(backlog.textContent).not.toContain("more");
  });

  it("says which state narrows the board, with its note", () => {
    render(Project, {
      data: {
        ...DATA,
        state_filter: "nope",
        state_clear_href: "/p/WEB?ws=log-in",
        state_note: 'no board column for state "nope"',
      },
    });
    const a = screen.getByRole("link", { name: "State: nope ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB?ws=log-in");
    expect(screen.getByText('no board column for state "nope"')).toBeTruthy();
  });

  it("draws the Inbox column and links to the rest of the inbox", () => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        columns: [
          {
            title: "Inbox",
            count: 25,
            cards: [],
            more: { count: 25, href: "/p/WEB?proposed=true" },
          },
          ...DATA.columns,
        ],
      },
    });
    expect(screen.getByText("Inbox (25)")).toBeTruthy();
    const [inbox] = container.querySelectorAll(".col");
    expect(
      within(inbox as HTMLElement)
        .getByRole("link", { name: "+25 more" })
        .getAttribute("href"),
    ).toBe("/p/WEB?proposed=true");
  });

  it("says the board shows only the inbox, with its note, and links back", () => {
    render(Project, {
      data: {
        ...DATA,
        proposed_filter: "Inbox only",
        proposed_clear_href: "/p/WEB",
        proposed_note: "Only the first 500 of 600 tasks are shown",
      },
    });
    const a = screen.getByRole("link", { name: "Inbox only ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB");
    expect(
      screen.getByText("Only the first 500 of 600 tasks are shown"),
    ).toBeTruthy();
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
    const legend = container.querySelectorAll("section")[2];
    const a = legend.querySelector("a.tag.ws3")!;
    expect(a.getAttribute("href")).toBe("/p/WEB?ws=log-in");
    expect(a.getAttribute("title")).toBe("a login");
    const hrefs = [...container.querySelectorAll("a")].map((x) =>
      x.getAttribute("href"),
    );
    expect(hrefs).toContain("/d/WEB/notes/a%20b.md");
    expect(
      within(container.querySelectorAll("section")[4] as HTMLElement).getByText(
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
