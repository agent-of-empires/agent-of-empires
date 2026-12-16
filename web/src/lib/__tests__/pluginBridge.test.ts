import { describe, expect, it } from "vitest";
import { parseRequest, resolveRequest, type BridgeGrants } from "../pluginBridge";

const RW = ["session.read", "session.write"];
const MENU = { id: "s", x: 10, y: 20 };
const open: BridgeGrants = { capabilities: ["session.read"], readOnly: false, cityhall: false };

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
  const grants: BridgeGrants = { capabilities: [], readOnly: false, cityhall: false };
  const call = (params: Record<string, unknown>) => resolveRequest({ id: 1, method: "openSession", params }, grants);

  it("carries newTab through, false when absent", () => {
    expect(call({ id: "s" })).toEqual({ call: { method: "openSession", sessionId: "s", newTab: false } });
    expect(call({ id: "s", newTab: true })).toEqual({ call: { method: "openSession", sessionId: "s", newTab: true } });
    expect(call({ id: "s", newTab: false })).toEqual({
      call: { method: "openSession", sessionId: "s", newTab: false },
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

  it("maps action params to the call", () => {
    expect(resolve("action", { method: "move", params: { to: "done" }, sessionId: "s" })).toEqual({
      call: { method: "action", action: "move", params: { to: "done" }, sessionId: "s" },
    });
  });
});
