import type { KeyboardState } from "./keyboard.ts";
import { PUSH_CALLS, type PushCall } from "./pushCalls.ts";
import { countWaiting } from "./sessions.ts";
import { readSpeechRequest, type SpeechRequest } from "./speech.ts";
import type { SizeStep } from "./size.ts";
import { speechScript } from "./speechPage.ts";
import type { PageTheme } from "./sharedTheme.ts";
import { PAGE_COLORS, readLook, type Look } from "./theme.ts";
import { themeScript } from "./themePage.ts";

/**
 * Runs in the dashboard before its own code and listens to what it reads and says anyway. Speech for another server
 * (speech.ts) and the list of themes are all it asks for itself, and only on a page that is signed in, so it does not
 * count toward the Daemon's sign-in lockout. It also gives the page `window.aoeApp` (web/src/lib/phoneApp.ts), through which the
 * dashboard's own switcher opens the app's list.
 *
 * `key` stays inside this closure. Every frame of the page can reach the message handler, plugin pages too, so a
 * message without it is dropped.
 */
export function bridgeScript(key: string, serverName: string, theme: PageTheme | null, push = false): string {
  return `(function () {
  var original = window.fetch;
  var last = "";
  function post(message) {
    message.key = ${JSON.stringify(key)};
    window.ReactNativeWebView.postMessage(JSON.stringify(message));
  }
  function send(message) {
    var text = JSON.stringify(message);
    if (text === last) return;
    last = text;
    post(message);
  }
  // Lists and sign-in checks are numbered as they start. One from before the newest news, a sign-out above all, says
  // nothing any more.
  var started = 0;
  var from = 0;
  function news(read, message) {
    if (read < from) return;
    from = read;
    send(message);
  }
  // What the dashboard itself says it shows (web/src/lib/phoneApp.ts). Null until it does: one from before that never
  // does, and its state is guessed from what it reads.
  var shown = null;
  // The newest list, while the page still shows something else.
  var held = null;
  function pageIs(state) {
    shown = state;
    if (state === "connected") {
      if (held) send(held);
    } else if (state === "signed-out") {
      from = started + 1;
      send({ kind: "sign-in" });
    } else send({ kind: "unreachable" });
    held = null;
  }
  function gotList(read, body) {
    var message = { kind: "sessions", body: body };
    if (shown === null || shown === "connected") return news(read, message);
    if (read < from) return;
    from = read;
    held = message;
  }
  function guess(read, message) {
    if (shown === null) news(read, message);
  }
  function signedOut() {
    if (shown !== null) return;
    from = started + 1;
    send({ kind: "sign-in" });
  }
  // The dashboard's own word (web/src/lib/fetchInterceptor.ts), since a 401 can also mean a wrong passphrase.
  window.addEventListener("aoe:login-required", signedOut);
  window.addEventListener("aoe:token-expired", signedOut);
  window.aoeApp = {
    serverName: ${JSON.stringify(serverName)},
    openServers: function () { post({ kind: "open-servers" }); },
    hasSwitcher: function () { switcher = true; post({ kind: "switcher" }); },
    openSettings: function () { post({ kind: "open-settings" }); },
    hasSettings: function (has) { settings = has !== false; post({ kind: "settings", has: settings }); },
    pageIs: pageIs,
    setCount: function (badge, badgeAt) { post({ kind: "count", badge: badge, badgeAt: badgeAt }); }
  };
  // For unsavedScript.
  window.aoeAppUnsaved = function (id, unsaved) { post({ kind: "unsaved", id: id, unsaved: unsaved }); };
  // For goScript.
  window.aoeAppWent = function (id) { post({ kind: "went", id: id }); };
  ${speechScript}
  ${themeScript(theme)}
  ${push ? pushScript : ""}
  // The pages behind stay loaded, and for WebKit visible and in focus. aoe holds back notifications of what is looked at
  // (web/src/hooks/useDashboardPresence.ts).
  var front = false;
  document.hasFocus = function () { return front; };
  window.aoeAppFront = function (now) {
    if (now === front) return;
    front = now;
    window.dispatchEvent(new Event(now ? "focus" : "blur"));
  };
  // A page that loads again is neither signed in nor signed out, and has no switcher, until it says so.
  post({ kind: "connecting" });
  var switcher = false;
  var settings = false;
  var other = false;
  // Back from another document the page can go on where it was, without running this again.
  window.addEventListener("pageshow", function (event) {
    if (!event.persisted) return;
    post({ kind: "connecting" });
    if (switcher) post({ kind: "switcher" });
    if (settings) post({ kind: "settings", has: true });
    if (other) post({ kind: "other" });
    if (last) post(JSON.parse(last));
  });
  // A proxy's sign-in never says anything, and must not wait for it. Only the dashboard has this script.
  document.addEventListener("DOMContentLoaded", function () {
    other = !document.querySelector('script[src="/theme-bootstrap.js"]');
    if (other) post({ kind: "other" });
  });
  // The document, since its root element may not be there yet.
  new MutationObserver(function () {
    var root = document.documentElement;
    var style = getComputedStyle(root);
    var names = ${JSON.stringify(PAGE_COLORS)};
    var colors = {};
    for (var color in names) {
      colors[color] = names[color].map(function (name) { return style.getPropertyValue(name).trim(); }).filter(Boolean)[0];
    }
    post({ kind: "look", own: !appTheme, light: root.dataset.themeAppearance === "light", colors: colors });
  }).observe(document, { subtree: true, attributes: true, attributeFilter: ["data-theme-appearance"] });
  // The dashboard opens a file in a new tab that is empty at first (web/src/lib/openInNewTab.ts). What it asks for next
  // is the file, and only that request has its name. It goes along with the blob to its address, for saveScript.
  var open = window.open;
  var opens = false;
  // The dashboard asks once more when the network failed.
  var cut = {};
  window.open = function (url) {
    opens = url === "about:blank";
    return open.apply(window, arguments);
  };
  var names = new WeakMap();
  window.aoeAppFiles = {};
  var createUrl = URL.createObjectURL;
  URL.createObjectURL = function (blob) {
    var address = createUrl.apply(URL, arguments);
    if (names.has(blob)) window.aoeAppFiles[address] = names.get(blob);
    return address;
  };
  function keepName(answer, url) {
    answer.then(function (res) {
      var path = url.searchParams.get("path") || decodeURIComponent(url.pathname);
      var read = res.blob;
      res.blob = function () {
        return read.call(res).then(function (blob) {
          names.set(blob, path.slice(path.lastIndexOf("/") + 1));
          return blob;
        });
      };
    }, function () { cut[url.href] = true; }).catch(function () {});
  }
  window.fetch = function (input, init) {
    var path = "";
    var method = "GET";
    var search = "";
    try {
      var url = new URL(typeof input === "string" ? input : input.url || String(input), location.href);
      if (url.origin === location.origin) { path = url.pathname; search = url.search; }
      method = String((init && init.method) || input.method || "GET").toUpperCase();
    } catch (e) {}
    var spoken = path.indexOf("/api/speech") === 0 ? speech(path, method, init) : null;
    if (spoken) return spoken;
    var answer = original.apply(window, arguments);
    if (url && (opens || cut[url.href])) {
      delete cut[url.href];
      keepName(answer, url);
    }
    opens = false;
    // The dashboard reads Trash and its own check of all sessions from the same address.
    var list = path === "/api/sessions" && method === "GET" && !/^(trashed|all)$/.test(url.searchParams.get("state"));
    // The page shows its sign-in after this, whatever the answer, and without a word.
    if (path === "/api/logout") answer.then(signedOut, signedOut);
    // The page also shows its sign-in after this answer, without an event.
    var check = path === "/api/login/status";
    if (list || check) {
      var read = ++started;
      answer.then(function (res) {
        return res.clone().json().then(function (body) {
          if (check) return res.ok && body.required && !body.authenticated && guess(read, { kind: "sign-in" });
          if (res.ok && body.sessions) return gotList(read, body);
          // aoe's own refusals. The dashboard is still connected then, and says itself when one ends the sign-in.
          if (!/^(login_required|unauthorized|rate_limited)$/.test(body.error)) throw body;
        });
      }).catch(function () {
        // Any other answer than a list means that the server is not there. One that was given up says nothing.
        if (list && !(init && init.signal && init.signal.aborted)) guess(read, { kind: "unreachable" });
      });
    }
    if (appTheme && path === "/api/theme/current" && method === "GET") return coverAnswer(answer);
    if (path !== "/api/speech" || search === "?own") return answer;
    if (method === "GET") return withApp(answer, init && init.signal);
    // It has its own setup now, and shows it.
    return answer.then(function (res) { if (res.ok) lent = false; return res; });
  };
})();
true;`;
}

