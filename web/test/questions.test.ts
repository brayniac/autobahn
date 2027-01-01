// The inbox's Questions section and answer form (AB-2529).
import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import ActionRow from "../src/lib/ActionRow.svelte";
import Inbox from "../src/pages/Inbox.svelte";
import InboxToken from "../src/pages/InboxToken.svelte";
import QuestionCard from "../src/lib/QuestionCard.svelte";
import {
  TOKEN_KEY,
  answerPath,
  getToken,
  submitAnswer,
} from "../src/lib/answer";
import type {
  InboxData,
  InboxQuestion,
  InboxWaiting,
} from "../src/lib/types/api";

const Q: InboxQuestion = {
  id: "WEB-3#q1",
  anchor: "WEB-3-q1",
  task: "WEB-3",
  project: "WEB",
  title: "Pick a cache",
  question_html: "<p>Which cache <strong>first</strong>?</p>",
  context_html: "<p>Seen in the profile.</p>",
  options: [
    { id: "a", label: "LRU", detail_html: null, recommended: true },
    {
      id: "b",
      label: "S3-FIFO",
      detail_html: "<p>newer</p>",
      recommended: false,
    },
  ],
  recommendation: "a",
  allow_other: true,
  asked_by: "alice/claude-code",
  asked: "2026-12-26 10:00",
  asked_age: "1 hour ago",
  client_applied: false,
};

function memStore(init: Record<string, string> = {}): Storage {
  const m = new Map(Object.entries(init));
  return {
    get length() {
      return m.size;
    },
    clear: () => m.clear(),
    getItem: (k) => m.get(k) ?? null,
    key: (i) => [...m.keys()][i] ?? null,
    removeItem: (k) => void m.delete(k),
    setItem: (k, v) => void m.set(k, String(v)),
  };
}

function ok(body: unknown): Response {
  return new Response(JSON.stringify(body), { status: 200 });
}

