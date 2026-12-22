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

  it("lets only an input hint leave out its id", () => {
    const hint = { aoeBridge: 1, method: "input.focus", params: { keyboard: true } };
    expect(parseRequest(hint)).toEqual({ method: "input.focus", params: { keyboard: true } });
    expect(parseRequest({ ...hint, id: "" })).toBeNull();
    expect(parseRequest({ ...hint, method: "sessions.list" })).toBeNull();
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
    { method: "request", params: { name: "picture.get_1-a" }, grants: { capabilities: [] }, error: null },
    { method: "request", params: { name: "picture" }, grants: { readOnly: true }, error: "read_only" },
    { method: "request", params: { name: "picture" }, grants: { cityhall: true }, error: "cityhall_mode" },
    { method: "request", params: {}, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: "" }, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: "." }, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: ".." }, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: "../action" }, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: "Picture" }, grants: {}, error: "invalid_params" },
    { method: "request", params: { name: "picture", params: [1] }, grants: {}, error: "invalid_params" },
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
    {
      method: "input.touch",
      params: { phase: "start", x: 1, y: 2, time: 5, roomLeft: false, roomRight: true, selection: false },
      grants: { capabilities: [], readOnly: true, cityhall: true },
      error: null,
    },
    {
      method: "input.touch",
      params: { phase: "swipe", x: 1, y: 2, time: 5, roomLeft: false, roomRight: false, selection: false },
      grants: {},
      error: "invalid_params",
    },
    {
      method: "input.touch",
      params: { phase: "start", x: Number.NaN, y: 0, time: 5, roomLeft: false, roomRight: false, selection: false },
      grants: {},
      error: "invalid_params",
    },
    {
      method: "input.touch",
      params: { phase: "start", x: 1, y: 0, roomLeft: false, roomRight: false, selection: false },
      grants: {},
      error: "invalid_params",
    },
    {
      method: "input.key",
      params: {
        key: "k",
        code: "KeyK",
        meta: true,
        ctrl: false,
        alt: false,
        shift: false,
        repeat: false,
        typing: true,
      },
      grants: { capabilities: [], readOnly: true, cityhall: true },
      error: null,
    },
    {
      method: "input.key",
      params: { key: "", code: "", meta: false, ctrl: false, alt: false, shift: false, repeat: false, typing: false },
      grants: {},
      error: "invalid_params",
    },
    { method: "input.focus", params: { keyboard: false }, grants: { readOnly: true, cityhall: true }, error: null },
    { method: "input.focus", params: { keyboard: "yes" }, grants: {}, error: "invalid_params" },
    {
      method: "speech.status",
      params: {},
      grants: { capabilities: ["speech"], readOnly: true, cityhall: true },
      error: null,
    },
    { method: "speech.status", params: {}, grants: { capabilities: [] }, error: "capability_denied" },
    { method: "speech.start", params: { lang: "en-US" }, grants: { capabilities: ["speech"] }, error: null },
    { method: "speech.start", params: {}, grants: { capabilities: ["speech"], readOnly: true }, error: "read_only" },
    {
      method: "speech.start",
      params: {},
      grants: { capabilities: ["speech"], cityhall: true },
      error: "cityhall_mode",
    },
    { method: "speech.start", params: { lang: "\n" }, grants: { capabilities: ["speech"] }, error: "invalid_params" },
    {
      method: "speech.stop",
      params: {},
      grants: { capabilities: ["speech"], readOnly: true, cityhall: true },
      error: null,
    },
    { method: "speech.speak", params: { text: "hello", rate: 1.1 }, grants: { capabilities: ["speech"] }, error: null },
    { method: "speech.speak", params: { text: "" }, grants: { capabilities: ["speech"] }, error: "invalid_params" },
    {
      method: "speech.speak",
      params: { text: "hello", rate: 3 },
      grants: { capabilities: ["speech"] },
      error: "invalid_params",
    },
    { method: "speech.cancel", params: {}, grants: { capabilities: ["speech"] }, error: null },
    { method: "wakeLock.acquire", params: {}, grants: { capabilities: ["speech"] }, error: null },
    {
      method: "wakeLock.release",
      params: {},
      grants: { capabilities: ["speech"], readOnly: true },
      error: null,
    },
    { method: "wakeLock.acquire", params: {}, grants: {}, error: "capability_denied" },
    { method: "input.tab", params: { shift: true }, grants: { capabilities: [] }, error: "unknown_method" },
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

  it("maps speech and wake-lock calls", () => {
    expect(resolve("speech.start", { lang: "en-US" }, { capabilities: ["speech"] })).toEqual({
      call: { method: "speech.start", lang: "en-US" },
    });
    expect(resolve("speech.speak", { text: "hi", rate: 1.25 }, { capabilities: ["speech"] })).toEqual({
      call: { method: "speech.speak", text: "hi", rate: 1.25 },
    });
    expect(resolve("speech.stop", {}, { capabilities: ["speech"] })).toEqual({ call: { method: "speech.stop" } });
    expect(resolve("wakeLock.acquire", {}, { capabilities: ["speech"] })).toEqual({
      call: { method: "wakeLock.acquire" },
    });
  });

  it("maps a context menu to the call, items defaulting to none", () => {
    expect(resolve("session.contextMenu", MENU)).toEqual({
      call: { method: "session.contextMenu", sessionId: "s", x: 10, y: 20, items: [] },
    });
  });

  it("maps an input hint to the call", () => {
    expect(
      resolve("input.touch", { phase: "end", x: -3, y: 4, time: 5, roomLeft: true, roomRight: false, selection: true }),
    ).toEqual({
      call: {
        method: "input.touch",
        phase: "end",
        x: -3,
        y: 4,
        time: 5,
        roomLeft: true,
        roomRight: false,
        selection: true,
      },
    });
  });

  it("maps a worker request to the call, dropping any other field and defaulting params", () => {
    expect(resolve("request", { name: "picture", params: { id: 7 }, pluginId: "other.kit" })).toEqual({
      call: { method: "request", name: "picture", params: { id: 7 } },
    });
    expect(resolve("request", { name: "picture" })).toEqual({
      call: { method: "request", name: "picture", params: {} },
    });
  });

  it("maps action params to the call", () => {
    expect(resolve("action", { method: "move", params: { to: "done" }, sessionId: "s" })).toEqual({
      call: { method: "action", action: "move", params: { to: "done" }, sessionId: "s" },
    });
  });
});