const CARD = "aoe-install-banner-dismissed";
/** That it was the app that hid the card, and not the person. */
const CARD_HIDDEN = "aoe-app-hid-card";

/** Counts the dashboard's "Get notifications on this device" card as dismissed: its steps are for a page in Safari. */
export const hideInstallCardScript = `try {
  if (localStorage.getItem("${CARD}") !== "1") {
    localStorage.setItem("${CARD}", "1");
    localStorage.setItem("${CARD_HIDDEN}", "1");
  }
} catch (e) {}
`;

/** `window.aoeAppPush` (web/src/lib/pushDevice.ts). Its answers come back through `answerScript`, in this frame only. */
const pushScript = `var asked = {};
  var page = Math.random().toString(36).slice(2);
  var count = 0;
  var calls = {};
  ${JSON.stringify(PUSH_CALLS)}.forEach(function (call) {
    calls[call] = function () {
      return new Promise(function (resolve, reject) {
        // Named after this load of the page, or an answer for the one before could be taken for its own.
        var id = page + ++count;
        asked[id] = { resolve: resolve, reject: reject };
        post({ kind: "push", call: call, id: id });
      });
    };
  });
  // Only a dashboard that can turn them on looks for this. Its card says how, so hideInstallCardScript steps back.
  Object.defineProperty(window, "aoeAppPush", { get: function () {
    try {
      if (localStorage.getItem("${CARD_HIDDEN}")) {
        localStorage.removeItem("${CARD_HIDDEN}");
        localStorage.removeItem("${CARD}");
      }
    } catch (e) {}
    return calls;
  } });
  // For signOffScript.
  window.aoeAppSignedOff = function (gone) { post({ kind: "signed-off", gone: gone }); };
  window.aoeAppPushAnswer = function (id, answer) {
    var ask = asked[id];
    if (!ask) return;
    delete asked[id];
    if ("error" in answer) ask.reject(new Error(answer.error));
    else ask.resolve(answer.value);
  };`;

