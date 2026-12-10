import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import type { InboxData } from "../src/lib/types/api";

const DATA: InboxData = {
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
    const { container } = render(Inbox, { data: { items: [] } });
    expect(screen.getByText("No proposed tasks.")).toBeTruthy();
    expect(container.querySelector("table")).toBeNull();
  });

  it("carries the shared header", () => {
    render(Inbox, { data: { items: [] } });
    for (const name of ["Projects", "Inbox", "Activity", "Usage"]) {
      expect(screen.getByRole("link", { name })).toBeTruthy();
    }
  });
});