describe("Questions on the inbox", () => {
  it("renders a card with radio options, the recommendation and other", () => {
    const data: InboxData = {
      questions: [Q],
      waiting: [],
      needs_conversion: 0,
      items: [],
      flags: [],
      notifications: [],
      leads: [],
      alerts: [],
      auth: null,
    };
    const { container } = render(Inbox, { data });
    const card = container.querySelector("article#WEB-3-q1")!;
    expect(card).toBeTruthy();
    expect(card.querySelector("strong")!.textContent).toBe("first");
    const radios = [
      ...card.querySelectorAll<HTMLInputElement>('input[type="radio"]'),
    ].map((r) => r.value);
    expect(radios).toEqual(["a", "b", "other"]);
    const rec = card.querySelectorAll(".tag");
    expect(rec).toHaveLength(1);
    expect(rec[0].closest("label")!.textContent).toContain("LRU");
    expect(card.querySelector("details")!.textContent).toContain("profile");
    // No intro paragraph above the cards.
    expect(container.textContent).not.toContain("newest first");
  });

  it("has no other box when the question does not allow it", () => {
    const { container } = render(QuestionCard, {
      q: { ...Q, allow_other: false },
      store: memStore(),
    });
    const radios = container.querySelectorAll('input[type="radio"]');
    expect(radios).toHaveLength(2);
  });

  it("says when there are no questions", () => {
    render(Inbox, {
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
    expect(screen.getAllByText("None.").length).toBeGreaterThan(0);
    expect(document.querySelector("#signin-state")).toBeNull();
  });

  it("posts the answer with the stored token as a bearer header", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ id: Q.id, state: "answered", answer: "b" }),
    );
    const store = memStore({ [TOKEN_KEY]: "ab_secret" });
    const { container } = render(QuestionCard, {
      q: Q,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store,
    });
    await fireEvent.click(container.querySelector('input[value="b"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() => expect(screen.getByText("Answered: b.")).toBeTruthy());
    expect(fetchImpl).toHaveBeenCalledTimes(1);
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe("/api/questions/WEB-3%23q1/answer");
    expect(url).toBe(answerPath(Q.id));
    expect(init.method).toBe("POST");
    const headers = init.headers as Record<string, string>;
    expect(headers.Authorization).toBe("Bearer ab_secret");
    expect(JSON.parse(init.body as string)).toEqual({ answer: "b" });
  });

  it("asks for a note with other, and for a token when none is set", async () => {
    const fetchImpl = vi.fn();
    const { container } = render(QuestionCard, {
      q: Q,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(),
    });
    await fireEvent.click(container.querySelector('input[value="other"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    expect(screen.getByRole("alert").textContent).toContain("token page");
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it("shows the server's refusal", async () => {
    const fetchImpl = vi.fn(
      async () =>
        new Response(
          JSON.stringify({ error: "question WEB-3#q1 is answered" }),
          {
            status: 409,
          },
        ),
    );
    const { container } = render(QuestionCard, {
      q: Q,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore({ [TOKEN_KEY]: "ab_secret" }),
    });
    await fireEvent.click(container.querySelector('input[value="a"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "(409): question WEB-3#q1 is answered",
      ),
    );
  });
});

describe("Waiting-on-you actions (AB-3986)", () => {
  const W: InboxWaiting = {
    id: "WEB-7#q2",
    anchor: "WEB-7-q2",
    reference: "WEB-7",
    project: "WEB",
    title: "Rotate the deploy key",
    action: "Rotate the production key.",
    context_html: null,
    options: [
      { id: "done", label: "Done", detail_html: null, recommended: true },
      {
        id: "wont",
        label: "Not doing this",
        detail_html: null,
        recommended: false,
      },
    ],
    recommendation: "done",
    allow_other: true,
    asked_by: "alice/claude-code",
    asked: "2026-12-26 10:00",
    asked_age: "1 hour ago",
    client_applied: false,
  };

  it("ticks an action off through the question answer path", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ id: W.id, state: "answered", answer: "done" }),
    );
    const { container } = render(ActionRow, {
      w: W,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore({ [TOKEN_KEY]: "ab_secret" }),
    });
    await fireEvent.input(container.querySelector("input[type=text]")!, {
      target: { value: "Rotated this morning." },
    });
    await fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(screen.getByText("Answered: done.")).toBeTruthy(),
    );
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe(answerPath(W.id));
    expect(init.method).toBe("POST");
    expect((init.headers as Record<string, string>).Authorization).toBe(
      "Bearer ab_secret",
    );
    expect(JSON.parse(init.body as string)).toEqual({
      answer: "done",
      note: "Rotated this morning.",
    });
  });

  it("declines one, and shows the server's refusal when it comes", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ id: W.id, state: "answered", answer: "wont" }),
    );
    render(ActionRow, {
      w: W,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore({ [TOKEN_KEY]: "ab_secret" }),
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Not doing this" }),
    );
    await waitFor(() =>
      expect(screen.getByText("Answered: wont.")).toBeTruthy(),
    );
    const [, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(JSON.parse(init.body as string)).toEqual({ answer: "wont" });

    const refused = vi.fn(
      async () =>
        new Response(JSON.stringify({ error: "no answer token" }), {
          status: 401,
        }),
    );
    render(ActionRow, {
      w: W,
      fetchImpl: refused as unknown as typeof fetch,
      store: memStore({ [TOKEN_KEY]: "stale" }),
    });
    await fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "(401): no answer token",
      ),
    );
  });

  it("answers with the session from the inbox when signed in", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ id: W.id, state: "answered", answer: "done" }),
    );
    const data: InboxData = {
      questions: [],
      waiting: [W],
      needs_conversion: 0,
      items: [],
      flags: [],
      notifications: [],
      leads: [],
      alerts: [],
      auth: { actor: "alice", can_accept: false },
    };
    render(Inbox, {
      data,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(),
    });
    await fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(screen.getByText("Answered: done.")).toBeTruthy(),
    );
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe(answerPath(W.id));
    expect(
      (init.headers as Record<string, string>).Authorization,
    ).toBeUndefined();
  });

  it("says the session ended on a 401 when signed in", async () => {
    const fetchImpl = vi.fn(
      async () =>
        new Response(JSON.stringify({ error: "unauthorized" }), {
          status: 401,
        }),
    );
    render(ActionRow, {
      w: W,
      auth: { actor: "alice", can_accept: false },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(),
    });
    await fireEvent.click(screen.getByRole("button", { name: "Done" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "Your session ended",
      ),
    );
    const link = screen.getByRole("link", { name: "Sign in" });
    expect(link.getAttribute("href")).toBe("/api/oidc/login");
    // The buttons stay, to answer again after signing in.
    expect(screen.getByRole("button", { name: "Done" })).toBeTruthy();
  });

  it("submitAnswer wants a note with other and a choice", async () => {
    const fetchImpl = vi.fn();
    const store = memStore({ [TOKEN_KEY]: "t" });
    const f = fetchImpl as unknown as typeof fetch;
    expect(await submitAnswer(W.id, "other", "  ", null, store, f)).toEqual({
      kind: "error",
      message: "Say what you want in the note.",
    });
    expect(await submitAnswer(W.id, "", "", null, store, f)).toEqual({
      kind: "error",
      message: "Pick an option.",
    });
    expect(fetchImpl).not.toHaveBeenCalled();
  });
});

