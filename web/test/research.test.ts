import { fireEvent, render } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import Research from "../src/pages/Research.svelte";
import ResearchDay from "../src/pages/ResearchDay.svelte";
import { UI_ID } from "../src/lib/data";
import { grid } from "../src/lib/heatmap";
import {
  activityLine,
  dayTooltip,
  formatSpan,
  harvestText,
  nextSortOrder,
  overviewHref,
} from "../src/lib/research";
import type {
  ResearchDayData,
  ResearchOverviewData,
} from "../src/lib/types/api";

const OVERVIEW: ResearchOverviewData = {
  generated_at: "2026-12-16T18:00:00Z",
  model: "example/model-7b",
  profiles: [
    { name: "netstack", project: "NET", title: "Netstack", open_flags: 2 },
    { name: "valuecache", project: null, title: "Value Cache", open_flags: 0 },
  ],
  posting: {
    enabled: true,
    post_from: "2026-12-15",
    rule: "A flag awaits a task from 2026-12-15.",
  },
  activity: {
    recent_minutes: 10,
    recent_judged: 20,
    rate_per_min: 2.0,
    latest_judged_at: "2026-12-16T17:59:00Z",
    remaining_pairs_in_window: 120,
    eta_seconds: 3600,
  },
  totals: {
    days_7: { papers: 50, strong: 2, weak: 3, tasks: 4 },
    days_30: { papers: 200, strong: 5, weak: 10, tasks: 12 },
    all_time: { papers_stored: 1000, strong: 8, weak: 15, tasks: 18 },
  },
  window: { from: "2026-12-06", until: "2026-12-12", weeks: 1 },
  days: [
    {
      day: "2026-12-06",
      papers: 10,
      judged_pairs: 20,
      expected_pairs: 20,
      strong: 1,
      weak: 0,
      harvest_state: "final",
      harvest_final_days: 4,
      harvest_required_days: 4,
    },
    {
      day: "2026-12-10",
      papers: 25,
      judged_pairs: 40,
      expected_pairs: 50,
      strong: 1,
      weak: 2,
      harvest_state: "pending",
      harvest_final_days: 2,
      harvest_required_days: 4,
    },
  ],
  flags: {
    total_matching: 3,
    page: 1,
    page_size: 2,
    total_pages: 2,
    sort: "submitted",
    order: "desc",
    items: [
      {
        day: "2026-12-10",
        paper_id: "2612.00001",
        arxiv_url: "https://arxiv.org/abs/2612.00001",
        title: "Zero-Copy Packet Framing",
        profile: "netstack",
        project: "NET",
        verdict: "strong",
        matches: ["Framing"],
        summary: "Avoids extra copies in the RX ring.",
        judged_at: "2026-12-10T03:00:00Z",
        task_ref: "NET-1",
        task_status: "posted",
        live_task: {
          status: "proposed",
          canonical_ref: "NET-1",
          project: "NET",
          project_status: "active",
          state: "backlog",
          proposed: true,
          href: "/t/NET-1",
          inbox_href: "/p/NET?proposed=true",
        },
        feedback: null,
      },
      {
        day: "2026-12-06",
        paper_id: "cs/0701001",
        arxiv_url: "https://arxiv.org/abs/cs/0701001",
        title: "Adaptive Slab Eviction",
        profile: "valuecache",
        project: null,
        verdict: "weak",
        matches: ["Eviction"],
        summary: "Learns slab weights online.",
        judged_at: "2026-12-06T03:00:00Z",
        task_ref: "OLD-99",
        task_status: "posted",
        live_task: {
          status: "missing",
          canonical_ref: "OLD-99",
          project: null,
          project_status: null,
          state: null,
          proposed: false,
          href: null,
          inbox_href: null,
        },
        feedback: null,
      },
    ],
  },
  query: {
    weeks: 1,
    until: "2026-12-12",
    project: null,
    verdict: null,
    task: null,
    q: null,
    sort: "submitted",
    order: "desc",
    page: 1,
    page_size: null,
  },
};