export const answerScript = (id: string, answer: { value: unknown } | { error: string }) =>
  `window.aoeAppPushAnswer?.(${JSON.stringify(id)}, ${JSON.stringify(answer)}); true;`;

/** Tells the page whether somebody can be looking at it. */
export const frontScript = (front: boolean) => `if (window.aoeAppFront) window.aoeAppFront(${front}); true;`;

/** Has the page tell its server to send this phone nothing more, as its own "Turn off" does. */
export const signOffScript = (endpoint: string) => `(function () {
  var endpoint = ${JSON.stringify(endpoint)};
  function status(query, headers) {
    return window.fetch("/api/push/status" + query, { headers: headers }).then(function (res) { return res.json(); });
  }
  window.fetch("/api/push/unsubscribe", {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify({ endpoint: endpoint }),
  }).then(function () {
    // It refuses in the same way when the phone was not there any more.
    return status("", { "X-Aoe-Push-Endpoint": endpoint });
  }).then(function (answer) {
    // An older aoe does not know the header.
    return answer.subscription ? answer : status("?endpoint=" + encodeURIComponent(endpoint));
  }).then(function (status) {
    return !!status.subscription && status.subscription.registered === false;
  }).catch(function () { return false; }).then(function (gone) {
    if (window.aoeAppSignedOff) window.aoeAppSignedOff(gone);
  });
})();
true;`;

