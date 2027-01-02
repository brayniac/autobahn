// `/leads` (docs/web-ui-redesign.md section 4.4).
import { render, screen } from "@testing-library/svelte";
import { describe, expect, it } from "vitest";
import Leads from "../src/pages/Leads.svelte";
import type { LeadRow, LeadsClient, LeadsData } from "../src/lib/types/api";

const QUIET: LeadRow = {
  project: "IDLE",
  href: "/p/IDLE",
  status: "quiet",
  lease: null,
  expired_lease: null,
  last_end: null,
  demand: [],
  demand_text: "",
  oldest: null,
  oldest_age: null,
};

const LEASE = {
  holder: "alice/claude-code",
  session: "ops-lead",
  client: "c1",
  reserved: false,
  claimed: "2026-12-25T00:30:00Z",
  claimed_age: "10 min ago",
  renewed: "2026-12-25T00:30:00Z",
  renewed_age: "10 min ago",
  expires: "2026-12-25T01:00:00Z",
  expires_in: "in 20 min",
};

const ROWS: LeadRow[] = [
  {
    ...QUIET,
    project: "WEB",
    href: "/p/WEB",
    status: "needed",
    demand: [{ kind: "review", count: 2, label: "2 reviews" }],
    demand_text: "2 reviews",
    oldest: "2026-12-25T00:00:00Z",
    oldest_age: "40 min ago",
  },
  {
    ...QUIET,
    project: "OPS",
    href: "/p/OPS",
    status: "held",
    lease: LEASE,
    demand_text: "1 review",
  },
  {
    ...QUIET,
    project: "DOCS",
    href: "/p/DOCS",
    status: "expired",
    expired_lease: {
      ...LEASE,
      session: "docs-lead",
      client: null,
      expires: "2026-12-25T00:30:00Z",
      expires_in: "10 min ago",
    },
  },
  {
    ...QUIET,
    project: "OFF",
    href: "/p/OFF",
    status: "off",
    demand_text: "1 review",
  },
  {
    ...QUIET,
    last_end: {
      kind: "released",
      by: "alice/claude-code",
      session: "quiet-lead",
      at: "2026-12-25T00:00:00Z",
      at_age: "40 min ago",
    },
  },
];

const CLIENT: LeadsClient = {
  id: "c1",
  display: "mac-studio",
  owner: "alice/autobahn-client",
  version: "0.1.36",
  tags: ["os:macos"],
  facts: ["cores: 24"],
  projects: [
    { project: "OPS", href: "/p/OPS", missing: [] },
    { project: "WEB", href: "/p/WEB", missing: ["gpu"] },
  ],
  alive: true,
  last_seen: "2026-12-25T00:39:00Z",
  last_seen_age: "1 min ago",
};

const DATA: LeadsData = {
  leads: ROWS,
  clients: [
    CLIENT,
    {
      ...CLIENT,
      id: "c2",
      display: "linux-box",
      tags: ["os:linux"],
      projects: [{ project: "WEB", href: "/p/WEB", missing: ["os:macos"] }],
      alive: false,
      last_seen_age: "9 min ago",
    },
  ],
  alive_minutes: 5,
  retention_days: 30,
};

