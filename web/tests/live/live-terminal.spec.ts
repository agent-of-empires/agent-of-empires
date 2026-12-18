// The live terminal view against a real server and tmux: resize, scrollback, size ownership, HTTP sends.

import { spawnSync } from "node:child_process";
import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";
import { randomUUID } from "node:crypto";
import { devices, type Page } from "@playwright/test";
import { test, expect, type ServeHandle, type ServeOptions } from "../helpers/liveTest";
import { seedSessionViaAoeAdd, waitForSessions } from "../helpers/aoeServe";
import { clickSidebarSession, openMobileSidebar } from "../helpers/sidebar";

test.use({ ...devices["iPhone 13"] });

const serveAgent = (spawnServe: (opts?: ServeOptions) => Promise<ServeHandle>, title: string, agentScript: string) =>
  spawnServe({ seedFn: seedSessionViaAoeAdd({ title, agentScript }) });

async function openLiveSession(page: Page, serve: ServeHandle, title: string, query = "") {
  await page.goto(`${serve.baseUrl}/${query}`);
  await openMobileSidebar(page);
  await clickSidebarSession(page, title);
  await page.locator("[data-live-terminal]").first().waitFor({ state: "visible", timeout: 15_000 });
}

test.describe("grid transport", () => {
  test("a resize keeps the live grid and its OSC 52 forwarding", async ({ page, context, spawnServe }) => {
    test.setTimeout(90_000);
    const marker = `POST_RESEED_${randomUUID().slice(0, 8)}`;
    // Prints the marker and an OSC 52 copy only after the first input byte.
    const serve = await serveAgent(
      spawnServe,
      "clipboard-fallback",
      `#!/bin/bash
printf 'CLIPBOARD_READY\\n'
IFS= read -r -n 1 _
printf '\\n${marker}\\n'
printf '\\e]52;c;YWZ0ZXItcmVzaXpl\\a'
while true; do sleep 1; done
`,
    );
    const session = (await waitForSessions(serve.baseUrl)).find((s) => s.title === "clipboard-fallback");
    if (!session) throw new Error("clipboard fixture session was not seeded");
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const socketUrl = new URL(`/sessions/${session.id}/live-ws`, serve.baseUrl);
    socketUrl.protocol = socketUrl.protocol === "https:" ? "wss:" : "ws:";

    type ResizeWindow = typeof window & {
      __liveResize: {
        socket?: WebSocket;
        send: WebSocket["send"];
        connections: number;
        events: Array<{ type: "transport"; grid: boolean } | { type: "close"; code: number }>;
      };
    };
    // Journal the pinned socket and drop client resizes so only the explicit one below applies.
    await page.addInitScript((socketUrl) => {
      const original = WebSocket.prototype.send;
      const state: ResizeWindow["__liveResize"] = { send: original, connections: 0, events: [] };
      (window as ResizeWindow).__liveResize = state;
      const sockets = new WeakSet<WebSocket>();
      const desc = Object.getOwnPropertyDescriptor(WebSocket.prototype, "onmessage")!;
      Object.defineProperty(WebSocket.prototype, "onmessage", {
        configurable: true,
        get() {
          return desc.get!.call(this) as unknown;
        },
        set(this: WebSocket, handler: ((ev: MessageEvent) => void) | null) {
          if (this.url === socketUrl && handler && !sockets.has(this)) {
            sockets.add(this);
            state.connections += 1;
            state.socket ??= this;
            this.addEventListener("close", (event) => state.events.push({ type: "close", code: event.code }));
            this.addEventListener("message", (event) => {
              if (typeof event.data !== "string") return;
              const message = JSON.parse(event.data) as { type?: string; grid: boolean };
              if (message.type === "transport") state.events.push({ type: "transport", grid: message.grid });
            });
          }
          desc.set!.call(this, handler);
        },
      });
      WebSocket.prototype.send = function (data: Parameters<WebSocket["send"]>[0]) {
        if (this.url === socketUrl && typeof data === "string") {
          try {
            if ((JSON.parse(data) as { type?: string }).type === "resize") return;
          } catch {
            // Non-JSON text frames pass through.
          }
        }
        return original.call(this, data);
      };
    }, socketUrl.href);

    const paneGeometry = () => {
      const result = spawnSync(
        "tmux",
        ["-S", serve.tmuxSocket, "list-panes", "-a", "-F", "#{pane_width} #{pane_height}"],
        { env: serve.env, encoding: "utf8" },
      );
      const [cols, rows] = result.stdout.trim().split(/\s+/).map(Number);
      return result.status === 0 && cols && rows ? { cols, rows } : undefined;
    };

    await openLiveSession(page, serve, "clipboard-fallback", "?livedebug=1");
    const terminal = page.locator('[data-term="agent"] [data-live-terminal]');
    await expect(terminal.locator("[data-live-content]")).toContainText("CLIPBOARD_READY", { timeout: 30_000 });
    await expect
      .poll(() => page.evaluate(() => (window as ResizeWindow).__liveResize.events[0]), { timeout: 30_000 })
      .toEqual({ type: "transport", grid: true });
    await page.evaluate(() => navigator.clipboard.writeText(""));
    let geometry: { cols: number; rows: number } | undefined;
    await expect
      .poll(() => (geometry = paneGeometry() ?? geometry), {
        timeout: 15_000,
        message: "isolated tmux pane exposed its geometry",
      })
      .toBeDefined();
    const resized = { cols: geometry!.cols + 1, rows: geometry!.rows + 1 };
    await page.evaluate(({ cols, rows }) => {
      const { socket, send } = (window as ResizeWindow).__liveResize;
      if (!socket || socket.readyState !== WebSocket.OPEN) throw new Error("pinned live WebSocket is not open");
      send.call(socket, JSON.stringify({ type: "resize", cols, rows }));
    }, resized);
    await expect
      .poll(paneGeometry, { timeout: 15_000, message: "tmux applied both resize dimensions" })
      .toEqual(resized);
    // rows comes from the received frame, unlike the client's render column count.
    await expect(terminal.locator("[data-live-debug]")).toContainText(new RegExp(`\\brows=${resized.rows}\\b`), {
      timeout: 30_000,
    });
    await terminal.click();
    await page.keyboard.type("c");
    await expect
      .poll(
        () =>
          terminal.evaluate((root) => ({
            rows: Number(/\brows=(\d+)\b/.exec(root.querySelector("[data-live-debug]")?.textContent ?? "")?.[1]),
            output: root.querySelector("[data-live-content]")?.textContent ?? "",
          })),
        { timeout: 30_000, message: "the resized frame rendered output caused by the later input" },
      )
      .toEqual({ rows: resized.rows, output: expect.stringContaining(marker) });
    await expect
      .poll(() => page.evaluate(() => navigator.clipboard.readText()), {
        timeout: 30_000,
        message: "OSC 52 emitted after the resize reached the same viewer",
      })
      .toBe("after-resize");
    const journal = await page.evaluate(() => {
      const { socket, connections, events } = (window as ResizeWindow).__liveResize;
      return { connections, events, open: socket?.readyState === WebSocket.OPEN };
    });
    expect(journal.connections, "no replacement viewer before the post-resize output and clipboard").toBe(1);
    expect(journal.open, "the pinned viewer is still open").toBe(true);
    expect(
      journal.events.filter((event) => event.type !== "transport" || !event.grid),
      "no close or transient fallback from the initial grid announcement through the witness",
    ).toEqual([]);
  });
});

