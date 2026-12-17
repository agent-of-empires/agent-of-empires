import { expect, type Page } from "@playwright/test";
import type { LiveClientMessage, LiveServerMessage } from "../../src/lib/generated/liveWire";
import { RUNTIME_PROTOCOL_VERSION } from "../../src/lib/generated/runtimeProtocol";
import { sessionResponse } from "./sessions";

export interface MockHandle {
  wsMessages: Buffer[];
  /** Everything sent on the live-ws route, input bytes and JSON control. */
  liveMessages: Buffer[];
  liveInput: Buffer[];
  waitForLiveReady: () => Promise<void>;
  /** Switch to explicit frames and await the real reducer's debug frame counter. */
  pushLiveFrame: (frame: LiveFrameFields) => Promise<void>;
  pushLiveClipboard: (text: string) => void;
}

type LiveFrameMessage = Extract<LiveServerMessage, { type: "frame" }>;
type LiveFrameDefaults = Pick<LiveFrameMessage, "cursor" | "altScreen" | "mouse" | "mouseSgr" | "pane0">;
type LiveFrameFields = Omit<LiveFrameMessage, "type" | "seq" | keyof LiveFrameDefaults> & Partial<LiveFrameDefaults>;

/** `history` numbered scrollback lines, then a `rows`-tall screen with a prompt on its first line. */
export function makeLiveFrame(
  opts: { rows?: number; history?: number; window?: number; line?: (i: number) => string } = {},
) {
  const rows = opts.rows ?? 24;
  const history = opts.history ?? 0;
  const window = Math.min(opts.window ?? rows, rows + history);
  const fetchedHistory = Math.max(0, window - rows);
  const line = opts.line ?? ((i: number) => `history line ${String(i).padStart(3, "0")} lorem ipsum`);
  const lines: string[] = [];
  for (let i = history - fetchedHistory + 1; i <= history; i++) {
    lines.push(line(i));
  }
  lines.push("$ ready");
  for (let i = 1; i < rows; i++) lines.push("");
  return {
    content: lines.join("\n") + "\n",
    rows,
    history,
    cursor: { x: 8, y: 0 },
  };
}

function liveFrameMessage(seq: number, frame: LiveFrameFields): LiveServerMessage {
  return {
    ...frame,
    type: "frame",
    seq,
    cursor: frame.cursor ?? null,
    altScreen: frame.altScreen ?? false,
    mouse: frame.mouse ?? false,
    mouseSgr: frame.mouseSgr ?? false,
    pane0: frame.pane0 ?? null,
  };
}

