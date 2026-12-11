import { describe, expect, it } from "vitest";
import { num, usd } from "../src/lib/format";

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

describe("num", () => {
  it.each([
    [0, "0"],
    [999, "999"],
    [1234567, "1,234,567"],
  ])("%s -> %s", (v, s) => expect(num(v)).toBe(s));
});
