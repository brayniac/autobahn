import { render } from "@testing-library/svelte";
import { readFileSync, readdirSync } from "node:fs";
import { join } from "node:path";
import { describe, expect, it } from "vitest";
import About from "../src/pages/About.svelte";
import Doc from "../src/pages/Doc.svelte";
import type { AboutData, DocData } from "../src/lib/types/api";

const ABOUT: AboutData = {
  key: "WEB",
  name: "Website <i>x</i>",
  summary_html: "<p>The <strong>main</strong> site.</p><ul><li>one</li></ul>",
};

const DOC: DocData = {
  title: "Deploy <b>it</b>",
  project: "WEB",
  path: "runbooks/deploy",
  version: 3,
  updated_by: "alice/finder",
  updated_at: "2026-12-10 09:00",
  html: "<p>Run <code>make deploy</code>.</p>",
};

describe("About", () => {
  it("renders the summary HTML inside .md and links back", () => {
    const { container } = render(About, { data: ABOUT });
    expect(container.querySelector(".md strong")?.textContent).toBe("main");
    expect(container.querySelectorAll(".md li")).toHaveLength(1);
    expect(container.querySelector("a[href='/p/WEB']")).not.toBeNull();
  });

  it("sets the tab title from the data", () => {
    render(About, { data: ABOUT });
    expect(document.title).toBe("About WEB · Website <i>x</i> · autobahn");
  });

  it("renders the name as text", () => {
    const { container } = render(About, { data: ABOUT });
    expect(container.querySelector("h1 i")).toBeNull();
    expect(container.querySelector("h1")?.textContent).toBe(
      "WEB · Website <i>x</i>",
    );
  });

  it("says when there is no summary", () => {
    const { container } = render(About, {
      data: { ...ABOUT, summary_html: null },
    });
    expect(container.textContent).toContain("No summary.");
    expect(container.querySelector(".md")).toBeNull();
  });
});

describe("Doc", () => {
  it("sets the tab title from the data", () => {
    render(Doc, { data: DOC });
    expect(document.title).toBe("Deploy <b>it</b> · autobahn");
  });

  it("shows the heading, the facts line and the body", () => {
    const { container } = render(Doc, { data: DOC });
    expect(container.querySelector("h1")?.textContent).toBe("Deploy <b>it</b>");
    expect(container.querySelector("h1 b")).toBeNull();
    expect(container.querySelector(".md code")?.textContent).toBe(
      "make deploy",
    );
    const facts = container.querySelector("p.muted")?.textContent ?? "";
    expect(facts).toContain("runbooks/deploy");
    expect(facts).toContain("version 3");
    expect(facts).toContain("alice/finder, 2026-12-10 09:00");
    expect(container.querySelector("a[href='/p/WEB']")).not.toBeNull();
  });
});

// {@html} is allowed on the lines listed below only, each marked with a
// per-line eslint exception. The sanitiser is the server's:
// crates/autobahn-server/tests/web.rs checks that a <script> or an onerror= in
// markdown does not reach the JSON these pages read.
describe("{@html}", () => {
  const SRC = join(import.meta.dirname, "../src");
  function files(dir: string): string[] {
    return readdirSync(dir, { withFileTypes: true }).flatMap((e) =>
      e.isDirectory()
        ? files(join(dir, e.name))
        : e.name.endsWith(".svelte")
          ? [join(dir, e.name)]
          : [],
    );
  }

  // The exact expressions allowed on each file's {@html} lines, one per
  // line. A line count is not enough: a second {@html data.title} on the
  // same line would pass it and be stored XSS. QuestionCard.svelte inserts
  // an owner question's markdown, rendered by the server (AB-2529);
  // ActionRow.svelte an owner action's context, rendered the same way
  // (AB-3986).
  const ALLOWED: Record<string, string[]> = {
    "lib/ActionRow.svelte": ["{@html w.context_html}"],
    "lib/QuestionCard.svelte": [
      "{@html q.question_html}",
      "{@html q.context_html}",
      "{@html o.detail_html}",
    ],
    "pages/About.svelte": ["{@html data.summary_html}"],
    "pages/Doc.svelte": ["{@html data.html}"],
  };

  it("appears only on the allowed lines, once each, with the allowed expression, after its exception", () => {
    const found: Record<string, string[]> = {};
    for (const f of files(SRC)) {
      const rel = f.slice(SRC.length + 1);
      const lines = readFileSync(f, "utf8").split("\n");
      lines.forEach((line, i) => {
        if (!line.includes("{@html")) return;
        expect(lines[i - 1]).toContain(
          "eslint-disable-next-line svelte/no-at-html-tags",
        );
        expect(line.split("{@html").length - 1).toBe(1);
        const expr = line
          .slice(line.indexOf("{@html"))
          .match(/^\{@html [^}]*\}/);
        expect(ALLOWED[rel] ?? []).toContain(expr?.[0]);
        (found[rel] ??= []).push(expr![0]);
      });
    }
    expect(found).toEqual(ALLOWED);
  });
});