describe("Leads", () => {
  it("links the Accounts page from the clients", () => {
    const { container } = render(Leads, { data: DATA });
    const link = container.querySelector("section.clients a[href='/accounts']");
    expect(link).not.toBeNull();
  });

  it("groups the projects by state under headings, in order", () => {
    const { container } = render(Leads, { data: DATA });
    const groups = [...container.querySelectorAll("section.lead-group")];
    expect(groups.map((g) => g.querySelector("h2")!.textContent)).toEqual([
      "Needs a lead",
      "Held",
      "Expired",
      "Off",
      "Quiet",
    ]);
    for (const g of groups) {
      const rows = g.querySelectorAll("tbody tr");
      expect(rows).toHaveLength(1);
      expect(
        rows[0].classList.contains(`lead-${g.getAttribute("data-status")}`),
      ).toBe(true);
    }
    const heads = [...groups[0].querySelectorAll("th")].map(
      (h) => h.textContent,
    );
    expect(heads).toEqual([
      "Project",
      "State",
      "Holder",
      "Expires",
      "Demand",
      "Oldest",
    ]);
    // No intro prose: the grouping is the ordering.
    expect(container.textContent).not.toContain("come first");
  });

  it("shows the holder with the session in the title and ages as <time>", () => {
    const { container } = render(Leads, { data: DATA });
    const ops = container.querySelector('tr[data-project="OPS"]')!;
    const cells = ops.querySelectorAll("td");
    expect(cells[0].querySelector("a")!.getAttribute("href")).toBe("/p/OPS");
    expect(cells[1].querySelector(".badge")!.textContent!.trim()).toBe("Held");
    expect(cells[2].textContent!.trim()).toBe("alice/claude-code");
    expect(cells[2].getAttribute("title")).toBe("session ops-lead · client c1");
    const exp = cells[3].querySelector("time")!;
    expect(exp.textContent).toBe("in 20 min");
    expect(exp.getAttribute("datetime")).toBe("2026-12-25T01:00:00Z");
    expect(cells[4].textContent).toBe("1 review");

    const web = container.querySelector('tr[data-project="WEB"]')!;
    const oldest = web.querySelectorAll("td")[5].querySelector("time")!;
    expect(oldest.textContent).toBe("40 min ago");
    expect(oldest.getAttribute("title")).toBe("2026-12-25T00:00:00Z");
    expect(web.querySelectorAll("td")[4].textContent).toBe("2 reviews");
  });

  it("says a passed expiry in words, and a quiet row's last session", () => {
    const { container } = render(Leads, { data: DATA });
    const docs = container.querySelector('tr[data-project="DOCS"]')!;
    const exp = docs.querySelectorAll("td")[3];
    expect(exp.textContent!.replace(/\s+/g, " ").trim()).toBe(
      "expired 10 min ago",
    );
    const idle = container.querySelector('tr[data-project="IDLE"]')!;
    expect(
      idle.querySelectorAll("td")[2].textContent!.replace(/\s+/g, " "),
    ).toContain("released 40 min ago");
    const off = container.querySelector('tr[data-project="OFF"] .badge')!;
    expect(off.getAttribute("title")).toContain("lead.enabled = false");
  });

  it("says a session whose lease expired died", () => {
    const row: LeadRow = {
      ...QUIET,
      last_end: {
        kind: "expired",
        by: "alice/claude-code",
        session: "quiet-lead",
        at: "2026-12-25T00:00:00Z",
        at_age: "40 min ago",
      },
    };
    const { container } = render(Leads, { data: { ...DATA, leads: [row] } });
    const holder = container.querySelectorAll('tr[data-project="IDLE"] td')[2];
    expect(holder.textContent!.replace(/\s+/g, " ").trim()).toBe(
      "last alice/claude-code died (lease expired) 40 min ago",
    );
  });

  it("lists the clients with their projects, seen age and state", () => {
    const { container } = render(Leads, { data: DATA });
    const heads = [...container.querySelectorAll("table.clients th")].map(
      (h) => h.textContent,
    );
    expect(heads).toEqual(["Client", "Leads", "Tags", "Seen", "State"]);
    const mac = container.querySelector('tr[data-client="c1"]')!;
    const cells = mac.querySelectorAll("td");
    expect(cells[0].textContent!.trim()).toBe("mac-studio");
    expect(cells[0].getAttribute("title")).toBe(
      "c1 · alice/autobahn-client · 0.1.36 · cores: 24",
    );
    expect(
      [...cells[1].querySelectorAll("a")].map((a) => a.getAttribute("href")),
    ).toEqual(["/p/OPS", "/p/WEB"]);
    expect(cells[1].textContent!.replace(/\s+/g, " ").trim()).toBe("OPS, WEB");
    expect(cells[3].querySelector("time")!.textContent).toBe("1 min ago");
    // Missing tags only where it is not capable, named per project.
    expect(cells[4].textContent!.replace(/\s+/g, " ").trim()).toBe(
      "alive · missing gpu for WEB",
    );
    expect(cells[4].getAttribute("title")).toBe(
      "alive: seen within 5 min; stale: not seen since; deleted after 30 days unseen",
    );
    const linux = container.querySelector('tr[data-client="c2"]')!;
    expect(
      linux.querySelectorAll("td")[4].textContent!.replace(/\s+/g, " ").trim(),
    ).toBe("stale · missing os:macos");
  });

  it("says None. when there are no projects or clients", () => {
    render(Leads, {
      data: { leads: [], clients: [], alive_minutes: 5, retention_days: 30 },
    });
    expect(screen.getAllByText("None.")).toHaveLength(2);
  });

  it("carries the navigation with Leads", () => {
    const { container } = render(Leads, { data: DATA });
    const nav = [...container.querySelectorAll("header a")];
    const link = nav.find((a) => a.textContent === "Leads")!;
    expect(link.getAttribute("href")).toBe("/leads");
  });
});
