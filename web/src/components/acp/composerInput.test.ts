import { describe, expect, it } from "vitest";

import { decideEnterAction } from "./composerInput";

const keys = { key: "Enter", shiftKey: false, ctrlKey: false, metaKey: false, altKey: false, isComposing: false };

describe("decideEnterAction", () => {
  it.each([
    // Plain desktop Enter uses the custom handler when it owns submission.
    [{}, false, true, "send"],
    [{}, false, false, "default"],
    [{}, true, true, "default"],
    [{}, true, false, "default"],
    [{ key: "a" }, false, true, "default"],
    [{ isComposing: true }, false, true, "default"],
    [{ shiftKey: true }, false, true, "default"],
    [{ ctrlKey: true }, false, true, "default"],
    [{ metaKey: true }, false, true, "default"],
  ])("%o mobile=%s intercept=%s -> %s", (over, isMobile, intercept, expected) => {
    expect(decideEnterAction({ ...keys, ...over }, { isMobile, intercept })).toBe(expected);
  });
});
