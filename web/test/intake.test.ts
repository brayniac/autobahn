// Accept and Decline of a proposed task (AB-5906): who sees the controls on
// the inbox, what they post, and what a refusal shows.
import { fireEvent, render, screen } from "@testing-library/svelte";
import { describe, expect, it, vi } from "vitest";
import Inbox from "../src/pages/Inbox.svelte";
import IntakeControls from "../src/lib/IntakeControls.svelte";
import { intakeClosed, intakePath } from "../src/lib/intake";
import type { InboxData } from "../src/lib/types/api";

const READ = "2026-12-10T09:00:00Z";

function data(auth: InboxData["auth"]): InboxData {
  return {
    questions: [],
    waiting: [],
    needs_conversion: 0,
    notifications: [],
    leads: [],
    alerts: [],
    flags: [],
    auth,
    items: [
      {
        reference: "WEB-2",
        project: "WEB",
        title: "A proposed task",
        creator: "alice/finder",
        created: READ,
        created_age: "2 h ago",
        updated_at: READ,
        research_flag: false,
        excerpt: "",
      },
    ],
  };
}

function memoryStore(token: string | null = null): Storage {
  const m = new Map<string, string>();
  if (token !== null) m.set("autobahn-answer-token", token);
  return {
    get length() {
      return m.size;
    },
    clear: () => m.clear(),
    getItem: (k) => m.get(k) ?? null,
    key: (i) => [...m.keys()][i] ?? null,
    removeItem: (k) => void m.delete(k),
    setItem: (k, v) => void m.set(k, v),
  };
}

function task(over: Record<string, unknown> = {}) {
  return {
    reference: "WEB-2",
    title: "A proposed task",
    state: "backlog",
    priority: 2,
    proposed: false,
    updated_at: "2026-12-10T09:05:00Z",
    excerpt: "",
    research_flag: false,
    ...over,
  };
}

function reply(status: number, body: unknown): Response {
  return new Response(JSON.stringify(body), { status });
}

describe("The inbox's Accept and Decline", () => {
  it("shows the controls only to a signed-in owner who may accept", () => {
    const cases: [string, InboxData["auth"], string | null, boolean][] = [
      ["may accept", { actor: "alice", can_accept: true }, null, true],
      ["cannot accept", { actor: "alice", can_accept: false }, null, false],
      ["signed out", { actor: null, can_accept: false }, null, false],
      ["answer token", null, "ab_answer", false],
      ["no sign-in, no token", null, null, false],
    ];
    for (const [what, auth, token, shown] of cases) {
      const { container, unmount } = render(Inbox, {
        data: data(auth),
        store: memoryStore(token),
      });
      const buttons = [...container.querySelectorAll("button")].map((b) =>
        b.textContent!.trim(),
      );
      expect(buttons.includes("Accept"), what).toBe(shown);
      expect(buttons.includes("Decline"), what).toBe(shown);
      // The tool line stays for everyone without the controls.
      expect(
        container.textContent!.includes(
          "Accept or decline with accept_task / update_task.",
        ),
        what,
      ).toBe(!shown);
      unmount();
    }
  });
});

describe("The inbox's row for a research flag", () => {
  it("has no controls, even for an owner who may accept", () => {
    const d = data({ actor: "alice", can_accept: true });
    d.items[0].research_flag = true;
    const { container } = render(Inbox, { data: d, store: memoryStore() });
    const buttons = [...container.querySelectorAll("button")].map((b) =>
      b.textContent!.trim(),
    );
    expect(buttons.includes("Accept")).toBe(false);
    expect(container.textContent).toContain("a lead answers research flags");
  });
});

