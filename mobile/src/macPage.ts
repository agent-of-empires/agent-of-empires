/** Cmd +, Cmd - and Cmd 0 in a page, as in a browser. `key` is the one of `bridgeScript`. */
const sizeKeysScript = (key: string) => `(function () {
  addEventListener("keydown", function (event) {
    if (!event.metaKey || event.ctrlKey || event.altKey) return;
    var by = { "+": 1, "=": 1, "-": -1, "_": -1, "0": 0 }[event.key];
    if (by === undefined) return;
    event.preventDefault();
    event.stopPropagation();
    window.ReactNativeWebView.postMessage(JSON.stringify({ kind: "size", by: by, key: ${JSON.stringify(key)} }));
  }, true);
})();
true;\n`;

/** A page keeps clear of a phone's clock (`.safe-area-inset` in web/src/index.css, in newer ones by `--page-top`). A
 *  Mac's window has none. */
const noClockScript = `(function () {
  var style = new CSSStyleSheet();
  style.replaceSync(":root { --page-top: 0px !important; } .safe-area-inset { padding-top: 0 !important; }");
  document.adoptedStyleSheets = document.adoptedStyleSheets.concat(style);
})();
true;\n`;

/** Why the app does not record, by the names in modules/page-top/ios/PageSound.m. */
const NO_SOUND = {
  server: "You did not allow this server the microphone. Try again and choose Allow.",
  system:
    "macOS does not let aoe use the microphone. Allow it in System Settings, under Privacy & Security, Microphone.",
  none: "No microphone could be opened.",
};

/**
 * `window.aoeApp.openMicrophone` (web/src/lib/phoneApp.ts): on a Mac, WebKit gives the page of an iPhone app no
 * microphone, so the app records. It answers only the server's own top page. Runs after `bridgeScript`.
 */
const soundScript = `(function () {
  var handlers = window.webkit && window.webkit.messageHandlers;
  if (!handlers || !handlers.aoeSound || !window.aoeApp) return;
  var why = ${JSON.stringify(NO_SOUND)};
  function app(what, id) {
    return handlers.aoeSound.postMessage({ do: what, id: id });
  }
  // What the page before this one still records ends.
  app("new page").catch(function () {});
  window.aoeApp.openMicrophone = function () {
    // The questions first: when they are answered, the page may be another one, and nothing starts.
    return app("ask").then(function () { return app("start"); }).then(function (sound) {
      return {
        rate: sound.rate,
        read: function () {
          return app("read", sound.id).then(function (piece) {
            if (typeof piece !== "string") return null;
            var bytes = Uint8Array.from(atob(piece), function (c) { return c.charCodeAt(0); });
            return Float32Array.from(new Int16Array(bytes.buffer), function (sample) { return sample / 32768; });
          });
        },
        close: function () { app("close", sound.id).catch(function () {}); }
      };
    }, function (e) { throw new Error(why[e.message] || "The microphone did not open."); });
  };
})();
true;\n`;

/** What a page gets besides on a Mac, and nothing anywhere else. */
export const macScript = (onMac: boolean, key: string) =>
  onMac ? sizeKeysScript(key) + noClockScript + soundScript : "";

/** The edges at which the app itself keeps clear. `underClock`: the page does it at the top. */
export const appEdges = (onMac: boolean, underClock: boolean): ("top" | "left" | "right")[] =>
  onMac || underClock ? ["left", "right"] : ["top", "left", "right"];

/** The name under which modules/page-top/ios/PageTop.m keeps a server's yes: WebKit's port is 0 for the usual one. */
export function microphoneName(origin: string): string {
  const { protocol, hostname, port } = new URL(origin);
  return `${protocol}//${hostname}:${port || 0}`;
}
