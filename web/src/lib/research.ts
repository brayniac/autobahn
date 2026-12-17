// Formatting and URL helpers for /research/* pages.
import type {
  ResearchActivity,
  ResearchDaySummary,
  ResearchDigestQuery,
  ResearchFeedbackQuery,
  ResearchOverviewQuery,
  ResearchPapersQuery,
} from "./types/api";

/** Format seconds as "45 s", "7 min", "3 h 05 min", or "2 d 4 h". */
export function formatSpan(secs: number): string {
  const s = Math.max(0, Math.floor(secs));
  if (s < 120) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  if (s < 86_400) {
    const h = Math.floor(s / 3600);
    const m = String(Math.floor((s % 3600) / 60)).padStart(2, "0");
    return `${h} h ${m} min`;
  }
  const d = Math.floor(s / 86_400);
  const h = Math.floor((s % 86_400) / 3600);
  return `${d} d ${h} h`;
}

/** Human-readable judge activity line matching researcher's "now" line. */
export function activityLine(a: ResearchActivity): string {
  const latest =
    a.latest_judged_at === null
      ? "no verdicts stored yet"
      : `latest verdict ${a.latest_judged_at.replace("T", " ").replace(/Z$/, "")} UTC`;
  let out =
    a.recent_judged > 0
      ? `Judging: ${a.recent_judged} pairs in the last ${a.recent_minutes} min (${a.rate_per_min.toFixed(1)}/min); ${latest}.`
      : `Idle: no verdicts in the last ${a.recent_minutes} min; ${latest}.`;
  if (a.remaining_pairs_in_window > 0) {
    out += ` ${a.remaining_pairs_in_window} pairs in window not judged`;
    if (a.eta_seconds !== null) {
      out += `, about ${formatSpan(a.eta_seconds)} at this rate`;
    }
    out += ".";
  }
  return out;
}

/** Human-readable harvest state phrase. */
export function harvestText(d: ResearchDaySummary): string {
  if (d.harvest_state === "final") return "harvest final";
  if (d.harvest_state === "pending") {
    return `harvest pending (${d.harvest_final_days} of ${d.harvest_required_days} days final)`;
  }
  if (d.harvest_state === "no_log") return "no harvest log";
  return d.harvest_state ? `harvest ${d.harvest_state}` : "no harvest log";
}

/** Per-day tooltip text for the papers and flags calendar heatmaps. */
export function dayTooltip(
  day: string,
  d: ResearchDaySummary | undefined,
): string {
  if (!d) {
    return `${day}: 0 papers; judged 0 of 0 pairs; 0 strong, 0 weak; no harvest log`;
  }
  return `${day}: ${d.papers} papers; judged ${d.judged_pairs} of ${d.expected_pairs} pairs; ${d.strong} strong, ${d.weak} weak; ${harvestText(d)}`;
}

export interface OverviewHrefParams {
  weeks?: number | null;
  until?: string | null;
  project?: string | null;
  verdict?: string | null;
  task?: string | null;
  q?: string | null;
  sort?: string | null;
  order?: string | null;
  page?: number | null;
  page_size?: number | null;
}

/** Build a `/research` URL with non-empty query parameters in stable order. */
export function overviewHref(p: OverviewHrefParams): string {
  const qs = new URLSearchParams();
  if (p.weeks !== null && p.weeks !== undefined) {
    qs.set("weeks", String(p.weeks));
  }
  if (p.until) qs.set("until", p.until);
  if (p.project) qs.set("project", p.project);
  if (p.verdict) qs.set("verdict", p.verdict);
  if (p.task) qs.set("task", p.task);
  if (p.q) qs.set("q", p.q);
  if (p.sort) qs.set("sort", p.sort);
  if (p.order) qs.set("order", p.order);
  if (p.page !== null && p.page !== undefined && p.page > 1) {
    qs.set("page", String(p.page));
  }
  if (p.page_size !== null && p.page_size !== undefined) {
    qs.set("page_size", String(p.page_size));
  }
  const str = qs.toString();
  return str === "" ? "/research" : `/research?${str}`;
}