/** Has the dashboard go to one of its addresses by itself (web/src/lib/phoneApp.ts). When it does not, as an older one or
 *  a sign-in page, it is asked what `unsavedScript` asks. */
export const goScript = (link: string, id: number) => `(function () {
  var open = new CustomEvent("aoe-app-open", { cancelable: true, detail: ${JSON.stringify(new URL(link).href)} });
  if (window.dispatchEvent(open)) { ${unsavedScript(id)} }
  else window.aoeAppWent(${id});
})();
true;`;

/** Loads an address of the dashboard in a page that has loaded, as a notification of the web version does. */
export const openScript = (link: string) => {
  // The full address: a path that starts with two slashes names another site.
  const to = JSON.stringify(new URL(link).href);
  // A page of a plugin may have moved on inside while its address stayed.
  return `if (location.href !== ${to} || location.pathname.indexOf("/plugins/") === 0) location.assign(${to}); true;`;
};

export const renameScript = (serverName: string) =>
  `if (window.aoeApp) {
  window.aoeApp.serverName = ${JSON.stringify(serverName)};
  window.dispatchEvent(new Event("aoe-app-renamed"));
}
true;`;

/** Puts the code or token a link carries into the page's own address before the dashboard reads it. The request goes out
 *  without it, and nothing in the app has to keep it once the page has loaded. */
export function signInScript(link: string): string {
  const { pathname, search, hash } = new URL(link);
  return `try { history.replaceState(null, "", ${JSON.stringify(pathname + search + hash)}); } catch (e) {}\n`;
}

/** Saves a file the page has made. The rest is in modules/page-top. */
export const saveScript = (url: string) => `(function () {
  var address = ${JSON.stringify(url)};
  var link = document.createElement("a");
  link.href = address;
  link.download = window.aoeAppFiles[address] || "";
  delete window.aoeAppFiles[address];
  link.click();
})();
true;`;

const VIEW = '[data-testid="structured-view-root"]';
/** Holds the message box, but not the field that edits a queued message. */
const BOX = '[id^="conversation-composer-"]';
const MESSAGES = ':has(> [data-testid="acp-viewport"])';
const REMOVE = '[title="Remove attachment"]';
const ATTACHED = `:has(${REMOVE})`;

const NO_TITLE_BAR = "header { display: none !important; }";

/** What stands above the box: the lines right above it, those at the top of the page, and the page's banners. */
const ABOVE = `:has(> ${BOX}) > :not(${BOX}), ${VIEW} > div:has(+ div ${BOX}), [data-phone-banner]`;

/** Says over the messages that something is hidden. A later hint wins; `@layer` puts the general one below the rest. */
const hint = (hidden: string, text: string) => `${VIEW}:has(${hidden}) ${MESSAGES}::after { content: "${text}"; }`;

const WRITING_STYLE = [
  NO_TITLE_BAR,
  // Off the screen, but still read out by VoiceOver.
  `${ABOVE} { position: absolute !important; width: 1px; height: 1px; overflow: hidden; clip-path: inset(50%); }`,
  `${BOX} textarea { max-height: 64px !important; }`,
  // Attachments go beside the text, where they take no line of their own.
  `${BOX} form > ${ATTACHED} { position: absolute; top: 8px; right: 0; max-width: 45%; flex-wrap: nowrap; overflow-x: auto; }`,
  `${BOX} form${ATTACHED} textarea { margin-right: 45%; }`,
  `${MESSAGES}::after { position: absolute; top: 0; width: 100%; height: max(100%, 18px); z-index: 20;
    display: flex; align-items: center; justify-content: center; font-size: 12px; line-height: 1;
    background: var(--color-surface-900); color: var(--color-status-waiting); }`,
  // Any line right above the box but the handle that folds it, and any at the top but the plan.
  `@layer aoe-app { ${hint(
    `:not(.h-0) ~ ${BOX}, > div:nth-child(2) > :not([data-testid="plan-strip"])`,
    "There is more here. Close the keyboard to see it.",
  )} }`,
  hint('[data-testid="needs-you-bar"]', "The agent needs you. Close the keyboard to answer."),
  hint(
    '[aria-label="Retry rejected prompt"], [data-testid="interaction-error"]',
    "Something did not go through. Close the keyboard to see it.",
  ),
].join("\n");