describe("The token page", () => {
  it("checks the token with /api/me before keeping it", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ actor: { display: "alice" }, customers: [] }),
    );
    const store = memStore();
    const { container } = render(InboxToken, {
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store,
    });
    const input = container.querySelector("input")!;
    await fireEvent.input(input, { target: { value: " ab_tok " } });
    await fireEvent.click(
      screen.getByRole("button", { name: "Check and save" }),
    );
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toContain("alice"),
    );
    expect(getToken(store)).toBe("ab_tok");
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe("/api/me");
    expect((init.headers as Record<string, string>).Authorization).toBe(
      "Bearer ab_tok",
    );
    await fireEvent.click(screen.getByRole("button", { name: "Forget" }));
    expect(getToken(store)).toBeNull();
  });

  it("keeps nothing when the server refuses the token", async () => {
    const fetchImpl = vi.fn(
      async () =>
        new Response("{}", { status: 401, statusText: "Unauthorized" }),
    );
    const store = memStore();
    const { container } = render(InboxToken, {
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store,
    });
    await fireEvent.input(container.querySelector("input")!, {
      target: { value: "bad" },
    });
    await fireEvent.click(
      screen.getByRole("button", { name: "Check and save" }),
    );
    await waitFor(() =>
      expect(screen.getByRole("status").textContent).toContain("refused"),
    );
    expect(getToken(store)).toBeNull();
  });
});