const DAY_DATA: ResearchDayData = {
  day: "2026-12-10",
  prev_day: "2026-12-09",
  next_day: "2026-12-11",
  model: "example/model-7b",
  profiles_count: 2,
  activity: OVERVIEW.activity,
  day_summary: {
    papers: 25,
    judged_pairs: 40,
    expected_pairs: 50,
    strong: 1,
    weak: 2,
    harvest_state: "pending",
    harvest_final_days: 2,
    harvest_required_days: 4,
  },
  groups: [
    {
      profile: "netstack",
      project: "NET",
      flags: [
        {
          ...OVERVIEW.flags.items[0],
          live_task: {
            status: "accepted",
            canonical_ref: "NET-1",
            project: "NET",
            project_status: "paused",
            state: "canceled",
            proposed: false,
            href: "/t/NET-1",
            inbox_href: null,
          },
          feedback: {
            answer: "relevant",
            source: "alice/lead",
            reason: "Directly applicable.",
            answered_at: "2026-12-10T10:00:00Z",
          },
        },
      ],
    },
  ],
};

afterEach(() => {
  document.getElementById(UI_ID)?.remove();
  vi.restoreAllMocks();
});

describe("Layout Research nav tab", () => {
  it("hides Research tab when #autobahn-ui is absent and shows it when present", () => {
    const first = render(Inbox, { data: { items: [], flags: [] } });
    expect(
      first.container.querySelector('header a[href="/research"]'),
    ).toBeNull();
    first.unmount();

    const script = document.createElement("script");
    script.type = "application/json";
    script.id = UI_ID;
    script.textContent = JSON.stringify({ research: true });
    document.body.appendChild(script);

    const second = render(Inbox, { data: { items: [], flags: [] } });
    expect(
      second.container.querySelector('header a[href="/research"]')?.textContent,
    ).toBe("Research");
  });
});

describe("research helpers", () => {
  it("formats spans, activity, harvest state, and tooltips", () => {
    expect(formatSpan(45)).toBe("45 s");
    expect(formatSpan(420)).toBe("7 min");
    expect(formatSpan(3 * 3600 + 5 * 60)).toBe("3 h 05 min");
    expect(formatSpan(2 * 86_400 + 4 * 3600)).toBe("2 d 4 h");
    expect(activityLine(OVERVIEW.activity)).toContain("Judging: 20 pairs");
    expect(activityLine(OVERVIEW.activity)).toContain("about 1 h 00 min");
    expect(harvestText(DAY_DATA.day_summary)).toBe(
      "harvest pending (2 of 4 days final)",
    );
    expect(dayTooltip("2026-12-10", DAY_DATA.day_summary)).toContain(
      "2026-12-10: 25 papers; judged 40 of 50 pairs; 1 strong, 2 weak; harvest pending",
    );
  });

  it("builds overview hrefs and tracks busiestDay in generic heatmap grid", () => {
    expect(overviewHref({})).toBe("/research");
    expect(
      overviewHref({ project: "NET", verdict: "strong", q: "ring", page: 1 }),
    ).toBe("/research?project=NET&verdict=strong&q=ring");
    expect(overviewHref({ page: 2, sort: "title", order: "asc" })).toBe(
      "/research?sort=title&order=asc&page=2",
    );
    expect(nextSortOrder("submitted", "submitted", "desc")).toBe("asc");
    expect(nextSortOrder("title", "submitted", "desc")).toBe("asc");
    expect(nextSortOrder("submitted", "title", "asc")).toBe("desc");

    const g = grid(
      OVERVIEW.window.from,
      OVERVIEW.window.until,
      OVERVIEW.days,
      (d) => d.papers,
    );
    expect(g.busiestDay).toBe("2026-12-10");
    expect(g.max).toBe(25);
  });
});

