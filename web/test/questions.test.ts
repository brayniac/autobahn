// The inbox's Questions section and answer form (AB-2529).
import { fireEvent, render, screen, waitFor } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import InboxToken from "../src/pages/InboxToken.svelte";
import QuestionCard from "../src/lib/QuestionCard.svelte";
import { TOKEN_KEY, answerPath, getToken } from "../src/lib/answer";
import type { InboxData, InboxQuestion } from "../src/lib/types/api";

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
      unstructured: [{ reference: "WEB-9", project: "WEB", title: "Old ask" }],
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
    const old = screen.getByRole("link", { name: "WEB-9" });
    expect(old.getAttribute("href")).toBe("/t/WEB-9");
    expect(screen.getByRole("link", { name: "token page" })).toBeTruthy();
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
        unstructured: [],
        items: [],
        flags: [],
        notifications: [],
        leads: [],
        alerts: [],
        auth: null,
      },
    });
    expect(screen.getByText("No open owner questions.")).toBeTruthy();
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
      auth: { actor: "alice" },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(), // no token anywhere in this browser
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

  it("asks to sign in when sign-in is on, signed out, and no token", async () => {
    const fetchImpl = vi.fn();
    const { container } = render(QuestionCard, {
      q: Q,
      auth: { actor: null },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      store: memStore(),
    });
    await fireEvent.click(container.querySelector('input[value="a"]')!);
    await fireEvent.click(screen.getByRole("button", { name: "Answer" }));
    expect(screen.getByRole("alert").textContent).toContain("sign in");
    expect(fetchImpl).not.toHaveBeenCalled();
  });

  it("the inbox names the signed-in person and signs out", async () => {
    const fetchImpl = vi.fn(async () => new Response(null, { status: 204 }));
    const reload = vi.fn();
    const data: InboxData = {
      questions: [Q],
      unstructured: [],
      items: [],
      flags: [],
      notifications: [],
      leads: [],
      alerts: [],
      auth: { actor: "alice" },
    };
    const { container } = render(Inbox, {
      data,
      fetchImpl: fetchImpl as unknown as typeof fetch,
      reload,
    });
    expect(container.querySelector("#signin-state")!.textContent).toContain(
      "Signed in as alice",
    );
    // The token-page hint is gone; the card is still there.
    expect(screen.queryByRole("link", { name: "token page" })).toBeNull();
    expect(container.querySelector("article#WEB-3-q1")).toBeTruthy();
    await fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(reload).toHaveBeenCalled());
    const [url, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(url).toBe("/api/logout");
    expect(init.method).toBe("POST");
  });

  it("the inbox links to sign-in when signed out", () => {
    const { container } = render(Inbox, {
      data: {
        questions: [],
        unstructured: [],
        items: [],
        flags: [],
        notifications: [],
        leads: [],
        alerts: [],
        auth: { actor: null },
      },
    });
    const link = container.querySelector("#signin-state a")!;
    expect(link.getAttribute("href")).toBe("/api/oidc/login");
    expect(link.textContent).toBe("Sign in");
  });

  it("the token page shows the signed-in state instead of the form", async () => {
    const fetchImpl = vi.fn(async () => new Response(null, { status: 204 }));
    const reload = vi.fn();
    const signedIn = render(InboxToken, {
      data: { auth: { actor: "alice" } },
      fetchImpl: fetchImpl as unknown as typeof fetch,
      reload,
    });
    expect(
      signedIn.container.querySelector("#signin-state")!.textContent,
    ).toContain("Signed in as alice");
    expect(signedIn.container.querySelector("input")).toBeNull();
    await fireEvent.click(screen.getByRole("button", { name: "Sign out" }));
    await waitFor(() => expect(reload).toHaveBeenCalled());
    signedIn.unmount();

    const signedOut = render(InboxToken, {
      data: { auth: { actor: null } },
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
