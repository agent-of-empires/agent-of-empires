import { describe, expect, it } from "vitest";
import { parseRequest, resolveRequest, type BridgeGrants } from "../pluginBridge";

const RW = ["session.read", "session.write"];
const MENU = { id: "s", x: 10, y: 20 };
const DASHBOARD = "https://aoe.example";
const open: BridgeGrants = { capabilities: ["session.read"], readOnly: false, cityhall: false, origin: DASHBOARD };

describe("parseRequest", () => {
  it.each([
    ["a non-object", "ready"],
    ["null", null],
    ["a missing version", { id: 1, method: "ready" }],
    ["another version", { aoeBridge: 2, id: 1, method: "ready" }],
    ["a missing id", { aoeBridge: 1, method: "ready" }],
    ["an empty id", { aoeBridge: 1, id: "", method: "ready" }],
    ["an oversized id", { aoeBridge: 1, id: "x".repeat(129), method: "ready" }],
    ["a non-finite id", { aoeBridge: 1, id: Number.NaN, method: "ready" }],
    ["a missing method", { aoeBridge: 1, id: 1 }],
    ["array params", { aoeBridge: 1, id: 1, method: "ready", params: [] }],
  ])("drops %s", (_name, data) => {
    expect(parseRequest(data)).toBeNull();
  });

  it("accepts string and number ids and defaults params", () => {
    expect(parseRequest({ aoeBridge: 1, id: "a", method: "ready" })).toEqual({ id: "a", method: "ready", params: {} });
    expect(parseRequest({ aoeBridge: 1, id: 7, method: "openSession", params: { id: "s" } })).toEqual({
      id: 7,
      method: "openSession",
      params: { id: "s" },
    });
  });
});

describe("openSession newTab", () => {
  const grants: BridgeGrants = { capabilities: [], readOnly: false, cityhall: false, origin: DASHBOARD };
  const call = (params: Record<string, unknown>) => resolveRequest({ id: 1, method: "openSession", params }, grants);

  it("carries newTab through, false when absent", () => {
    expect(call({ id: "s" })).toEqual({ call: { method: "openSession", sessionId: "s", newTab: false } });
    expect(call({ id: "s", newTab: true })).toEqual({ call: { method: "openSession", sessionId: "s", newTab: true } });
    expect(call({ id: "s", newTab: false })).toEqual({
      call: { method: "openSession", sessionId: "s", newTab: false },
    });
  });
});

describe("openUrl", () => {
  const grants: BridgeGrants = { capabilities: ["browser_open"], readOnly: false, cityhall: false, origin: DASHBOARD };
  const call = (params: Record<string, unknown>, g: Partial<BridgeGrants> = {}) =>
    resolveRequest({ id: 1, method: "openUrl", params }, { ...grants, ...g });

  it.each([
    ["https://example.org/a?b=c#d", "https://example.org/a?b=c#d"],
    ["http://example.org", "http://example.org/"],
    // Without the canonical form window.open would resolve these two against the dashboard.
    ["https:example.org", "https://example.org/"],
    ["https:/session/x", "https://session/x"],
    ["  https://example.org/a", "https://example.org/a"],
    ["HTTPS://Example.ORG", "https://example.org/"],
    // Another scheme on the dashboard's host is another origin, so it opens in a new tab like any other site.
    ["http://aoe.example/x", "http://aoe.example/x"],
  ])("accepts %s as its parsed href", (url, href) => {
    expect(call({ url })).toEqual({ call: { method: "openUrl", url: href } });
  });

  it.each([
    ["a javascript: url", "javascript:alert(1)"],
    ["a data: url", "data:text/html,x"],
    ["a relative path", "/session/s"],
    ["a scheme-relative url", "//example.org"],
    ["a dashboard-origin url", `${DASHBOARD}/session/s`],
    ["a dashboard-origin url without its slashes", "https:aoe.example/session/s"],
    ["a dashboard-origin url with its default port", "https://AOE.example:443/"],
    ["a dashboard-origin url with userinfo", "https://u:p@aoe.example/"],
    ["a dashboard-origin url with backslashes", "https:\\\\aoe.example\\x"],
    ["a non-string", 42],
    ["a missing url", undefined],
  ])("refuses %s", (_name, url) => {
    expect(call({ url })).toEqual(expect.objectContaining({ error: "invalid_params" }));
  });

  it("requires browser_open", () => {
    expect(call({ url: "https://example.org" }, { capabilities: ["session.read"] })).toEqual(
      expect.objectContaining({ error: "capability_denied" }),
    );
  });

  it("is allowed read-only and in CityHall mode", () => {
    expect(call({ url: "https://example.org" }, { readOnly: true, cityhall: true })).toEqual({
      call: { method: "openUrl", url: "https://example.org/" },
    });
  });
});

