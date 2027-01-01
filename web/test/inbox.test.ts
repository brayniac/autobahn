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
      created: "2026-12-10T09:00:00Z",
      created_age: "2 h ago",
      updated_at: "2026-12-10T09:00:00Z",
      research_flag: false,
      excerpt: "A paper <script>alert(1)</script> on caching.",
    },
  ],
  flags: [],
};

describe("Inbox", () => {
  it("lists each proposed task as Task, Title, Project, By, Age, view", () => {
    const { container } = render(Inbox, { data: DATA });
    const heads = [...container.querySelectorAll("table.proposed th")].map(
      (h) => h.textContent!.trim(),
    );
    expect(heads).toEqual(["Task", "Title", "Project", "By", "Age", ""]);
    const rows = container.querySelectorAll("table.proposed tbody tr");
    expect(rows).toHaveLength(1);
    const cells = [...rows[0].querySelectorAll("td")];
    expect(cells[0].textContent).toBe("WEB-2");
    expect(
      screen.getByRole("link", { name: "view" }).getAttribute("href"),
    ).toBe("/t/WEB-2");
    expect(screen.getByRole("link", { name: "WEB" }).getAttribute("href")).toBe(
      "/p/WEB",
    );
    expect(screen.getByText("alice/finder")).toBeTruthy();
    // The age per L5, the excerpt in the row's title.
    const age = cells[4].querySelector("time")!;
    expect(age.textContent).toBe("2 h ago");
    expect(age.getAttribute("datetime")).toBe("2026-12-10T09:00:00Z");
    expect(age.getAttribute("title")).toBe("2026-12-10T09:00:00Z");
    expect(rows[0].getAttribute("title")).toContain("A paper");
    // The one accept/decline line.
    expect(
      screen.getByText("Accept or decline with accept_task / update_task."),
    ).toBeTruthy();
  });

  it("renders HTML in titles and bodies as text", () => {
    const { container } = render(Inbox, { data: DATA });
    expect(
      screen.getByText("Read the caching paper <u>t-proposed</u>"),
    ).toBeTruthy();
    expect(container.querySelector("main u")).toBeNull();
    expect(container.querySelector("main script")).toBeNull();
  });

  it("lists open lead alerts under Problems, absent when there are none", () => {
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
    expect(items[0].closest("section.problems")).toBeTruthy();
    // No intro: the row is the instruction.
    expect(container.textContent).not.toContain("An alert clears itself");
  });

  it("has no Problems section when there are no alerts or failures", () => {
    const { container } = render(Inbox, { data: DATA });
    expect(container.querySelector("section.problems")).toBeNull();
    expect(container.textContent).not.toContain("Problems");
  });

  it("says when there are no proposed tasks", () => {
    const { container } = render(Inbox, {
      data: { ...EMPTY, items: [], flags: [] },
    });
    expect(screen.getAllByText("None.")).toHaveLength(3);
    expect(container.querySelector("table")).toBeNull();
    expect(container.textContent).not.toContain("accept_task");
  });

  it("lists research flags per project, linking to the board's inbox", () => {
    const { container } = render(Inbox, {
      data: {
        ...EMPTY,
        items: DATA.items,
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
    const rows = container.querySelectorAll("table.flags tbody tr");
    expect(rows).toHaveLength(1);
    const count = rows[0].querySelector("td.n a")!;
    expect(count.textContent).toBe("300");
    expect(count.getAttribute("href")).toBe("/p/WEB?proposed=true");
    // The board lists the flags with the project's proposed task.
    expect(count.getAttribute("title")).toBe("300 of the 301 listed there");
    expect(rows[0].querySelector("td a")!.getAttribute("href")).toBe("/p/WEB");
    const age = screen.getByText("13 days ago");
    expect(age.getAttribute("title")).toBe("2026-12-01 08:00");
  });

  it("says when there are no research flags", () => {
    const { container } = render(Inbox, {
      data: { ...EMPTY, items: [], flags: [] },
    });
    expect(container.querySelector("table.flags")).toBeNull();
    expect(container.textContent).not.toContain("search_tasks");
  });

  it("carries the shared header", () => {
    render(Inbox, { data: { ...EMPTY, items: [], flags: [] } });
    for (const name of ["Projects", "Inbox", "Leads", "Activity", "Usage"]) {
      expect(screen.getByRole("link", { name })).toBeTruthy();
    }
    expect(
      screen.getByRole("link", { name: "Leads" }).getAttribute("href"),
    ).toBe("/leads");
  });
  it("lists failed notifications only when there are some", () => {
    const { container, unmount } = render(Inbox, {
      data: { ...EMPTY, items: [], flags: [] },
    });
    expect(screen.queryByText("Problems")).toBeNull();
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
    expect(screen.getByText("Problems")).toBeTruthy();
    const heads = [...document.querySelectorAll("table.notifications th")].map(
      (h) => h.textContent!.trim(),
    );
    expect(heads).toEqual(["Project", "Task", "Failed", "Error"]);
    const rows = document.querySelectorAll("table.notifications tbody tr");
    expect(rows).toHaveLength(1);
    // Kind and About move to the row's title.
    expect(rows[0].textContent).not.toContain("WEB-3#q1, WEB-4#q1");
    expect(rows[0].getAttribute("title")).toBe(
      "owner_question · WEB-3#q1, WEB-4#q1 · 4 attempts",
    );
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

describe("Inbox without leads", () => {
  it("renders no Leads section, whatever the leads field holds", () => {
    const { container } = render(Inbox, {
      data: {
        ...DATA,
        leads: [
          {
            project: "WEB",
            href: "/p/WEB",
            status: "needed",
            lease: null,
            expired_lease: null,
            last_end: null,
            demand: [{ kind: "review", count: 2, label: "2 reviews" }],
            demand_text: "2 reviews",
            oldest: null,
            oldest_age: null,
          } satisfies LeadRow,
        ],
      },
    });
    expect(container.querySelector(".lead-row")).toBeNull();
    expect(container.textContent).not.toContain("Needs a lead");
    expect(container.textContent).not.toContain("2 reviews");
  });
});
