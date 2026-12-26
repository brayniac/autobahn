import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import type { InboxData } from "../src/lib/types/api";

const EMPTY = { questions: [], unstructured: [], notifications: [] };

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