describe("resolveRequest", () => {
  const resolve = (method: string, params: Record<string, unknown>, grants: Partial<BridgeGrants> = {}) =>
    resolveRequest({ id: 1, method, params }, { ...open, ...grants });
  const errorOf = (r: ReturnType<typeof resolve>) => ("error" in r ? r.error : null);

  it.each([
    { method: "ready", params: {}, grants: { capabilities: [] }, error: null },
    { method: "sessions.list", params: {}, grants: {}, error: null },
    { method: "sessions.list", params: {}, grants: { capabilities: [] }, error: "capability_denied" },
    { method: "plugins.uiState", params: {}, grants: { capabilities: ["session.write"] }, error: "capability_denied" },
    { method: "plugins.uiState", params: {}, grants: { readOnly: true, cityhall: true }, error: null },
    { method: "action", params: { method: "move" }, grants: { capabilities: [] }, error: null },
    { method: "action", params: { method: "move" }, grants: { readOnly: true }, error: "read_only" },
    { method: "action", params: { method: "move" }, grants: { cityhall: true }, error: "cityhall_mode" },
    { method: "action", params: {}, grants: {}, error: "invalid_params" },
    { method: "action", params: { method: "move", params: "x" }, grants: {}, error: "invalid_params" },
    { method: "action", params: { method: "move", sessionId: 3 }, grants: {}, error: "invalid_params" },
    { method: "openSession", params: { id: "s" }, grants: { readOnly: true, cityhall: true }, error: null },
    { method: "openSession", params: {}, grants: {}, error: "invalid_params" },
    {
      method: "openSession",
      params: { id: "s", newTab: true },
      grants: { readOnly: true, cityhall: true },
      error: null,
    },
    { method: "openSession", params: { id: "s", newTab: "yes" }, grants: {}, error: "invalid_params" },
    { method: "session.archive", params: { id: "s" }, grants: { capabilities: RW }, error: null },
    { method: "session.trash", params: { id: "s" }, grants: { capabilities: RW }, error: null },
    { method: "session.archive", params: { id: "s" }, grants: {}, error: "capability_denied" },
    { method: "session.trash", params: { id: "s" }, grants: {}, error: "capability_denied" },
    { method: "session.trash", params: {}, grants: { capabilities: RW }, error: "invalid_params" },
    {
      method: "session.trash",
      params: { id: "s" },
      grants: { capabilities: ["session.write"] },
      error: "capability_denied",
    },
    {
      method: "session.archive",
      params: { id: "s" },
      grants: { capabilities: RW, readOnly: true },
      error: "read_only",
    },
    {
      method: "session.trash",
      params: { id: "s" },
      grants: { capabilities: RW, cityhall: true },
      error: "cityhall_mode",
    },
    { method: "session.contextMenu", params: MENU, grants: { readOnly: true, cityhall: true }, error: null },
    { method: "session.contextMenu", params: MENU, grants: { capabilities: [] }, error: "capability_denied" },
    { method: "session.contextMenu", params: { id: "s", x: 1 }, grants: {}, error: "invalid_params" },
    { method: "session.contextMenu", params: { ...MENU, x: -1 }, grants: {}, error: "invalid_params" },
    { method: "session.contextMenu", params: { ...MENU, items: [{ id: "a" }] }, grants: {}, error: "invalid_params" },
    {
      method: "session.contextMenu",
      params: { ...MENU, items: Array.from({ length: 21 }, (_, i) => ({ id: `${i}`, label: "x" })) },
      grants: {},
      error: "invalid_params",
    },
    { method: "sessions.archive", params: {}, grants: {}, error: "unknown_method" },
    { method: "toString", params: {}, grants: {}, error: "unknown_method" },
  ])("$method with $grants -> $error", ({ method, params, grants, error }) => {
    expect(errorOf(resolve(method, params, grants))).toBe(error);
  });

  it("maps a session target to the call", () => {
    expect(resolve("session.trash", { id: "s" }, { capabilities: RW })).toEqual({
      call: { method: "session.trash", sessionId: "s" },
    });
  });

  it("maps a context menu to the call, items defaulting to none", () => {
    expect(resolve("session.contextMenu", MENU)).toEqual({
      call: { method: "session.contextMenu", sessionId: "s", x: 10, y: 20, items: [] },
    });
  });

  it("maps action params to the call", () => {
    expect(resolve("action", { method: "move", params: { to: "done" }, sessionId: "s" })).toEqual({
      call: { method: "action", action: "move", params: { to: "done" }, sessionId: "s" },
    });
  });
});