describe("header.tabs", () => {
  const tabs = (params: Record<string, unknown>, grants: Partial<BridgeGrants> = {}) =>
    resolveRequest({ id: 1, method: "header.tabs", params }, { ...open, capabilities: [], ...grants });
  const one = { id: "a", title: "A" };

  it("needs no capability and is allowed on a read-only or CityHall dashboard", () => {
    const full = {
      id: "b",
      title: "B",
      icon: "hammer",
      count: 0,
      mark: { icon: "pause", tone: "muted" },
      label: "B, paused",
      iconOnly: true,
    };
    for (const grants of [{}, { readOnly: true }, { cityhall: true }]) {
      expect(tabs({ tabs: [one, full], selected: "a" }, grants)).toEqual({
        call: { method: "header.tabs", tabs: [one, full], selected: "a" },
      });
    }
    expect(tabs({ tabs: [], selected: null })).toHaveProperty("call");
    expect(tabs({ tabs: [one], selected: "gone" })).toHaveProperty("call");
  });

  it.each([
    ["no list", { selected: null }],
    ["no selected", { tabs: [one] }],
    ["51 tabs", { tabs: Array.from({ length: 51 }, (_, i) => ({ id: `${i}`, title: "T" })), selected: null }],
    ["a repeated id", { tabs: [one, one], selected: null }],
    ["an empty title", { tabs: [{ ...one, title: "" }], selected: null }],
    ["a title over 80 characters", { tabs: [{ ...one, title: "x".repeat(81) }], selected: null }],
    ["a fractional count", { tabs: [{ ...one, count: 1.5 }], selected: null }],
    ["a negative count", { tabs: [{ ...one, count: -1 }], selected: null }],
    ["an unknown mark tone", { tabs: [{ ...one, mark: { icon: "x", tone: "danger" } }], selected: null }],
    ["a label over 200 characters", { tabs: [{ ...one, label: "x".repeat(201) }], selected: null }],
    ["a non-boolean iconOnly", { tabs: [{ ...one, iconOnly: 1 }], selected: null }],
    ["one bad tab among good ones", { tabs: [one, null], selected: null }],
    ["a list with a hole", { tabs: Object.assign(Array(2), { 0: one }), selected: null }],
  ])("refuses %s", (_name, params) => {
    expect(tabs(params)).toMatchObject({ error: "invalid_params" });
  });
});
