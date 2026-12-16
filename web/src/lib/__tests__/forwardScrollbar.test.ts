import { describe, expect, it } from "vitest";
import { forwardScrollRate } from "../forwardScrollbar";

describe("forwardScrollRate", () => {
  it("is signed by direction and symmetric", () => {
    const down = forwardScrollRate(20, 40);
    expect(down).toBeGreaterThan(0);
    expect(forwardScrollRate(-20, 40)).toBe(-down);
  });
});
