// `/pipeline` (AB-4046, docs/pipeline.md section 4).
import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Pipeline from "../src/pages/Pipeline.svelte";
import type {
  FleetPipelineData,
  FleetPipelineRow,
  StageColumn,
} from "../src/lib/types/api";

const STAGES = [
  ["needs-you", "Needs you"],
  ["blocked", "Blocked"],
  ["inbox", "Inbox"],
  ["backlog", "Backlog"],
  ["research", "Research"],
  ["ready", "Ready"],
  ["development", "Development"],
  ["measuring", "Measuring"],
  ["review", "Review"],
  ["merge", "Merge"],
];

function counts(key: string, n: Record<string, number>) {
  return STAGES.map(([stage]) => ({
    stage,
    count: n[stage] ?? 0,
    href: `/p/${key}?stage=${stage}`,
  }));
}

const MEASURING: StageColumn = {
  stage: "measuring",
  title: "Measuring",
  count: 1,
  href: "/p/WEB?stage=measuring",
  rows: [
    {
      reference: "WEB-3",
      title: "parked experiment",
      stage: "measuring",
      detail: "waiting on experiment 01a251ef",
      question: null,
      ws: null,
    },
  ],
  more: null,
};

const NEEDS_YOU: StageColumn = {
  stage: "needs-you",
  title: "Needs you",
  count: 21,
  href: "/p/WEB?stage=needs-you",
  rows: [
    {
      reference: "WEB-4",
      title: "asks the owner",
      stage: "ready",
      detail: "question #q1 open 5 h: which?",
      question: { id: "WEB-4#q1", href: "/inbox#WEB-4-q1", kind: "decision" },
      ws: null,
    },
  ],
  more: { count: 20, href: "/p/WEB?stage=needs-you" },
};

const WEB: FleetPipelineRow = {
  key: "WEB",
  name: "Website",
  status: "active",
  inactive: false,
  href: "/p/WEB",
  counts: counts("WEB", { "needs-you": 21, measuring: 1, ready: 4 }),
  needs_conversion: 1,
  done: 7,
  attention: [NEEDS_YOU, MEASURING],
};

const OLD: FleetPipelineRow = {
  key: "OLD",
  name: "Old one",
  status: "paused",
  inactive: true,
  href: "/p/OLD",
  counts: counts("OLD", {}),
  needs_conversion: 0,
  done: 0,
  attention: [],
};

const DATA: FleetPipelineData = {
  stages: STAGES.map(([stage, title]) => ({ stage, title })),
  projects: [WEB, OLD],
  done_days: 30,
  period_links: [
    { days: 7, href: "/pipeline?days=7", current: false },
    { days: 30, href: "/pipeline?days=30", current: true },
  ],
};

describe("Pipeline", () => {
  it("shows a column per stage and a row per project", () => {
    const { container } = render(Pipeline, { data: DATA });
    const heads = [...container.querySelectorAll("thead th")].map((th) =>
      th.textContent?.trim(),
    );
    expect(heads).toEqual([
      "Project",
      ...STAGES.map(([, title]) => title),
      "Done",
    ]);
    const projects = container.querySelectorAll("tr.project");
    expect(projects).toHaveLength(2);
    expect(projects[1].classList.contains("inactive")).toBe(true);
    expect(projects[1].textContent).toContain("(paused)");
  });

  it("links a non-zero count to the project's stage", () => {
    const { container } = render(Pipeline, { data: DATA });
    const row = container.querySelector("tr.project")!;
    const ready = row.querySelector("td.stage-ready a")!;
    expect(ready.textContent).toBe("4");
    expect(ready.getAttribute("href")).toBe("/p/WEB?stage=ready");
    expect(row.querySelector("td.stage-review a")).toBeNull();
    expect(row.querySelector("td.stage-review")!.textContent?.trim()).toBe("0");
  });

  it("lists the attention stages under the project", () => {
    const { container } = render(Pipeline, { data: DATA });
    const rows = container.querySelectorAll("tr.attention");
    // OLD has nothing to list, so it has no attention row.
    expect(rows).toHaveLength(1);
    const groups = [...rows[0].querySelectorAll(".stage-group h4")].map(
      (h) => h.textContent,
    );
    expect(groups).toEqual(["Needs you (21)", "Measuring (1)"]);
    expect(rows[0].textContent).toContain("waiting on experiment 01a251ef");
    expect(screen.getByText("+20 more").getAttribute("href")).toBe(
      "/p/WEB?stage=needs-you",
    );
    // A question row of another stage names its stage and links its card.
    expect(rows[0].querySelector(".tag.stage")!.textContent).toBe("ready");
    expect(screen.getByText("answer").getAttribute("href")).toBe(
      "/inbox#WEB-4-q1",
    );
    expect(rows[0].textContent).toContain("1 needs-owner task without");
  });

  it("says when there is no project", () => {
    render(Pipeline, { data: { ...DATA, projects: [] } });
    expect(screen.getByText("No projects.")).toBeTruthy();
  });

  it("carries the navigation with Pipeline", () => {
    const { container } = render(Pipeline, { data: DATA });
    const nav = [...container.querySelectorAll("header a")];
    const link = nav.find((a) => a.textContent === "Pipeline")!;
    expect(link.getAttribute("href")).toBe("/pipeline");
  });
});