export async function mockTerminalApis(
  page: Page,
  opts: {
    liveHistory?: number;
    /** History line text by 1-based line number; defaults to a short line that never wraps. */
    liveHistoryLine?: (i: number) => string;
    delayLiveWindowShrinkMs?: number;
    tool?: string;
    extraSessions?: Array<{ id: string; title: string }>;
    /** Extra SessionResponse fields merged over the primary session's defaults. */
    sessionFields?: Record<string, unknown>;
    pendingPaste?: boolean;
    onLiveMessage?: (url: string, message: Buffer) => void;
    /** Another window holds control until an explicit `claim`; `owner` is #5543's kind, absent when unknown. */
    viewOnly?: { owner?: "tui" | "web"; transportReason?: "pipe_owned" };
  } = {},
): Promise<MockHandle> {
  await page.addInitScript(() => {
    const url = new URL(location.href);
    url.searchParams.set("livedebug", "1");
    history.replaceState(null, "", url);
  });
  const liveSockets: Array<{ send: (message: LiveServerMessage) => void; frames: number }> = [];
  let customFrames = false;
  const consumedFrames = () =>
    page
      .locator("[data-live-debug]")
      .first()
      .textContent()
      .then((text) => Number(text?.match(/ frames=(\d+)/)?.[1] ?? 0));
  const handle: MockHandle = {
    wsMessages: [],
    liveMessages: [],
    liveInput: [],
    waitForLiveReady: async () => {
      await page.evaluate(() => document.fonts.ready.then(() => undefined));
      await expect(page.locator("[data-live-content]").first()).toContainText("$ ready");
      await expect.poll(() => handle.liveMessages.some((m) => m.toString().includes('"type":"resize"'))).toBe(true);
      await expect.poll(async () => (await consumedFrames()) >= (liveSockets.at(-1)?.frames ?? Infinity)).toBe(true);
    },
    pushLiveFrame: async (frame) => {
      customFrames = true;
      for (const ws of liveSockets) {
        try {
          ws.send(liveFrameMessage(ws.frames + 1, frame));
          ws.frames++;
        } catch {
          // closed socket at test teardown; ignore
        }
      }
      const expected = liveSockets.at(-1)?.frames;
      expect(expected, "a live socket must be connected before publishing").toBeDefined();
      await expect.poll(consumedFrames).toBe(expected);
    },
    pushLiveClipboard: (text) => {
      for (const ws of liveSockets) {
        try {
          ws.send({ type: "clipboard", text });
        } catch {
          // closed socket at test teardown; ignore
        }
      }
    },
  };
  await page.route("**/api/login/status*", (r) => r.fulfill({ json: { required: false, authenticated: true } }));
  await page.route(/\/api\/sessions(\?.*)?$/, (r) => {
    if (r.request().method() === "POST") return r.fulfill({ status: 400 });
    return r.fulfill({
      headers: { "aoe-runtime-epoch": "mock-runtime", "aoe-runtime-revision": "1" },
      json: {
        sessions: [
          sessionResponse({
            id: "pinch-test",
            tool: opts.tool ?? "claude",
            status: "Running",
            ...opts.sessionFields,
          }),
          ...(opts.extraSessions ?? []).map((session) =>
            sessionResponse({ ...session, tool: opts.tool ?? "claude", status: "Running" }),
          ),
        ],
        workspace_ordering: [],
      },
    });
  });
  await page.route("**/api/sessions/*/ensure", (r) => r.fulfill({ json: { ok: true } }));
  if (opts.pendingPaste) {
    let release: (() => void) | null = null;
    const gate = new Promise<void>((resolve) => {
      release = resolve;
    });
    await page.exposeFunction("releasePasteImage", () => release?.());
    await page.route("**/api/sessions/*/paste-image", async (r) => {
      await gate;
      await r.fulfill({ json: { path: "/tmp/paste/shot.png" } });
    });
  }
  await page.route("**/api/sessions/*/terminal*", (r) => r.fulfill({ status: 200, body: "" }));
  await page.route("**/api/sessions/*/acp/files", (r) => r.fulfill({ json: { files: [] } }));
  await page.route("**/api/sessions/*/container-terminal*", (r) => r.fulfill({ status: 200, body: "" }));
  await page.route("**/api/sessions/*/diff/files", (r) =>
    r.fulfill({ json: { files: [], per_repo_bases: [], warning: null } }),
  );
  for (const path of ["settings", "themes", "agents", "profiles", "groups", "devices", "docker/status", "about"]) {
    await page.route(`**/api/${path}`, (r) =>
      r.fulfill({ json: path === "about" ? { profile: "default" } : path === "docker/status" ? {} : [] }),
    );
  }
  await page.routeWebSocket(/\/sessions\/.*\/(ws|container-ws)$/, (ws) => {
    ws.onMessage((msg) => {
      if (Buffer.isBuffer(msg)) handle.wsMessages.push(msg);
      else handle.wsMessages.push(Buffer.from(msg));
    });
    setTimeout(() => {
      try {
        ws.send(Buffer.from("$ "));
      } catch {
        // ws may have been closed while the test ended — safe to ignore
      }
    }, 50);
  });
  // Registered after the generic ws route so it wins for the ACP socket.
  await page.routeWebSocket(/\/sessions\/[^/]+\/acp\/ws/, (ws) => {
    ws.send(JSON.stringify({ kind: "protocol", version: RUNTIME_PROTOCOL_VERSION }));
  });
  // Replies to resize and window messages with a sized frame, like src/server/live_ws.rs.
  await page.routeWebSocket(/\/sessions\/.*\/live-ws(\?.*)?$/, (ws) => {
    const send = (message: LiveServerMessage) => ws.send(JSON.stringify(message));
    const socket = { send, frames: 0 };
    liveSockets.push(socket);
    let owned = !opts.viewOnly;
    // `owner` arrives with #5543, ahead of the generated wire type.
    const sendOwner = () =>
      ws.send(
        JSON.stringify({ type: "size_owner", is_owner: owned, ...(owned ? {} : { owner: opts.viewOnly?.owner }) }),
      );
    if (opts.viewOnly?.transportReason) send({ type: "transport", grid: false, reason: opts.viewOnly.transportReason });
    let rows = 24;
    let window = 24;
    const history = opts.liveHistory ?? 120;
    const reply = (responseRows = rows, responseWindow = window) => {
      if (customFrames) return;
      try {
        send(
          liveFrameMessage(
            socket.frames + 1,
            makeLiveFrame({ rows: responseRows, history, window: responseWindow, line: opts.liveHistoryLine }),
          ),
        );
        socket.frames++;
      } catch {
        // closed socket at test teardown; ignore
      }
    };
    ws.onMessage((msg) => {
      const message = Buffer.isBuffer(msg) ? msg : Buffer.from(msg);
      handle.liveMessages.push(message);
      opts.onLiveMessage?.(ws.url(), message);
      if (Buffer.isBuffer(msg)) {
        handle.liveInput.push(msg);
        return;
      }
      try {
        const control = JSON.parse(String(msg)) as LiveClientMessage;
        if (control.type === "paste" && control.request_id !== undefined) {
          send({ type: "paste_result", request_id: control.request_id, result: owned ? "delivered" : "refused" });
        } else if (control.type === "claim_if_vacant") {
          sendOwner();
        } else if (control.type === "claim") {
          owned = true;
          sendOwner();
        } else if (control.type === "resize" && control.rows) {
          // A view-only socket draws the owner's grid; only the owner's resize takes.
          if (owned) {
            rows = control.rows;
            window = Math.max(window, rows);
          }
          sendOwner();
          reply();
        } else if (control.type === "window" && control.lines) {
          const shrinking = control.lines < window;
          window = control.lines;
          if (shrinking && opts.delayLiveWindowShrinkMs) {
            const responseRows = rows;
            const responseWindow = window;
            setTimeout(() => reply(responseRows, responseWindow), opts.delayLiveWindowShrinkMs);
          } else {
            reply();
          }
        }
      } catch {
        // non-JSON text; ignore
      }
    });
    reply();
  });
  return handle;
}

