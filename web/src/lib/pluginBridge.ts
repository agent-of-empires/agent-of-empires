// Plugin page bridge v1: validation and gating for messages a page frame posts to the dashboard. See docs/plugin-api.md#page-bridge.

import type { ResolvedTheme } from "./theme";

export const BRIDGE_VERSION = 1;

export type BridgeErrorCode =
  | "unknown_method"
  | "invalid_params"
  | "capability_denied"
  | "read_only"
  | "cityhall_mode"
  | "busy"
  | "failed";

export type BridgeId = string | number;

export interface BridgeRequest {
  /** Absent only on an input hint, which then gets no reply. */
  id?: BridgeId;
  method: string;
  params: Record<string, unknown>;
}

export type BridgeCall =
  | { method: "ready" }
  | { method: "sessions.list" }
  | { method: "plugins.uiState" }
  | { method: "action"; action: string; params: Record<string, unknown>; sessionId?: string }
  | { method: "request"; name: string; params: Record<string, unknown> }
  | { method: "openSession"; sessionId: string; newTab: boolean }
  | { method: "openUrl"; url: string }
  | ({ method: "header.tabs" } & PageTabs)
  | { method: "reload" }
  | { method: "session.archive" | "session.trash"; sessionId: string }
  | { method: "session.contextMenu"; sessionId: string; x: number; y: number; items: PageMenuItem[] }
  | {
      method: "input.touch";
      phase: "start" | "move" | "end" | "cancel";
      x: number;
      y: number;
      time: number;
      roomLeft: boolean;
      roomRight: boolean;
      selection: boolean;
    }
  | {
      method: "input.key";
      key: string;
      code: string;
      meta: boolean;
      ctrl: boolean;
      alt: boolean;
      shift: boolean;
      repeat: boolean;
      typing: boolean;
    }
  | { method: "input.focus"; keyboard: boolean }
  | { method: "speech.start"; hints: string[]; send: boolean }
  | { method: "speech.place"; recording: number; strip: PageStrip | null }
  | { method: "speech.stop" | "speech.cancel"; recording: number };

/** A place in the page's frame, in its own pixels. */
export interface PageStrip {
  x: number;
  y: number;
  width: number;
  height: number;
}

/** A page-supplied entry appended to the host session menu; picking it resolves the call with its id. */
export interface PageMenuItem {
  id: string;
  label: string;
}

const MAX_MENU_ITEMS = 20;

/** One of the tabs a page draws in the dashboard header. */
export interface PageTab {
  id: string;
  title: string;
  icon?: string;
  count?: number;
  mark?: { icon: string; tone: "muted" | "warning" };
  label?: string;
  iconOnly?: boolean;
  movable?: boolean;
}

export interface PageTabs {
  tabs: PageTab[];
  selected: string | null;
}

const MAX_TABS = 50;

/** As many as the Daemon passes on; it also cuts each to size. */
const MAX_SPEECH_HINTS = 100;

export interface BridgeGrants {
  capabilities: readonly string[];
  readOnly: boolean;
  cityhall: boolean;
  /** The dashboard's own origin, which openUrl refuses: its routes go through openSession. */
  origin: string;
}

export type BridgeResolution = { call: BridgeCall } | { error: BridgeErrorCode; message: string };

export const isRecord = (v: unknown): v is Record<string, unknown> =>
  typeof v === "object" && v !== null && !Array.isArray(v);

const isText = (v: unknown): v is string => typeof v === "string" && v.length > 0;

/** The envelope, or null when the message must be dropped without a reply. */
export function parseRequest(data: unknown): BridgeRequest | null {
  if (!isRecord(data) || data.aoeBridge !== BRIDGE_VERSION) return null;
  const { id, method, params } = data;
  const validId = (isText(id) && id.length <= 128) || (typeof id === "number" && Number.isFinite(id));
  if (!isText(method)) return null;
  if (!validId && !(id === undefined && method.startsWith("input."))) return null;
  if (params !== undefined && !isRecord(params)) return null;
  return { ...(validId && { id }), method, params: params ?? {} };
}

type Parse = (params: Record<string, unknown>, grants: BridgeGrants) => BridgeCall | null;

// The target must be a session sessions.list returns, so the page needs to read it too.
const TARGET_CAPS = ["session.read", "session.write"];

const isCoord = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v) && v >= 0;

const isFiniteNum = (v: unknown): v is number => typeof v === "number" && Number.isFinite(v);

const isBool = (v: unknown): v is boolean => typeof v === "boolean";

export const isBounded = (v: unknown, min: number, max: number): v is string =>
  typeof v === "string" && v.length >= min && v.length <= max;

const isPhase = (v: unknown): v is "start" | "move" | "end" | "cancel" =>
  v === "start" || v === "move" || v === "end" || v === "cancel";