/** Upright, the lines above the box give way to it and scroll, all but an approval that waits. */
const OPEN_STYLE = [
  `:has(> ${BOX}) { display: flex; flex-direction: column; min-height: 0; }`,
  `:has(> ${BOX}) > * { flex: 0 1 auto; min-height: 0; overflow-y: auto; }`,
  `:has(> ${BOX}) > ${BOX}, :has(> ${BOX}) > [data-testid="needs-you-bar"] { flex: none; overflow: visible; }`,
].join("\n");

/**
 * Runs while the on-screen keyboard is open. Scrolling the messages or sending closes it. In the message box, `open`
 * lets the lines above it scroll, so Send stays in sight; `cramped` hides them until the keyboard closes, keeps the box two lines high, and
 * lets a tap outside it only close the keyboard. Where the dashboard's names differ, nothing changes.
 */
export function writingScript(keyboard: KeyboardState): string {
  return `(function () {
  if (window.aoeAppKeyboard) window.aoeAppKeyboard();
  if (${keyboard === "closed"}) return;
  var cramped = ${keyboard === "cramped"};
  var style = document.createElement("style");
  document.head.append(style);
  function fit(field) {
    style.textContent = field.matches('${BOX} textarea')
      ? ${JSON.stringify(keyboard === "cramped" ? WRITING_STYLE : OPEN_STYLE)}
      : cramped && field.matches('${VIEW} textarea') ? ${JSON.stringify(NO_TITLE_BAR)} : "";
  }
  if (document.activeElement) fit(document.activeElement);
  function focused(event) {
    if (event.target.matches("input, textarea")) fit(event.target);
  }
  function writing() {
    var box = document.activeElement;
    return box && box.matches('${BOX} textarea') && box.form ? box : null;
  }
  var start = null;
  function down(event) {
    start = event.touches.length === 1 ? event.touches[0] : null;
  }
  function moved(touch) {
    return Math.hypot(touch.clientX - start.clientX, touch.clientY - start.clientY) >= 10;
  }
  function move(event) {
    var box = start && writing();
    if (box && event.target.closest('${MESSAGES}') && moved(event.touches[0])) box.blur();
  }
  function up(event) {
    var box = writing();
    var end = event.changedTouches[0];
    // By its place: a touch that just misses the box can name the box as its target.
    if (!cramped || !box || box.form.contains(document.elementFromPoint(end.clientX, end.clientY))) return;
    // Or iOS gives that near miss to the box, and a tap on a suggested prompt sends it.
    event.preventDefault();
    if (start && !moved(end)) box.blur();
  }
  function empty(box) {
    return !box.value && !box.form.querySelector('${REMOVE}');
  }
  function click(event) {
    var box = document.querySelector('${BOX} textarea');
    if (!box || empty(box) || !box.form.contains(event.target)) return;
    var button = event.target.closest("button");
    if (!button || button.matches('${REMOVE}')) return;
    // Every way to send, and no other button, leaves the box empty.
    setTimeout(function () { if (empty(box)) box.blur(); }, 50);
  }
  var on = [
    ["focusin", focused, {}],
    ["touchstart", down, { capture: true, passive: true }],
    ["touchmove", move, { capture: true, passive: true }],
    ["touchend", up, { capture: true, passive: false }],
    ["click", click, { capture: true }]
  ];
  on.forEach(function (l) { document.addEventListener(l[0], l[1], l[2]); });
  window.aoeAppKeyboard = function () {
    style.remove();
    on.forEach(function (l) { document.removeEventListener(l[0], l[1], l[2]); });
    window.aoeAppKeyboard = null;
  };
})();
true;`;
}