describe("IntakeControls", () => {
  it("accepts with the updated_at the page read, the state and priority", async () => {
    const fetchImpl = vi.fn(async () =>
      reply(200, task({ state: "ready", priority: 1 })),
    );
    const { container } = render(IntakeControls, {
      reference: "WEB-2",
      updatedAt: READ,
      fetchImpl,
    });
    const [state, priority] = container.querySelectorAll("select");
    await fireEvent.change(state, { target: { value: "ready" } });
    await fireEvent.change(priority, { target: { value: "1" } });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText("Accepted: WEB-2 is now ready, P1.");
    const [path, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(path).toBe(intakePath("WEB-2", "accept"));
    expect(init.method).toBe("POST");
    // The session cookie, not a bearer header.
    expect(
      (init.headers as Record<string, string>).Authorization,
    ).toBeUndefined();
    expect(JSON.parse(init.body as string)).toEqual({
      updated_at: READ,
      state: "ready",
      priority: 1,
    });
  });

  it("asks for a reason before declining, then sends it", async () => {
    const fetchImpl = vi.fn(async () =>
      reply(200, task({ state: "canceled", proposed: true })),
    );
    const { container } = render(IntakeControls, {
      reference: "WEB-2",
      updatedAt: READ,
      fetchImpl,
    });
    await fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    await screen.findByText("Say in one line why you decline it.");
    expect(fetchImpl).not.toHaveBeenCalled();
    const reason = container.querySelector("input[type=text]")!;
    await fireEvent.input(reason, { target: { value: " out of scope " } });
    await fireEvent.click(screen.getByRole("button", { name: "Decline" }));
    await screen.findByText("Declined: WEB-2 is now canceled, P2.");
    const [path, init] = fetchImpl.mock.calls[0] as unknown as [
      string,
      RequestInit,
    ];
    expect(path).toBe(intakePath("WEB-2", "decline"));
    expect(JSON.parse(init.body as string)).toEqual({
      updated_at: READ,
      reason: "out of scope",
    });
  });

  it("shows the refusal and the current task when it changed, and sends the new updated_at next", async () => {
    const now = task({
      title: "The edited title",
      proposed: true,
      excerpt: "The edited body.",
    });
    const fetchImpl = vi
      .fn()
      .mockResolvedValueOnce(
        reply(409, {
          error: "WEB-2 changed since you read it (updated_at is …)",
          task: now,
        }),
      )
      .mockResolvedValueOnce(reply(200, task()));
    render(IntakeControls, { reference: "WEB-2", updatedAt: READ, fetchImpl });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText(
      "WEB-2 changed since you read it (updated_at is …)",
    );
    expect(screen.getByText("The edited title")).toBeTruthy();
    expect(screen.getByText("The edited body.")).toBeTruthy();
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText("Accepted: WEB-2 is now backlog, P2.");
    const second = fetchImpl.mock.calls[1] as [string, RequestInit];
    expect(JSON.parse(second[1].body as string).updated_at).toBe(
      now.updated_at,
    );
  });

  it("hides the controls when the task is no longer proposed", async () => {
    const fetchImpl = vi.fn(async () =>
      reply(409, {
        error: "WEB-2 is not proposed; nothing to accept",
        task: task(),
      }),
    );
    render(IntakeControls, { reference: "WEB-2", updatedAt: READ, fetchImpl });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText("WEB-2 is not proposed; nothing to accept");
    expect(screen.queryByRole("button", { name: "Accept" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Decline" })).toBeNull();
  });

  it("hides the controls when another tab declined it, though it is still proposed", async () => {
    const fetchImpl = vi.fn(async () =>
      reply(409, {
        error: "WEB-2 is already canceled; nothing to accept or decline here",
        task: task({ state: "canceled", proposed: true }),
      }),
    );
    render(IntakeControls, { reference: "WEB-2", updatedAt: READ, fetchImpl });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText(
      "WEB-2 is already canceled; nothing to accept or decline here",
    );
    expect(screen.queryByRole("button", { name: "Accept" })).toBeNull();
    expect(screen.queryByRole("button", { name: "Decline" })).toBeNull();
    expect(screen.queryByText(/accept or decline what it says now/)).toBeNull();
  });

  it("closes on a done task and on a research flag as well", () => {
    expect(intakeClosed(task({ proposed: true, state: "done" }))).toBe(true);
    expect(intakeClosed(task({ proposed: true, research_flag: true }))).toBe(
      true,
    );
    expect(intakeClosed(task({ proposed: true }))).toBe(false);
  });

  it("re-enables the controls when the connection drops in the answer's body", async () => {
    const broken = {
      ok: false,
      status: 500,
      statusText: "",
      text: () => Promise.reject(new TypeError("network error")),
    } as unknown as Response;
    const fetchImpl = vi.fn(async () => broken);
    const { container } = render(IntakeControls, {
      reference: "WEB-2",
      updatedAt: READ,
      fetchImpl,
    });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText("TypeError: network error");
    for (const f of container.querySelectorAll("fieldset"))
      expect(f.disabled).toBe(false);
  });

  it("says the session ended on a 401, and shows any other refusal", async () => {
    const fetchImpl = vi
      .fn()
      .mockResolvedValueOnce(reply(401, { error: "unauthorized" }))
      .mockResolvedValueOnce(
        reply(403, { error: "alice cannot accept tasks" }),
      );
    render(IntakeControls, { reference: "WEB-2", updatedAt: READ, fetchImpl });
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText(/Your session ended/);
    await fireEvent.click(screen.getByRole("button", { name: "Accept" }));
    await screen.findByText("Refused (403): alice cannot accept tasks");
  });
});
