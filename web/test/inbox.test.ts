import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import type { InboxData, LeadRow } from "../src/lib/types/api";

const EMPTY = {
  questions: [],
  waiting: [],
  needs_conversion: 0,
  notifications: [],
  leads: [],
  alerts: [],
  auth: null,
};

const DATA: InboxData = {
  ...EMPTY,
  items: [
    {
      reference: "WEB-2",
      project: "WEB",
      title: "Read the caching paper <u>t-proposed</u>",
      creator: "alice/finder",
      created: "2026-12-10 09:00",
      excerpt: "A paper <script>alert(1)</script> on caching.",
    },
  ],
  flags: [],
};

describe("Inbox", () => {
  it("lists each proposed task with links, creator and excerpt", () => {
    const { container } = render(Inbox, { data: DATA });
    const link = screen.getByRole("link", { name: "WEB-2" });
    expect(link.getAttribute("href")).toBe("/t/WEB-2");
    expect(screen.getByRole("link", { name: "WEB" }).getAttribute("href")).toBe(
      "/p/WEB",
    );
    expect(screen.getByText("alice/finder")).toBeTruthy();
    expect(screen.getByText("2026-12-10 09:00")).toBeTruthy();
    expect(container.querySelectorAll("tbody tr")).toHaveLength(1);
  });

  it("renders HTML in titles and bodies as text", () => {
    const { container } = render(Inbox, { data: DATA });
    expect(
      screen.getByText("Read the caching paper <u>t-proposed</u>"),
    ).toBeTruthy();
    expect(container.querySelector("main u")).toBeNull();
    expect(container.querySelector("main script")).toBeNull();
  });

  it("lists open lead alerts, and says when there are none", () => {
    const { container } = render(Inbox, {
      data: {
        ...DATA,
        alerts: [
          {
            project: "WEB",
            href: "/p/WEB",
            text: "no client can lead WEB: needs os:macos; capable clients: none registered",
            raised: "2026-12-10T09:00:00Z",
            raised_age: "1 h ago",
          },
        ],
      },
    });
    const items = container.querySelectorAll("ul.alerts li");
    expect(items).toHaveLength(1);
    expect(items[0].textContent).toContain("needs os:macos");
    expect(items[0].querySelector("a")!.getAttribute("href")).toBe("/p/WEB");
    const empty = render(Inbox, { data: DATA });
    expect(empty.getAllByText("No alerts.")).toBeTruthy();
  });

  it("says when there are no proposed tasks", () => {
    const { container } = render(Inbox, {
      data: { ...EMPTY, items: [], flags: [] },
    });
    expect(screen.getByText("No proposed tasks.")).toBeTruthy();
    expect(container.querySelector("table")).toBeNull();
  });

  it("lists research flags per project, linking to the board's inbox", () => {
    const { container } = render(Inbox, {
      data: {
        ...EMPTY,
        items: [],
        flags: [
          {
            project: "WEB",
            count: 300,
            oldest: "2026-12-01 08:00",
            oldest_age: "13 days ago",
            href: "/p/WEB?proposed=true",
          },
        ],
      },
    });
    expect(screen.getByText("No proposed tasks.")).toBeTruthy();
    const rows = container.querySelectorAll("table.flags tbody tr");
    expect(rows).toHaveLength(1);
    const link = screen.getByRole("link", { name: "WEB" });
    expect(link.getAttribute("href")).toBe("/p/WEB?proposed=true");
    expect(rows[0].textContent).toContain("300");
    const age = screen.getByText("13 days ago");
    expect(age.getAttribute("title")).toBe("2026-12-01 08:00");
  });

  it("says when there are no research flags", () => {
    render(Inbox, { data: { ...EMPTY, items: [], flags: [] } });
    expect(screen.getByText("No open research flags.")).toBeTruthy();
  });

  it("carries the shared header", () => {
    render(Inbox, { data: { ...EMPTY, items: [], flags: [] } });
    for (const name of ["Projects", "Inbox", "Activity", "Usage"]) {
      expect(screen.getByRole("link", { name })).toBeTruthy();
    }
  });
  it("lists failed notifications only when there are some", () => {
    const { container, unmount } = render(Inbox, {
      data: { ...EMPTY, items: [], flags: [] },
    });
    expect(screen.queryByText("Failed notifications")).toBeNull();
    unmount();
    render(Inbox, {
      data: {
        ...EMPTY,
        items: [],
        flags: [],
        notifications: [
          {
            id: "n1",
            kind: "owner_question",
            project: "WEB",
            task: "WEB-3",
            about: "WEB-3#q1, WEB-4#q1",
            attempts: 4,
            error: "command: notify exited with exit status: 3",
            failed: "2026-12-25T00:38:00Z",
            failed_age: "5 minutes ago",
          },
        ],
      },
    });
    expect(screen.getByText("Failed notifications")).toBeTruthy();
    const rows = document.querySelectorAll("table.notifications tbody tr");
    expect(rows).toHaveLength(1);
    expect(rows[0].textContent).toContain("WEB-3#q1, WEB-4#q1");
    expect(rows[0].textContent).toContain("exit status: 3");
    expect(
      screen.getByRole("link", { name: "WEB-3" }).getAttribute("href"),
    ).toBe("/t/WEB-3");
    expect(screen.getByText("5 minutes ago").getAttribute("title")).toBe(
      "2026-12-25T00:38:00Z",
    );
    expect(container).toBeTruthy();
  });
});