/** As when the page closes: the dashboard stores drafts, and objects while a change is not saved. */
export const unsavedScript = (id: number) => `(function () {
  var leaving = new Event("beforeunload", { cancelable: true });
  window.dispatchEvent(leaving);
  window.aoeAppUnsaved(${id}, leaving.defaultPrevented);
})();
true;`;

/** Has the page look again at what can change outside it, as after a look at another window. */
export const lookAgainScript = 'window.dispatchEvent(new Event("focus")); true;';

export const closeKeyboardScript = "document.activeElement?.blur(); true;";

export type BridgeMessage =
  /** The first word of every document. */
  | { kind: "connecting" }
  | { kind: "sign-in" }
  | { kind: "unreachable" }
  | { kind: "sessions"; waiting: number }
  | { kind: "open-servers" }
  /** Cmd + or Cmd - on a Mac (size.ts). */
  | { kind: "size"; by: SizeStep }
  /** The page has its own button for the list of servers. */
  | { kind: "switcher" }
  | { kind: "open-settings" }
  /** Whether the page's Settings lead to the app's. Not when their view failed to load. */
  | { kind: "settings"; has: boolean }
  /** The page is no dashboard. */
  | { kind: "other" }
  | { kind: "look"; look: Look }
  | { kind: "speech"; request: SpeechRequest }
  /** The answer to `listThemesScript`. sharedTheme.ts reads it. */
  | { kind: "themes"; id: unknown; themes: unknown }
  /** What came of `lendScript`. Whether it is one, speech.ts decides. */
  | { kind: "speech-answer"; id: unknown; answer: unknown }
  /** The answer to `unsavedScript`. */
  | { kind: "unsaved"; id: unknown; unsaved: boolean }
  /** The dashboard goes to the address of `goScript` itself. */
  | { kind: "went"; id: unknown }
  | { kind: "push"; call: PushCall; id: string }
  /** How much waits on this server, and since when by its own clock. */
  | { kind: "count"; badge: number; badgeAt: number }
  /** The answer to `signOffScript`: whether the server sends this phone nothing any more. */
  | { kind: "signed-off"; gone: boolean };

export function readMessage(data: string, key: string): BridgeMessage | null {
  let message: Record<string, unknown> | null;
  try {
    message = JSON.parse(data);
  } catch {
    return null;
  }
  if (message?.key !== key) return null;
  switch (message.kind) {
    case "connecting":
    case "sign-in":
    case "unreachable":
    case "open-servers":
    case "switcher":
    case "open-settings":
    case "other":
      return { kind: message.kind };
    case "settings":
      return { kind: "settings", has: message.has === true };
    case "went":
      return { kind: "went", id: message.id };
    case "unsaved":
      return { kind: "unsaved", id: message.id, unsaved: message.unsaved === true };
    case "size":
      return message.by === 1 || message.by === 0 || message.by === -1 ? { kind: "size", by: message.by } : null;
    case "look": {
      const look = readLook(message);
      // Not the server's own, but the one the app has put over it.
      return look && message.own === true ? { kind: "look", look } : null;
    }
    case "speech": {
      const request = readSpeechRequest(message);
      return request && { kind: "speech", request };
    }
    case "themes":
      return { kind: "themes", id: message.id, themes: message.themes };
    case "speech-answer":
      return { kind: "speech-answer", id: message.id, answer: message.answer };
    case "push": {
      const call = PUSH_CALLS.find((name) => name === message.call);
      return call && typeof message.id === "string" ? { kind: "push", call, id: message.id } : null;
    }
    case "count": {
      const { badge, badgeAt } = message;
      const isCount = typeof badge === "number" && Number.isInteger(badge) && badge >= 0 && badge <= 9_999;
      return isCount && typeof badgeAt === "number" && badgeAt > 0 ? { kind: "count", badge, badgeAt } : null;
    }
    case "signed-off":
      return { kind: "signed-off", gone: message.gone === true };
    case "sessions": {
      const waiting = countWaiting(message.body);
      return waiting === null ? null : { kind: "sessions", waiting };
    }
    default:
      return null;
  }
}