describe("Research page", () => {
  it("renders volume totals, linked heatmaps, live tasks, and CSP-safe form submit", async () => {
    const navigated: string[] = [];
    const { container } = render(Research, {
      data: OVERVIEW,
      navigate: (url) => navigated.push(url),
    });

    // Two heatmaps with day links to /research/day/{day}
    const maps = container.querySelectorAll(".heatmap svg");
    expect(maps).toHaveLength(2);
    expect(
      maps[0].querySelector('a[href="/research/day/2026-12-10"] rect title')
        ?.textContent,
    ).toContain("25 papers");

    // Live proposed task links to /t/NET-1 and inbox /p/NET?proposed=true
    expect(container.querySelector('a[href="/t/NET-1"]')).not.toBeNull();
    expect(
      container.querySelector('a[href="/p/NET?proposed=true"]')?.textContent,
    ).toBe("inbox");

    // Missing task renders as plain text + missing tag (no broken link)
    expect(container.querySelector('a[href="/t/OLD-99"]')).toBeNull();
    expect(container.textContent).toContain("OLD-99");
    expect(container.textContent).toContain("missing");

    // External arXiv links carry rel="noopener noreferrer"
    const arxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/2612.00001"]',
    );
    expect(arxiv?.getAttribute("rel")).toBe("noopener noreferrer");

    // CSP-safe filter submission uses preventDefault + navigate (resetting page)
    const form = container.querySelector("form.filters") as HTMLFormElement;
    const projectSel = form.querySelector(
      'select[name="project"]',
    ) as HTMLSelectElement;
    const verdictSel = form.querySelector(
      'select[name="verdict"]',
    ) as HTMLSelectElement;
    const qInput = form.querySelector('input[name="q"]') as HTMLInputElement;
    await fireEvent.change(projectSel, { target: { value: "NET" } });
    await fireEvent.change(verdictSel, { target: { value: "strong" } });
    await fireEvent.input(qInput, { target: { value: "framing" } });
    const submitEvent = new Event("submit", {
      bubbles: true,
      cancelable: true,
    });
    form.dispatchEvent(submitEvent);
    expect(submitEvent.defaultPrevented).toBe(true);
    expect(navigated).toEqual([
      "/research?weeks=1&until=2026-12-12&project=NET&verdict=strong&q=framing&sort=submitted&order=desc",
    ]);

    // Pagination Next link
    expect(
      container.querySelector('a[rel="next"]')?.getAttribute("href"),
    ).toContain("page=2");
  });
});

describe("ResearchDay page", () => {
  it("renders day summary, prev/next links, grouped flags, accepted-canceled state, and feedback", () => {
    const { container } = render(ResearchDay, { data: DAY_DATA });
    expect(container.querySelector("h1")?.textContent).toBe("2026-12-10");
    expect(
      container.querySelector('a[href="/research/day/2026-12-09"]'),
    ).not.toBeNull();
    expect(
      container.querySelector('a[href="/research/day/2026-12-11"]'),
    ).not.toBeNull();
    expect(container.querySelector('a[href="/p/NET"]')).not.toBeNull();
    expect(container.textContent).toContain("accepted");
    expect(container.textContent).toContain("canceled");
    expect(container.textContent).toContain("paused");
    expect(container.textContent).toContain("Directly applicable.");
  });

  it("renders an empty message when the day has no flags", () => {
    const { container } = render(ResearchDay, {
      data: { ...DAY_DATA, groups: [] },
    });
    expect(container.textContent).toContain("No flags for 2026-12-10.");
  });

  it("renders duplicate match labels without throwing each_key_duplicate", () => {
    const dupGroup = {
      ...DAY_DATA.groups[0],
      flags: [
        {
          ...DAY_DATA.groups[0].flags[0],
          matches: ["Framing", "Framing"],
        },
      ],
    };
    const { container } = render(ResearchDay, {
      data: { ...DAY_DATA, groups: [dupGroup] },
    });
    const tags = Array.from(container.querySelectorAll("td span.tag")).filter(
      (el) => el.textContent === "Framing",
    );
    expect(tags).toHaveLength(2);
  });
});