test("scrollback remains available through the web capture limit", async ({ page, spawnServe }) => {
  test.setTimeout(90_000);
  // 2,500 lines exceed the VT seed cache (2,000) but not the advertised 4,000-line capture.
  const serve = await spawnServe({
    seedFn: seedSessionViaAoeAdd({
      title: "scrollback-test",
      agentScript: `#!/bin/bash\nfor i in $(seq 1 2500); do echo "scrollline $i"; done\necho "PROMPT_READY"\nwhile true; do sleep 1; done\n`,
      prepare: (_dir, env) => {
        // Raise the history limit on the pinned socket before the agent pane exists.
        for (const args of [
          ["new-session", "-d", "-s", "history-bootstrap", "sleep 30"],
          ["set-option", "-g", "history-limit", "4000"],
        ]) {
          const res = spawnSync("tmux", ["-S", env.AOE_TMUX_SOCKET!, ...args], { env });
          if (res.status !== 0) throw new Error(String(res.stderr));
        }
      },
    }),
  });
  await openLiveSession(page, serve, "scrollback-test");
  await page
    .locator("[data-live-content]")
    .filter({ hasText: "PROMPT_READY" })
    .waitFor({ state: "attached", timeout: 30_000 });
  const scroller = page.locator("[data-live-terminal] > div").first();
  // More than one screenful is already loaded above the live edge.
  await expect
    .poll(() =>
      scroller.evaluate((el) => {
        const rows = Array.from(el.querySelectorAll("[data-live-content] > div")) as HTMLElement[];
        const h = rows.length >= 2 ? rows[rows.length - 1]!.getBoundingClientRect().height : 16;
        const nums = rows.flatMap((r) => {
          const n = /scrollline (\d+)/.exec(r.textContent ?? "")?.[1];
          return n ? [Number(n)] : [];
        });
        return nums.length > 0 && Math.max(...nums) - Math.min(...nums) > Math.round(el.clientHeight / h);
      }),
    )
    .toBe(true);

  // The oldest 500 lines must come from tmux via the capture fallback.
  await scroller.evaluate((el) => {
    el.scrollTop = 0;
    el.dispatchEvent(new Event("scroll"));
  });
  await expect
    .poll(
      () =>
        scroller.evaluate((el) => {
          const top = el.scrollTop;
          const bottom = top + el.clientHeight;
          return Array.from(el.querySelectorAll("[data-live-content] > div"))
            .filter((row): row is HTMLElement => row instanceof HTMLElement)
            .filter((row) => row.offsetTop >= top && row.offsetTop < bottom)
            .map((row) => row.textContent ?? "")
            .join("|");
        }),
      { timeout: 10_000 },
    )
    .toContain("scrollline 1");
});

