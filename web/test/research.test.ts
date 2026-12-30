import { fireEvent, render } from "@testing-library/svelte";
import { afterEach, describe, expect, it, vi } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import Research from "../src/pages/Research.svelte";
import ResearchDay from "../src/pages/ResearchDay.svelte";
import ResearchDigest from "../src/pages/ResearchDigest.svelte";
import ResearchFeedback from "../src/pages/ResearchFeedback.svelte";
import ResearchPaper from "../src/pages/ResearchPaper.svelte";
import ResearchPapers from "../src/pages/ResearchPapers.svelte";
import { UI_ID } from "../src/lib/data";
import { grid } from "../src/lib/heatmap";
import {
  activityLine,
  dayTooltip,
  digestHref,
  feedbackHref,
  feedbackStateLabel,
  formatBytes,
  formatPrecision,
  formatRunProgress,
  formatSpan,
  formatUtc,
  harvestText,
  isIsoDay,
  nextSortOrder,
  overviewHref,
  papersHref,
  runStatusClass,
} from "../src/lib/research";
import type {
  ResearchDayData,
  ResearchDigestData,
  ResearchFeedbackData,
  ResearchOverviewData,
  ResearchPaperDetailData,
  ResearchPapersData,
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
        paper_href: "/research/papers/2612.00001",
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
        paper_href: "/research/papers/cs/0701001",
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
  runs: {
    judge: {
      current: {
        id: 43,
        kind: "judge",
        started_at: "2026-12-16T17:50:00Z",
        finished_at: null,
        updated_at: "2026-12-16T17:59:00Z",
        done: 400,
        total: 1000,
        url: "http://127.0.0.1:8090/v1",
        status: "running",
      },
      last: {
        id: 42,
        kind: "judge",
        started_at: "2026-12-16T02:30:05Z",
        finished_at: "2026-12-16T04:48:19Z",
        updated_at: "2026-12-16T04:48:19Z",
        done: 13200,
        total: 13200,
        url: "http://127.0.0.1:8090/v1",
        status: "ok",
      },
    },
    daily: {
      current: null,
      last: {
        id: 41,
        kind: "daily",
        started_at: "2026-12-16T02:00:00Z",
        finished_at: "2026-12-16T05:00:00Z",
        updated_at: "2026-12-16T05:00:00Z",
        done: null,
        total: null,
        url: null,
        status: "ok",
      },
    },
    recent: [
      {
        id: 43,
        kind: "judge",
        started_at: "2026-12-16T17:50:00Z",
        finished_at: null,
        updated_at: "2026-12-16T17:59:00Z",
        done: 400,
        total: 1000,
        url: "http://127.0.0.1:8090/v1",
        status: "running",
      },
      {
        id: 41,
        kind: "daily",
        started_at: "2026-12-16T02:00:00Z",
        finished_at: "2026-12-16T05:00:00Z",
        updated_at: "2026-12-16T05:00:00Z",
        done: null,
        total: null,
        url: null,
        status: "ok",
      },
    ],
    mirror: {
      pdfs_stored: 420000,
      pdfs_bytes: 1_280_000_000_000,
      texts_ok: 410000,
      texts_empty: 8500,
      texts_failed: 1500,
      last_target_wanted: 430000,
      last_run_at: "2026-12-15T06:00:00Z",
    },
  },
  runs_note: null,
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
    const first = render(Inbox, {
      data: {
        questions: [],
        waiting: [],
        needs_conversion: 0,
        items: [],
        flags: [],
        notifications: [],
        leads: [],
        alerts: [],
        auth: null,
      },
    });
    expect(
      first.container.querySelector('header a[href="/research"]'),
    ).toBeNull();
    first.unmount();

    const script = document.createElement("script");
    script.type = "application/json";
    script.id = UI_ID;
    script.textContent = JSON.stringify({ research: true });
    document.body.appendChild(script);

    const second = render(Inbox, {
      data: {
        questions: [],
        waiting: [],
        needs_conversion: 0,
        items: [],
        flags: [],
        notifications: [],
        leads: [],
        alerts: [],
        auth: null,
      },
    });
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

    // Paper titles link to /research/papers/{id} (including old-style cs/0701001)
    // while external arXiv links sit beside them with rel="noopener noreferrer"
    const detail = container.querySelector(
      'a[href="/research/papers/2612.00001"]',
    );
    expect(detail?.textContent).toBe("Zero-Copy Packet Framing");
    const oldDetail = container.querySelector(
      'a[href="/research/papers/cs/0701001"]',
    );
    expect(oldDetail?.textContent).toBe("Adaptive Slab Eviction");
    const arxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/2612.00001"]',
    );
    expect(arxiv?.getAttribute("rel")).toBe("noopener noreferrer");
    expect(arxiv?.textContent?.trim()).toBe("arXiv");
    const oldArxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/cs/0701001"]',
    );
    expect(oldArxiv?.getAttribute("rel")).toBe("noopener noreferrer");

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

  it("renders Runs & Mirror section with active/last runs, mirror summary, recent table, and degrades cleanly when runs is null", () => {
    expect(formatBytes(2 * 1024 * 1024 * 1024)).toBe("2.0 GiB");
    expect(formatBytes(1_280_000_000_000)).toBe("1.16 TiB");
    expect(runStatusClass("ok")).toBe("moving");
    expect(runStatusClass("running")).toBe("ready");
    expect(runStatusClass("abandoned")).toBe("waiting");
    expect(runStatusClass("failed")).toBe("needs-you");
    expect(runStatusClass("novel_status")).toBe("quiet");
    expect(formatUtc("2026-12-16T02:30:05Z")).toBe("2026-12-16 02:30:05 UTC");
    expect(formatUtc(null)).toBe("-");
    expect(formatRunProgress(400, 1000)).toBe("400 / 1,000 (40%)");
    expect(formatRunProgress(null, null)).toBe("-");

    const { container } = render(Research, { data: OVERVIEW });
    expect(container.textContent).toContain("Runs & Mirror");
    expect(container.textContent).toContain("400 / 1,000 (40%)");
    expect(container.textContent).toContain("13,200 / 13,200 (100%)");
    expect(container.textContent).toContain("http://127.0.0.1:8090/v1");
    expect(container.textContent).toContain("420,000 PDFs (1.16 TiB)");
    expect(container.textContent).toContain("of 430,000 wanted (98%)");
    expect(container.textContent).toContain(
      "410,000 ok, 8,500 empty, 1,500 failed",
    );
    expect(container.textContent).toContain("Recent runs (2)");
    // Run URL is rendered as plain <code>, never as a clickable link.
    expect(
      container.querySelector('a[href="http://127.0.0.1:8090/v1"]'),
    ).toBeNull();
    expect(container.querySelectorAll("script")).toHaveLength(0);

    // Degraded state when talking to an older researcher serve (runs: null).
    const { container: degraded } = render(Research, {
      data: {
        ...OVERVIEW,
        runs: null,
        runs_note: "Run status requires a newer researcher serve.",
      },
    });
    expect(degraded.textContent).toContain("Runs & Mirror");
    expect(degraded.textContent).toContain(
      "Run status requires a newer researcher serve.",
    );
    expect(degraded.textContent).not.toContain("Recent runs");

    // Empty runs and unconfigured mirror state.
    const { container: emptyRuns } = render(Research, {
      data: {
        ...OVERVIEW,
        runs: {
          judge: { current: null, last: null },
          daily: { current: null, last: null },
          recent: [],
          mirror: null,
        },
        runs_note: null,
      },
    });
    expect(emptyRuns.textContent).toContain("No judge runs recorded yet.");
    expect(emptyRuns.textContent).toContain("No daily runs recorded yet.");
    expect(emptyRuns.textContent).toContain(
      "PDF mirror not configured or empty.",
    );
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
    expect(
      container.querySelector('a[href="/research/papers/2612.00001"]')
        ?.textContent,
    ).toBe("Zero-Copy Packet Framing");
    const dayArxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/2612.00001"]',
    );
    expect(dayArxiv?.getAttribute("rel")).toBe("noopener noreferrer");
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

const PAPERS_DATA: ResearchPapersData = {
  model: "example/model-7b",
  profiles: [
    { name: "netstack", project: "NET", title: "Netstack" },
    { name: "valuecache", project: null, title: "Value Cache" },
  ],
  categories: ["cs.DC", "cs.NI", "cs.OS"],
  category_matched: true,
  page: 2,
  page_size: 50,
  has_more: true,
  items: [
    {
      id: "2612.00001",
      paper_href: "/research/papers/2612.00001",
      arxiv_url: "https://arxiv.org/abs/2612.00001",
      submitted: "2026-12-16T01:00:00Z",
      submitted_day: "2026-12-16",
      title: "Zero-Copy <script>alert(1)</script> Framing",
      authors: "A. One, B. Two",
      abstract_text: "Synthetic abstract with <b>html</b>.",
      primary_category: "cs.NI",
      other_categories: ["cs.OS"],
      verdicts: [
        {
          profile: "netstack",
          project: "NET",
          verdict: "strong",
          summary: "Avoids RX ring copies.",
          task_ref: "NET-1",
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
        },
      ],
      none_profiles: ["valuecache"],
      unjudged_profiles: [],
    },
    {
      id: "cs/0701001",
      paper_href: "/research/papers/cs/0701001",
      arxiv_url: "https://arxiv.org/abs/cs/0701001",
      submitted: "2026-12-15T01:00:00Z",
      submitted_day: "2026-12-15",
      title: "Unjudged Paper",
      authors: "C. Three",
      abstract_text: "",
      primary_category: "cs.DC",
      other_categories: [],
      verdicts: [],
      none_profiles: [],
      unjudged_profiles: ["netstack", "valuecache"],
    },
  ],
  query: {
    title: "framing",
    author: "One",
    category: "cs.NI",
    since: "2026-12-01",
    until: "2026-12-16",
    page: 2,
    page_size: null,
    include_categories: null,
  },
};

describe("ResearchPapers page", () => {
  it("builds papers hrefs and validates ISO days", () => {
    expect(papersHref({})).toBe("/research/papers");
    expect(
      papersHref({
        title: "slab",
        author: "One",
        category: "cs.OS",
        since: "2026-12-01",
        until: "2026-12-16",
        page: 1,
      }),
    ).toBe(
      "/research/papers?title=slab&author=One&category=cs.OS&since=2026-12-01&until=2026-12-16",
    );
    expect(papersHref({ title: "slab", page: 3, page_size: 25 })).toBe(
      "/research/papers?title=slab&page=3&page_size=25",
    );
    expect(isIsoDay("2026-12-16")).toBe(true);
    expect(isIsoDay("not-a-day")).toBe(false);
  });

  it("renders papers, arXiv links, live tasks, escaped text, CSP-safe submit, Clear, and pagination", async () => {
    const navigated: string[] = [];
    const { container } = render(ResearchPapers, {
      data: PAPERS_DATA,
      navigate: (url) => navigated.push(url),
    });

    // Sub-nav marks Papers current and links to Overview, Digest, and Feedback
    const subnav = container.querySelector("nav.subnav");
    expect(subnav?.querySelector("strong")?.textContent).toBe("Papers");
    expect(subnav?.querySelector('a[href="/research"]')?.textContent).toBe(
      "Overview",
    );
    expect(
      subnav?.querySelector('a[href="/research/digest"]')?.textContent,
    ).toBe("Digest");
    expect(
      subnav?.querySelector('a[href="/research/feedback"]')?.textContent,
    ).toBe("Feedback");

    // Paper title links to /research/papers/{id} (including old-style cs/0701001),
    // external arXiv link sits beside it with rel="noopener noreferrer", and HTML is escaped
    const paperLink = container.querySelector(
      'a[href="/research/papers/2612.00001"]',
    );
    expect(paperLink?.textContent).toBe(
      "Zero-Copy <script>alert(1)</script> Framing",
    );
    expect(
      container.querySelector('a[href="/research/papers/cs/0701001"]')
        ?.textContent,
    ).toBe("Unjudged Paper");
    const arxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/2612.00001"]',
    );
    expect(arxiv?.getAttribute("rel")).toBe("noopener noreferrer");
    expect(arxiv?.textContent?.trim()).toBe("arXiv");
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(container.querySelector("details.abstract p")?.textContent).toBe(
      "Synthetic abstract with <b>html</b>.",
    );

    // Live proposed task renders canonical ref link and inbox link
    expect(container.querySelector('a[href="/t/NET-1"]')).not.toBeNull();
    expect(
      container.querySelector('a[href="/p/NET?proposed=true"]')?.textContent,
    ).toBe("inbox");
    expect(container.textContent).toContain("none for valuecache");
    expect(container.textContent).toContain("not judged");

    // Plain Clear link resets filters
    const clear = Array.from(container.querySelectorAll("form.filters a")).find(
      (a) => a.textContent === "Clear",
    );
    expect(clear?.getAttribute("href")).toBe("/research/papers");

    // Previous omits page=1 and keeps filters; Next increments to page=3
    expect(container.querySelector('a[rel="prev"]')?.getAttribute("href")).toBe(
      "/research/papers?title=framing&author=One&category=cs.NI&since=2026-12-01&until=2026-12-16",
    );
    expect(container.querySelector('a[rel="next"]')?.getAttribute("href")).toBe(
      "/research/papers?title=framing&author=One&category=cs.NI&since=2026-12-01&until=2026-12-16&page=3",
    );

    // CSP-safe form submit calls preventDefault and navigates with URLSearchParams (resetting page to 1)
    const form = container.querySelector("form.filters") as HTMLFormElement;
    const titleInput = form.querySelector(
      'input[name="title"]',
    ) as HTMLInputElement;
    const authorInput = form.querySelector(
      'input[name="author"]',
    ) as HTMLInputElement;
    const categoryInput = form.querySelector(
      'input[name="category"]',
    ) as HTMLInputElement;
    const sinceInput = form.querySelector(
      'input[name="since"]',
    ) as HTMLInputElement;
    const untilInput = form.querySelector(
      'input[name="until"]',
    ) as HTMLInputElement;
    await fireEvent.input(titleInput, { target: { value: "cache eviction" } });
    await fireEvent.input(authorInput, { target: { value: "Smith" } });
    await fireEvent.input(categoryInput, { target: { value: "cs.OS" } });
    await fireEvent.input(sinceInput, { target: { value: "2026-11-01" } });
    await fireEvent.input(untilInput, { target: { value: "2026-12-15" } });
    const submitEvent = new Event("submit", {
      bubbles: true,
      cancelable: true,
    });
    form.dispatchEvent(submitEvent);
    expect(submitEvent.defaultPrevented).toBe(true);
    expect(navigated).toEqual([
      "/research/papers?title=cache+eviction&author=Smith&category=cs.OS&since=2026-11-01&until=2026-12-15",
    ]);
  });

  it("renders all three empty states cleanly", () => {
    const unmatched = render(ResearchPapers, {
      data: { ...PAPERS_DATA, category_matched: false, items: [], page: 1 },
    });
    expect(unmatched.container.textContent).toContain(
      "No stored paper is in that category.",
    );
    unmatched.unmount();

    const pastPage = render(ResearchPapers, {
      data: {
        ...PAPERS_DATA,
        category_matched: true,
        items: [],
        page: 3,
        has_more: false,
      },
    });
    expect(pastPage.container.textContent).toContain("No papers on this page.");
    pastPage.unmount();

    const noMatch = render(ResearchPapers, {
      data: {
        ...PAPERS_DATA,
        category_matched: true,
        items: [],
        page: 1,
        has_more: false,
      },
    });
    expect(noMatch.container.textContent).toContain("No papers match.");
  });
});

