// The inbox's answer form (AB-2529): the answer token kept in this browser,
// and the POST that answers an owner question. The web UI's own routes are
// GET-only; the answer goes to the JSON API, through the server's bearer
// layer, with the answer token as `Authorization: Bearer`. A bearer header,
// not a cookie, so a page on another site cannot send it.
//
// With web sign-in configured (AB-3948) the browser holds a session cookie
// instead: the answer posts with no Authorization header and the server
// resolves the `HttpOnly` cookie, which this script cannot read, to the
// signed-in person.

import type { SignedIn } from "./types/api";

/** The `localStorage` key of the answer token. */
export const TOKEN_KEY = "autobahn-answer-token";

/** The stored answer token, or null. */
export function getToken(store: Storage = localStorage): string | null {
  const t = store.getItem(TOKEN_KEY);
  return t === null || t.trim() === "" ? null : t.trim();
}

export function setToken(token: string, store: Storage = localStorage): void {
  store.setItem(TOKEN_KEY, token.trim());
}

export function clearToken(store: Storage = localStorage): void {
  store.removeItem(TOKEN_KEY);
}

/** The API path of a question's answer: the id's `#` is encoded. */
export function answerPath(id: string): string {
  return `/api/questions/${encodeURIComponent(id)}/answer`;
}

/** Where the sign-in starts when web sign-in is configured. */
export const SIGNIN_PATH = "/api/oidc/login";

/** End the session. Returns whether the server confirmed it. */
export async function logout(
  fetchImpl: typeof fetch = fetch,
): Promise<boolean> {
  try {
    const resp = await fetchImpl("/api/logout", { method: "POST" });
    return resp.ok;
  } catch {
    return false;
  }
}

export type AnswerResult =
  | { ok: true; state: string; answer: string }
  | { ok: false; status: number; error: string };

/** Post an answer: with `token` as a bearer header, or, when `token` is
 * null, with the session cookie the browser sends on its own. */
export async function postAnswer(
  id: string,
  answer: string,
  note: string,
  token: string | null,
  fetchImpl: typeof fetch = fetch,
): Promise<AnswerResult> {
  const body: { answer: string; note?: string } = { answer };
  if (note.trim() !== "") body.note = note.trim();
  const headers: Record<string, string> = {
    "Content-Type": "application/json",
  };
  if (token !== null) headers.Authorization = `Bearer ${token}`;
  let resp: Response;
  try {
    resp = await fetchImpl(answerPath(id), {
      method: "POST",
      headers,
      body: JSON.stringify(body),
    });
  } catch (e) {
    return { ok: false, status: 0, error: String(e) };
  }
  const text = await resp.text();
  if (!resp.ok) {
    let error = text;
    try {
      const j = JSON.parse(text) as { error?: string };
      if (typeof j.error === "string") error = j.error;
    } catch {
      // Not JSON: keep the text.
    }
    return { ok: false, status: resp.status, error: error || resp.statusText };
  }
  const q = JSON.parse(text) as { state: string; answer: string };
  return { ok: true, state: q.state, answer: q.answer };
}

/** What answering from a page came to. */
export type SubmitResult =
  | { kind: "answered"; answer: string }
  | { kind: "session-ended" }
  | { kind: "error"; message: string };

/** Answer a question from a page: with the session cookie when web sign-in
 * is configured (`auth` given), else with the stored answer token. The
 * question cards and the "Waiting on you" rows share this path. */
export async function submitAnswer(
  id: string,
  choice: string,
  note: string,
  auth: SignedIn | null,
  store: Storage,
  fetchImpl: typeof fetch = fetch,
): Promise<SubmitResult> {
  // With sign-in configured, only the session cookie answers: a stored
  // answer token is never read (the inbox deletes it). Without sign-in,
  // the stored answer token answers.
  let token: string | null = null;
  if (auth !== null) {
    if (auth.actor === null)
      return { kind: "error", message: "Not signed in: sign in to answer." };
  } else {
    token = getToken(store);
    if (token === null)
      return {
        kind: "error",
        message: "No answer token in this browser: set one on the token page.",
      };
  }
  if (choice === "") return { kind: "error", message: "Pick an option." };
  if (choice === "other" && note.trim() === "")
    return { kind: "error", message: "Say what you want in the note." };
  const r = await postAnswer(id, choice, note, token, fetchImpl);
  if (r.ok) return { kind: "answered", answer: r.answer };
  // The server answered 401 to a signed-in answer: the session expired or
  // was ended elsewhere.
  if (auth !== null && r.status === 401) return { kind: "session-ended" };
  return { kind: "error", message: `Not answered (${r.status}): ${r.error}` };
}

/** Check a token with `GET /api/me`; returns the actor's display name. */
export async function checkToken(
  token: string,
  fetchImpl: typeof fetch = fetch,
): Promise<{ ok: true; who: string } | { ok: false; error: string }> {
  try {
    const resp = await fetchImpl("/api/me", {
      headers: { Authorization: `Bearer ${token}` },
    });
    if (!resp.ok)
      return { ok: false, error: `${resp.status} ${resp.statusText}` };
    const me = (await resp.json()) as { actor?: { display?: string } };
    return { ok: true, who: me.actor?.display ?? "?" };
  } catch (e) {
    return { ok: false, error: String(e) };
  }
}