describe("Web sign-in (AB-3948)", () => {
  it("posts with the session, not a bearer header, when signed in", async () => {
    const fetchImpl = vi.fn(async () =>
      ok({ id: Q.id, state: "answered", answer: "a" }),
    );
    const { container } = render(QuestionCard, {
      q: Q,
      auth: { actor: "alice", can_accept: false },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      // A token left from before sign-in is not sent.
      store: memStore({ [TOKEN_KEY]: "old-answer-token" }),
    });
    await fireEvent.click(container.querySelector('input[value="a"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() => expect(screen.getByText("Answered: a.")).toBeTruthy());
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe(answerPath(Q.id));
    const headers = init.headers as Record<string, string>;
    expect(headers.Authorization).toBeUndefined();
  });

  it("asks to sign in when sign-in is on and signed out, token or not", async () => {
    for (const store of [
      memStore(),
      memStore({ [TOKEN_KEY]: "old-answer-token" }),
    ]) {
      const fetchImpl = vi.fn();
      const { container, unmount } = render(QuestionCard, {
        q: Q,
        auth: { actor: null, can_accept: false },
        fetchImpl: fetchImpl as unknown as typeof fetch,
        store,
      });
      await fireEvent.click(container.querySelector('input[value="a"]')!);
      await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
      expect(screen.getByRole("alert").textContent).toBe(
        "Not signed in: sign in to answer.",
      );
      expect(fetchImpl).not.toHaveBeenCalled();
      unmount();
    }
  });

  it("says the session ended on a 401, keeping the choice and the note", async () => {
    const fetchImpl = vi.fn(
      async () =>
        new Response(JSON.stringify({ error: "unauthorized" }), {
          status: 401,
        }),
    );
    const { container } = render(QuestionCard, {
      q: Q,
      auth: { actor: "alice", can_accept: false },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(),
    });
    await fireEvent.click(container.querySelector('input[value="b"]')!);
    const note = container.querySelector("textarea")!;
    await fireEvent.input(note, { target: { value: "keep me" } });
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toContain(
        "Your session ended",
      ),
    );
    const link = screen.getByRole("link", { name: "Sign in" });
    expect(link.getAttribute("href")).toBe("/api/oidc/login");
    expect(link.getAttribute("target")).toBe("_blank");
    expect(link.getAttribute("rel")).toBe("noopener");
    expect(
      (container.querySelector('input[value="b"]') as HTMLInputElement).checked,
    ).toBe(true);
    expect(container.querySelector("textarea")!.value).toBe("keep me");
  });

  it("without sign-in a 401 is reported as before", async () => {
    const fetchImpl = vi.fn(
      async () =>
        new Response(JSON.stringify({ error: "unauthorized" }), {
          status: 401,
        }),
    );
    const { container } = render(QuestionCard, {
      q: Q,
      auth: null,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore({ [TOKEN_KEY]: "t" }),
    });
    await fireEvent.click(container.querySelector('input[value="a"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    await waitFor(() =>
      expect(screen.getByRole("alert").textContent).toBe(
        "Not answered (401): unauthorized",
      ),
    );
  });

  it("the inbox deletes a stored token when sign-in is on", () => {
    const data = (auth: InboxData["auth"]): InboxData => ({
      questions: [],
      waiting: [],
      needs_conversion: 0,
      items: [],
      flags: [],
      notifications: [],
      leads: [],
      alerts: [],
      auth,
    });
    for (const auth of [
      { actor: null, can_accept: false },
      { actor: "alice", can_accept: false },
    ]) {
      const store = memStore({ [TOKEN_KEY]: "old-answer-token" });
      const { unmount } = render(Inbox, { data: data(auth), store });
      expect(getToken(store), JSON.stringify(auth)).toBeNull();
      unmount();
    }
    // Without sign-in the token stays: it is how the inbox answers.
    const store = memStore({ [TOKEN_KEY]: "answer-token" });
    render(Inbox, { data: data(null), store });
    expect(getToken(store)).toBe("answer-token");
  });

  it("the token page deletes a stored token when sign-in is on", () => {
    for (const auth of [
      { actor: null, can_accept: false },
      { actor: "alice", can_accept: false },
    ]) {
      const store = memStore({ [TOKEN_KEY]: "old-answer-token" });
      const { unmount } = render(InboxToken, { data: { auth }, store });
      expect(getToken(store), JSON.stringify(auth)).toBeNull();
      unmount();
    }
    const store = memStore({ [TOKEN_KEY]: "answer-token" });
    render(InboxToken, { data: { auth: null }, store });
    expect(getToken(store)).toBe("answer-token");
  });

  it("the inbox names the signed-in person and signs out", async () => {
    const fetchImpl = vi.fn(async () => new Response(null, { status: 204 }));
    const reload = vi.fn();
    const data: InboxData = {
      questions: [Q],
      waiting: [],
      needs_conversion: 0,
      items: [],
      flags: [],
      notifications: [],
      leads: [],
      alerts: [],
      auth: { actor: "alice", can_accept: false },
    };
    const store = memStore();
    const { container } = render(Inbox, {
      data,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store,
      reload,
    });
    expect(container.querySelector("#signin-state")!.textContent).toContain(
      "Signed in as alice",
    );
    // A token set after the page loaded is deleted on sign-out too.
    store.setItem(TOKEN_KEY, "late-token");
    // The token-page hint is gone; the card is still there.
    expect(document.querySelector('a[href="/inbox/token"]')).toBeNull();
    expect(container.querySelector("article#WEB-3-q1")).toBeTruthy();
    await fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(reload).toHaveBeenCalled());
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe("/api/logout");
    expect(init.method).toBe("POST");
    expect(getToken(store)).toBeNull();
  });

  it("the inbox links to sign-in when signed out", () => {
    const { container } = render(Inbox, {
      data: {
        questions: [Q],
        waiting: [],
        needs_conversion: 0,
        items: [],
        flags: [],
        notifications: [],
        leads: [],
        alerts: [],
        auth: { actor: null, can_accept: false },
      },
    });
    const link = container.querySelector("#signin-state a")!;
    expect(link.getAttribute("href")).toBe("/api/oidc/login");
    expect(link.textContent).toBe("Sign in.");
  });

  it("the token page shows the signed-in state instead of the form", async () => {
    const fetchImpl = vi.fn(async () => new Response(null, { status: 204 }));
    const reload = vi.fn();
    const store = memStore();
    const signedIn = render(InboxToken, {
      data: { auth: { actor: "alice", can_accept: false } },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store,
      reload,
    });
    expect(
      signedIn.container.querySelector("#signin-state")!.textContent,
    ).toContain("Signed in as alice");
    expect(signedIn.container.querySelector("input")).toBeNull();
    store.setItem(TOKEN_KEY, "late-token");
    await fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(reload).toHaveBeenCalled());
    expect(getToken(store)).toBeNull();
    signedIn.unmount();

    const signedOut = render(InboxToken, {
      data: { auth: { actor: null, can_accept: false } },
    });
    expect(
      signedOut.container.querySelector("#signin-state")!.textContent,
    ).toContain("Not signed in");
    expect(signedOut.container.querySelector("input")).toBeNull();
    const link = signedOut.container.querySelector(
      'a[href="/api/oidc/login"]',
    )!;
    expect(link.textContent).toBe("Sign in");
  });
});