const PAPER_DETAIL_DATA: ResearchPaperDetailData = {
  model: "example/model-7b",
  paper: {
    id: "cs/0701001",
    paper_href: "/research/papers/cs/0701001",
    arxiv_url: "https://arxiv.org/abs/cs/0701001",
    datestamp: "2026-12-16",
    submitted: "2026-12-16T01:00:00Z",
    submitted_day: "2026-12-16",
    latest_version: "v2",
    latest_posted: "2026-12-16T04:00:00Z",
    primary_category: "cs.OS",
    categories: ["cs.OS", "cs.PF"],
    title: "Adaptive <script>alert(1)</script> Slab Eviction",
    authors: "A. One, B. Two",
    abstract_text: "Synthetic <b>abstract</b> for detail view.",
    comments: "12 pages",
    license: "http://creativecommons.org/licenses/by/4.0/",
    deleted: false,
    harvested_at: "2026-12-16T06:00:00Z",
  },
  mirror: {
    versions: [
      { version: 1, size: 1_245_000, fetched_at: "2026-12-16T07:00:00Z" },
    ],
    text_status: "ok",
  },
  verdicts: [
    {
      profile: "valuecache",
      project: "CACHE",
      model: "example/model-7b",
      prompt: "cur1234",
      is_current_prompt: true,
      verdict: "strong",
      matches: ["Eviction"],
      mechanism: "Replaces LRU with a learned filter.",
      reason: "Directly cuts flash write amplification.",
      secs: 1.84,
      judged_at: "2026-12-16T03:12:04Z",
    },
    {
      profile: "valuecache",
      project: "CACHE",
      model: "older/model-3b",
      prompt: "old9999",
      is_current_prompt: false,
      verdict: "weak",
      matches: ["Caching"],
      mechanism: null,
      reason: "Earlier model rated weak.",
      secs: 0.9,
      judged_at: "2026-12-15T03:00:00Z",
    },
  ],
  posted: [
    {
      profile: "valuecache",
      project: "CACHE",
      task_ref: "CACHE-12",
      live_task: {
        status: "proposed",
        canonical_ref: "CACHE-12",
        project: "CACHE",
        project_status: "active",
        state: "backlog",
        proposed: true,
        href: "/t/CACHE-12",
        inbox_href: "/p/CACHE?proposed=true",
      },
      kind: "flag",
      verdict: "strong",
      prompt: "cur1234",
      posted_at: "2026-12-16T03:14:00Z",
    },
  ],
  feedback: [
    {
      profile: "valuecache",
      project: "CACHE",
      source: "alice/lead",
      answer: "relevant",
      reason: "Applies to our slab admission policy.",
      task_ref: "CACHE-12",
      live_task: {
        status: "accepted",
        canonical_ref: "CACHE-12",
        project: "CACHE",
        project_status: "active",
        state: "ready",
        proposed: false,
        href: "/t/CACHE-12",
        inbox_href: null,
      },
      answered_at: "2026-12-16T10:05:00Z",
    },
  ],
};

