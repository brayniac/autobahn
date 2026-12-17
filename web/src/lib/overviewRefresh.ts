import type { OverviewData } from "./types/api";

/** How often the overview polls `/overview.json` while the tab is visible. */
export const OVERVIEW_REFRESH_MS = 30_000;

/** Format a Date as `HH:MM:SS UTC` for the stale/expired refresh note. */
export function formatUpdatedUtc(d: Date): string {
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${pad(d.getUTCHours())}:${pad(d.getUTCMinutes())}:${pad(d.getUTCSeconds())} UTC`;
}

/** Structural check so a non-overview JSON payload is treated as a refresh failure. */
export function isOverviewData(v: unknown): v is OverviewData {
  if (v === null || typeof v !== "object") return false;
  const o = v as Record<string, unknown>;
  return (
    o.period !== null &&
    typeof o.period === "object" &&
    typeof (o.period as Record<string, unknown>).days === "number" &&
    Array.isArray(o.projects) &&
    o.heatmaps !== null &&
    typeof o.heatmaps === "object" &&
    Array.isArray((o.heatmaps as Record<string, unknown>).days) &&
    Array.isArray(o.memory_activations)
  );
}
