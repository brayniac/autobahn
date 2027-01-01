// Accept and Decline of a proposed task from the web UI (AB-5906): the
// inbox's proposed-task rows and a proposed task's own page. The POST goes
// to the JSON API with the session cookie the browser sends on its own, as
// an answer does (./answer.ts); the server takes only a web sign-in session
// on these routes, refuses a cross-origin request, and calls the same
// service functions as the MCP tools accept_task and update_task.

/** The task as the server returned it after an accept or decline, or with
 * its refusal when the task changed since the page read it. */
export interface IntakeTask {
  reference: string;
  title: string;
  state: string;
  priority: number;
  proposed: boolean;
  /** RFC 3339, to the second. */
  updated_at: string;
  excerpt: string;
  /** The task carries the research-flag label; a lead answers it. */
  research_flag: boolean;
}

/** Whether Accept and Decline no longer apply to `t`: it is no longer
 * proposed, it is done or canceled (a declined task stays proposed), or it
 * is a research flag. */
export function intakeClosed(t: IntakeTask): boolean {
  return (
    !t.proposed ||
    t.state === "done" ||
    t.state === "canceled" ||
    t.research_flag
  );
}

export type IntakeResult =
  | { kind: "done"; task: IntakeTask }
  /** The task changed since the page read it, or is no longer proposed:
   * the server's refusal and the task as it is now. */
  | { kind: "changed"; message: string; task: IntakeTask | null }
  | { kind: "session-ended" }
  | { kind: "error"; message: string };

export interface AcceptArgs {
  updated_at: string;
  state: "backlog" | "ready";
  /** null leaves the priority as it is. */
  priority: number | null;
}

/** The API path of a task's accept or decline. */
export function intakePath(
  reference: string,
  action: "accept" | "decline",
): string {
  return `/api/tasks/${encodeURIComponent(reference)}/${action}`;
}

async function post(
  path: string,
  body: object,
  fetchImpl: typeof fetch,
): Promise<IntakeResult> {
  let resp: Response;
  let text: string;
  try {
    resp = await fetchImpl(path, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body),
    });
    // Inside the try: a connection lost while the body arrives is an error
    // too, and must not leave the controls disabled.
    text = await resp.text();
  } catch (e) {
    return { kind: "error", message: String(e) };
  }
  let json: unknown = null;
  try {
    json = JSON.parse(text);
  } catch {
    // Not JSON: keep the text.
  }
  if (resp.ok) return { kind: "done", task: json as IntakeTask };
  if (resp.status === 401) return { kind: "session-ended" };
  const j = (json ?? {}) as { error?: unknown; task?: unknown };
  const message =
    typeof j.error === "string" ? j.error : text || resp.statusText;
  if (resp.status === 409)
    return {
      kind: "changed",
      message,
      task: (j.task as IntakeTask | null | undefined) ?? null,
    };
  return { kind: "error", message: `Refused (${resp.status}): ${message}` };
}

/** Accept a proposed task, as accept_task does. */
export function postAccept(
  reference: string,
  args: AcceptArgs,
  fetchImpl: typeof fetch = fetch,
): Promise<IntakeResult> {
  const body: { updated_at: string; state: string; priority?: number } = {
    updated_at: args.updated_at,
    state: args.state,
  };
  if (args.priority !== null) body.priority = args.priority;
  return post(intakePath(reference, "accept"), body, fetchImpl);
}

/** Decline a proposed task, as update_task with state canceled does after a
 * progress note with the reason. */
export function postDecline(
  reference: string,
  updatedAt: string,
  reason: string,
  fetchImpl: typeof fetch = fetch,
): Promise<IntakeResult> {
  return post(
    intakePath(reference, "decline"),
    { updated_at: updatedAt, reason: reason.trim() },
    fetchImpl,
  );
}