describe("ResearchPaper page", () => {
  it("renders metadata, mirror, current/historical verdicts, live task links, feedback, and zero feedback forms", () => {
    const { container } = render(ResearchPaper, { data: PAPER_DETAIL_DATA });

    // Zero <form> elements (no unauthenticated web feedback form)
    expect(container.querySelectorAll("form")).toHaveLength(0);
    expect(container.querySelectorAll("script")).toHaveLength(0);

    // Title escapes HTML; external arXiv link carries rel="noopener noreferrer"
    expect(container.querySelector("h1")?.textContent?.trim()).toBe(
      "Adaptive <script>alert(1)</script> Slab Eviction",
    );
    const arxiv = container.querySelector(
      'a[href="https://arxiv.org/abs/cs/0701001"]',
    );
    expect(arxiv?.getAttribute("rel")).toBe("noopener noreferrer");
    expect(
      container.querySelector('a[href="/research/day/2026-12-16"]'),
    ).not.toBeNull();

    // Mirror info and formatted size
    expect(formatBytes(512)).toBe("512 B");
    expect(formatBytes(2048)).toBe("2.0 KiB");
    expect(formatBytes(1_245_000)).toBe("1.2 MiB");
    expect(container.textContent).toContain("v1 (1.2 MiB");
    expect(container.textContent).toContain("ok");

    // Current and historical verdicts separated cleanly
    expect(container.textContent).toContain(
      "Replaces LRU with a learned filter.",
    );
    expect(container.querySelector("details summary")?.textContent).toContain(
      "Historical verdicts (1)",
    );
    expect(container.textContent).toContain("Earlier model rated weak.");

    // Live task links to /t/CACHE-12 and /p/CACHE?proposed=true
    expect(container.querySelector('a[href="/t/CACHE-12"]')).not.toBeNull();
    expect(
      container.querySelector('a[href="/p/CACHE?proposed=true"]')?.textContent,
    ).toBe("inbox");
    expect(container.textContent).toContain(
      "Applies to our slab admission policy.",
    );
  });
});

