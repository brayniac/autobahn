import { render } from "@testing-library/svelte";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

const made: { config: unknown; destroy: ReturnType<typeof vi.fn> }[] = [];

vi.mock("chart.js", () => {
  class Chart {
    static defaults: Record<string, unknown> = {};
    static register() {}
    destroy: ReturnType<typeof vi.fn>;
    constructor(_canvas: unknown, config: unknown) {
      this.destroy = vi.fn();
      made.push({ config, destroy: this.destroy });
    }
  }
  const stub = class {};
  return {
    Chart,
    BarController: stub,
    BarElement: stub,
    CategoryScale: stub,
    Legend: stub,
    LinearScale: stub,
    LineController: stub,
    LineElement: stub,
    PointElement: stub,
    Tooltip: stub,
  };
});

import UsageChart from "../src/lib/UsageChart.svelte";
import type { Report } from "../src/lib/types/api";

const REPORT = {
  days: 1,
  from: "2026-12-10",
  to: "2026-12-10",
  projects: [],
  daily: [],
} as unknown as Report;

let listeners: ((e?: unknown) => void)[] = [];
let removed: unknown[] = [];

function setPalette(n: number) {
  const s = document.documentElement.style;
  for (const k of ["attempts", "reviews", "lead", "tokens", "text", "grid"]) {
    s.setProperty(`--chart-${k}`, `v${n}-${k}`);
  }
}

beforeEach(() => {
  made.length = 0;
  listeners = [];
  removed = [];
  setPalette(1);
  window.matchMedia = vi.fn().mockImplementation(() => ({
    matches: false,
    addEventListener: (_: string, f: () => void) => listeners.push(f),
    removeEventListener: (_: string, f: () => void) => removed.push(f),
  })) as unknown as typeof window.matchMedia;
});

afterEach(() => {
  document.documentElement.removeAttribute("style");
});

describe("UsageChart lifecycle", () => {
  it("redraws once on a scheme change, with the new colours", async () => {
    const { unmount } = render(UsageChart, {
      report: REPORT,
      kind: "daily",
      label: "x",
    });
    expect(made).toHaveLength(1);
    expect(JSON.stringify(made[0].config)).toContain("v1-attempts");
    expect(listeners).toHaveLength(1);

    setPalette(2);
    listeners[0]();
    expect(made[0].destroy).toHaveBeenCalledTimes(1);
    expect(made).toHaveLength(2);
    expect(JSON.stringify(made[1].config)).toContain("v2-attempts");
    expect(JSON.stringify(made[1].config)).not.toContain("v1-attempts");
    const { Chart } = await import("chart.js");
    expect(Chart.defaults.color).toBe("v2-text");
    expect(Chart.defaults.borderColor).toBe("v2-grid");

    unmount();
    expect(made[1].destroy).toHaveBeenCalledTimes(1);
    expect(made[0].destroy).toHaveBeenCalledTimes(1);
    expect(removed).toEqual([listeners[0]]);
  });

  it("destroys the previous chart and listener when the report prop updates", async () => {
    const { rerender, unmount } = render(UsageChart, {
      report: REPORT,
      kind: "daily",
      label: "x",
    });
    expect(made).toHaveLength(1);
    expect(listeners).toHaveLength(1);

    const nextReport = { ...REPORT, days: 7 } as unknown as Report;
    await rerender({ report: nextReport, kind: "daily", label: "x" });
    expect(made[0].destroy).toHaveBeenCalledTimes(1);
    expect(made).toHaveLength(2);
    expect(listeners).toHaveLength(2);
    expect(removed).toEqual([listeners[0]]);

    const thirdReport = { ...REPORT, days: 30 } as unknown as Report;
    await rerender({ report: thirdReport, kind: "daily", label: "x" });
    expect(made[1].destroy).toHaveBeenCalledTimes(1);
    expect(made).toHaveLength(3);
    expect(listeners).toHaveLength(3);
    expect(removed).toEqual([listeners[0], listeners[1]]);

    unmount();
    expect(made[2].destroy).toHaveBeenCalledTimes(1);
    expect(removed).toEqual(listeners);
  });
});
