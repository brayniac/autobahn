// The web UI's build. Each page is its own HTML entry (one shell per page,
// no client-side router); the server reads the built shell from the binary,
// puts the page's JSON where the `<!--autobahn:data-->` comment is, and
// serves it at the page's URL. Output goes to crates/autobahn-server/web-dist/,
// which is committed and embedded by the crate's build.rs.
// See docs/journal/2026-12-10-web-ui-svelte.md.
//
// The theme, src/theme.css, is its own entry, so it builds to one file,
// assets/theme-<hash>.css, which the askama pages link too (build.rs finds
// its name). themeLink() links it from every page shell, ahead of the
// page's own stylesheet. See docs/journal/2026-12-10-web-ui-theme.md.
import { defineConfig, type Plugin } from "vitest/config";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { svelteTesting } from "@testing-library/svelte/vite";

const THEME = "src/theme.css";

function themeLink(): Plugin {
  return {
    name: "autobahn-theme-link",
    transformIndexHtml: {
      order: "post",
      handler(html, ctx) {
        if (!ctx.bundle) return html;
        const theme = Object.values(ctx.bundle).filter(
          (f) => f.type === "asset" && f.originalFileNames.includes(THEME),
        );
        if (theme.length !== 1) {
          throw new Error(`expected one built ${THEME}, got ${theme.length}`);
        }
        const link = `<link rel="stylesheet" href="/${theme[0].fileName}">`;
        if (!html.includes("</title>")) {
          throw new Error(`${ctx.path} has no </title> to put the theme after`);
        }
        return html.replace("</title>", `</title>\n    ${link}`);
      },
    },
  };
}

export default defineConfig({
  plugins: [svelte(), svelteTesting(), themeLink()],
  build: {
    outDir: "../crates/autobahn-server/web-dist",
    emptyOutDir: true,
    assetsDir: "assets",
    sourcemap: false,
    license: true,
    rollupOptions: {
      input: {
        theme: THEME,
        // A script, not a page: the askama task page links it (AB-5906).
        "task-intake": "src/task-intake.ts",
        inbox: "inbox.html",
        "inbox-token": "inbox-token.html",
        leads: "leads.html",
        accounts: "accounts.html",
        pipeline: "pipeline.html",
        activity: "activity.html",
        about: "about.html",
        doc: "doc.html",
        usage: "usage.html",
        overview: "overview.html",
        project: "project.html",
        research: "research.html",
        "research-day": "research-day.html",
        "research-papers": "research-papers.html",
        "research-paper": "research-paper.html",
        "research-digest": "research-digest.html",
        "research-feedback": "research-feedback.html",
      },
    },
  },
  test: {
    environment: "jsdom",
    include: ["test/**/*.test.ts"],
  },
});