const DIGEST_DATA: ResearchDigestData = {
  model: "example/model-7b",
  mode: "date",
  date: "2026-12-16",
  available_dates: ["2026-12-16", "2026-12-15"],
  profiles: [
    { name: "netstack", project: "NET", title: "Netstack" },
    { name: "valuecache", project: null, title: "Value Cache" },
  ],
  items: [
    {
      paper_id: "2612.00001",
      paper_href: "/research/papers/2612.00001",
      arxiv_url: "https://arxiv.org/abs/2612.00001",
      title: "Confirmed <script>Paper</script>",
      authors: "A. One",
      submitted_day: "2026-12-16",
      primary_category: "cs.NI",
      profile: "netstack",
      project: "NET",
      verdict: "strong",
      current_prompt: true,
      matches: ["Framing"],
      mechanism: "Eliminates RX copies.",
      reason: "Directly applicable.",
      digest_date: "2026-12-16",
      task_ref: "NET-1",
      live_task: {
        status: "accepted",
        canonical_ref: "NET-1",
        project: "NET",
        project_status: "active",
        state: "ready",
        proposed: false,
        href: "/t/NET-1",
        inbox_href: null,
      },
      feedback: {
        answer: "relevant",
        source: "alice/lead",
        reason: "Confirmed by lead.",
        answered_at: "2026-12-16T10:00:00Z",
      },
      feedback_state: "confirmed",
    },
    {
      paper_id: "cs/0701001",
      paper_href: "/research/papers/cs/0701001",
      arxiv_url: "https://arxiv.org/abs/cs/0701001",
      title: "Rejected Old-Style Paper",
      authors: "B. Two",
      submitted_day: "2026-12-15",
      primary_category: "cs.OS",
      profile: "valuecache",
      project: null,
      verdict: "weak",
      current_prompt: false,
      matches: ["Eviction"],
      mechanism: null,
      reason: "Weak overlap.",
      digest_date: "2026-12-16",
      task_ref: "NET-2",
      live_task: {
        status: "declined",
        canonical_ref: "NET-2",
        project: "NET",
        project_status: "active",
        state: "canceled",
        proposed: true,
        href: "/t/NET-2",
        inbox_href: null,
      },
      feedback: {
        answer: "not-relevant",
        source: "alice/lead",
        reason: "Out of scope.",
        answered_at: "2026-12-16T11:00:00Z",
      },
      feedback_state: "rejected",
    },
  ],
  query: {
    mode: "date",
    date: "2026-12-16",
    project: null,
  },
};

