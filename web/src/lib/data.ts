// Reads the JSON the server put in the page shell. The server writes it in a
// `<script type="application/json" id="autobahn-data">` element in place of
// the shell's `<!--autobahn:data-->` comment (src/web/app.rs). A JSON script
// element is a data block: the browser does not run it, so the CSP's
// `script-src 'self'` does not apply to it. The server escapes `<`, `>` and
// `&` in the JSON, so a title cannot close the element.

export const DATA_ID = "autobahn-data";
export const UI_ID = "autobahn-ui";

export interface UiConfig {
  research: boolean;
}

export function uiConfig(doc: Document = document): UiConfig {
  const el = doc.getElementById(UI_ID);
  if (el === null || el.textContent === null || el.textContent === "") {
    return { research: false };
  }
  try {
    const parsed = JSON.parse(el.textContent) as Partial<UiConfig>;
    return { research: parsed.research === true };
  } catch {
    return { research: false };
  }
}

export function pageData<T>(doc: Document = document): T {
  const el = doc.getElementById(DATA_ID);
  if (el === null || el.textContent === null || el.textContent === "") {
    throw new Error(`#${DATA_ID} is missing from the page`);
  }
  return JSON.parse(el.textContent) as T;
}

/** The path of a task page. */
export function taskHref(reference: string): string {
  return `/t/${encodeURIComponent(reference)}`;
}

/** The path of a project page. */
export function projectHref(key: string): string {
  return `/p/${encodeURIComponent(key)}`;
}

/** The path of a project doc; the path's `/` separators stay. */
export function docHref(project: string, path: string): string {
  return `/d/${encodeURIComponent(project)}/${path
    .split("/")
    .map(encodeURIComponent)
    .join("/")}`;
}

/** The project page filtered to a workstream (`-` for none). */
export function wsHref(key: string, slug: string): string {
  return `${projectHref(key)}?ws=${encodeURIComponent(slug)}`;
}

/** The project's board (not its default pipeline view) filtered to a
 * workstream (`-` for none). */
export function boardWsHref(key: string, slug: string): string {
  return `${projectHref(key)}?view=board&ws=${encodeURIComponent(slug)}`;
}

/** The path of a research day page. */
export function researchDayHref(day: string): string {
  return `/research/day/${encodeURIComponent(day)}`;
}
