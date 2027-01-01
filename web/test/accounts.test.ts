// `/accounts` (AB-5349).
import { render } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Accounts from "../src/pages/Accounts.svelte";
import type {
  AccountRow,
  AccountsClient,
  AccountsData,
} from "../src/lib/types/api";

const ROW: AccountRow = {
  name: "team-max",
  vendor: "claude",
  badge: "running",
  reason: "under pace",
  stale: false,
  stale_reason: null,
  state: "under",
  share_percent: 50,
  pacing: "linear",
  burn_window_hours: 12,
  burn_share_percent: 100,
  phase: "paced",
  used_percent: 12.5,
  allowed_percent: 28.6,
  resets_at: "2027-01-04T00:00:00Z",
  resets_in: "in 3 d",
  read_at: "2027-01-01T00:00:00Z",
  read_age: "2 min ago",
  workers: ["claude"],
  leads: true,
  lead_projects: ["WEB"],
};

const CLIENT: AccountsClient = {
  id: "c1",
  display: "mac-studio",
  owner: "alice/autobahn-client",
  alive: true,
  last_seen: "2027-01-01T00:01:00Z",
  last_seen_age: "1 min ago",
  subscriptions: [
    ROW,
    {
      ...ROW,
      name: "spare",
      badge: "paused",
      reason: "weekly limit reached",
      state: "over_limit",
      share_percent: 100,
      used_percent: 100,
      allowed_percent: 100,
      workers: [],
      lead_projects: [],
    },
    {
      ...ROW,
      name: "old-reading",
      badge: "unlimited",
      reason: "usage unread: login expired",
      state: "unlimited",
      stale: true,
      stale_reason: "reading older than 15 min",
      used_percent: null,
      allowed_percent: 100,
      phase: null,
      resets_at: null,
      resets_in: null,
      read_at: null,
      read_age: null,
      leads: false,
      workers: [],
    },
  ],
};

const DATA: AccountsData = {
  clients: [
    CLIENT,
    {
      ...CLIENT,
      id: "c2",
      display: "linux-box",
      alive: false,
      last_seen_age: "9 min ago",
      subscriptions: [
        { ...ROW, stale: true, stale_reason: "client not seen in 5+ min" },
      ],
    },
  ],
  alive_minutes: 5,
  reading_stale_minutes: 15,
  sign_in_needed: false,
};

function text(el: Element): string {
  return el.textContent!.replace(/\s+/g, " ").trim();
}

describe("Accounts", () => {
  it("lists one table per client, the state badge first", () => {
    const { container } = render(Accounts, { data: DATA });
    const sections = [...container.querySelectorAll("section.account-client")];
    expect(sections.map((s) => s.getAttribute("data-client"))).toEqual([
      "c1",
      "c2",
    ]);
    const heads = [...sections[0].querySelectorAll("th")].map((h) =>
      h.textContent!.trim(),
    );
    expect(heads).toEqual([
      "State",
      "Subscription",
      "Used / allowed",
      "Share",
      "Pacing",
      "Burn",
      "Resets",
      "Read",
      "Routes",
    ]);
    const team = sections[0].querySelector('tr[data-subscription="team-max"]')!;
    const cells = team.querySelectorAll("td");
    expect(cells[0].querySelector(".badge")!.textContent).toBe("running");
    expect(cells[0].querySelector(".badge")!.classList).toContain("moving");
    expect(text(cells[0])).toBe("running under pace");
    expect(text(cells[2])).toBe("12.5% / 28.6%");
    expect(text(cells[3])).toBe("50%");
    expect(text(cells[4])).toBe("linear · paced");
    expect(text(cells[5])).toBe("12 h → 100%");
    const resets = cells[6].querySelector("time")!;
    expect(resets.textContent).toBe("in 3 d");
    expect(resets.getAttribute("datetime")).toBe("2027-01-04T00:00:00Z");
    expect(text(cells[8])).toBe("workers claude · leads WEB");
  });

  it("draws used against allowed against 100%", () => {
    const { container } = render(Accounts, { data: DATA });
    const bar = container.querySelector(
      'tr[data-subscription="team-max"] .usage-bar',
    ) as HTMLElement;
    expect((bar.querySelector(".used") as HTMLElement).style.width).toBe(
      "12.5%",
    );
    expect((bar.querySelector(".allowed") as HTMLElement).style.left).toBe(
      "28.6%",
    );
    expect(bar.classList.contains("over")).toBe(false);
    const spare = container.querySelector(
      'tr[data-subscription="spare"] .usage-bar',
    )!;
    expect(spare.classList.contains("over")).toBe(true);
    expect(
      container.querySelector('tr[data-subscription="spare"] .badge')!
        .classList,
    ).toContain("needs-you");
  });

  it("marks stale readings and stale clients, and hides neither", () => {
    const { container } = render(Accounts, { data: DATA });
    const old = container.querySelector(
      'tr[data-subscription="old-reading"]',
    )!;
    expect(old.classList.contains("stale")).toBe(true);
    const badges = [...old.querySelectorAll(".badge")].map(
      (b) => b.textContent,
    );
    expect(badges).toEqual(["unlimited", "stale"]);
    expect(old.querySelectorAll(".badge")[1].getAttribute("title")).toBe(
      "reading older than 15 min",
    );
    expect(text(old.querySelectorAll("td")[0])).toContain(
      "usage unread: login expired",
    );
    expect(text(old.querySelectorAll("td")[2])).toBe("– / 100%");

    const linux = container.querySelector('section[data-client="c2"]')!;
    expect(text(linux.querySelector("h2")!)).toBe("linux-box stale");
    expect(linux.querySelector("tr.stale")).not.toBeNull();
  });

  it("says None with no clients, and asks to sign in when needed", () => {
    let r = render(Accounts, { data: { ...DATA, clients: [] } });
    expect(text(r.container.querySelector("main")!)).toBe("Accounts None.");
    r.unmount();
    r = render(Accounts, {
      data: { ...DATA, clients: [], sign_in_needed: true },
    });
    expect(text(r.container.querySelector("main")!)).toBe(
      "Accounts Sign in to see your accounts.",
    );
  });
});