describe("ResearchDigest page", () => {
  it("builds digest hrefs without combining mode=pending and date", () => {
    expect(digestHref({})).toBe("/research/digest");
    expect(digestHref({ date: "2026-12-15", project: "NET" })).toBe(
      "/research/digest?date=2026-12-15&project=NET",
    );
    expect(
      digestHref({ mode: "pending", date: "2026-12-15", project: "NET" }),
    ).toBe("/research/digest?mode=pending&project=NET");
    expect(feedbackStateLabel("confirmed")).toBe("confirmed");
    expect(feedbackStateLabel("rejected")).toBe("rejected");
    expect(feedbackStateLabel("open")).toBe("open task");
    expect(feedbackStateLabel("not_posted")).toBe("not posted");
  });

  it("renders confirmed first, dims rejected items, links paper titles + arXiv, and handles CSP-safe submit", async () => {
    const navigated: string[] = [];
    const { container } = render(ResearchDigest, {
      data: DIGEST_DATA,
      navigate: (url) => navigated.push(url),
    });

    const cards = container.querySelectorAll("ul.papers > li.card");
    expect(cards).toHaveLength(2);
    expect(cards[0].classList.contains("dimmed")).toBe(false);
    expect(cards[1].classList.contains("dimmed")).toBe(true);
    expect(cards[1].textContent).toContain("older prompt");

    // Titles link to /research/papers/{id}; external arXiv links have rel="noopener noreferrer"
    expect(
      container.querySelector('a[href="/research/papers/2612.00001"]')
        ?.textContent,
    ).toBe("Confirmed <script>Paper</script>");
    expect(
      container.querySelector('a[href="/research/papers/cs/0701001"]')
        ?.textContent,
    ).toBe("Rejected Old-Style Paper");
    expect(container.querySelectorAll("script")).toHaveLength(0);
    expect(
      container
        .querySelector('a[href="https://arxiv.org/abs/cs/0701001"]')
        ?.getAttribute("rel"),
    ).toBe("noopener noreferrer");

    // Plain <a href> date and pending links
    expect(
      container.querySelector(
        'p.period a[href="/research/digest?mode=pending"]',
      ),
    ).not.toBeNull();
    expect(
      container.querySelector(
        'p.period a[href="/research/digest?date=2026-12-15"]',
      ),
    ).not.toBeNull();

    // CSP-safe filter submit: pending mode omits date
    const form = container.querySelector("form.filters") as HTMLFormElement;
    const dateSel = form.querySelector(
      'select[name="date"]',
    ) as HTMLSelectElement;
    const projSel = form.querySelector(
      'select[name="project"]',
    ) as HTMLSelectElement;
    await fireEvent.change(dateSel, { target: { value: "pending" } });
    await fireEvent.change(projSel, { target: { value: "NET" } });
    const submitEvent = new Event("submit", {
      bubbles: true,
      cancelable: true,
    });
    form.dispatchEvent(submitEvent);
    expect(submitEvent.defaultPrevented).toBe(true);
    expect(navigated).toEqual(["/research/digest?mode=pending&project=NET"]);
  });

  it("preserves a queried date outside available_dates when filtering by project", async () => {
    const navigated: string[] = [];
    const { container } = render(ResearchDigest, {
      data: {
        ...DIGEST_DATA,
        date: "2025-01-01",
        query: { mode: "date", date: "2025-01-01", project: null },
      },
      navigate: (url) => navigated.push(url),
    });

    const form = container.querySelector("form.filters") as HTMLFormElement;
    const dateSel = form.querySelector(
      'select[name="date"]',
    ) as HTMLSelectElement;
    const projSel = form.querySelector(
      'select[name="project"]',
    ) as HTMLSelectElement;
    expect(dateSel.value).toBe("2025-01-01");
    await fireEvent.change(projSel, { target: { value: "NET" } });
    const submitEvent = new Event("submit", {
      bubbles: true,
      cancelable: true,
    });
    form.dispatchEvent(submitEvent);
    expect(submitEvent.defaultPrevented).toBe(true);
    expect(navigated).toEqual(["/research/digest?date=2025-01-01&project=NET"]);
  });
});