// The four answering modes of docs/web-ui-redesign.md section 4.3's table:
// the state line above the first card (or above "Waiting on you" when
// there is no question), its link, and whether the question forms and the
// action buttons are enabled.
describe("Answering modes on the inbox (section 4.3)", () => {
  const ACTION: InboxWaiting = {
    id: "WEB-7#q2",
    anchor: "WEB-7-q2",
    reference: "WEB-7",
    project: "WEB",
    title: "Rotate the deploy key",
    action: "Rotate the production key.",
    context_html: null,
    options: [
      { id: "done", label: "Done", detail_html: null, recommended: true },
      {
        id: "wont",
        label: "Not doing this",
        detail_html: null,
        recommended: false,
      },
    ],
    recommendation: "done",
    allow_other: true,
    asked_by: "alice/claude-code",
    asked: "2026-12-26 10:00",
    asked_age: "1 hour ago",
    client_applied: false,
  };
  const data = (
    auth: InboxData["auth"],
    questions: InboxQuestion[] = [Q],
  ): InboxData => ({
    questions,
    waiting: [ACTION],
    needs_conversion: 0,
    items: [],
    flags: [],
    notifications: [],
    leads: [],
    alerts: [],
    auth,
  });
  const text = (e: Element | null) =>
    e!.textContent!.replace(/\s+/g, " ").trim();

  /** Whether every question fieldset and action fieldset is enabled. */
  function forms(container: HTMLElement): { card: boolean; action: boolean } {
    const card = container.querySelector<HTMLFieldSetElement>(
      "article.question fieldset",
    )!;
    const action = container.querySelector<HTMLFieldSetElement>(
      "ul.waiting fieldset",
    )!;
    return { card: !card.disabled, action: !action.disabled };
  }

  it("signed in: names the person with Sign out, forms enabled", () => {
    for (const init of [{}, { [TOKEN_KEY]: "stale-token" }] as Record<
      string,
      string
    >[]) {
      const { container, unmount } = render(Inbox, {
        data: data({ actor: "dana", can_accept: false }),
        store: memStore(init),
      });
      const line = container.querySelector("#signin-state")!;
      expect(text(line)).toBe("Signed in as dana · Sign out");
      expect(line.querySelector("a")).toBeNull();
      expect(line.querySelector("button")!.textContent).toBe("Sign out");
      // Whatever the local storage held.
      expect(forms(container), JSON.stringify(init)).toEqual({
        card: true,
        action: true,
      });
      unmount();
    }
  });

  it("signed out: answering is off, links sign-in, forms disabled", () => {
    for (const init of [{}, { [TOKEN_KEY]: "stale-token" }] as Record<
      string,
      string
    >[]) {
      const { container, unmount } = render(Inbox, {
        data: data({ actor: null, can_accept: false }),
        store: memStore(init),
      });
      const line = container.querySelector("#signin-state")!;
      expect(text(line)).toBe("Answering is off: not signed in. Sign in.");
      expect(line.querySelector("a")!.getAttribute("href")).toBe(
        "/api/oidc/login",
      );
      expect(forms(container)).toEqual({ card: false, action: false });
      unmount();
    }
  });

  it("token mode with a token: no line, forms enabled", () => {
    const { container } = render(Inbox, {
      data: data(null),
      store: memStore({ [TOKEN_KEY]: "answer-token" }),
    });
    expect(container.querySelector("#signin-state")).toBeNull();
    expect(container.textContent).not.toContain("Answering is off");
    expect(forms(container)).toEqual({ card: true, action: true });
  });

  it("token mode without a token: answering is off, links the token page", () => {
    const { container } = render(Inbox, {
      data: data(null),
      store: memStore(),
    });
    const line = container.querySelector("#signin-state")!;
    expect(text(line)).toBe(
      "Answering is off: no answer token in this browser. Set one.",
    );
    expect(line.querySelector("a")!.getAttribute("href")).toBe("/inbox/token");
    expect(forms(container)).toEqual({ card: false, action: false });
  });

  it("with nothing to answer: only the signed-in line, with Sign out", () => {
    const empty = (auth: InboxData["auth"]): InboxData => ({
      ...data(auth, []),
      waiting: [],
    });
    const signedIn = render(Inbox, {
      data: empty({ actor: "dana", can_accept: false }),
      store: memStore(),
    });
    const lines = signedIn.container.querySelectorAll("#signin-state");
    expect(lines).toHaveLength(1);
    expect(text(lines[0])).toBe("Signed in as dana · Sign out");
    expect(screen.getByRole("button", { name: "Sign out" })).toBeTruthy();
    signedIn.unmount();

    for (const auth of [{ actor: null, can_accept: false }, null]) {
      const { container, unmount } = render(Inbox, {
        data: empty(auth),
        store: memStore(),
      });
      expect(
        container.querySelector("#signin-state"),
        JSON.stringify(auth),
      ).toBeNull();
      unmount();
    }
  });

  // `storage`: another tab set or forgot the token. `pageshow`: the browser
  // restored this page from its back/forward cache.
  for (const event of ["storage", "pageshow"]) {
    it(`token mode: reads the token again on ${event}`, async () => {
      const store = memStore();
      const { container } = render(Inbox, { data: data(null), store });
      expect(forms(container)).toEqual({ card: false, action: false });

      store.setItem(TOKEN_KEY, "answer-token");
      await fireEvent(window, new Event(event));
      expect(container.querySelector("#signin-state")).toBeNull();
      expect(forms(container)).toEqual({ card: true, action: true });

      store.removeItem(TOKEN_KEY);
      await fireEvent(window, new Event(event));
      expect(text(container.querySelector("#signin-state"))).toContain(
        "no answer token in this browser",
      );
      expect(forms(container)).toEqual({ card: false, action: false });
    });
  }

  it("puts the line above the first card, or above Waiting on you", () => {
    const withQ = render(Inbox, {
      data: data({ actor: null, can_accept: false }),
      store: memStore(),
    });
    const line = withQ.container.querySelector("#signin-state")!;
    const card = withQ.container.querySelector("article.question")!;
    expect(
      line.compareDocumentPosition(card) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
    withQ.unmount();

    const noQ = render(Inbox, {
      data: data({ actor: null, can_accept: false }, []),
      store: memStore(),
    });
    const line2 = noQ.container.querySelector("#signin-state")!;
    const waiting = screen.getByText("Waiting on you");
    expect(
      line2.compareDocumentPosition(waiting) & Node.DOCUMENT_POSITION_FOLLOWING,
    ).toBeTruthy();
  });
});

describe("The token page per mode (section 4.3 item 6)", () => {
  it("signed in: the person, Sign out, one line, no form", () => {
    const { container } = render(InboxToken, {
      data: { auth: { actor: "dana", can_accept: false } },
      store: memStore(),
    });
    expect(container.querySelector("#signin-state")!.textContent).toContain(
      "Signed in as dana.",
    );
    expect(screen.getByRole("button", { name: "Sign out" })).toBeTruthy();
    expect(screen.getByText("No answer token is needed.")).toBeTruthy();
    expect(container.querySelector("input")).toBeNull();
    expect(container.querySelector("details")).toBeNull();
    expect(
      screen
        .getByRole("link", { name: "Back to the inbox" })
        .getAttribute("href"),
    ).toBe("/inbox");
  });

  it("signed out: Not signed in and a Sign in link, no form", () => {
    const { container } = render(InboxToken, {
      data: { auth: { actor: null, can_accept: false } },
      store: memStore(),
    });
    expect(container.querySelector("#signin-state")!.textContent).toContain(
      "Not signed in.",
    );
    expect(
      screen.getByRole("link", { name: "Sign in" }).getAttribute("href"),
    ).toBe("/api/oidc/login");
    expect(container.querySelector("input")).toBeNull();
    expect(container.querySelector("details")).toBeNull();
    expect(
      screen.getByRole("link", { name: "Back to the inbox" }),
    ).toBeTruthy();
  });

  it("token mode: the state line, the form, then the closed how-to", () => {
    for (const [init, state] of [
      [{}, "No answer token is set."],
      [{ [TOKEN_KEY]: "t" }, "This browser has an answer token."],
    ] as const) {
      const { container, unmount } = render(InboxToken, {
        data: { auth: null },
        store: memStore(init),
      });
      const line = container.querySelector("#token-state")!;
      expect(line.textContent!.trim()).toBe(state);
      const input = container.querySelector("input")!;
      const details = container.querySelector("details")!;
      expect(details.open).toBe(false);
      expect(details.querySelector("summary")!.textContent).toBe(
        "How to issue a token",
      );
      expect(details.textContent).toContain(
        "autobahn-admin token-create <you> --answer",
      );
      // The how-to is the only place the method prose appears.
      const main = container.querySelector("main")!;
      const outside = main.textContent!.replace(details.textContent!, "");
      expect(outside).not.toContain("token-create");
      // Order: state line, form, how-to.
      expect(
        line.compareDocumentPosition(input) & Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
      expect(
        input.compareDocumentPosition(details) &
          Node.DOCUMENT_POSITION_FOLLOWING,
      ).toBeTruthy();
      expect(
        screen.getByRole("link", { name: "Back to the inbox" }),
      ).toBeTruthy();
      unmount();
    }
  });
});
