import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Activity from "../src/pages/Activity.svelte";
import type { ActivityData, ActivityItem } from "../src/lib/types/api";

const EVENT: ActivityItem = {
  at: "2026-12-10 09:00",
  actor: "alice/finder",
  kind: "task_created",
  project: "WEB",
  task: "WEB-1",
  task_title: "Rotate <b>certs</b>",
  summary: "created in ready",
  data: '{"title":"x"}',
  handoff_title: null,
  left_to_do: null,
};

const HANDOFF: ActivityItem = {
  ...EVENT,
  kind: "handoff_written",
  summary: "handoff written",
  data: "",
  handoff_title: "Fix it.",
  left_to_do: "Run <script>alert(1)</script> twice",
};

const DATA: ActivityData = {
  hours: 24,
  dropped_older: false,
  stopped_at: null,
  events_read_max: 20000,
  limit: 1000,
  items: [EVENT, HANDOFF],
};

describe("Activity", () => {
  it("lists events with project and task links and the data cell", () => {
    const { container } = render(Activity, { data: DATA });
    expect(screen.getByText(/The last 24 hours/)).toBeTruthy();
    const links = screen.getAllByRole("link", { name: "WEB-1" });
    expect(links[0].getAttribute("href")).toBe("/t/WEB-1");
    expect(
      screen.getAllByRole("link", { name: "WEB" })[0].getAttribute("href"),
    ).toBe("/p/WEB");
    expect(container.querySelectorAll("tbody tr")).toHaveLength(2);
    expect(container.querySelector("code.data")?.textContent).toBe(
      '{"title":"x"}',
    );
  });

  it("shows a handoff's title and left to do instead of the data", () => {
    const { container } = render(Activity, { data: DATA });
    expect(screen.getByText("Fix it.")).toBeTruthy();
    expect(container.querySelector("pre.data")?.textContent).toBe(
      "Left to do: Run <script>alert(1)</script> twice",
    );
    expect(container.querySelectorAll("code.data")).toHaveLength(1);
  });

  it("renders HTML in titles and notes as text", () => {
    const { container } = render(Activity, { data: DATA });
    expect(container.querySelector("main b")).toBeNull();
    expect(container.querySelector("main script")).toBeNull();
    expect(container.textContent).toContain("Rotate <b>certs</b>");
  });

  it("leaves the project and task cells empty without them", () => {
    const { container } = render(Activity, {
      data: {
        ...DATA,
        items: [{ ...EVENT, project: null, task: null, task_title: null }],
      },
    });
    expect(container.querySelectorAll("tbody a")).toHaveLength(0);
  });

  it("says when the window was cut to the newest events", () => {
    render(Activity, { data: { ...DATA, dropped_older: true } });
    expect(screen.getByText(/only the newest 1000 are listed/)).toBeTruthy();
    expect(screen.queryByText(/not the newest ones/)).toBeNull();
  });

  it("says when the read stopped before the newest events", () => {
    render(Activity, {
      data: { ...DATA, dropped_older: true, stopped_at: "2026-12-10 08:00" },
    });
    const note = screen.getByText(/not the newest ones/);
    expect(note.textContent).toContain("more than 20000 events");
    expect(note.textContent).toContain("up to 2026-12-10 08:00");
    expect(screen.queryByText(/only the newest/)).toBeNull();
  });

  it("says when there is no activity", () => {
    const { container } = render(Activity, { data: { ...DATA, items: [] } });
    expect(screen.getByText("No activity.")).toBeTruthy();
    expect(container.querySelector("table")).toBeNull();
  });
});
