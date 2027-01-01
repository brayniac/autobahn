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
import type {
  LeadRow,
  Pipeline,
  ProjectData,
  Spend,
  StageColumn,
  StageRow,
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

const DATA: ProjectData = {
  key: "WEB",
  name: "Web <b>site</b>",
  customer: "acme",
  status: "active",
  repo: "https://example.com/web",
  has_summary: true,
  view: "board",
  pipeline_href: "/p/WEB",
  board_href: "/p/WEB?view=board",
  view_note: null,
  pipeline: null,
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
    total: spend(153.7, 10, 50, 47),
    attempts: 41,
    reviews: 3,
    lead_windows: 1,
    href: "/usage?project=WEB&days=30",
  },
  period_links: [
    { days: 7, href: "/p/WEB?ws=log-in&days=7", current: false },
    { days: 30, href: "/p/WEB?ws=log-in&days=30", current: true },
  ],
  events: [
    {
      at: "2026-12-10T10:00:00Z",
      at_age: "2 h ago",
      actor: "pi",
      kind: "task_created",
      task: "WEB-1",
      doc: null,
      summary: "created in ready",
      data: "{}",
    },
    {
      at: "2026-12-10T10:01:00Z",
      at_age: "2 h ago",
      actor: "server",
      kind: "doc_written",
      task: null,
      doc: { project: "WEB", path: "notes/a b.md" },
      summary: "doc written, version 2",
      data: "",
    },
  ],
  activity_href: "/activity?project=WEB",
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
    // A card's workstream tag keeps the board.
    expect(tag.getAttribute("href")).toBe("/p/WEB?view=board&ws=log-in");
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
  });

  const leadRow = (lead: Partial<LeadRow>): Element => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        lead: {
          ...DATA.lead,
          status: "quiet",
          lease: null,
          demand: [],
          demand_text: "",
          oldest: null,
          oldest_age: null,
          ...lead,
        },
      },
    });
    return container.querySelector("section.lead .lead-row")!;
  };
  const TWO_REVIEWS = {
    demand: [{ kind: "review", count: 2, label: "2 reviews" }],
    demand_text: "2 reviews",
    oldest: "2026-12-10T07:00:00Z",
    oldest_age: "3 h ago",
  };

  it("highlights a needed lead and says how the last session ended", () => {
    const row = leadRow({
      ...TWO_REVIEWS,
      status: "needed",
      last_end: {
        kind: "expired",
        by: "alice/claude-code",
        session: "lead-1",
        at: "2026-12-10T08:00:00Z",
        at_age: "2 h ago",
      },
    });
    expect(row.classList.contains("lead-needed")).toBe(true);
    expect(row.textContent).toContain("Needs a lead");
    expect(row.textContent).toContain("2 reviews");
    expect(row.textContent).toContain("died (lease expired)");
  });

  it("says a quiet project has no lead and no demand", () => {
    const row = leadRow({});
    expect(row.classList.contains("lead-quiet")).toBe(true);
    expect(row.textContent).toContain("No lead and no demand.");
  });

  it("names lead.enabled = false when it suppresses demand", () => {
    const row = leadRow({ ...TWO_REVIEWS, status: "off" });
    expect(row.classList.contains("lead-off")).toBe(true);
    expect(row.textContent).toContain("Off: lead.enabled = false");
    expect(row.textContent).toContain("2 reviews");
    expect(row.textContent).not.toContain("No lead and no demand.");
  });

  it("shows an expired, unswept lease as expired, not held", () => {
    const row = leadRow({
      status: "expired",
      expired_lease: {
        holder: "bob/claude-code",
        session: "s9",
        client: null,
        reserved: false,
        claimed: "2026-12-10T07:00:00Z",
        claimed_age: "3 h ago",
        renewed: "2026-12-10T08:00:00Z",
        renewed_age: "2 h ago",
        expires: "2026-12-10T08:30:00Z",
        expires_in: "90 min ago",
      },
    });
    expect(row.textContent).toContain("Lease expired");
    expect(row.textContent).not.toContain("Lead held");
    expect(row.textContent).toContain("bob/claude-code");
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
    // On the board, the legend filters the board.
    expect(a.getAttribute("href")).toBe("/p/WEB?view=board&ws=log-in");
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

  it("shows recent events as summaries with the JSON in a details", () => {
    const { container } = render(Project, { data: DATA });
    const section = [...container.querySelectorAll("section")].find(
      (s) => s.querySelector("h2")?.textContent === "Recent activity",
    ) as HTMLElement;
    const rows = [...section.querySelectorAll("tbody tr")];
    expect(rows).toHaveLength(2);
    const time = rows[0].querySelector("time")!;
    expect(time.textContent).toBe("2 h ago");
    expect(time.getAttribute("datetime")).toBe("2026-12-10T10:00:00Z");
    expect(rows[0].querySelector(".summary")?.textContent).toBe(
      "created in ready",
    );
    // The JSON is reachable only inside a details; an event with none
    // has no details.
    expect(rows[0].querySelector("details code.data")?.textContent).toBe("{}");
    expect(section.querySelectorAll("code.data")).toHaveLength(1);
    expect(rows[1].querySelector("details")).toBeNull();
    expect(
      within(section)
        .getByRole("link", { name: "All activity for WEB" })
        .getAttribute("href"),
    ).toBe("/activity?project=WEB");
  });

  it("cuts the usage section to one line linking to /usage", () => {
    const { container } = render(Project, { data: DATA });
    const section = container.querySelector("section.usage") as HTMLElement;
    const lines = section.querySelectorAll("p");
    expect(lines).toHaveLength(1);
    const links = lines[0].querySelectorAll("a");
    expect(links).toHaveLength(1);
    expect(links[0].getAttribute("href")).toBe("/usage?project=WEB&days=30");
    expect(links[0].textContent!.replace(/\s+/g, " ").trim()).toBe(
      "Spend 30 d: $153.70 · 41 attempts · 3 reviews · 1 lead window",
    );
    // The coverage is the link's title, not text.
    expect(links[0].getAttribute("title")).toBe(
      "47/50 records with a recorded cost",
    );
    // No chart, table, heatmap, period link or note is left on the page.
    expect(section.querySelector("table, canvas, svg, details")).toBeNull();
    expect(container.querySelectorAll(".heatmap")).toHaveLength(0);
    expect(container.textContent).not.toContain("Each square");
    expect(container.textContent).not.toContain("usage.json");
  });

  it("says when no usage record has a recorded cost", () => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        usage: { ...DATA.usage, total: NONE, attempts: 0, reviews: 0 },
      },
    });
    const link = container.querySelector("section.usage a")!;
    expect(link.textContent!.replace(/\s+/g, " ").trim()).toBe(
      "Spend 30 d: no recorded cost · 0 attempts · 0 reviews · 1 lead window",
    );
    expect(link.getAttribute("title")).toBeNull();
  });

  it("sets the tab title", () => {
    render(Project, { data: DATA });
    expect(document.title).toBe("WEB · Web <b>site</b> · autobahn");
  });
});