const FEEDBACK_DATA: ResearchFeedbackData = {
  model: "example/model-7b",
  by_profile: [
    {
      profile: "netstack",
      project: "NET",
      open_flags: 4,
      inbox_href: "/p/NET?proposed=true",
      posted_flags: 10,
      answered_relevant: 3,
      answered_not_relevant: 5,
      answered_none: 1,
      awaiting_feedback: 1,
      strong_relevant: 2,
      strong_not_relevant: 1,
      strong_precision: 2 / 3,
      weak_relevant: 1,
      weak_not_relevant: 4,
      weak_precision: 0.2,
      overall_precision: 0.375,
      recall_samples_posted: 2,
      recall_samples_relevant: 0,
      recall_samples_not_relevant: 2,
    },
    {
      profile: "valuecache",
      project: null,
      open_flags: 0,
      inbox_href: null,
      posted_flags: 0,
      answered_relevant: 0,
      answered_not_relevant: 0,
      answered_none: 0,
      awaiting_feedback: 0,
      strong_relevant: 0,
      strong_not_relevant: 0,
      strong_precision: null,
      weak_relevant: 0,
      weak_not_relevant: 0,
      weak_precision: null,
      overall_precision: null,
      recall_samples_posted: 0,
      recall_samples_relevant: 0,
      recall_samples_not_relevant: 0,
    },
  ],
  totals: {
    posted_flags: 10,
    answered_relevant: 3,
    answered_not_relevant: 5,
    answered_none: 1,
    awaiting_feedback: 1,
    strong_relevant: 2,
    strong_not_relevant: 1,
    strong_precision: 2 / 3,
    weak_relevant: 1,
    weak_not_relevant: 4,
    weak_precision: 0.2,
    overall_precision: 0.375,
    recall_samples_posted: 2,
    recall_samples_relevant: 0,
    recall_samples_not_relevant: 2,
  },
  total_open_flags: 4,
  not_relevant_reasons: [
    {
      profile: "netstack",
      project: "NET",
      total: 5,
      items: [
        {
          paper_id: "cs/0701001",
          paper_href: "/research/papers/cs/0701001",
          arxiv_url: "https://arxiv.org/abs/cs/0701001",
          title: "Cluster <script>Placement</script>",
          verdict: "weak",
          reason: "Outside this engine.",
          source: "alice/lead",
          task_ref: "NET-19",
          live_task: {
            status: "declined",
            canonical_ref: "NET-19",
            project: "NET",
            project_status: "active",
            state: "canceled",
            proposed: true,
            href: "/t/NET-19",
            inbox_href: null,
          },
          answered_at: "2026-12-16T09:00:00Z",
        },
      ],
    },
  ],
  query: {
    since: "2026-12-01",
    until: "2026-12-16",
    project: null,
    reasons_limit: null,
  },
};

