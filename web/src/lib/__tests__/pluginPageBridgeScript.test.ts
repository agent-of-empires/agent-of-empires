// @vitest-environment jsdom

import { readFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { afterEach, describe, expect, it } from "vitest";
import { SHORTCUTS, matchShortcut, type ShortcutDef } from "../shortcuts";

const script = readFileSync(
  resolve(dirname(fileURLToPath(import.meta.url)), "../../../public/plugin-page-bridge.js"),
  "utf8",
);

interface PageWindow extends Window {
  aoePageBridge: { attach(port: MessagePort): void };
  aoeGesture: { claim(event?: Event): void };
  __port1?: MessagePort;
  __port2?: MessagePort;
}

function openPage() {
  const iframe = document.createElement("iframe");
  document.body.appendChild(iframe);
  const win = iframe.contentWindow as PageWindow;
  const doc = iframe.contentDocument!;
  // Vitest installs MessageChannel on the top window only. jsdom's postMessage
  // also drops the transfer list, so the harness keeps port2 itself.
  win.MessageChannel = window.MessageChannel;
  const realParent = win.parent;
  win.eval(script);
  return { iframe, win, doc, realParent };
}

function macOf(win: Window) {
  return /Mac|iPhone|iPad|iPod/.test(win.navigator.platform || "");
}

// The bridge posts a key on a later task. The port may deliver that on the task after.
async function flush() {
  await new Promise((resolve) => setTimeout(resolve, 0));
  await new Promise((resolve) => setTimeout(resolve, 0));
}

function listen(port: MessagePort) {
  const posts: Array<{ method?: string; params?: Record<string, unknown>; event?: string }> = [];
  port.addEventListener("message", (event) => posts.push(event.data));
  port.start();
  return posts;
}

async function connect(win: PageWindow, transferred: "port1" | "port2" = "port2") {
  win.eval(`
    const channel = new MessageChannel();
    window.__port1 = channel.port1;
    window.__port2 = channel.port2;
    parent.postMessage({ aoeBridge: 1, id: 1, method: "ready", params: { nonce: "n" } }, "*", [channel.${transferred}]);
  `);
  await flush();
  const port = win[`__${transferred}`];
  if (!port) throw new Error("ready did not open a port");
  return { port, posts: listen(port) };
}

function touch(win: Window, type: string, el: Element, x: number, y: number) {
  const event = new win.Event(type, { bubbles: true, cancelable: true });
  const point = [{ clientX: x, clientY: y, target: el }];
  const lifted = type === "touchend" || type === "touchcancel";
  Object.defineProperty(event, "touches", { value: lifted ? [] : point });
  Object.defineProperty(event, "changedTouches", { value: point });
  el.dispatchEvent(event);
  return event;
}

function key(win: Window, target: EventTarget, init: KeyboardEventInit) {
  const event = new win.KeyboardEvent("keydown", { bubbles: true, cancelable: true, composed: true, ...init });
  target.dispatchEvent(event);
  return event;
}

function initFor(trigger: ShortcutDef["trigger"], mac: boolean): KeyboardEventInit {
  const mod = trigger.mod ? (mac ? { metaKey: true } : { ctrlKey: true }) : {};
  const key =
    trigger.key ??
    (trigger.code === "KeyB" ? "b" : trigger.code === "KeyN" ? "N" : trigger.code === "Backquote" ? "`" : "");
  return {
    key,
    code: trigger.code ?? "",
    shiftKey: trigger.shift ?? false,
    altKey: trigger.alt ?? false,
    metaKey: trigger.meta ?? mod.metaKey ?? false,
    ctrlKey: trigger.ctrl ?? mod.ctrlKey ?? false,
  };
}

afterEach(() => {
  document.body.innerHTML = "";
});

describe("plugin-page-bridge.js", () => {
  it.each(["port1", "port2"] as const)("captures a ready that transfers %s", async (transferred) => {
    const { win } = openPage();
    expect(win.eval("new MessageChannel() instanceof MessageChannel")).toBe(true);
    const { posts } = await connect(win, transferred);
    const start = touch(win, "touchstart", win.document.body, 40, 20);
    await flush();
    expect(posts.at(-1)).toMatchObject({
      method: "input.touch",
      params: { phase: "start", x: 40, y: 20, time: start.timeStamp },
    });
    expect(posts.some((message) => message.method === "ready")).toBe(false);
  });

  it("gives the page its own MessageChannel back once connected, so later channels are not held", async () => {
    const { win } = openPage();
    expect(win.MessageChannel).not.toBe(window.MessageChannel);
    await connect(win);
    expect(win.MessageChannel).toBe(window.MessageChannel);
  });

  it("attach uses a port the page opened first", async () => {
    const { win, realParent } = openPage();
    win.eval(`
      const channel = new MessageChannel();
      window.__port1 = channel.port1;
      window.__port2 = channel.port2;
    `);
    const posts = listen(win.__port2!);
    win.aoePageBridge.attach(win.__port1!);
    expect(new win.MessageEvent("message", { source: realParent }).source).toBe(win.parent);
    touch(win, "touchstart", win.document.body, 12, 8);
    await flush();
    expect(posts.at(-1)).toMatchObject({ method: "input.touch" });
    // An id would draw a reply into the page's own handler, where it could match a pending request.
    expect(posts.at(-1)).not.toHaveProperty("id");
  });

  it("sends scroll room, and drops an opt-out and a claim", async () => {
    const { win, doc } = openPage();
    const { posts } = await connect(win);
    const scroller = doc.createElement("div");
    scroller.style.overflowX = "scroll";
    Object.defineProperties(scroller, {
      scrollWidth: { value: 600 },
      clientWidth: { value: 200 },
      scrollLeft: { value: 20 },
    });
    const child = doc.createElement("span");
    scroller.appendChild(child);
    doc.body.appendChild(scroller);
    touch(win, "touchstart", child, 30, 10);
    await flush();
    expect(posts.at(-1)).toMatchObject({
      method: "input.touch",
      params: { phase: "start", roomLeft: true, roomRight: true },
    });

    const blocked = doc.createElement("div");
    blocked.setAttribute("data-aoe-gesture", "off");
    const inner = doc.createElement("span");
    blocked.appendChild(inner);
    doc.body.appendChild(blocked);
    const before = posts.length;
    touch(win, "touchstart", inner, 30, 10);
    touch(win, "touchmove", inner, 90, 10);
    await flush();
    expect(posts.length).toBe(before);

    const claimed = doc.createElement("div");
    claimed.addEventListener("touchstart", (event) => win.aoeGesture.claim(event));
    doc.body.appendChild(claimed);
    touch(win, "touchstart", claimed, 30, 10);
    await flush();
    expect(posts.length).toBe(before);
  });

  it("forwards the host shortcut table and nothing else", async () => {
    const { win, doc } = openPage();
    const { posts } = await connect(win);
    const mac = macOf(win);
    const input = doc.createElement("input");
    doc.body.appendChild(input);
    for (const shortcut of SHORTCUTS) {
      if (shortcut.trigger.scope === "sessionInput") continue;
      const target = shortcut.trigger.scope === "textless" ? doc.body : input;
      const init = initFor(shortcut.trigger, mac);
      const before = posts.length;
      const event = key(win, target, init);
      await flush();
      const matched = matchShortcut(event, { mac, isInput: target === input, isSessionInput: false });
      if (matched) {
        expect(posts.length, shortcut.id).toBe(before + 1);
        expect(posts.at(-1)).toMatchObject({
          method: "input.key",
          params: { key: init.key, typing: target === input },
        });
        // A bare key is not cancelled here. Cancelling it before the page's later
        // listeners would look like the page had claimed it, and afterwards is too late.
        expect(event.defaultPrevented).toBe(shortcut.trigger.scope === "textless" ? false : matched.preventDefault);
      } else {
        expect(posts.length, shortcut.id).toBe(before);
      }
    }

    const beforeExtra = posts.length;
    const copy = key(win, input, { key: "c", code: "KeyC", ctrlKey: true });
    const bare = key(win, input, { key: "n", code: "KeyN" });
    await flush();
    expect(copy.defaultPrevented).toBe(false);
    expect(bare.defaultPrevented).toBe(false);
    expect(posts.length).toBe(beforeExtra);

    const owned = doc.createElement("div");
    owned.setAttribute("data-owns-escape", "open");
    doc.body.appendChild(owned);
    const beforeEscape = posts.length;
    const escape = key(win, owned, { key: "Escape", code: "Escape" });
    await flush();
    expect(escape.defaultPrevented).toBe(false);
    expect(posts.length).toBe(beforeEscape);

    // An Escape the page handled stays there; one it left alone goes to the host.
    const dialog = doc.createElement("div");
    doc.body.appendChild(dialog);
    const handle = (event: Event) => event.preventDefault();
    win.addEventListener("keydown", handle);
    key(win, dialog, { key: "Escape", code: "Escape" });
    await flush();
    expect(posts.length).toBe(beforeEscape);
    win.removeEventListener("keydown", handle);
    key(win, dialog, { key: "Escape", code: "Escape" });
    await flush();
    expect(posts.length).toBe(beforeEscape + 1);
  });

  it("leaves Tab alone, posts focus, and blurs on a blur push", async () => {
    const { win, doc } = openPage();
    const { port, posts } = await connect(win);
    const tab = key(win, doc.body, { key: "Tab", code: "Tab" });
    await flush();
    expect(tab.defaultPrevented).toBe(false);
    expect(posts.some((message) => message.method === "input.tab")).toBe(false);

    const field = doc.createElement("textarea");
    doc.body.appendChild(field);
    field.focus();
    await flush();
    expect(posts.filter((message) => message.method === "input.focus").at(-1)).toMatchObject({
      params: { keyboard: true },
    });
    field.dispatchEvent(new win.FocusEvent("focusout", { bubbles: true, relatedTarget: null }));
    await flush();
    expect(posts.filter((message) => message.method === "input.focus").at(-1)).toMatchObject({
      params: { keyboard: false },
    });

    field.focus();
    port.postMessage({ aoeBridge: 1, event: "blur", data: {} });
    await flush();
    expect(doc.activeElement).not.toBe(field);
  });

  it("treats a shadow input as typing and still sees the real parent after ready", async () => {
    const { win, doc, realParent } = openPage();
    const { posts } = await connect(win);
    const fromParent = new win.MessageEvent("message", { source: realParent });
    expect(fromParent.source).toBe(win.parent);

    const host = doc.createElement("div");
    const root = host.attachShadow({ mode: "open" });
    const input = doc.createElement("input");
    root.appendChild(input);
    doc.body.appendChild(host);
    const typed = key(win, input, { key: "n", code: "KeyN" });
    await flush();
    expect(typed.defaultPrevented).toBe(false);
    expect(posts.some((message) => message.method === "input.key")).toBe(false);
  });

  it.each(["pointerup", "pointercancel"])(
    "a pen claim with no touch ends at %s, and the next swipe is sent",
    async (end) => {
      const { win, doc } = openPage();
      const { posts } = await connect(win);
      const pen = new win.Event("pointerdown");
      Object.defineProperty(pen, "pointerType", { value: "pen" });
      win.aoeGesture.claim(pen);
      doc.body.dispatchEvent(new win.Event(end, { bubbles: true }));
      touch(win, "touchstart", doc.body, 5, 5);
      await expect
        .poll(() => posts.filter((p) => p.method === "input.touch").map((p) => p.params?.phase))
        .toEqual(["start"]);
    },
  );

  it("a mouse pointer claim leaves the next touch, and a touch pointer claim drops it", async () => {
    const { win, doc } = openPage();
    const { posts } = await connect(win);
    const el = doc.createElement("div");
    doc.body.appendChild(el);
    const mouse = new win.Event("pointerdown", { bubbles: true });
    Object.defineProperty(mouse, "pointerType", { value: "mouse" });
    win.aoeGesture.claim(mouse);
    touch(win, "touchstart", el, 40, 10);
    await flush();
    expect(posts.at(-1)).toMatchObject({ method: "input.touch", params: { phase: "start" } });

    const finger = new win.Event("pointerdown", { bubbles: true });
    Object.defineProperty(finger, "pointerType", { value: "touch" });
    win.aoeGesture.claim(finger);
    const before = posts.length;
    touch(win, "touchstart", el, 80, 10);
    await flush();
    expect(posts.length).toBe(before);

    el.addEventListener("keydown", (event) => event.preventDefault());
    const bare = key(win, el, { key: "n", code: "KeyN" });
    const chord = key(win, el, { key: "k", code: "KeyK", metaKey: true, ctrlKey: true });
    expect(chord.defaultPrevented).toBe(true);
    await flush();
    expect(bare.defaultPrevented).toBe(true);
    expect(posts.filter((message) => message.method === "input.key")).toEqual([
      expect.objectContaining({ params: expect.objectContaining({ key: "k" }) }),
    ]);
  });

  it("lets a later document listener and a window listener keep a bare key", async () => {
    const posted = async (listenOn: "document" | "window") => {
      const { win, doc } = openPage();
      const { posts } = await connect(win);
      const target = listenOn === "document" ? doc : win;
      target.addEventListener("keydown", (event) => {
        if (event.key === "n") event.preventDefault();
      });
      const bare = key(win, doc.body, { key: "n", code: "KeyN" });
      const chord = key(win, doc.body, { key: "k", code: "KeyK", metaKey: true, ctrlKey: true });
      expect(chord.defaultPrevented).toBe(true);
      await flush();
      expect(bare.defaultPrevented).toBe(true);
      return posts.filter((message) => message.method === "input.key").map((message) => message.params?.key);
    };
    expect(await posted("document")).toEqual(["k"]);
    expect(await posted("window")).toEqual(["k"]);
  });

  it("reports a text input focused after a checkbox in the same open shadow", async () => {
    const { win, doc } = openPage();
    const { posts } = await connect(win);
    const host = doc.createElement("div");
    const root = host.attachShadow({ mode: "open" });
    const box = doc.createElement("input");
    box.type = "checkbox";
    const field = doc.createElement("input");
    root.append(box, field);
    doc.body.appendChild(host);
    box.focus();
    field.focus();
    await flush();
    expect(posts.filter((message) => message.method === "input.focus").at(-1)).toMatchObject({
      params: { keyboard: true },
    });
  });

  it("posts the touch end when the touched node is already gone", async () => {
    const { win, doc } = openPage();
    const { posts } = await connect(win);
    const el = doc.createElement("div");
    doc.body.appendChild(el);
    touch(win, "touchstart", el, 40, 10);
    touch(win, "touchmove", el, 160, 10);
    el.remove();
    touch(win, "touchend", el, 160, 10);
    await flush();
    expect(posts.map((message) => message.params?.phase)).toEqual(["start", "move", "end"]);
  });
});
