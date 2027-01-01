import { fireEvent, render, screen, within } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import Activity from "../src/pages/Activity.svelte";
import type {
  ActivityData,
  ActivityItem,
  MemoryActivationRow,
} from "../src/lib/types/api";

const EVENT: ActivityItem = {
  at: "2026-12-10T09:00:00Z",
  at_age: "9 min ago",
  day: "Today",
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

const OLDER: ActivityItem = {
  ...EVENT,
  at: "2026-12-08T09:00:00Z",
  at_age: "2 d ago",
  day: "2026-12-08",
  summary: "claimed for 120 min, from ready",
  kind: "task_claimed",
};

const WINDOWS = [
  [6, "6 h"],
  [24, "24 h"],
  [72, "3 d"],
  [168, "7 d"],
  [720, "30 d"],
] as const;

const DATA: ActivityData = {
  hours: 24,
  window_links: WINDOWS.map(([hours, label]) => ({
    hours,
    label,
    href: `/activity?hours=${hours}`,
    current: hours === 24,
  })),
  project_filter: null,
  project_note: null,
  project_clear_href: "/activity?hours=24",
  project_keys: ["API", "WEB"],
  dropped_older: false,
  stopped_at: null,
  events_read_max: 20000,
  limit: 1000,
  items: [EVENT, HANDOFF, OLDER],
  memory_activations: [],
};

const ACTIVATION: MemoryActivationRow = {
  at: "2026-12-15T10:00:00Z",
  age: "5 min ago",
  scope: "project",
  target: "project WEB",
  project: "WEB",
  actor: "alice",
  route: "api",
  memory_ids: ["mem-1"],
  batch_id: null,
  count: 1,
  description: "Run <b>cargo test</b>",
};

describe("Activity", () => {
  it("lists events with project and task links", () => {
    const { container } = render(Activity, { data: DATA });
    const links = screen.getAllByRole("link", { name: "WEB-1" });
    expect(links[0].getAttribute("href")).toBe("/t/WEB-1");
    expect(
      screen.getAllByRole("link", { name: "WEB" })[0].getAttribute("href"),
    ).toBe("/p/WEB");
    expect(container.querySelectorAll("tbody tr")).toHaveLength(3);
  });

  it("shows the summary with the JSON only inside a details", () => {
    const { container } = render(Activity, { data: DATA });
    const rows = [...container.querySelectorAll("section.day tbody tr")];
    expect(rows[0].querySelector(".summary")?.textContent).toBe(
      "created in ready",
    );
    expect(rows[0].querySelector(".summary")?.getAttribute("title")).toBe(
      "task_created",
    );
    for (const code of container.querySelectorAll("code.data")) {
      expect(code.closest("details")).not.toBeNull();
    }
    expect(rows[0].querySelector("details code.data")?.textContent).toBe(
      '{"title":"x"}',
    );
    // An event with no data has no details.
    expect(rows[1].querySelector("details")).toBeNull();
  });

  it("renders each time as an age with the instant", () => {
    const { container } = render(Activity, { data: DATA });
    const time = container.querySelector("tbody time")!;
    expect(time.textContent).toBe("9 min ago");
    expect(time.getAttribute("datetime")).toBe("2026-12-10T09:00:00Z");
    expect(time.getAttribute("title")).toBe("2026-12-10T09:00:00Z");
  });

  it("groups events under day headings", () => {
    const { container } = render(Activity, { data: DATA });
    const days = [...container.querySelectorAll("section.day")];
    expect(days.map((d) => d.querySelector("h2")?.textContent)).toEqual([
      "Today",
      "2026-12-08",
    ]);
    expect(days[0].querySelectorAll("tbody tr")).toHaveLength(2);
    expect(days[1].querySelectorAll("tbody tr")).toHaveLength(1);
  });

  it("offers the windows as links, the current one bold", () => {
    const { container } = render(Activity, { data: DATA });
    const line = container.querySelector("p.period") as HTMLElement;
    expect(line.querySelector("strong")?.textContent).toBe("24 h");
    const hrefs = [...line.querySelectorAll("a")].map((a) => [
      a.textContent,
      a.getAttribute("href"),
    ]);
    expect(hrefs).toEqual([
      ["6 h", "/activity?hours=6"],
      ["3 d", "/activity?hours=72"],
      ["7 d", "/activity?hours=168"],
      ["30 d", "/activity?hours=720"],
    ]);
    expect(container.textContent).not.toContain("?hours=N");
  });

  it("shows a handoff's title and left to do", () => {
    const { container } = render(Activity, { data: DATA });
    expect(screen.getByText("Fix it.")).toBeTruthy();
    expect(container.querySelector("pre.data")?.textContent).toBe(
      "Left to do: Run <script>alert(1)</script> twice",
    );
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
    expect(container.querySelectorAll("section.day tbody a")).toHaveLength(0);
  });

  it("says None. with no events", () => {
    const { container } = render(Activity, { data: { ...DATA, items: [] } });
    expect(container.querySelector("section.day")).toBeNull();
    expect(screen.getAllByText("None.").length).toBeGreaterThan(0);
  });

  it("says when the window was cut to the newest events", () => {
    render(Activity, { data: { ...DATA, dropped_older: true } });
    expect(screen.getByText(/only the newest 1000 are listed/)).toBeTruthy();
  });

  it("says when the read stopped before the newest events", () => {
    render(Activity, {
      data: { ...DATA, stopped_at: "2026-12-10T08:00:00Z" },
    });
    expect(screen.getByText(/up to 2026-12-10T08:00:00Z/)).toBeTruthy();
  });

  it("offers the project filter as a form that navigates", async () => {
    const navigate = vi.fn();
    const { container } = render(Activity, { data: DATA, navigate });
    const form = container.querySelector("form.filters") as HTMLFormElement;
    const select = form.querySelector("select")!;
    expect([...select.options].map((o) => o.value)).toEqual(["", "API", "WEB"]);
    expect(form.querySelector("a.clear")).toBeNull();
    select.value = "WEB";
    await fireEvent.submit(form);
    expect(navigate).toHaveBeenCalledWith("/activity?project=WEB&hours=24");
    select.value = "";
    await fireEvent.submit(form);
    expect(navigate).toHaveBeenLastCalledWith("/activity?hours=24");
  });

  it("names an active filter with a clear link", () => {
    const { container } = render(Activity, {
      data: { ...DATA, project_filter: "WEB" },
    });
    const clear = container.querySelector("a.clear")!;
    expect(clear.textContent!.trim()).toBe("project: WEB ✕");
    expect(clear.getAttribute("href")).toBe("/activity?hours=24");
    expect((container.querySelector("select") as HTMLSelectElement).value).toBe(
      "WEB",
    );
  });

  it("notes an unknown project", () => {
    const { container } = render(Activity, {
      data: {
        ...DATA,
        project_filter: "NOPE",
        project_note: 'no project with key "NOPE"',
        items: [],
      },
    });
    const note = container.querySelector(".project-note") as HTMLElement;
    expect(note.textContent).toContain('no project with key "NOPE"');
    expect(
      within(note)
        .getByRole("link", { name: "every project" })
        .getAttribute("href"),
    ).toBe("/activity?hours=24");
  });

  it("lists memory activations after the events", () => {
    const { container } = render(Activity, {
      data: {
        ...DATA,
        memory_activations: [
          ACTIVATION,
          {
            ...ACTIVATION,
            scope: "user",
            target: "user",
            project: null,
            memory_ids: ["mem-2"],
            description: null,
          },
        ],
      },
    });
    const section = container.querySelector("section.activations")!;
    expect(section.querySelector("h2")?.textContent).toBe(
      "Recent memory activations",
    );
    const rows = [...section.querySelectorAll("tbody tr")];
    expect(rows).toHaveLength(2);
    expect(rows[0].querySelector("time")?.textContent).toBe("5 min ago");
    expect(rows[0].textContent).toContain("Run <b>cargo test</b>");
    expect(section.querySelector("tbody b")).toBeNull();
    expect(rows[1].textContent).toContain("(user-scoped; hidden)");
    // The section follows the event groups.
    const sections = [...container.querySelectorAll("section")];
    expect(sections[sections.length - 1]).toBe(section);
  });

  it("says None. with no memory activations", () => {
    const { container } = render(Activity, { data: DATA });
    const section = container.querySelector("section.activations")!;
    expect(section.textContent).toContain("None.");
  });
});