const isMenuItem = (v: unknown): v is PageMenuItem =>
  isRecord(v) && isText(v.id) && v.id.length <= 128 && isText(v.label) && v.label.length <= 80;

const parseContextMenu: Parse = ({ id, x, y, items }) => {
  if (!isText(id) || !isCoord(x) || !isCoord(y)) return null;
  if (items !== undefined && !(Array.isArray(items) && items.length <= MAX_MENU_ITEMS && items.every(isMenuItem))) {
    return null;
  }
  return { method: "session.contextMenu", sessionId: id, x, y, items: items ?? [] };
};

export const optional = (v: unknown, valid: (v: unknown) => boolean) => v === undefined || valid(v);

export const isCount = (v: unknown): v is number => Number.isSafeInteger(v) && (v as number) >= 0;

const isTab = (v: unknown): v is PageTab =>
  isRecord(v) &&
  isBounded(v.id, 1, 128) &&
  isBounded(v.title, 1, 80) &&
  optional(v.icon, isText) &&
  optional(v.count, isCount) &&
  optional(v.mark, (m) => isRecord(m) && isText(m.icon) && (m.tone === "muted" || m.tone === "warning")) &&
  optional(v.label, (l) => isBounded(l, 0, 200)) &&
  optional(v.iconOnly, isBool) &&
  optional(v.movable, isBool);

const parseHeaderTabs: Parse = ({ tabs, selected }) => {
  // Spread, as `every` skips the holes of a sparse array.
  if (!Array.isArray(tabs) || tabs.length > MAX_TABS || ![...tabs].every(isTab)) return null;
  if (new Set(tabs.map((t) => t.id)).size !== tabs.length) return null;
  if (selected !== null && typeof selected !== "string") return null;
  return { method: "header.tabs", tabs, selected };
};

/** An absolute http(s) URL off `origin`, as its parsed `href`, or null. The parsed form is what gets opened:
 *  `window.open` resolves its argument against the dashboard, so `https:example.org` would otherwise open a
 *  dashboard path. */
const externalWebUrl = (v: unknown, origin: string): string | null => {
  if (!isText(v)) return null;
  try {
    const url = new URL(v);
    const web = url.protocol === "http:" || url.protocol === "https:";
    return web && url.origin !== origin ? url.href : null;
  } catch {
    return null;
  }
};

/** The manifest's rule for a `provider_calls` name. The name becomes a URL segment, which `..` would climb out of. */
const isCallName = (v: unknown): v is string =>
  typeof v === "string" && /^[a-z0-9_.-]+$/.test(v) && v !== "." && v !== "..";

const parseWorkerRequest: Parse = ({ name, params }) =>
  isCallName(name) && (params === undefined || isRecord(params))
    ? { method: "request", name, params: params ?? {} }
    : null;

const parseOpenUrl: Parse = ({ url }, { origin }) => {
  const href = externalWebUrl(url, origin);
  return href ? { method: "openUrl", url: href } : null;
};

const sessionTarget =
  (method: "session.archive" | "session.trash"): Parse =>
  ({ id }) =>
    isText(id) ? { method, sessionId: id } : null;

const parseSpeechStart: Parse = ({ hints = [], send = false }) =>
  // Spread, as `every` skips the holes of a sparse array.
  Array.isArray(hints) &&
  hints.length <= MAX_SPEECH_HINTS &&
  [...hints].every((hint) => isBounded(hint, 0, 200)) &&
  isBool(send)
    ? { method: "speech.start", hints, send }
    : null;

const parseSpeechPlace: Parse = ({ id, strip }) => {
  if (!Number.isSafeInteger(id)) return null;
  const recording = id as number;
  if (strip === null) return { method: "speech.place", recording, strip };
  if (!isRecord(strip)) return null;
  const { x, y, width, height } = strip;
  return isFiniteNum(x) && isFiniteNum(y) && isFiniteNum(width) && isFiniteNum(height)
    ? { method: "speech.place", recording, strip: { x, y, width, height } }
    : null;
};

/** A recording sends the owner's voice to the Speech server, on their key: never in a read-only dashboard. */
const speech = (parse: Parse) => ({ capabilities: ["speech.input"], mutates: true, parse });

const speechTarget = (method: "speech.stop" | "speech.cancel") =>
  speech(({ id }) => (Number.isSafeInteger(id) ? { method, recording: id as number } : null));

