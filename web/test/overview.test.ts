import { fireEvent, render, screen } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import Overview from "../src/pages/Overview.svelte";
import { OVERVIEW_REFRESH_MS } from "../src/lib/overviewRefresh";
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
  memory_activations: [],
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

  it("links a nonzero count to the filtered board, keeps zero as text", () => {
    const { container } = render(Overview, {
      data: {
        ...DATA,
        projects: [
          row({
            key: "WEB",
            backlog: 3,
            ready: 0,
            in_progress: 2,
            review: 1,
            blocked: 4,
            proposed: 5,
            research_flags: 6,
            attention: 7,
          }),
        ],
      },
    });
    const cells = [...container.querySelectorAll("tbody td.n")];
    const hrefs = cells.map((c) => c.querySelector("a")?.getAttribute("href"));
    expect(hrefs.slice(0, 7)).toEqual([
      "/p/WEB?state=backlog",
      undefined, // ready is 0: plain text
      "/p/WEB?state=in_progress",
      "/p/WEB?state=review",
      "/p/WEB?state=blocked",
      // Proposed and Research flags: ?proposed=true lists both kinds, so
      // neither count would be what its link shows.
      undefined,
      undefined,
    ]);
    // Attention has no filtered view yet; it stays text.
    expect(cells[7].querySelector("a")).toBeNull();
    expect(cells[1].textContent?.trim()).toBe("0");
  });

  it("collapses the heatmap method prose into a closed details", () => {
    const { container } = render(Overview, { data: DATA });
    const details = container.querySelector("details.method")!;
    expect(details).not.toBeNull();
    expect(details.hasAttribute("open")).toBe(false);
    expect(details.querySelector("summary")?.textContent).toBe(
      "How these numbers are counted",
    );
    expect(details.textContent).toContain("Each square is one UTC day");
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

  it("shows recent memory activations, hiding descriptions for user scope and grouping batches", () => {
    const { container } = render(Overview, {
      data: {
        ...DATA,
        memory_activations: [
          {
            at: "2026-12-15 10:00",
            age: "5 min ago",
            scope: "project",
            target: "project NEEDY",
            project: "NEEDY",
            actor: "alice",
            route: "api",
            memory_ids: ["mem-1"],
            batch_id: null,
            count: 1,
            description: "Run <b>cargo test</b>",
          },
          {
            at: "2026-12-15 09:00",
            age: "1 h ago",
            scope: "user",
            target: "user",
            project: null,
            actor: "alice",
            route: "autobahn-admin",
            memory_ids: ["mem-2"],
            batch_id: null,
            count: 1,
            description: null,
          },
          {
            at: "2026-12-15 08:00",
            age: "2 h ago",
            scope: "customer",
            target: "customer acme",
            project: null,
            actor: "alice",
            route: "api",
            memory_ids: ["mem-3", "mem-4"],
            batch_id: "batch-9",
            count: 2,
            description: null,
          },
        ],
      },
    });
    const section = container.querySelector("section.activations")!;
    expect(section).not.toBeNull();
    expect(section.querySelector(".scroll-x > table")).not.toBeNull();
    const rows = [...section.querySelectorAll("tbody tr")];
    expect(rows).toHaveLength(3);
    expect(rows[0].textContent).toContain("mem-1");
    expect(rows[0].textContent).toContain("api");
    expect(rows[0].textContent).toContain("Run <b>cargo test</b>");
    expect(section.querySelector("tbody b")).toBeNull();
    expect(rows[1].textContent).toContain("mem-2");
    expect(rows[1].textContent).toContain("autobahn-admin");
    expect(rows[1].textContent).toContain("(user-scoped; hidden)");
    expect(rows[2].textContent).toContain("batch-9");
    expect(rows[2].textContent).toContain("(2)");
  });
});

function setVisibility(state: DocumentVisibilityState, dispatch = true) {
  Object.defineProperty(document, "visibilityState", {
    configurable: true,
    value: state,
  });
  if (dispatch) {
    document.dispatchEvent(new Event("visibilitychange"));
  }
}

function jsonResponse(body: unknown, status = 200): Response {
  return {
    ok: status >= 200 && status < 300,
    status,
    json: async () => body,
  } as unknown as Response;
}

