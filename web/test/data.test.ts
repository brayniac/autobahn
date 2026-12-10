import { describe, expect, it } from "vitest";
import { DATA_ID, pageData, projectHref, taskHref } from "../src/lib/data";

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

describe("hrefs", () => {
  it("percent-encodes path segments", () => {
    expect(taskHref("WEB-1")).toBe("/t/WEB-1");
    expect(projectHref("A/B?c")).toBe("/p/A%2FB%3Fc");
  });
});
