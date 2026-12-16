import { expect, it } from "vitest";

import { deriveSpinnerState } from "./acpRattle";

it("deriveSpinnerState prefers tool, then thinking, then working (#1213)", () => {
  expect(deriveSpinnerState(true, "Terminal")).toBe("tool");
  expect(deriveSpinnerState(false, "Terminal")).toBe("tool");
  expect(deriveSpinnerState(true, null)).toBe("thinking");
  expect(deriveSpinnerState(false, null)).toBe("working");
});