test.describe("size ownership", () => {
  const PROMPT = "READY>";
  // Scrollback, then a parked prompt redrawn with a bare CR on SIGWINCH like a real agent.
  const PROMPTBOX = `#!/bin/bash
for i in $(seq 1 30); do echo "line-$i"; done
printf '${PROMPT} '
trap "printf '\\r${PROMPT} '" WINCH
while true; do sleep 1; done
`;
  const ON_PROMPT = { promptRows: 1, cursor: "on the prompt row" };

  async function openPhones(browser: import("@playwright/test").Browser, serve: ServeHandle) {
    const ctxA = await browser.newContext({ ...devices["iPhone 13"] });
    const ctxB = await browser.newContext({ ...devices["iPhone 13"], viewport: { width: 360, height: 740 } });
    const open = async (page: Page) => {
      await openLiveSession(page, serve, "takeover-test");
      await expect.poll(() => page.locator("[data-live-content]").innerText(), { timeout: 15_000 }).toContain(PROMPT);
    };
    return { ctxA, ctxB, a: await ctxA.newPage(), b: await ctxB.newPage(), open };
  }

  /**
   * Prompt row count plus the cursor's offset from it, phrased so a mismatch reports the offset. The WINCH redraw
   * never adds a newline, so a second prompt row means the grid put the cursor on a row the pane never had (#3824).
   */
  const promptAlignment = (page: Page) =>
    page.evaluate((prompt) => {
      const content = document.querySelector("[data-live-content]");
      const cursor = document.querySelector("[data-live-cursor]");
      if (!content || !cursor) return { promptRows: -1, cursor: "no live content" };
      const promptRows = Array.from(content.children).filter(
        (el) => !el.hasAttribute("data-live-cursor") && (el.textContent ?? "").includes(prompt),
      );
      if (!promptRows[0]) return { promptRows: 0, cursor: "no prompt row" };
      const rect = promptRows[0].getBoundingClientRect();
      const delta = cursor.getBoundingClientRect().top - rect.top;
      const offBy = rect.height > 0 ? Math.round(delta / rect.height) : Number.NaN;
      return {
        promptRows: promptRows.length,
        cursor: Math.abs(delta) < 2 ? "on the prompt row" : `${offBy} rows off (${delta.toFixed(1)}px)`,
      };
    }, PROMPT);

  // The docked strip's Take control; the strip goes away once this tab has control.
  async function takeOver(page: Page) {
    const button = page.locator("[data-live-take-control]");
    await button.waitFor({ state: "visible", timeout: 10_000 });
    await button.click();
    await button.waitFor({ state: "detached", timeout: 10_000 });
  }

  test("released lock auto-reclaims without another take-over tap", async ({ browser, spawnServe }) => {
    test.setTimeout(120_000);
    const serve = await serveAgent(spawnServe, "takeover-test", PROMPTBOX);
    const { ctxA, ctxB, a, b, open } = await openPhones(browser, serve);
    try {
      await open(a);
      await expect(a.locator("[data-live-take-control]")).toHaveCount(0);
      await open(b);
      await takeOver(b);
      await a.locator("[data-live-take-control]").waitFor({ state: "visible", timeout: 10_000 });
      // A visible demoted viewer reclaims the vacant lock on its own.
      await ctxB.close();
      await a.locator("[data-live-take-control]").waitFor({ state: "detached", timeout: 15_000 });
      await expect.poll(() => promptAlignment(a), { timeout: 10_000 }).toEqual(ON_PROMPT);
    } finally {
      await ctxA.close();
      await ctxB.close().catch(() => {});
    }
  });
});