const row = (
  reference: string,
  stage: string,
  detail: string,
  question: { id: string; href: string; kind: string } | null = null,
  ws: StageRow["ws"] = null,
): StageRow => ({
  reference,
  title: `Title of ${reference}`,
  stage,
  detail,
  question,
  ws,
});

const column = (
  stage: string,
  title: string,
  rows: StageRow[],
  count = rows.length,
): StageColumn => ({
  stage,
  title,
  count,
  href: `/p/WEB?stage=${stage}`,
  rows,
  more:
    count > rows.length
      ? { count: count - rows.length, href: `/p/WEB?stage=${stage}` }
      : null,
});

const PIPELINE: Pipeline = {
  waiting: [
    column("needs-you", "Needs you", [
      row("WEB-7", "ready", "question #q1 open 5 h: which cache?", {
        id: "WEB-7#q1",
        href: "/inbox#WEB-7-q1",
        kind: "decision",
      }),
      row("WEB-8", "needs-you", "blocked on a person for 2 d"),
      row(
        "WEB-9",
        "needs-you",
        "question #q1 open 1 h: rotate the key",
        { id: "WEB-9#q1", href: "/inbox#WEB-9-q1", kind: "action" },
        { name: "Log in", slug: "log-in", color: 3 },
      ),
    ]),
    column("blocked", "Blocked", []),
  ],
  needs_conversion: 2,
  strip: [
    column("inbox", "Inbox", []),
    column("backlog", "Backlog", []),
    column("research", "Research", []),
    column("ready", "Ready", [row("WEB-7", "ready", "ready for 3 h")], 25),
    column("development", "Development", []),
    column("measuring", "Measuring", [
      row("WEB-3", "measuring", "waiting on experiment 7f2c", null, {
        name: "Log in",
        slug: "log-in",
        color: 3,
      }),
    ]),
    column("review", "Review", []),
    column("merge", "Merge", [
      row("WEB-4", "merge", "accepted 2 d ago; branch task/web-4 unmerged"),
    ]),
  ],
  done: 6,
  done_days: 30,
  stage_filter: null,
  stage_clear_href: "/p/WEB",
  stage_note: null,
};