describe("Inbox owner to-dos", () => {
  const ACTION = {
    id: "WEB-7#q2",
    anchor: "WEB-7-q2",
    reference: "WEB-7",
    project: "WEB",
    title: "Rotate the deploy key",
    action: "Rotate the production key.",
    context_html: "<p>Step <strong>one</strong>.</p>",
    options: [
      { id: "done", label: "Done", detail_html: null, recommended: true },
      {
        id: "wont",
        label: "Not doing this",
        detail_html: null,
        recommended: false,
      },
    ],
    recommendation: "done",
    allow_other: true,
    asked_by: "alice/claude-code",
    asked: "2026-12-26 10:00",
    asked_age: "1 hour ago",
    client_applied: false,
  };

  it("lists an open action as one line with its two answers", () => {
    const { container } = render(Inbox, {
      data: { ...DATA, waiting: [ACTION] },
    });
    expect(screen.getByText("Waiting on you")).toBeTruthy();
    const items = container.querySelectorAll("ul.waiting li");
    expect(items).toHaveLength(1);
    const row = items[0];
    expect(row.id).toBe("WEB-7-q2");
    expect(row.querySelector("a")!.getAttribute("href")).toBe("/t/WEB-7");
    expect(row.textContent).toContain("Rotate the production key.");
    // The context is folded; the answers are the question's options.
    expect(row.querySelector("details")!.textContent).toContain("Step one.");
    const buttons = [...row.querySelectorAll("button")].map(
      (b) => b.textContent,
    );
    expect(buttons).toEqual(["Done", "Not doing this"]);
    expect(container.textContent).not.toContain("Unstructured");
    expect(container.textContent).not.toContain("editing the task");
  });

  it("shows unconverted needs-owner tasks only as a count", () => {
    const { container } = render(Inbox, {
      data: { ...DATA, needs_conversion: 2 },
    });
    const note = container.querySelector("p.needs-conversion")!;
    const text = note.textContent!.replace(/\s+/g, " ");
    expect(text).toContain("2 needs-owner tasks carry no open question");
    expect(text).toContain("Nothing for you to read");
    // A count, not a list: no task links and no list items.
    expect(note.querySelector("a")).toBeNull();
    expect(container.querySelector("ul.waiting")).toBeNull();
  });

  it("renders neither section when there is nothing for the owner", () => {
    const { container } = render(Inbox, { data: DATA });
    expect(container.textContent).not.toContain("Waiting on you");
    expect(container.querySelector("p.needs-conversion")).toBeNull();
    expect(container.textContent).not.toContain("Unstructured");
  });
});

const QUIET: LeadRow = {
  project: "OPS",
  href: "/p/OPS",
  status: "quiet",
  lease: null,
  expired_lease: null,
  last_end: null,
  demand: [],
  demand_text: "",
  oldest: null,
  oldest_age: null,
};

describe("Inbox leads", () => {
  it("highlights a project that needs a lead and shows its demand", () => {
    const { container } = render(Inbox, {
      data: {
        ...EMPTY,
        items: [],
        flags: [],
        leads: [
          {
            ...QUIET,
            project: "WEB",
            href: "/p/WEB",
            status: "needed",
            last_end: {
              kind: "expired",
              by: "alice/claude-code",
              session: "lead-1",
              at: "2026-12-10T08:00:00Z",
              at_age: "2 h ago",
            },
            demand: [
              { kind: "review", count: 2, label: "2 reviews" },
              {
                kind: "owner_answered",
                count: 1,
                label: "1 answered question",
              },
            ],
            demand_text: "2 reviews, 1 answered question",
            oldest: "2026-12-10T07:00:00Z",
            oldest_age: "3 h ago",
          },
          QUIET,
        ],
      },
    });
    const rows = container.querySelectorAll("section.leads .lead-row");
    expect(rows).toHaveLength(2);
    expect(rows[0].classList.contains("lead-needed")).toBe(true);
    expect(rows[0].textContent).toContain("Needs a lead");
    expect(rows[0].textContent).toContain("2 reviews, 1 answered question");
    expect(rows[0].textContent).toContain("died (lease expired)");
    expect(rows[1].classList.contains("lead-quiet")).toBe(true);
    expect(rows[1].textContent).toContain("No lead and no demand.");
  });

  it("names lead.enabled = false when it suppresses demand", () => {
    const { container } = render(Inbox, {
      data: {
        ...EMPTY,
        items: [],
        flags: [],
        leads: [
          {
            ...QUIET,
            status: "off",
            demand: [{ kind: "review", count: 2, label: "2 reviews" }],
            demand_text: "2 reviews",
            oldest: "2026-12-10T07:00:00Z",
            oldest_age: "3 h ago",
          },
        ],
      },
    });
    const row = container.querySelector("section.leads .lead-row")!;
    expect(row.classList.contains("lead-off")).toBe(true);
    expect(row.textContent).toContain("Off: lead.enabled = false");
    expect(row.textContent).toContain("2 reviews");
    expect(row.textContent).not.toContain("No lead and no demand.");
  });

  it("shows an expired, unswept lease as expired, not held", () => {
    const { container } = render(Inbox, {
      data: {
        ...EMPTY,
        items: [],
        flags: [],
        leads: [
          {
            ...QUIET,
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
          },
        ],
      },
    });
    const row = container.querySelector("section.leads .lead-row")!;
    expect(row.textContent).toContain("Lease expired");
    expect(row.textContent).not.toContain("Lead held");
    expect(row.textContent).toContain("bob/claude-code");
  });
});