test("HTTP sends normalize trailing breaks after paste delimiters without losing internal content", async ({
  spawnServe,
}) => {
  const serve = await serveAgent(
    spawnServe,
    "http-byte-capture",
    `#!/bin/bash
set -e
stty raw -echo
printf '\\e[?2004l'
exec python3 -u -c 'import os
f = open(os.path.join(os.environ["HOME"], "received.bin"), "ab", buffering=0)
open(os.path.join(os.environ["HOME"], "ready"), "w").close()
while True:
 b = os.read(0, 1)
 if not b: break
 f.write(b)
'
`,
  );
  for (const tool of ["tmux", "stty", "python3"]) {
    const result = spawnSync("bash", ["-c", 'command -v "$1"', "bash", tool], {
      env: serve.env,
      encoding: "utf8",
      timeout: 5_000,
    });
    expect(result.error, tool).toBeUndefined();
    expect(result.status, `required terminal capture tool: ${tool}`).toBe(0);
  }
  const session = (await waitForSessions(serve.baseUrl)).find((s) => s.title === "http-byte-capture");
  if (!session) throw new Error("HTTP capture session was not seeded");
  const ensured = await fetch(`${serve.baseUrl}/api/sessions/${session.id}/ensure`, { method: "POST" });
  expect(ensured.status).toBe(200);
  await ensured.body?.cancel();
  await expect.poll(() => existsSync(join(serve.home, "ready")), { timeout: 15_000 }).toBe(true);

  const tmux = (...args: string[]) => {
    const result = spawnSync("tmux", ["-S", serve.tmuxSocket, ...args], {
      env: serve.env,
      encoding: "utf8",
      timeout: 5_000,
    });
    expect(result.error).toBeUndefined();
    expect(result.status, result.stderr).toBe(0);
    return result.stdout;
  };
  const name = `${serve.tmuxPrefix}http-byte-capture_${session.id.slice(0, 8)}`;
  const panes = tmux("list-panes", "-a", "-F", "#{session_name} #{window_index} #{pane_id}")
    .trim()
    .split("\n")
    .map((line) => line.split(" "))
    .filter(([sessionName, window]) => sessionName === name && window === "0");
  expect(panes).toHaveLength(1);
  const pane = panes[0][2];
  const P = "0123456789abcdef";
  const cases = [
    { label: "control", message: P, bytes: P + "\r", status: 200 },
    { label: "LF", message: P + "\n", bytes: P + "\r", status: 200 },
    { label: "CRLF", message: P + "\r\n", bytes: P + "\r", status: 200 },
    { label: "delimiters", message: "\x1b[200~" + P + "\n\x1b[201~", bytes: P + "\r", status: 200 },
    { label: "internal breaks", message: P + "\nX\rY\r\n", bytes: P + "\rX\rY\r", status: 200 },
    { label: "spaces", message: P + " \t\n", bytes: P + " \t\r", status: 200 },
    { label: "only breaks", message: "\x1b[200~\r\n\n\x1b[201~", bytes: "", status: 400 },
  ];
  const file = join(serve.home, "received.bin");
  let expected = Buffer.alloc(0);
  for (const [index, { label, message, bytes, status }] of cases.entries()) {
    const response = await fetch(`${serve.baseUrl}/api/sessions/${session.id}/send`, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ message, revive: false }),
    });
    expect(response.status, label).toBe(status);
    expect(await response.json(), label).toEqual(status === 200 ? { sent: true } : { error: "message_empty" });
    // The new sentinel is consumed only after all bytes from this response's send.
    tmux("send-keys", "-t", pane, "-H", "1e");
    await expect
      .poll(() => readFileSync(file).filter((byte) => byte === 0x1e).length, { timeout: 10_000, message: label })
      .toBe(index + 1);
    expected = Buffer.concat([expected, Buffer.from(bytes), Buffer.from([0x1e])]);
    expect(readFileSync(file), label).toEqual(expected);
  }
});
