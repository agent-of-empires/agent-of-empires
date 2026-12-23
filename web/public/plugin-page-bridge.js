// Forwards raw touches, host shortcut chords, and focus from a plugin page.
// The dashboard decides; this file never names an action.
(function () {
  var port = null;
  var channels = [];
  var claimed = typeof WeakSet === "function" ? new WeakSet() : null;
  var watched = typeof WeakSet === "function" ? new WeakSet() : null;
  var arm = false;
  var current = null;

  var NON_TEXT = {
    button: 1,
    checkbox: 1,
    color: 1,
    file: 1,
    hidden: 1,
    image: 1,
    radio: 1,
    range: 1,
    reset: 1,
    submit: 1,
  };

  // The host table, global even while typing. Escape matches with any modifiers.
  var GLOBAL = [
    { key: "k", keyCI: true, mod: true, shift: false, alt: false, prevent: true },
    { code: "KeyB", mod: true, shift: false, alt: false, prevent: true },
    { code: "KeyB", mod: true, shift: false, alt: true, prevent: true },
    { code: "Backquote", mod: true, shift: false, alt: false, prevent: true },
    { code: "Backquote", mod: true, shift: true, alt: false, prevent: true },
    { code: "KeyN", mod: true, shift: true, alt: false, prevent: true },
    { key: "Escape", prevent: false, bare: true },
  ];
  var TEXTLESS = ["n", "a", "D", "s", "?"];

  function post(method, params) {
    // No id: the host sends no reply, so a hint never reaches the page's own handler.
    if (port) port.postMessage({ aoeBridge: 1, method: method, params: params });
  }

  // WebKit carries a tap over window.postMessage, not over a port, and the dashboard needs it to open the microphone.
  // Every speech call goes that way, so they keep their order. Only a dashboard that listens for them sends a tapNonce.
  function sendSpeechByWindow(nonce) {
    var send = port.postMessage;
    port.postMessage = function (message) {
      if (!message || message.aoeBridge !== 1 || !/^speech\./.test(message.method)) return send.apply(port, arguments);
      realParent.postMessage(Object.assign({}, message, { tapNonce: nonce }), "*");
    };
  }

  function onPortMessage(e) {
    var message = e.data;
    if (message && message.tapNonce) return sendSpeechByWindow(message.tapNonce);
    if (!message || message.event !== "blur") return;
    var active = document.activeElement;
    if (active && active !== document.body && active !== document.documentElement && active.blur) active.blur();
  }

  function restoreParent() {
    if (!realParent || realParent === window) return;
    try {
      window.parent = realParent;
    } catch (e) {
      // Assigning parent can fail. The port still works.
    }
  }

  function attach(next) {
    if (port || !next || !next.addEventListener) return;
    port = next;
    port.addEventListener("message", onPortMessage);
    if (port.start) port.start();
    restoreParent();
    // Discovery is over, so stop holding the page's channels.
    channels = [];
    if (Wrapped && window.MessageChannel === Wrapped) window.MessageChannel = RealChannel;
  }

  function capture(message, transfer) {
    if (port || !message || message.aoeBridge !== 1 || message.method !== "ready" || !transfer) return;
    var list = typeof transfer.length === "number" ? transfer : [];
    for (var i = channels.length - 1; i >= 0; i--) {
      var channel = channels[i];
      if (list.indexOf(channel.port2) !== -1) return attach(channel.port1);
      if (list.indexOf(channel.port1) !== -1) return attach(channel.port2);
    }
  }

  var RealChannel = window.MessageChannel;
  var Wrapped = null;
  if (typeof RealChannel === "function") {
    Wrapped = function MessageChannel() {
      if (!new.target) throw new TypeError("Failed to construct 'MessageChannel'");
      var channel = new RealChannel();
      if (!port) channels.push(channel);
      return channel;
    };
    Wrapped.prototype = RealChannel.prototype;
    window.MessageChannel = Wrapped;
  }

  var realParent = window.parent;
  if (realParent && realParent !== window) {
    var wrappedPost = function (message, target, transfer) {
      var origin = target;
      var ports = transfer;
      if (target && typeof target === "object") {
        origin = target.targetOrigin;
        ports = target.transfer;
      }
      capture(message, ports);
      // Shadow only long enough to see the ready transfer. A lasting proxy is not
      // window.parent, so event.source === window.parent would fail afterwards.
      if (port) restoreParent();
      if (ports) return realParent.postMessage(message, origin, ports);
      return realParent.postMessage(message, origin);
    };
    try {
      window.parent = new Proxy(realParent, {
        get: function (target, prop) {
          if (prop === "postMessage") return wrappedPost;
          var value = Reflect.get(target, prop);
          return typeof value === "function" ? value.bind(target) : value;
        },
      });
    } catch (e) {
      // A parent that cannot be shadowed still has aoePageBridge.attach.
    }
  }

  window.aoePageBridge = { attach: attach };
  window.aoeGesture = {
    claim: function (event) {
      if (event && claimed) claimed.add(event);
      // Only a mouse pointer leaves the next touch alone. A touch pointerdown arms.
      if (!event || event.pointerType !== "mouse") arm = true;
    },
  };

  // A pen may press with no touchstart. Its claim must not outlive the press and drop a later touch.
  function disarm() {
    arm = false;
  }
  window.addEventListener("pointerup", disarm, true);
  window.addEventListener("pointercancel", disarm, true);

  function elementOf(target) {
    if (!target) return null;
    if (target.nodeType === 1) return target;
    return target.parentElement || null;
  }

  // e.target stops at a shadow host. The composed path still names the inner node.
  function pathOf(e) {
    var path = e.composedPath && e.composedPath();
    if (path && path.length) return path;
    return e.target ? [e.target] : [];
  }

  function optedOut(path) {
    for (var i = 0; i < path.length; i++) {
      var el = elementOf(path[i]);
      if (!el) continue;
      if (el.hasAttribute && el.getAttribute("data-aoe-gesture") === "off") return true;
      if (el.closest && el.closest("[data-aoe-gesture=off]")) return true;
    }
    return false;
  }

  function scrollRoom(path) {
    var room = { left: false, right: false };
    for (var i = 0; i < path.length; i++) {
      var node = elementOf(path[i]);
      if (!node || node.scrollWidth <= node.clientWidth) continue;
      var overflow = getComputedStyle(node).overflowX;
      if (overflow === "auto" || overflow === "scroll") {
        if (node.scrollLeft + node.clientWidth < node.scrollWidth - 1) room.left = true;
        if (node.scrollLeft > 0) room.right = true;
      }
    }
    return room;
  }

  function selecting() {
    var sel = document.getSelection && document.getSelection();
    return !!(sel && sel.isCollapsed === false);
  }

  function pointOf(e) {
    var t = (e.touches && e.touches[0]) || (e.changedTouches && e.changedTouches[0]);
    return { x: t ? t.clientX : 0, y: t ? t.clientY : 0, time: e.timeStamp };
  }

  function postTouch(phase, point, roomLeft, roomRight) {
    post("input.touch", {
      phase: phase,
      x: point.x,
      y: point.y,
      time: point.time,
      roomLeft: roomLeft,
      roomRight: roomRight,
      selection: selecting(),
    });
  }

  function watchTouchEnd(target) {
    if (!target || !target.addEventListener) return;
    var done = function (e) {
      target.removeEventListener("touchend", done);
      target.removeEventListener("touchcancel", done);
      endTouch(e);
    };
    target.addEventListener("touchend", done);
    target.addEventListener("touchcancel", done);
  }

  document.addEventListener(
    "touchstart",
    function (e) {
      var path = pathOf(e);
      var drop = (claimed && claimed.has(e)) || arm || optedOut(path);
      arm = false;
      // A removed node does not bubble touchend to document. Listen on the node too.
      watchTouchEnd(elementOf(path[0]) || e.target);
      if (!e.touches || e.touches.length !== 1) {
        if (current && !current.ignore) postTouch("cancel", pointOf(e), false, false);
        current = null;
        return;
      }
      if (drop) {
        current = { ignore: true, left: false, right: false };
        return;
      }
      var room = scrollRoom(path);
      current = { ignore: false, left: room.left, right: room.right };
      postTouch("start", pointOf(e), room.left, room.right);
    },
    { passive: true },
  );

  document.addEventListener(
    "touchmove",
    function (e) {
      if (!current || current.ignore) return;
      if (e.touches && e.touches.length !== 1) {
        postTouch("cancel", pointOf(e), false, false);
        current = null;
        return;
      }
      postTouch("move", pointOf(e), current.left, current.right);
    },
    { passive: true },
  );

  function endTouch(e) {
    if (!current || current.ignore) {
      current = null;
      return;
    }
    postTouch(e.type === "touchcancel" ? "cancel" : "end", pointOf(e), false, false);
    current = null;
  }

  document.addEventListener("touchend", endTouch, { passive: true });
  document.addEventListener("touchcancel", endTouch, { passive: true });

  function isMac() {
    return /Mac|iPhone|iPad|iPod/.test(navigator.platform || "");
  }

  function typingTarget(path) {
    for (var i = 0; i < path.length; i++) {
      var el = elementOf(path[i]);
      if (!el) continue;
      var tag = el.tagName;
      if (tag === "INPUT" || tag === "TEXTAREA" || tag === "SELECT" || el.isContentEditable === true) return true;
      if (el.getAttribute && el.getAttribute("data-no-bare-shortcuts") !== null) return true;
      if (el.closest && el.closest("[data-no-bare-shortcuts]")) return true;
    }
    return false;
  }

  function ownsEscape(path) {
    for (var i = 0; i < path.length; i++) {
      var el = elementOf(path[i]);
      if (!el || !el.closest) continue;
      if (el.closest('[data-owns-escape][aria-expanded="true"], [data-owns-escape="open"]')) return true;
    }
    return false;
  }

  function globalMatch(e, spec, mod) {
    if (spec.mod !== undefined && spec.mod !== mod) return false;
    if (spec.shift !== undefined && spec.shift !== e.shiftKey) return false;
    if (spec.alt !== undefined && spec.alt !== e.altKey) return false;
    if (spec.code !== undefined) return e.code === spec.code;
    if (spec.key !== undefined) {
      return spec.keyCI ? String(e.key).toLowerCase() === spec.key : e.key === spec.key;
    }
    return false;
  }

  function matchedKey(e, typing) {
    var mod = isMac() ? e.metaKey : e.metaKey || e.ctrlKey;
    for (var i = 0; i < GLOBAL.length; i++) {
      if (globalMatch(e, GLOBAL[i], mod)) return GLOBAL[i];
    }
    if (typing || e.metaKey || e.ctrlKey || e.altKey) return null;
    for (var j = 0; j < TEXTLESS.length; j++) {
      if (e.key === TEXTLESS[j]) return { prevent: true, bare: true };
    }
    return null;
  }

  function raisesKeyboard(path) {
    for (var i = 0; i < path.length; i++) {
      var el = elementOf(path[i]);
      if (!el) continue;
      if (el.tagName === "TEXTAREA" || el.tagName === "SELECT") return true;
      if (el.tagName === "INPUT") return !NON_TEXT[el.type || "text"];
      if (el.isContentEditable === true) return true;
    }
    return false;
  }

  document.addEventListener(
    "keydown",
    function (e) {
      var path = pathOf(e);
      if (e.key === "Escape" && ownsEscape(path)) return;
      var typing = typingTarget(path);
      var match = matchedKey(e, typing);
      if (!match) return;
      // A native key checkpoints microtasks between listeners, so this waits a task.
      // A chord is cancelled now; preventDefault after the event does not stick.
      if (match.bare && e.defaultPrevented) return;
      if (!match.bare && match.prevent) e.preventDefault();
      setTimeout(function () {
        if (match.bare && e.defaultPrevented) return;
        post("input.key", {
          key: e.key,
          code: e.code || "",
          meta: !!e.metaKey,
          ctrl: !!e.ctrlKey,
          alt: !!e.altKey,
          shift: !!e.shiftKey,
          repeat: !!e.repeat,
          typing: typing,
        });
      });
    },
    false,
  );

  // A move inside one shadow root does not fire focusin on document.
  function watchRoot(root) {
    if (!root || !root.addEventListener || (watched && watched.has(root))) return;
    if (watched) watched.add(root);
    root.addEventListener("focusin", onFocusIn);
  }

  function deepest(node) {
    var guard = 0;
    while (node && node.shadowRoot && node.shadowRoot.activeElement && guard < 8) {
      watchRoot(node.shadowRoot);
      node = node.shadowRoot.activeElement;
      guard += 1;
    }
    return node;
  }

  function onFocusIn(e) {
    var path = pathOf(e);
    for (var i = 0; i < path.length; i++) {
      var host = elementOf(path[i]);
      if (host && host.shadowRoot) watchRoot(host.shadowRoot);
    }
    var node = deepest(elementOf(path[0]) || document.activeElement);
    post("input.focus", { keyboard: !!node && raisesKeyboard([node]) });
  }

  document.addEventListener("focusin", onFocusIn);

  document.addEventListener("focusout", function (e) {
    var next = e.relatedTarget ? deepest(elementOf(e.relatedTarget)) : null;
    post("input.focus", { keyboard: !!next && raisesKeyboard([next]) });
  });
})();