// Spy on WebSocket construction and localStorage writes before app scripts run, so tests can prove a change did
// not reopen the PTY or write storage.
export async function installTerminalSpies(page: Page) {
  await page.addInitScript(() => {
    const Orig = window.WebSocket;
    (window as unknown as { __WS_COUNT__: number }).__WS_COUNT__ = 0;
    window.WebSocket = class extends Orig {
      constructor(url: string | URL, protocols?: string | string[]) {
        super(url, protocols);
        (window as unknown as { __WS_COUNT__: number }).__WS_COUNT__ += 1;
      }
    } as typeof WebSocket;

    (window as unknown as { __LS_WRITES__: string[] }).__LS_WRITES__ = [];
    const origSetItem = Storage.prototype.setItem;
    Storage.prototype.setItem = function (key: string, value: string) {
      (window as unknown as { __LS_WRITES__: string[] }).__LS_WRITES__.push(`${key}=${value}`);
      return origSetItem.call(this, key, value);
    };
  });
}

export function readFontSize(page: Page, which: "mobile" | "desktop") {
  return page.evaluate((which) => {
    const raw = localStorage.getItem("aoe-web-settings");
    if (!raw) return null;
    const parsed = JSON.parse(raw);
    return which === "mobile" ? parsed.mobileFontSize : parsed.desktopFontSize;
  }, which);
}

export async function seedSettings(
  page: Page,
  settings: {
    mobileFontSize?: number;
    desktopFontSize?: number;
    autoOpenKeyboard?: boolean;
    persistentTerminals?: boolean;
    mobileToolbarKeys?: string[];
    showArrowJoystick?: boolean;
    showForwardScrollbar?: boolean;
    terminalFontFamily?: string;
  },
) {
  await page.evaluate((settings) => {
    localStorage.setItem(
      "aoe-web-settings",
      JSON.stringify({
        mobileFontSize: 8,
        desktopFontSize: 14,
        autoOpenKeyboard: true,
        ...settings,
      }),
    );
  }, settings);
}

// page.touchscreen is single-finger, so build raw Touch objects for two-finger gestures.
export async function fireTouches(
  page: Page,
  type: "touchstart" | "touchmove" | "touchend" | "touchcancel",
  points: { x: number; y: number }[],
) {
  await page.evaluate(
    ({ type, points }) => {
      const target = document.querySelector<HTMLElement>("[data-live-terminal] > div, .xterm");
      if (!target) throw new Error("no terminal surface mounted");
      const rect = target.getBoundingClientRect();
      const touches = points.map((p, i) => {
        const clientX = rect.left + p.x;
        const clientY = rect.top + p.y;
        return new Touch({
          identifier: i,
          target,
          clientX,
          clientY,
          pageX: clientX,
          pageY: clientY,
          screenX: clientX,
          screenY: clientY,
          radiusX: 2,
          radiusY: 2,
          rotationAngle: 0,
          force: 1,
        });
      });
      const lifted = type === "touchend" || type === "touchcancel";
      const ev = new TouchEvent(type, {
        bubbles: true,
        cancelable: true,
        touches: lifted ? [] : touches,
        targetTouches: lifted ? [] : touches,
        changedTouches: touches,
      });
      target.dispatchEvent(ev);
    },
    { type, points },
  );
}
