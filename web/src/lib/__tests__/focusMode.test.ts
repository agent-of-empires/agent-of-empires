import { describe, expect, it } from "vitest";

import { focusNavigation, focusSessionOfUrl } from "../focusMode";

describe("focusSessionOfUrl", () => {
  it.each([
    ["https://aoe.test/session/s1?focus=1", "s1"],
    ["https://aoe.test/session/a%20b/?focus=1#turn", "a b"],
    ["/session/s1?focus=1", "s1"],
    ["https://aoe.test/session/s1", null],
    ["https://aoe.test/session/s1?focus=0", null],
    ["https://aoe.test/session/s1/diff?focus=1", null],
    ["https://aoe.test/settings?focus=1", null],
    // Paths the router's `useMatch("/session/:sessionId")` also accepts.
    ["https://aoe.test/Session/S1?focus=1", "S1"],
    ["https://aoe.test/SESSION/s1//?focus=1", "s1"],
    ["https://aoe.test/session/a%2Fb?focus=1", "a/b"],
    ["https://aoe.test/session/%ZZ?focus=1", "%ZZ"],
  ])("reads %s as %s", (url, expected) => {
    expect(focusSessionOfUrl(url)).toBe(expected);
  });
});

describe("focusNavigation", () => {
  it.each([
    [null, "b", "here"],
    [null, undefined, "here"],
    ["a", "a", "focused"],
    ["a", "b", "new-window"],
    ["a", undefined, "new-window"],
  ] as const)("in focus %s, a target session %s goes %s", (focus, target, expected) => {
    expect(focusNavigation(focus, target)).toBe(expected);
  });
});
