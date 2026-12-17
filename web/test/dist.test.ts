// Checks the committed build in crates/autobahn-server/web-dist/: every page
// shell has exactly one data marker and no inline script, so it runs under
// the server's `script-src 'self'`.
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";

const DIST = join(import.meta.dirname, "../../crates/autobahn-server/web-dist");
const shells = readdirSync(DIST).filter((f) => f.endsWith(".html"));

describe("built shells", () => {
  it("include the ported pages", () => {
    expect(shells).toContain("inbox.html");
    expect(shells).toContain("activity.html");
    expect(shells).toContain("about.html");
    expect(shells).toContain("doc.html");
    expect(shells).toContain("overview.html");
    expect(shells).toContain("research.html");
    expect(shells).toContain("research-day.html");
    expect(shells).toContain("research-papers.html");
    expect(shells).toContain("research-paper.html");
    expect(shells).toContain("research-digest.html");
    expect(shells).toContain("research-feedback.html");
  });

  for (const shell of shells) {
    it(`${shell} has one data marker and only external scripts`, () => {
      const html = readFileSync(join(DIST, shell), "utf8");
      expect(html.split("<!--autobahn:data-->")).toHaveLength(2);
      const scripts = html.match(/<script\b[^>]*>/g) ?? [];
      expect(scripts.length).toBeGreaterThan(0);
      for (const tag of scripts) {
        expect(tag).toMatch(/\ssrc="\/assets\//);
      }
      expect(html).not.toMatch(/<style\b/);
      expect(html).not.toMatch(/\son[a-z]+=/i);
    });

    it(`${shell} links the theme stylesheet first`, () => {
      const html = readFileSync(join(DIST, shell), "utf8");
      const sheets = [
        ...html.matchAll(/<link rel="stylesheet"[^>]*href="([^"]+)"/g),
      ].map((m) => m[1]);
      expect(sheets[0]).toMatch(/^\/assets\/theme-[\w-]+\.css$/);
      expect(sheets.filter((h) => h.includes("/theme-"))).toHaveLength(1);
    });
  }
});