export const SORT_COLUMNS = [
  "project",
  "verdict",
  "title",
  "submitted",
  "task",
] as const;

export type SortColumn = (typeof SORT_COLUMNS)[number];

/** Next sort order when clicking a column header. */
export function nextSortOrder(
  col: SortColumn,
  currentSort: string,
  currentOrder: string,
): "asc" | "desc" {
  if (currentSort === col) {
    return currentOrder === "asc" ? "desc" : "asc";
  }
  return col === "submitted" ? "desc" : "asc";
}

/** Convert echoed server query params into `OverviewHrefParams`. */
export function fromQuery(q: ResearchOverviewQuery): OverviewHrefParams {
  return {
    weeks: q.weeks,
    until: q.until,
    project: q.project,
    verdict: q.verdict,
    task: q.task,
    q: q.q,
    sort: q.sort,
    order: q.order,
    page: q.page,
    page_size: q.page_size,
  };
}

/** CSS badge class for a flag verdict (reuses theme.css tokens). */
export function verdictClass(verdict: string): string {
  if (verdict === "strong") return "needs-you";
  if (verdict === "weak") return "waiting";
  return "quiet";
}

/** CSS badge class for a live task triage status (reuses theme.css tokens). */
export function triageClass(status: string): string {
  switch (status) {
    case "proposed":
      return "waiting";
    case "accepted":
      return "moving";
    case "declined":
      return "quiet";
    case "open":
      return "ready";
    case "closed":
      return "quiet";
    default:
      return "quiet";
  }
}

/** Sorted, deduplicated project/profile filter options for `/research`. */
export function projectFilterOptions(
  profiles: { name: string; project: string | null }[],
  selected: string | null,
): string[] {
  const seen = new Set<string>();
  for (const p of profiles) {
    seen.add(p.project ?? p.name);
  }
  if (selected) seen.add(selected);
  return [...seen].sort();
}

export interface PapersHrefParams {
  title?: string | null;
  author?: string | null;
  category?: string | null;
  since?: string | null;
  until?: string | null;
  page?: number | null;
  page_size?: number | null;
}

/** Build a `/research/papers` URL with non-empty query parameters in stable order. */
export function papersHref(p: PapersHrefParams): string {
  const qs = new URLSearchParams();
  if (p.title) qs.set("title", p.title);
  if (p.author) qs.set("author", p.author);
  if (p.category) qs.set("category", p.category);
  if (p.since) qs.set("since", p.since);
  if (p.until) qs.set("until", p.until);
  if (p.page !== null && p.page !== undefined && p.page > 1) {
    qs.set("page", String(p.page));
  }
  if (p.page_size !== null && p.page_size !== undefined) {
    qs.set("page_size", String(p.page_size));
  }
  const str = qs.toString();
  return str === "" ? "/research/papers" : `/research/papers?${str}`;
}

/** Convert echoed server query params into `PapersHrefParams`. */
export function fromPapersQuery(q: ResearchPapersQuery): PapersHrefParams {
  return {
    title: q.title,
    author: q.author,
    category: q.category,
    since: q.since,
    until: q.until,
    page: q.page,
    page_size: q.page_size,
  };
}

/** Whether a string is a `YYYY-MM-DD` date suitable for linking to `/research/day/{day}`. */
export function isIsoDay(day: string): boolean {
  return /^\d{4}-\d{2}-\d{2}$/.test(day);
}

export interface DigestHrefParams {
  mode?: string | null;
  date?: string | null;
  project?: string | null;
}

/** Build a `/research/digest` URL with non-empty query parameters in stable order. */
export function digestHref(p: DigestHrefParams): string {
  const qs = new URLSearchParams();
  if (p.mode === "pending") {
    qs.set("mode", "pending");
  } else if (p.date) {
    qs.set("date", p.date);
  }
  if (p.project) qs.set("project", p.project);
  const str = qs.toString();
  return str === "" ? "/research/digest" : `/research/digest?${str}`;
}