const METHODS = new Map<string, { capabilities?: string[]; mutates?: boolean; parse: Parse }>([
  ["ready", { parse: () => ({ method: "ready" }) }],
  ["sessions.list", { capabilities: ["session.read"], parse: () => ({ method: "sessions.list" }) }],
  ["plugins.uiState", { capabilities: ["session.read"], parse: () => ({ method: "plugins.uiState" }) }],
  [
    "action",
    {
      mutates: true,
      parse: ({ method, params, sessionId }) => {
        if (!isText(method) || (params !== undefined && !isRecord(params))) return null;
        if (sessionId !== undefined && !isText(sessionId)) return null;
        return { method: "action", action: method, params: params ?? {}, sessionId };
      },
    },
  ],
  // `mutates`, since the host cannot tell whether a worker's method changes something.
  ["request", { mutates: true, parse: parseWorkerRequest }],
  [
    "openSession",
    {
      parse: ({ id, newTab }) =>
        isText(id) && (newTab === undefined || typeof newTab === "boolean")
          ? { method: "openSession", sessionId: id, newTab: newTab === true }
          : null,
    },
  ],
  // Not `mutates`: opening a link changes nothing in aoe.
  ["openUrl", { capabilities: ["browser_open"], parse: parseOpenUrl }],
  // Not `mutates`: it changes only the header of the dashboard showing the page.
  ["header.tabs", { parse: parseHeaderTabs }],
  // Not `mutates`: a read-only dashboard shows the new version too.
  ["reload", { parse: () => ({ method: "reload" }) }],
  ["session.archive", { capabilities: TARGET_CAPS, mutates: true, parse: sessionTarget("session.archive") }],
  ["session.trash", { capabilities: TARGET_CAPS, mutates: true, parse: sessionTarget("session.trash") }],
  // Not `mutates`: the user picks every action in the host's own menu, which applies the dashboard's modes itself.
  ["session.contextMenu", { capabilities: ["session.read"], parse: parseContextMenu }],
  // Hints. The host applies its own tracker and shortcut table; a page cannot name the action.
  [
    "input.touch",
    {
      parse: ({ phase, x, y, time, roomLeft, roomRight, selection }) =>
        isPhase(phase) &&
        isFiniteNum(x) &&
        isFiniteNum(y) &&
        isFiniteNum(time) &&
        isBool(roomLeft) &&
        isBool(roomRight) &&
        isBool(selection)
          ? { method: "input.touch", phase, x, y, time, roomLeft, roomRight, selection }
          : null,
    },
  ],
  [
    "input.key",
    {
      parse: ({ key, code, meta, ctrl, alt, shift, repeat, typing }) =>
        isBounded(key, 1, 32) &&
        isBounded(code, 0, 32) &&
        isBool(meta) &&
        isBool(ctrl) &&
        isBool(alt) &&
        isBool(shift) &&
        isBool(repeat) &&
        isBool(typing)
          ? { method: "input.key", key, code, meta, ctrl, alt, shift, repeat, typing }
          : null,
    },
  ],
  ["input.focus", { parse: ({ keyboard }) => (isBool(keyboard) ? { method: "input.focus", keyboard } : null) }],
  ["speech.start", speech(parseSpeechStart)],
  ["speech.place", speech(parseSpeechPlace)],
  ["speech.stop", speechTarget("speech.stop")],
  ["speech.cancel", speechTarget("speech.cancel")],
]);

/** Validates params, then gates on the plugin's capabilities and the dashboard mode. */
export function resolveRequest(req: BridgeRequest, grants: BridgeGrants): BridgeResolution {
  const spec = METHODS.get(req.method);
  if (!spec) return { error: "unknown_method", message: `Unknown method ${req.method}.` };
  const call = spec.parse(req.params, grants);
  if (!call) return { error: "invalid_params", message: `Invalid params for ${req.method}.` };
  const missing = spec.capabilities?.find((cap) => !grants.capabilities.includes(cap));
  if (missing) return { error: "capability_denied", message: `${req.method} requires the ${missing} capability.` };
  if (spec.mutates && grants.readOnly) return { error: "read_only", message: "The dashboard is read-only." };
  if (spec.mutates && grants.cityhall) return { error: "cityhall_mode", message: "Not available in CityHall mode." };
  return { call };
}

/** Thrown by a call to reply with `code` rather than `failed`. */
export class BridgeRefusal extends Error {
  readonly code: BridgeErrorCode;
  constructor(code: BridgeErrorCode, message: string) {
    super(message);
    this.code = code;
  }
}

export const bridgeReply = (id: BridgeId, result: unknown) => ({ aoeBridge: BRIDGE_VERSION, id, result });

export const bridgeError = (id: BridgeId, code: BridgeErrorCode, message: string) => ({
  aoeBridge: BRIDGE_VERSION,
  id,
  error: { code, message },
});

export const bridgePush = (
  event: "context" | "theme" | "selection" | "link" | "blur" | "tab" | "tabMoved" | "speech",
  data: unknown,
) => ({
  aoeBridge: BRIDGE_VERSION,
  event,
  data,
});

export const themePayload = (theme: ResolvedTheme) => ({
  appearance: theme.appearance,
  cssVars: { ...theme.web.cssVars, ...theme.terminal.cssVars },
});