const PIPELINE_DATA: ProjectData = {
  ...DATA,
  view: "pipeline",
  columns: [],
  pipeline: PIPELINE,
};

describe("Project pipeline", () => {
  it("draws the strip in its order, with each stage's count linking to ?stage=", () => {
    const { container } = render(Project, { data: PIPELINE_DATA });
    expect(container.querySelector("h2")!.textContent).not.toBe("Board");
    const heads = [...container.querySelectorAll(".strip .col h3 a")];
    expect(heads.map((h) => h.textContent)).toEqual([
      "Inbox (0)",
      "Backlog (0)",
      "Research (0)",
      "Ready (25)",
      "Development (0)",
      "Measuring (1)",
      "Review (0)",
      "Merge (1)",
    ]);
    expect(heads[5].getAttribute("href")).toBe("/p/WEB?stage=measuring");
    const measuring = container.querySelector(".strip .stage-measuring")!;
    expect(measuring.textContent).toContain("WEB-3");
    expect(measuring.textContent).toContain("waiting on experiment 7f2c");
    // A row's workstream is a tag, as on a board card, not a link.
    const tag = measuring.querySelector(".tag.ws3")!;
    expect(tag.textContent!.trim()).toBe("Log in");
    expect(tag.tagName).toBe("SPAN");
    const merge = container.querySelector(".strip .stage-merge")!;
    expect(merge.textContent).toContain("branch task/web-4 unmerged");
    expect(merge.querySelector("a.ref")!.getAttribute("href")).toBe("/t/WEB-4");
    const more = screen.getByRole("link", { name: "+24 more" });
    expect(more.getAttribute("href")).toBe("/p/WEB?stage=ready");
    // Done is a count in text, not a link; there is no board.
    const done = container.querySelector(".done-count")!;
    expect(done.textContent).toContain("Done in the last 30 days: 6");
    expect(done.querySelector("a")).toBeNull();
    // The period links sit beside it and keep the page's filters.
    expect(
      screen.getByRole("link", { name: "7 days" }).getAttribute("href"),
    ).toBe("/p/WEB?ws=log-in&days=7");
    expect(screen.queryByRole("link", { name: "30 days" })).toBeNull();
    expect(container.querySelector(".card")).toBeNull();
  });

  it("puts the Waiting band above the strip, with questions and the conversion count", () => {
    const { container } = render(Project, { data: PIPELINE_DATA });
    const band = container.querySelector(".waiting-band")!;
    const strip = container.querySelector(".strip")!;
    expect(
      band.compareDocumentPosition(strip) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    const you = band.querySelector(".stage-needs-you")!;
    expect(you.querySelector("h4 a")!.textContent).toBe("Needs you (3)");
    const items = you.querySelectorAll("li");
    expect(items).toHaveLength(3);
    // A question on a task in another stage shows that stage and the
    // question, and links to the inbox.
    expect(items[0].querySelector(".tag.stage")!.textContent).toBe("ready");
    expect(items[0].textContent).toContain("which cache?");
    expect(
      within(items[0] as HTMLElement)
        .getByRole("link", { name: "answer" })
        .getAttribute("href"),
    ).toBe("/inbox#WEB-7-q1");
    // A needs-you task shows no stage tag of its own.
    expect(items[1].querySelector(".tag.stage")).toBeNull();
    expect(items[1].textContent).toContain("blocked on a person");
    // A to-do links to its inbox row in the inbox's words, with its
    // workstream tag.
    expect(
      within(items[2] as HTMLElement)
        .getByRole("link", { name: "Done or decline" })
        .getAttribute("href"),
    ).toBe("/inbox#WEB-9-q1");
    expect(
      within(items[2] as HTMLElement).queryByRole("link", { name: "answer" }),
    ).toBeNull();
    expect(items[2].querySelector(".tag.ws3")!.textContent!.trim()).toBe(
      "Log in",
    );
    const blocked = band.querySelector(".stage-blocked")!;
    expect(blocked.textContent).toContain("None.");
    expect(band.querySelector(".needs-conversion")!.textContent).toContain(
      "2 needs-owner tasks without a question",
    );
  });

  it("links the legend to the pipeline filtered to the workstream", () => {
    const { container } = render(Project, { data: PIPELINE_DATA });
    const legend = container.querySelectorAll("section")[2];
    expect(legend.querySelector("a.tag.ws3")!.getAttribute("href")).toBe(
      "/p/WEB?ws=log-in",
    );
  });

  it("switches views: the pipeline is current, the board a link", () => {
    const { container } = render(Project, { data: PIPELINE_DATA });
    // The nav's "Pipeline" is the fleet page; the switch is in <main>.
    const main = within(container.querySelector("main")!);
    expect(main.getByRole("link", { name: "Board" }).getAttribute("href")).toBe(
      "/p/WEB?view=board",
    );
    expect(main.queryByRole("link", { name: "Pipeline" })).toBeNull();
  });

  it("on the board, links back to the pipeline", () => {
    const { container } = render(Project, { data: DATA });
    const main = within(container.querySelector("main")!);
    expect(
      main.getByRole("link", { name: "Pipeline" }).getAttribute("href"),
    ).toBe("/p/WEB");
    expect(main.queryByRole("link", { name: "Board" })).toBeNull();
  });

  it("says which stage narrows the pipeline, with its note, and links back", () => {
    render(Project, {
      data: {
        ...PIPELINE_DATA,
        pipeline: {
          ...PIPELINE,
          waiting: [],
          strip: [],
          done: null,
          stage_filter: "nope",
          stage_note: 'no pipeline stage "nope"',
        },
      },
    });
    const a = screen.getByRole("link", { name: "Stage: nope ✕" });
    expect(a.getAttribute("href")).toBe("/p/WEB");
    expect(screen.getByText('no pipeline stage "nope"')).toBeTruthy();
    expect(screen.queryByText(/Done in the last/)).toBeNull();
  });

  it("shows the note for an unknown view and neither view", () => {
    const { container } = render(Project, {
      data: {
        ...DATA,
        view: "kanban",
        columns: [],
        view_note: 'no project view "kanban": the views are pipeline and board',
      },
    });
    expect(container.textContent).toContain('no project view "kanban"');
    expect(container.querySelector(".board")).toBeNull();
    expect(container.querySelector(".waiting")).toBeNull();
  });
});

describe("Project page charts", () => {
  it("draws no chart: the usage figures are on /usage", () => {
    render(Project, { data: DATA });
    expect(made).toHaveLength(0);
  });
});
