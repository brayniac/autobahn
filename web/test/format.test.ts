import { describe, expect, it } from "vitest";
import { costSummary, num, usd } from "../src/lib/format";

describe("usd", () => {
  it.each([
    [0.125, "0.12"],
    [0.375, "0.38"],
    [4.625, "4.62"],
    [1.005, "1.00"],
    [777.77, "777.77"],
    [0, "0.00"],
  ])("%s -> %s", (v, s) => expect(usd(v)).toBe(s));
});

describe("costSummary", () => {
  it("shows - when no record is costed, fraction when some are, and plain USD when all are", () => {
    expect(costSummary(null, 0, 0)).toBe("-");
    expect(costSummary(null, 0, 2)).toBe("-");
    expect(costSummary(4.0, 1, 2)).toBe("4.00 (1/2)");
    expect(costSummary(4.0, 2, 2)).toBe("4.00");
    expect(costSummary(0.125, 2, 2)).toBe("0.12");
  });
});

describe("num", () => {
  it.each([
    [0, "0"],
    [999, "999"],
    [1234567, "1,234,567"],
  ])("%s -> %s", (v, s) => expect(num(v)).toBe(s));
});