/** Convert echoed server query params into `DigestHrefParams`. */
export function fromDigestQuery(q: ResearchDigestQuery): DigestHrefParams {
  return {
    mode: q.mode === "pending" ? "pending" : null,
    date: q.mode === "pending" ? null : q.date,
    project: q.project,
  };
}

export interface FeedbackHrefParams {
  since?: string | null;
  until?: string | null;
  project?: string | null;
  reasons_limit?: number | null;
}

/** Build a `/research/feedback` URL with non-empty query parameters in stable order. */
export function feedbackHref(p: FeedbackHrefParams): string {
  const qs = new URLSearchParams();
  if (p.since) qs.set("since", p.since);
  if (p.until) qs.set("until", p.until);
  if (p.project) qs.set("project", p.project);
  if (p.reasons_limit !== null && p.reasons_limit !== undefined) {
    qs.set("reasons_limit", String(p.reasons_limit));
  }
  const str = qs.toString();
  return str === "" ? "/research/feedback" : `/research/feedback?${str}`;
}

/** Convert echoed server query params into `FeedbackHrefParams`. */
export function fromFeedbackQuery(
  q: ResearchFeedbackQuery,
): FeedbackHrefParams {
  return {
    since: q.since,
    until: q.until,
    project: q.project,
    reasons_limit: q.reasons_limit,
  };
}

/** CSS badge class for a digest item's derived feedback state. */
export function feedbackStateClass(state: string): string {
  switch (state) {
    case "confirmed":
      return "moving";
    case "open":
      return "waiting";
    case "rejected":
      return "quiet";
    default:
      return "quiet";
  }
}

/** Human-readable label for a digest item's derived feedback state. */
export function feedbackStateLabel(state: string): string {
  switch (state) {
    case "confirmed":
      return "confirmed";
    case "rejected":
      return "rejected";
    case "open":
      return "open task";
    case "not_posted":
      return "not posted";
    default:
      return state;
  }
}

/** Format a precision fraction with counts: "75% (6/8)", or "-" when denominator is 0. */
export function formatPrecision(
  value: number | null,
  relevant: number,
  notRelevant: number,
): string {
  const denom = relevant + notRelevant;
  if (value === null || denom === 0) return "-";
  return `${Math.round(value * 100)}% (${relevant}/${denom})`;
}

/** Format byte size for mirrored PDFs. */
export function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KiB`;
  if (bytes < 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024)).toFixed(1)} MiB`;
  if (bytes < 1024 * 1024 * 1024 * 1024)
    return `${(bytes / (1024 * 1024 * 1024)).toFixed(1)} GiB`;
  return `${(bytes / (1024 * 1024 * 1024 * 1024)).toFixed(2)} TiB`;
}

/** CSS badge class for a run status (reuses theme.css tokens). */
export function runStatusClass(status: string): string {
  switch (status) {
    case "ok":
      return "moving";
    case "running":
      return "ready";
    case "abandoned":
    case "stale":
      return "waiting";
    case "failed":
    case "stopped":
    case "error":
      return "needs-you";
    default:
      return "quiet";
  }
}

/** Format an RFC 3339 UTC timestamp cleanly as "YYYY-MM-DD HH:MM:SS UTC". */
export function formatUtc(ts: string | null): string {
  if (ts === null || ts === "") return "-";
  return `${ts.replace("T", " ").replace(/Z$/, "")} UTC`;
}

/** Format a run's done/total progress counts. */
export function formatRunProgress(
  done: number | null,
  total: number | null,
): string {
  if (done === null && total === null) return "-";
  if (done !== null && total !== null) {
    const pct = total > 0 ? ` (${Math.round((done / total) * 100)}%)` : "";
    return `${done.toLocaleString("en-US")} / ${total.toLocaleString("en-US")}${pct}`;
  }
  if (done !== null) return done.toLocaleString("en-US");
  return `0 / ${(total as number).toLocaleString("en-US")}`;
}
