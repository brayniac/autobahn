// The web UI's build. Each page is its own HTML entry (one shell per page,
// no client-side router); the server reads the built shell from the binary,
// puts the page's JSON where the `<!--autobahn:data-->` comment is, and
// serves it at the page's URL. Output goes to crates/autobahn-server/web-dist/,
// which is committed and embedded by the crate's build.rs.
// See docs/journal/2026-12-10-web-ui-svelte.md.
import { defineConfig } from "vitest/config";
import { svelte } from "@sveltejs/vite-plugin-svelte";
import { svelteTesting } from "@testing-library/svelte/vite";

export default defineConfig({
  plugins: [svelte(), svelteTesting()],
  build: {
    outDir: "../crates/autobahn-server/web-dist",
    emptyOutDir: true,
    assetsDir: "assets",
    sourcemap: false,
    rollupOptions: {
      input: {
        inbox: "inbox.html",
        activity: "activity.html",
      },
    },
  },
  test: {
    environment: "jsdom",
    include: ["test/**/*.test.ts"],
  },
});
