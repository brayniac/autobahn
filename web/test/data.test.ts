import { describe, expect, it } from "vitest";
import {
  DATA_ID,
  UI_ID,
  pageData,
  projectHref,
  researchDayHref,
  taskHref,
  uiConfig,
} from "../src/lib/data";

function docWith(html: string): Document {
  return new DOMParser().parseFromString(html, "text/html");
}

describe("pageData", () => {
  it("parses the JSON data block the server writes", () => {
    // The server escapes < > & as \u003c \u003e \u0026 (safe_json).
    const doc = docWith(
      `<script type="application/json" id="${DATA_ID}">{"title":"\\u003cu\\u003ex\\u003c/u\\u003e \\u0026"}</script>`,
    );
    expect(pageData<{ title: string }>(doc)).toEqual({ title: "<u>x</u> &" });
  });

  it("throws when the block is missing", () => {
    expect(() => pageData(docWith("<p>no data</p>"))).toThrow(DATA_ID);
  });
});

describe("uiConfig", () => {
  it("defaults to research: false when #autobahn-ui is absent or invalid", () => {
    expect(uiConfig(docWith("<p>plain</p>"))).toEqual({ research: false });
    expect(
      uiConfig(
        docWith(`<script type="application/json" id="${UI_ID}">{bad</script>`),
      ),
    ).toEqual({ research: false });
  });

  it("reads research: true from #autobahn-ui", () => {
    const doc = docWith(
      `<script type="application/json" id="${UI_ID}">{"research":true}</script>`,
    );
    expect(uiConfig(doc)).toEqual({ research: true });
  });
});

describe("hrefs", () => {
  it("percent-encodes path segments", () => {
    expect(taskHref("WEB-1")).toBe("/t/WEB-1");
    expect(projectHref("A/B?c")).toBe("/p/A%2FB%3Fc");
    expect(researchDayHref("2026-12-16")).toBe("/research/day/2026-12-16");
  });
});