describe("Overview live refresh", () => {
  beforeEach(() => {
    vi.useFakeTimers();
    vi.setSystemTime(new Date("2026-12-10T12:00:00Z"));
    setVisibility("visible", false);
  });

  afterEach(() => {
    setVisibility("visible", false);
    vi.unstubAllGlobals();
    vi.restoreAllMocks();
    vi.useRealTimers();
  });

  it("polls /overview.json?days=<current> on the interval and updates in place", async () => {
    expect(OVERVIEW_REFRESH_MS).toBe(30_000);
    const updated: OverviewData = {
      ...DATA,
      period: { days: 7, from: "2026-12-04", to: "2026-12-10" },
      projects: [
        row({
          key: "NEEDY",
          name: "Needs <u>you</u>",
          badge: {
            label: "With lead",
            class: "with-lead",
            reason: "1 in review",
          },
          backlog: 1,
          ready: 2,
          in_progress: 2,
          review: 5,
          blocked: 5,
          proposed: 0,
          research_flags: 7,
          attention: 1,
          last_activity: "just now",
          last_activity_at: "2026-12-10 12:00",
          spend_usd: 1.5,
          spend_records: 2,
          spend_with_cost: 2,
        }),
      ],
    };
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(updated));
    vi.stubGlobal("fetch", fetchMock);

    const { container } = render(Overview, {
      data: {
        ...DATA,
        period: { days: 7, from: "2026-12-04", to: "2026-12-10" },
      },
    });
    expect(fetchMock).toHaveBeenCalledTimes(0);

    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS - 1);
    expect(fetchMock).toHaveBeenCalledTimes(0);

    await vi.advanceTimersByTimeAsync(1);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(fetchMock).toHaveBeenCalledWith(
      "/overview.json?days=7",
      expect.objectContaining({
        cache: "no-store",
        credentials: "same-origin",
        headers: { Accept: "application/json" },
        signal: expect.any(AbortSignal),
      }),
    );

    const rows = [...container.querySelectorAll("tbody tr")];
    expect(rows).toHaveLength(1);
    const badge = rows[0].querySelector(".badge")!;
    expect(badge.className).toBe("badge with-lead");
    expect(badge.textContent?.trim()).toBe("With lead");
    expect(badge.getAttribute("title")).toBe("1 in review");
    const cells = [...rows[0].children].map((c) => c.textContent?.trim());
    expect(cells[4]).toBe("2"); // in_progress
    expect(cells[5]).toBe("5"); // review
    expect(cells[10]).toBe("just now");
    expect(cells[11]).toBe("1.50");
    expect(container.querySelector(".refresh-note")).toBeNull();

    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("pauses while hidden and fetches once on becoming visible", async () => {
    const updated: OverviewData = {
      ...DATA,
      projects: [
        row({
          key: "NEEDY",
          name: "Website",
          badge: { label: "Moving", class: "moving", reason: "1 in progress" },
          in_progress: 1,
          last_activity: "just now",
        }),
      ],
    };
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(updated));
    vi.stubGlobal("fetch", fetchMock);

    const { container } = render(Overview, { data: DATA });
    setVisibility("hidden");

    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 5);
    expect(fetchMock).toHaveBeenCalledTimes(0);

    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Moving",
    );

    // A duplicate visibilitychange while already visible does not fetch again.
    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // The interval resumed after becoming visible.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("does not poll when mounted hidden until the tab becomes visible", async () => {
    setVisibility("hidden", false);
    const fetchMock = vi.fn().mockResolvedValue(jsonResponse(DATA));
    vi.stubGlobal("fetch", fetchMock);

    render(Overview, { data: DATA });
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 3);
    expect(fetchMock).toHaveBeenCalledTimes(0);

    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);
  });

  it("skips interval ticks and visibility resumes while a request is in flight", async () => {
    let resolveFetch!: (res: Response) => void;
    const updated: OverviewData = {
      ...DATA,
      projects: [
        row({
          key: "NEEDY",
          name: "Website",
          badge: { label: "Moving", class: "moving", reason: "1 in progress" },
          in_progress: 1,
        }),
      ],
    };
    const fetchMock = vi
      .fn()
      .mockImplementationOnce(
        () =>
          new Promise<Response>((resolve) => {
            resolveFetch = resolve;
          }),
      )
      .mockResolvedValue(jsonResponse(updated));
    vi.stubGlobal("fetch", fetchMock);

    const { container } = render(Overview, { data: DATA });

    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Additional ticks while in flight do not stack requests.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 3);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Hiding and showing while still in flight also does not stack.
    setVisibility("hidden");
    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Once the first request settles, the DOM updates and the next tick fetches.
    resolveFetch(jsonResponse(updated));
    await vi.advanceTimersByTimeAsync(0);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Moving",
    );

    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });

  it("keeps last data and shows a stale note on HTTP 500, network error, or bad JSON, then clears on success", async () => {
    const recovered: OverviewData = {
      ...DATA,
      projects: [
        row({
          key: "NEEDY",
          name: "Website",
          badge: { label: "Moving", class: "moving", reason: "1 in progress" },
          in_progress: 1,
        }),
      ],
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse({ error: "boom" }, 500))
      .mockRejectedValueOnce(new TypeError("network down"))
      .mockResolvedValueOnce(jsonResponse({ unexpected: true }, 200))
      .mockResolvedValueOnce(jsonResponse(recovered));
    vi.stubGlobal("fetch", fetchMock);

    const { container } = render(Overview, { data: DATA });

    // 1. Non-2xx (500) keeps previous data and shows stale note with last-updated time.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Needs you",
    );
    const note = container.querySelector(".refresh-note")!;
    expect(note).not.toBeNull();
    expect(note.getAttribute("role")).toBe("status");
    expect(note.textContent).toContain("12:00:00 UTC");
    expect(note.textContent).toContain("stale");

    // 2. Network rejection keeps previous data and stale note.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Needs you",
    );
    expect(container.querySelector(".refresh-note")?.textContent).toContain(
      "stale",
    );

    // 3. Invalid JSON shape counts as failure too.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Needs you",
    );
    expect(container.querySelector(".refresh-note")?.textContent).toContain(
      "stale",
    );

    // 4. Next successful tick updates data and clears the stale note.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Moving",
    );
    expect(container.querySelector(".refresh-note")).toBeNull();

    // 5. A later failure keeps the refreshed data and reports the refreshed timestamp (12:02:00 UTC).
    fetchMock.mockResolvedValueOnce(jsonResponse({ error: "down" }, 503));
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(5);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Moving",
    );
    const laterNote = container.querySelector(".refresh-note")!;
    expect(laterNote).not.toBeNull();
    expect(laterNote.textContent).toContain("12:02:00 UTC");
    expect(laterNote.textContent).toContain("stale");
  });

  it("shows a session-expired note once on 401 without retrying silently, and recovers on Retry or visibility resume", async () => {
    const recovered: OverviewData = {
      ...DATA,
      projects: [
        row({
          key: "NEEDY",
          name: "Website",
          badge: { label: "Ready", class: "ready", reason: "1 ready" },
          ready: 1,
        }),
      ],
    };
    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse({ error: "unauthorized" }, 401))
      .mockResolvedValueOnce(jsonResponse(recovered))
      .mockResolvedValueOnce(jsonResponse({ error: "unauthorized" }, 401))
      .mockResolvedValueOnce(jsonResponse(recovered))
      .mockResolvedValue(jsonResponse(recovered));
    vi.stubGlobal("fetch", fetchMock);

    const { container } = render(Overview, { data: DATA });

    // Tick 1: 401 keeps last data and shows the session-expired note.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(1);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Needs you",
    );
    const alert = container.querySelector(".refresh-note")!;
    expect(alert).not.toBeNull();
    expect(alert.getAttribute("role")).toBe("alert");
    expect(alert.textContent).toContain("Session expired");
    expect(alert.textContent).toContain("12:00:00 UTC");

    // Multiple intervals pass with no silent retries.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 4);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    // Clicking Retry succeeds, clears the expired note, and resumes polling.
    await fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(2);
    expect(container.querySelector(".badge")?.textContent?.trim()).toBe(
      "Ready",
    );
    expect(container.querySelector(".refresh-note")).toBeNull();

    // Resumed interval hits a second 401; returning from hidden recovers too.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(3);
    expect(container.querySelector(".refresh-note")?.textContent).toContain(
      "Session expired",
    );
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 2);
    expect(fetchMock).toHaveBeenCalledTimes(3);

    setVisibility("hidden");
    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(4);
    expect(container.querySelector(".refresh-note")).toBeNull();

    // Interval is running again after visibility recovery.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    expect(fetchMock).toHaveBeenCalledTimes(5);
  });

  it("updates heatmaps in place across polls without leaking SVG nodes or listeners", async () => {
    const initial: OverviewData = {
      ...DATA,
      heatmaps: {
        from: "2026-12-06",
        to: "2026-12-12",
        days: [
          {
            day: "2026-12-10",
            events: 2,
            completed: 1,
            cost_usd: 1.0,
            records: 1,
            with_cost: 1,
            tokens: 100,
          },
        ],
        note: "Cost is notional.",
        not_covered: "Not counted: x.",
      },
    };
    const poll1: OverviewData = {
      ...initial,
      heatmaps: {
        ...initial.heatmaps,
        days: [
          {
            day: "2026-12-10",
            events: 9,
            completed: 4,
            cost_usd: 3.5,
            records: 2,
            with_cost: 2,
            tokens: 2500,
          },
        ],
      },
    };
    const poll2: OverviewData = {
      ...initial,
      heatmaps: {
        ...initial.heatmaps,
        from: "2026-12-07",
        to: "2026-12-13",
        days: [
          {
            day: "2026-12-13",
            events: 12,
            completed: 6,
            cost_usd: 5.0,
            records: 3,
            with_cost: 3,
            tokens: 4000,
          },
        ],
      },
    };

    const fetchMock = vi
      .fn()
      .mockResolvedValueOnce(jsonResponse(poll1))
      .mockResolvedValueOnce(jsonResponse(poll2));
    vi.stubGlobal("fetch", fetchMock);

    const addSpy = vi.spyOn(document, "addEventListener");
    const removeSpy = vi.spyOn(document, "removeEventListener");

    const { container, unmount } = render(Overview, { data: initial });

    const initialSvgs = [...container.querySelectorAll(".heatmap svg")];
    expect(initialSvgs).toHaveLength(3);
    // 7 days + 5 legend squares = 12 rects per heatmap SVG.
    expect(initialSvgs.map((s) => s.querySelectorAll("rect").length)).toEqual([
      12, 12, 12,
    ]);

    // Switch Spend heatmap to Total tokens; it must stay selected across updates.
    const tokensBtn = screen.getByRole("button", { name: "Total tokens" });
    await fireEvent.click(tokensBtn);
    expect(tokensBtn.getAttribute("aria-pressed")).toBe("true");
    expect(screen.getByText(/Tokens: 100 tokens in total/)).toBeTruthy();

    // Poll 1: heatmaps update in place with no extra SVG or rect elements.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    const svgsAfter1 = [...container.querySelectorAll(".heatmap svg")];
    expect(svgsAfter1).toHaveLength(3);
    expect(svgsAfter1).toEqual(initialSvgs);
    expect(svgsAfter1.map((s) => s.querySelectorAll("rect").length)).toEqual([
      12, 12, 12,
    ]);
    expect(screen.getByText(/Events: 9 events in total/)).toBeTruthy();
    expect(screen.getByText(/Tokens: 2,500 tokens in total/)).toBeTruthy();
    expect(tokensBtn.getAttribute("aria-pressed")).toBe("true");

    // Poll 2: day range rolls forward; still 3 SVGs and 12 rects each.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS);
    const svgsAfter2 = [...container.querySelectorAll(".heatmap svg")];
    expect(svgsAfter2).toHaveLength(3);
    expect(svgsAfter2).toEqual(initialSvgs);
    expect(svgsAfter2.map((s) => s.querySelectorAll("rect").length)).toEqual([
      12, 12, 12,
    ]);
    expect(screen.getByText(/Events: 12 events in total/)).toBeTruthy();
    expect(screen.getByText(/Tokens: 4,000 tokens in total/)).toBeTruthy();

    // Unmount removes the visibilitychange listener and clears the interval.
    const addedVis = addSpy.mock.calls.filter(
      ([ev]) => ev === "visibilitychange",
    );
    expect(addedVis).toHaveLength(1);
    unmount();
    const removedVis = removeSpy.mock.calls.filter(
      ([ev]) => ev === "visibilitychange",
    );
    expect(removedVis).toHaveLength(1);
    expect(removedVis[0][1]).toBe(addedVis[0][1]);

    // No fetches happen after unmount, even on ticks or visibility toggles.
    await vi.advanceTimersByTimeAsync(OVERVIEW_REFRESH_MS * 3);
    setVisibility("hidden");
    setVisibility("visible");
    await vi.advanceTimersByTimeAsync(0);
    expect(fetchMock).toHaveBeenCalledTimes(2);
  });
});