describe("ResearchFeedback page", () => {
  it("builds feedback hrefs and formats precision", () => {
    expect(feedbackHref({})).toBe("/research/feedback");
    expect(
      feedbackHref({
        since: "2026-12-01",
        until: "2026-12-16",
        project: "NET",
        reasons_limit: 20,
      }),
    ).toBe(
      "/research/feedback?since=2026-12-01&until=2026-12-16&project=NET&reasons_limit=20",
    );
    expect(formatPrecision(0.75, 6, 2)).toBe("75% (6/8)");
    expect(formatPrecision(null, 0, 0)).toBe("-");
  });

  it("renders live inbox links, precision stats, capped reasons, and CSP-safe filter submit without any feedback write form", async () => {
    const navigated: string[] = [];
    const { container } = render(ResearchFeedback, {
      data: FEEDBACK_DATA,
      navigate: (url) => navigated.push(url),
    });

    // Only the read-only filter form exists; no feedback submission form
    const forms = container.querySelectorAll("form");
    expect(forms).toHaveLength(1);
    expect(forms[0].classList.contains("filters")).toBe(true);
    expect(container.querySelectorAll("textarea")).toHaveLength(0);
    expect(container.querySelectorAll("script")).toHaveLength(0);

    // Live open_flags links directly to /p/NET?proposed=true
    const inboxLink = container.querySelector('a[href="/p/NET?proposed=true"]');
    expect(inboxLink?.textContent).toBe("4");

    // Precision formatting and totals
    expect(container.textContent).toContain("67% (2/3)");
    expect(container.textContent).toContain("20% (1/5)");
    expect(container.textContent).toContain("38% (3/8)");

    // Capped reasons show "showing 1 of 5", paper detail link + external arXiv link + live task link
    expect(container.textContent).toContain("showing 1 of 5");
    expect(
      container.querySelector('a[href="/research/papers/cs/0701001"]')
        ?.textContent,
    ).toBe("Cluster <script>Placement</script>");
    expect(
      container
        .querySelector('a[href="https://arxiv.org/abs/cs/0701001"]')
        ?.getAttribute("rel"),
    ).toBe("noopener noreferrer");
    expect(container.querySelector('a[href="/t/NET-19"]')).not.toBeNull();

    // CSP-safe filter form submission
    const form = forms[0] as HTMLFormElement;
    const sinceInput = form.querySelector(
      'input[name="since"]',
    ) as HTMLInputElement;
    const projSel = form.querySelector(
      'select[name="project"]',
    ) as HTMLSelectElement;
    await fireEvent.input(sinceInput, { target: { value: "2026-12-05" } });
    await fireEvent.change(projSel, { target: { value: "NET" } });
    const submitEvent = new Event("submit", {
      bubbles: true,
      cancelable: true,
    });
    form.dispatchEvent(submitEvent);
    expect(submitEvent.defaultPrevented).toBe(true);
    expect(navigated).toEqual([
      "/research/feedback?since=2026-12-05&until=2026-12-16&project=NET",
    ]);
  });
});
