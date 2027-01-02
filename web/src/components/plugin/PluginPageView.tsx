import { useCallback, useEffect, useLayoutEffect, useRef, useState, useSyncExternalStore, type ReactNode } from "react";
import { createPortal } from "react-dom";
import { ChevronLeft, Columns2, ExternalLink, Maximize2, Minimize2, Rows2, X } from "lucide-react";
import { mintPluginPageTicket } from "../../lib/api";
import {
  BRIDGE_VERSION,
  BridgeRefusal,
  bridgeError,
  bridgePush,
  bridgeReply,
  parseRequest,
  resolveRequest,
  themePayload,
  type BridgeCall,
  type BridgeId,
  type PageTabs as PageTabList,
} from "../../lib/pluginBridge";
import { ErrorCount } from "../ErrorBar";
import { PageTabs } from "./PageTabs";
import { runCall, type MenuArgs, type PageHost } from "./pageBridgeCalls";
import { DictationNotices } from "../Dictation";
import { PageDictation } from "./PageDictation";
import { usePageSpeech } from "./usePageSpeech";
import { pageBackRef } from "../../lib/pageBackFocus";
import { isDeepLinkValue } from "../../lib/pluginHref";
import { usePluginPages, usePluginUiRead } from "../../lib/pluginUiContext";
import type { SessionMenuRequest } from "./PluginSessionMenu";
import { NAVIGATE_EVENT, openSessionTab, requestOpenSession } from "../../lib/sessionRoute";
import { setPagePlace } from "../../lib/pagePlace";
import { pluginPagePath } from "../../lib/pluginPages";
import { reorderTabs } from "../../lib/reorderTabs";
import { safeGetItem, safeSetItem } from "../../lib/safeStorage";
import { getResolvedTheme, subscribeTheme, type ResolvedTheme } from "../../lib/theme";
import { feedDrawerSwipe, subscribeDrawerEngage } from "../../hooks/useDrawerSwipe";
import { useIsWideViewport } from "../../hooks/useIsWideViewport";
import { useLatestRef } from "../../hooks/useLatestRef";
import { useMediaQuery } from "../../hooks/useMediaQuery";
import { useMobileKeyboard } from "../../hooks/useMobileKeyboard";
import { setPluginPageTextFocused } from "../../lib/editingFocus";
import { usePersistedFlag } from "../usePersistedFlag";
import { useHeaderPageSlot } from "../../lib/headerSlot";
import { setSplitPaneSession } from "../../lib/splitPaneSession";
import { BUTTON_SECONDARY, PHONE_BANNER_CARD } from "../../lib/surfaces";

interface Props {
  pluginId: string;
  pageId: string;
  onBack: () => void;
  readOnly: boolean;
  cityhall: boolean;
  theme: ResolvedTheme | null;
  /** The `?link=` value of the dashboard URL; forwarded only to a page that declares `deep_link`. */
  link: string | null;
  /** The split pane's pending session, `?session=`; the pane may not show it, such as on a page without split view. */
  selectedSessionId: string | null;
  onSelectSession: (id: string | null) => void;
  /** The selected session's title and full view, or null when the dashboard does not know it. */
  renderSession: () => { title: string; view: ReactNode } | null;
  /** The host session menu for `session.contextMenu`. */
  renderSessionMenu: (request: SessionMenuRequest) => ReactNode;
  /** The app's banners on a phone, under the page's header. */
  banner?: ReactNode;
}

/** Where split view puts the session. Each side keeps its own size, per browser because it fits a screen. */
const SPLIT_SIDES = {
  below: {
    storageKey: "aoe-plugin-page-split-height",
    size: "height",
    separator: "horizontal",
    cursor: "row-resize",
    growKey: "ArrowUp",
    shrinkKey: "ArrowDown",
  },
  beside: {
    storageKey: "aoe-plugin-page-split-width",
    size: "width",
    separator: "vertical",
    cursor: "col-resize",
    growKey: "ArrowLeft",
    shrinkKey: "ArrowRight",
  },
} as const;
type SplitSide = keyof typeof SPLIT_SIDES;
// Narrower, two columns are too tight and the session goes below whatever the viewer chose.
const BESIDE_MEDIA_QUERY = "(min-width: 1024px)";
const DEFAULT_SPLIT = 0.5;
const MIN_SPLIT = 0.2;
const MAX_SPLIT = 0.8;
const SPLIT_STEP = 0.05;
/** The pane header's buttons and some of its title, in pixels. */
const MIN_BESIDE_WIDTH = 160;
// A frame still loading after this is shown as failed rather than left blank.
const FRAME_LOAD_TIMEOUT_MS = 15_000;
// Rounded so arrow steps land on whole percents.
const clampSplit = (f: number, min = MIN_SPLIT) => Math.round(Math.min(MAX_SPLIT, Math.max(min, f)) * 100) / 100;

function loadSplit(side: SplitSide): number {
  const saved = parseFloat(safeGetItem(SPLIT_SIDES[side].storageKey) ?? "");
  return Number.isFinite(saved) ? clampSplit(saved) : DEFAULT_SPLIT;
}

const onFullscreen = (changed: () => void) => {
  document.addEventListener("fullscreenchange", changed);
  return () => document.removeEventListener("fullscreenchange", changed);
};

/** By route, not just id, so a session the dashboard has not loaded, such as one in Trash, still opens. */
function navigateToSession(id: string) {
  requestOpenSession(id, `/session/${encodeURIComponent(id)}`);
}

const SANDBOX = "allow-scripts allow-downloads";

/** Lets a link the user clicks open a normal tab; the Daemon's page policy repeats both lists. `openUrl` cannot do
 *  that in WebKit, which does not carry a click over a MessagePort. */
const LINK_TOKENS = "allow-popups allow-popups-to-escape-sandbox";

interface PageContext {
  readOnly: boolean;
  cityhall: boolean;
  pageUpdated: boolean;
  pluginId: string;
  pageId: string;
  link: string | null;
  webLinks: boolean;
  webImages: boolean;
  speech: boolean;
}

/** The `context` push: sent after `ready`, and again when `readOnly`, `cityhall`, `pageUpdated` or `speech` changes. */
function contextPush(context: PageContext) {
  return bridgePush("context", {
    ...context,
    bridgeVersion: BRIDGE_VERSION,
    inputBridge: true,
    headerTabs: true,
    inlineMedia: true,
    workerRequests: true,
  });
}

/** Sends a `context` push on the open port unless the page already has these modes. */
function pushChangedModes(
  port: { current: MessagePort | null },
  pushed: { current: string | null },
  context: PageContext,
) {
  const modes = `${context.readOnly}:${context.cityhall}:${context.pageUpdated}:${context.speech}`;
  if (!port.current || pushed.current === modes) return;
  pushed.current = modes;
  port.current.postMessage(contextPush(context));
}

function closePort(port: { current: MessagePort | null }) {
  port.current?.close();
  port.current = null;
  setPluginPageTextFocused(null);
  // The frame is gone, so a finger still down will not deliver touchend.
  feedDrawerSwipe({ phase: "cancel", x: 0, y: 0, time: 0, roomLeft: false, roomRight: false, selection: false });
}

function newNonce(): string {
  // getRandomValues, unlike randomUUID, also works on a plain-HTTP dashboard.
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
}

function clampTo(n: number, max: number) {
  return Math.min(Math.max(n, 0), Math.max(0, max));
}

function applyInput(call: BridgeCall, frame: HTMLIFrameElement | null) {
  switch (call.method) {
    case "input.touch": {
      if (!frame) return;
      const rect = frame.getBoundingClientRect();
      feedDrawerSwipe({
        phase: call.phase,
        x: rect.left + clampTo(call.x, rect.width),
        y: rect.top + clampTo(call.y, rect.height),
        time: call.time,
        roomLeft: call.roomLeft,
        roomRight: call.roomRight,
        selection: call.selection,
      });
      return;
    }
    case "input.key":
      // A page that is not the focused frame cannot type into the dashboard.
      if (document.activeElement !== frame) return;
      window.dispatchEvent(
        new CustomEvent("aoe-page-key", {
          detail: {
            key: call.key,
            code: call.code,
            metaKey: call.meta,
            ctrlKey: call.ctrl,
            altKey: call.alt,
            shiftKey: call.shift,
            repeat: call.repeat,
            typing: call.typing,
          },
        }),
      );
      return;
    case "input.focus":
      setPluginPageTextFocused(call.keyboard);
      return;
    default:
      return;
  }
}

/** A plugin page, full width. The frame gets an opaque origin: no dashboard storage, cookies, token or API; the bridge is its only data path. */
export function PluginPageView({
  pluginId,
  pageId,
  onBack,
  readOnly,
  cityhall,
  theme,
  link: rawLink,
  selectedSessionId,
  onSelectSession,
  renderSession,
  renderSessionMenu,
  banner,
}: Props) {
  const pages = usePluginPages();
  const readUiState = usePluginUiRead();
  const page = pages?.find((p) => p.plugin_id === pluginId && p.id === pageId);
  const opensLinks = page?.capabilities.includes("browser_open") ?? false;
  const hearsLink = page?.deep_link ?? false;
  const link = hearsLink && isDeepLinkValue(rawLink) ? rawLink : null;
  const linkRef = useRef(link);
  const [attempt, setAttempt] = useState(0);
  // Keyed by URL, not the page object, which a poll replaces whenever any plugin's pages change.
  const pageUrl = page?.url;
  const [minted, setMinted] = useState<{
    url: string;
    attempt: number;
    src: string | null;
    nonce: string;
    /** The page's revision when the ticket was asked for; its frame shows this one or a newer one. */
    revision?: string | null;
    /** Whether its links open by themselves: a sandbox applies only to the next document. */
    webLinks: boolean;
    /** Read with the revision: an open document keeps the policy it loaded with. */
    webImages: boolean;
    /** Whether the plugin had `speech.input` then: an older document does not gain it. */
    speech: boolean;
    refused?: boolean;
  } | null>(null);
  const [lost, setLost] = useState(false);
  // Each keyed by its frame, so the next one starts hidden and unexpired.
  const [loadedNonce, setLoadedNonce] = useState<string | null>(null);
  const [stalledNonce, setStalledNonce] = useState<string | null>(null);
  const viewRef = useRef<HTMLDivElement | null>(null);
  const frameRef = useRef<HTMLIFrameElement | null>(null);
  // A frame's second load is a new document behind the same window, so it no longer holds the handshake.
  const loads = useRef(0);
  // Transferred by the page with `ready`; a later document can never reach it, so nothing crosses a navigation.
  const port = useRef<MessagePort | null>(null);
  // The modes the page last heard in `context`, so a re-render with the same ones sends nothing.
  const pushedModes = useRef<string | null>(null);
  // Rides the frame URL's fragment, which never reaches the server; `ready` must echo it, so a document the page navigates to cannot take its identity unless the page hands it the nonce.
  const nonce = useRef<string | null>(null);
  // Sent over the open port alone, so a speech call through the window with it comes from the document that has the port, or from one that document gave it to.
  const tapNonce = useRef<string | null>(null);

  const wide = useIsWideViewport();
  const roomForBeside = useMediaQuery(BESIDE_MEDIA_QUERY, true);
  const [besidePref, toggleBeside] = usePersistedFlag(`aoe-plugin-page-split-beside:${pluginId}/${pageId}`, false);
  const side: SplitSide = roomForBeside && besidePref ? "beside" : "below";
  const ticket = page && minted?.url === page.url && minted.attempt === attempt ? minted : null;
  const webLinks = ticket?.webLinks ?? false;
  const loadsImages = page?.web_images ?? false;
  const webImages = ticket?.webImages ?? false;
  const mayDictate = page?.capabilities.includes("speech.input") ?? false;
  // Withdrawn for good from this document: a later grant waits for its reload.
  if (ticket?.speech && !mayDictate) setMinted({ ...ticket, speech: false });
  // A withdrawn permission ends with its document; a new one waits for the page's own reload.
  if ((webLinks && !opensLinks) || (webImages && !loadsImages)) setAttempt(attempt + 1);
  const frameNonce = ticket?.nonce ?? null;
  const loaded = !!ticket && loadedNonce === frameNonce;
  const stalled = !!ticket && stalledNonce === frameNonce;
  const revision = page?.revision;
  // Without a revision the file could not be read, or the Daemon is an older one.
  const newFile = !!ticket?.revision && !!revision && ticket.revision !== revision;
  const pageUpdated =
    newFile ||
    (!!ticket && ((opensLinks && !webLinks) || (loadsImages && !webImages) || (mayDictate && !ticket.speech)));
  // The split lives inside the framed page; an error in its place takes the session pane with it.
  const framed = !lost && !stalled && !(pages !== null && !page) && ticket?.src !== null && !ticket?.refused;
  const framing = framed && !!ticket?.src;
  // Whether the page's openSession opens the split instead of leaving the page. The page is full size until it does.
  const splitView = wide && !!page?.split_view && framed;
  const shown = splitView ? selectedSessionId : null;
  const [wantsMaximized, setMaximized] = useState(false);
  const splitOpen = shown !== null;
  const maximized = splitOpen && wantsMaximized;
  const fullscreen = useSyncExternalStore(onFullscreen, () => !!document.fullscreenElement);
  const {
    calls: speechCalls,
    dictation,
    offered: speech,
    row: dictationRow,
  } = usePageSpeech({
    enabled: mayDictate && !!ticket?.speech && !readOnly && !cityhall,
    // In full screen the frame covers the row.
    hidden: maximized || fullscreen,
    push: (data) => port.current?.postMessage(bridgePush("speech", data)),
  });
  const { keyboardHeight } = useMobileKeyboard();
  // A session below the page is where the keyboard opens, and clears it by itself.
  const coveredHeight = splitOpen && side === "below" ? 0 : keyboardHeight;
  // The hook leaves out the home indicator, which the frame reaches under.
  const keyboardTop = coveredHeight > 0 ? `calc(${coveredHeight}px + var(--safe-area-bottom))` : undefined;
  const selectionRef = useRef({ sessionId: shown, splitView });
  const openSessionRef = useRef<(id: string) => void>(navigateToSession);
  useEffect(() => {
    openSessionRef.current = splitView
      ? (id) => {
          setMaximized(false);
          onSelectSession(id);
        }
      : navigateToSession;
  }, [splitView, onSelectSession]);
  // On a narrowed viewport or with the page gone, the split drops its session, so the dashboard stops treating it as open.
  useEffect(() => {
    // Narrowing and frame loss have no handler to do this in; waiting for the first poll keeps a reload's `?session=`.
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-event-handler
    if (!splitView && selectedSessionId && pages !== null) onSelectSession(null);
  }, [splitView, selectedSessionId, onSelectSession, pages]);
  // Before paint, so the pane never renders without the dashboard's view of its session.
  useLayoutEffect(() => {
    setSplitPaneSession(shown);
    return () => setSplitPaneSession(null);
  }, [shown]);
  useEffect(() => {
    selectionRef.current = { sessionId: shown, splitView };
    port.current?.postMessage(bridgePush("selection", selectionRef.current));
  }, [shown, splitView]);
  // A split that closes with the focus inside leaves it on the body, so it goes back to the page.
  useEffect(() => {
    if (!splitOpen) return;
    return () => {
      if (document.activeElement === document.body) frameRef.current?.focus();
    };
  }, [splitOpen]);
  // A page opened while the modes were unsettled, such as before /api/about answered, learns the new ones.
  useEffect(
    () =>
      pushChangedModes(port, pushedModes, {
        readOnly,
        cityhall,
        pageUpdated,
        pluginId,
        pageId,
        link: linkRef.current,
        webLinks,
        webImages,
        speech,
      }),
    [readOnly, cityhall, pageUpdated, pluginId, pageId, webLinks, webImages, speech],
  );
  // A second link while the page is open arrives here instead of remounting it.
  useEffect(() => {
    linkRef.current = link;
    port.current?.postMessage(bridgePush("link", { link }));
  }, [link]);
  // Opening the same link again changes no URL, but the user may have moved on in the page.
  useEffect(() => {
    const openedAgain = (event: Event) => {
      const { path } = (event as CustomEvent<{ path: string }>).detail;
      const target = new URL(path, window.location.origin);
      const here = target.pathname === pluginPagePath({ plugin_id: pluginId, id: pageId });
      if (!here) return;
      setMaximized(false);
      if (hearsLink && target.searchParams.get("link") === link) {
        port.current?.postMessage(bridgePush("link", { link }));
      }
    };
    window.addEventListener(NAVIGATE_EVENT, openedAgain);
    return () => window.removeEventListener(NAVIGATE_EVENT, openedAgain);
  }, [link, hearsLink, pluginId, pageId]);

  // The tabs the open channel asked for; closing it drops them.
  const [tabs, setTabs] = useState<PageTabList | null>(null);
  const latestTabs = useLatestRef(tabs);
  const place = tabs?.selected ?? link;
  // Before paint, so no other row of the sidebar is marked first.
  useLayoutEffect(() => {
    setPagePlace(place);
    return () => setPagePlace(null);
  }, [place]);
  const pickTab = (id: string) => {
    setMaximized(false);
    setTabs((list) => list && { ...list, selected: id });
    port.current?.postMessage(bridgePush("tab", { id }));
  };
  const moveTab = (id: string, to: string) => {
    // The page can take a tab away while it is dragged, even the whole bar.
    const moved = (list: PageTabList | null) => {
      const at = (tab: string) => list?.tabs.findIndex((t) => t.id === tab && t.movable) ?? -1;
      return list && at(id) >= 0 && at(to) >= 0 ? { ...list, tabs: reorderTabs(list.tabs, at(id), at(to)) } : list;
    };
    if (moved(latestTabs.current) === latestTabs.current) return;
    setTabs(moved);
    port.current?.postMessage(bridgePush("tabMoved", { id, to }));
  };

  // The last request stays mounted after its menu closes, so a picker it opened can finish.
  const [menuRequest, setMenuRequest] = useState<SessionMenuRequest | null>(null);
  const menuResolve = useRef<((picked: string | null) => void) | null>(null);
  const menuKey = useRef(0);
  const [host] = useState(() => ({
    workerRequests: { running: 0 },
    setTabs: (list: PageTabList) => setTabs(list),
    openSession: (id: string, newTab: boolean) => (newTab ? openSessionTab(id) : openSessionRef.current(id)),
    openMenu: ({ x, y, ...rest }: MenuArgs): Promise<string | null> => {
      // The page sends frame coordinates, kept inside its frame; the menu floats in the dashboard viewport.
      const rect = frameRef.current?.getBoundingClientRect();
      menuResolve.current?.(null);
      return new Promise((resolve) => {
        menuResolve.current = resolve;
        menuKey.current += 1;
        setMenuRequest({
          key: menuKey.current,
          x: (rect?.left ?? 0) + Math.min(x, rect?.width ?? 0),
          y: (rect?.top ?? 0) + Math.min(y, rect?.height ?? 0),
          ...rest,
          onClose: resolve,
        });
      });
    },
  }));

  useEffect(
    () =>
      subscribeDrawerEngage(() => {
        port.current?.postMessage(bridgePush("blur", {}));
      }),
    [],
  );

  const attachFrame = useCallback(
    (frame: HTMLIFrameElement | null) => {
      frameRef.current = frame;
      loads.current = 0;
      closePort(port);
      speechCalls.drop();
      setTabs(null);
      menuResolve.current?.(null);
      setMenuRequest(null);
    },
    [speechCalls],
  );

  const installed = useRef({ revision, webLinks: opensLinks, webImages: loadsImages, speech: mayDictate });
  useEffect(() => {
    installed.current = { revision, webLinks: opensLinks, webImages: loadsImages, speech: mayDictate };
  }, [revision, opensLinks, loadsImages, mayDictate]);
  const reloadRef = useRef<(channel: MessagePort) => Promise<void>>(() => Promise.resolve());
  useEffect(() => {
    reloadRef.current = async (channel) => {
      const src = pageUrl && (await mintPluginPageTicket(pageUrl));
      if (!src) throw new BridgeRefusal("failed", "The page could not be opened again.");
      if (port.current !== channel) return;
      nonce.current = newNonce();
      setMinted({
        url: pageUrl,
        attempt,
        src,
        nonce: nonce.current,
        revision,
        webLinks: opensLinks,
        webImages: loadsImages,
        speech: mayDictate,
      });
    };
  }, [pageUrl, attempt, revision, opensLinks, loadsImages, mayDictate]);
  // The frame load authenticates with this ticket, so mint before rendering it.
  useEffect(() => {
    if (!pageUrl) return;
    let cancelled = false;
    const asked = installed.current;
    void mintPluginPageTicket(pageUrl).then((src) => {
      if (cancelled) return;
      nonce.current = newNonce();
      setMinted({ url: pageUrl, attempt, src, nonce: nonce.current, ...asked });
    });
    return () => {
      cancelled = true;
      // The ticket may work only once, so a plugin that comes back starts over.
      setMinted(null);
    };
  }, [pageUrl, attempt]);

  useEffect(() => {
    if (!framing || loaded) return;
    const timer = setTimeout(() => setStalledNonce(frameNonce), FRAME_LOAD_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [framing, loaded, frameNonce]);

  // Installed before the frame exists, so a page's handshake cannot beat it.
  useEffect(() => {
    if (!page) return;
    const grants = { capabilities: page.capabilities, readOnly, cityhall, origin: window.location.origin };
    const serve = (channel: MessagePort) => (e: MessageEvent) => {
      const call = parseRequest(e.data);
      if (!call) return;
      const reply = (message: (id: BridgeId) => unknown) => {
        if (call.id !== undefined) channel.postMessage(message(call.id));
      };
      const resolved = resolveRequest(call, grants);
      if ("error" in resolved) {
        reply((id) => bridgeError(id, resolved.error, resolved.message));
        return;
      }
      if (resolved.call.method.startsWith("input.")) {
        // A header page has no session drawer. Feeding the swipe would still blur its field.
        if (resolved.call.method !== "input.touch" || page.placement === "sidebar") {
          applyInput(resolved.call, frameRef.current);
        }
        reply((id) => bridgeReply(id, null));
        return;
      }
      // A call that outlives its frame must not open a menu over the next one.
      const live: PageHost = {
        workerRequests: host.workerRequests,
        readUiState,
        openSession: host.openSession,
        openMenu: (r) =>
          port.current === channel ? host.openMenu({ ...r, source: page.title }) : Promise.resolve(null),
        setTabs: (list) => {
          if (port.current === channel) host.setTabs(list);
        },
        pageUpdated,
        reload: () => reloadRef.current(channel),
        speech: speechCalls,
      };
      runCall(resolved.call, page.plugin_id, live).then(
        (result) => reply((id) => bridgeReply(id, result)),
        (e: unknown) =>
          reply((id) =>
            e instanceof BridgeRefusal
              ? bridgeError(id, e.code, e.message)
              : bridgeError(id, "failed", `${call.method} failed.`),
          ),
      );
    };
    // An open channel resolves against the current modes, not those at its handshake.
    if (port.current) port.current.onmessage = serve(port.current);
    const onMessage = (event: MessageEvent) => {
      // `event.origin` is "null" for the sandboxed frame; only the window identifies it.
      const frame = frameRef.current?.contentWindow;
      if (!frame || event.source !== frame || loads.current > 1) return;
      const req = parseRequest(event.data);
      if (port.current) {
        // The page script's way for a tap to reach getUserMedia, which must run before anything is awaited.
        if (req?.method.startsWith("speech.") && event.data.tapNonce === tapNonce.current) serve(port.current)(event);
        return;
      }
      // Sent by the Daemon's 401 page, whose status the dashboard cannot read.
      if (req?.method === "signInFailed") {
        setMinted((m) => m && { ...m, refused: true });
        return;
      }
      const channel = event.ports[0];
      if (
        req?.method !== "ready" ||
        req.id === undefined ||
        !channel ||
        !nonce.current ||
        req.params.nonce !== nonce.current
      )
        return;
      port.current = channel;
      tapNonce.current = newNonce();
      channel.onmessage = serve(channel);
      channel.postMessage({ ...bridgeReply(req.id, null), tapNonce: tapNonce.current });
      pushedModes.current = null;
      pushChangedModes(port, pushedModes, {
        readOnly,
        cityhall,
        pageUpdated,
        pluginId,
        pageId,
        link: linkRef.current,
        webLinks,
        webImages,
        speech,
      });
      if (theme) channel.postMessage(bridgePush("theme", themePayload(theme)));
      channel.postMessage(bridgePush("selection", selectionRef.current));
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [
    page,
    pluginId,
    pageId,
    readOnly,
    cityhall,
    pageUpdated,
    theme,
    host,
    webLinks,
    webImages,
    speech,
    speechCalls,
    readUiState,
  ]);

  useEffect(
    () =>
      subscribeTheme(() => {
        const next = getResolvedTheme();
        if (next) port.current?.postMessage(bridgePush("theme", themePayload(next)));
      }),
    [],
  );

  const onFrameLoad = () => {
    loads.current += 1;
    if (loads.current === 1) setLoadedNonce(nonce.current);
    if (loads.current > 1) {
      closePort(port);
      speechCalls.drop();
      setTabs(null);
      menuResolve.current?.(null);
      setMenuRequest(null);
      setLost(true);
    }
  };

  const reopen = ({ currentTarget }: { currentTarget: HTMLButtonElement }) => {
    // The button goes away, so the view keeps the keyboard's place. A lasting tabindex would take the focus on any click.
    if (document.activeElement === currentTarget && viewRef.current) {
      viewRef.current.tabIndex = -1;
      viewRef.current.focus({ preventScroll: true });
    }
    setLost(false);
    setAttempt((a) => a + 1);
  };

  let body = null;
  if (pages !== null && !page) {
    body = <Empty title="Page not found" detail={`No active plugin ${pluginId} declares a page ${pageId}.`} />;
  } else if (page && ticket?.src === null) {
    body = <Empty title="This page could not be opened" detail="Reload the dashboard to try again." />;
  } else if (stalled || ticket?.refused) {
    body = (
      <Empty
        title={stalled ? "This page did not load" : "This page could not sign in"}
        detail={stalled ? "It took too long to answer." : "The server refused its sign-in."}
      >
        <button onClick={reopen} className={`mt-3 ${BUTTON_SECONDARY}`}>
          Retry
        </button>
      </Empty>
    );
  } else if (lost) {
    body = (
      <Empty title="This page reloaded itself" detail="Its connection to the dashboard was closed.">
        <button onClick={reopen} className={`mt-3 ${BUTTON_SECONDARY}`}>
          Reopen
        </button>
      </Empty>
    );
  } else if (page && ticket?.src) {
    body = (
      <SplitLayout
        side={side}
        maximized={maximized}
        page={(dragging) => (
          <iframe
            key={ticket.nonce}
            ref={attachFrame}
            title={page.title}
            src={`${ticket.src}#${ticket.nonce}`}
            sandbox={webLinks ? `${SANDBOX} ${LINK_TOKENS}` : SANDBOX}
            // For a video's full-screen button. Not `allow="fullscreen"`: WebKit ignores it on this sandboxed frame.
            allowFullScreen
            // Only Chromium needs this for `navigator.clipboard.writeText` on a click.
            allow="clipboard-write"
            // The dashboard URL carries `?link=` and `?session=`, which the page must not read from `document.referrer`.
            referrerPolicy="no-referrer"
            onLoad={onFrameLoad}
            // Invisible until loaded: WebKit paints a loading frame white over any background.
            // No pointer events mid-drag: the frame would swallow the divider's mousemoves.
            className={`flex-1 min-h-0 w-full border-0 bg-surface-900 ${loaded ? "" : "invisible"} ${dragging ? "pointer-events-none" : ""}`}
            style={{ marginBottom: keyboardTop }}
            data-aoe-plugin-page=""
            data-testid="plugin-page-frame"
          />
        )}
        row={
          <PageDictation
            {...dictationRow}
            dictation={dictation}
            focusFrame={() => frameRef.current?.focus()}
            keyboardTop={keyboardTop}
          />
        }
        session={
          shown && (
            <SessionPane
              session={renderSession()}
              side={side}
              onToggleSide={roomForBeside && !maximized ? toggleBeside : null}
              maximized={maximized}
              onToggleMaximized={() => setMaximized(!maximized)}
              onOpenFull={() => navigateToSession(shown)}
              onClose={() => onSelectSession(null)}
            />
          )
        }
      />
    );
  }

  return (
    <div
      ref={viewRef}
      onBlur={({ target, currentTarget }) => {
        // The window losing the focus blurs it too, but it stays the active element.
        if (target === currentTarget && document.activeElement !== currentTarget)
          currentTarget.removeAttribute("tabindex");
      }}
      className="flex-1 flex flex-col overflow-hidden bg-surface-900 outline-none"
      data-testid="plugin-page-view"
    >
      <PageHeader
        title={page?.title ?? pageId}
        onBack={onBack}
        placement={pages == null ? null : page?.placement === "sidebar" ? "sidebar" : "header"}
        wide={wide}
        tabs={tabs?.tabs.length ? tabs : null}
        onPickTab={pickTab}
        onMoveTab={moveTab}
      />
      {/* The setup form only: the row over the frame shows what went wrong. */}
      <DictationNotices dictation={{ ...dictation, problem: null }} />
      {banner && <div className={`md:hidden mx-4 mb-3 ${PHONE_BANNER_CARD}`}>{banner}</div>}
      {body}
      {menuRequest && renderSessionMenu(menuRequest)}
    </div>
  );
}

/** A header page uses the app header on a wide screen and a back row on a phone. A sidebar page uses the header
 *  slot. The page's tabs take the place of its title, which TopBar hides where it draws that itself. Until the page
 *  list arrives, it draws nothing. */
function PageHeader({
  title,
  onBack,
  placement,
  wide,
  tabs,
  onPickTab,
  onMoveTab,
}: {
  title: string;
  onBack: () => void;
  placement: "header" | "sidebar" | null;
  wide: boolean;
  tabs: PageTabList | null;
  onPickTab: (id: string) => void;
  onMoveTab: (id: string, to: string) => void;
}) {
  const slot = useHeaderPageSlot();
  const focusedTabRef = useRef<string | null>(null);
  if (placement === null) return null;
  const bar = tabs && (
    <PageTabs
      pageTitle={title}
      list={tabs}
      onPick={onPickTab}
      onMove={onMoveTab}
      compact={!wide}
      focusedRef={focusedTabRef}
    />
  );
  if (slot) {
    return createPortal(
      bar ??
        (wide && placement === "sidebar" && (
          <span
            className="min-w-0 max-w-80 truncate text-[13px] md:text-body font-medium text-text-primary"
            title={title}
          >
            {title}
          </span>
        )),
      slot,
    );
  }
  if (placement === "sidebar") return null;
  return (
    <div data-testid="plugin-page-header" className="shrink-0 bg-surface-900 flex items-center gap-3 px-4 py-3">
      <button
        ref={pageBackRef}
        data-page-back=""
        type="button"
        onClick={onBack}
        aria-label="Back"
        className="relative tap-44 w-10 h-10 shrink-0 flex items-center justify-center rounded-full float-control text-text-secondary cursor-pointer active:scale-95 transition-transform"
      >
        <ChevronLeft className="size-5" strokeWidth={1.75} aria-hidden />
      </button>
      {bar ?? <h1 className="min-w-0 truncate text-[22px] font-semibold text-text-primary">{title}</h1>}
      <div className="ml-auto empty:hidden">
        <ErrorCount />
      </div>
    </div>
  );
}

/** Both panes keep their tree position, so opening, closing or moving the split never reloads the page frame, and
 *  moving it never remounts the session. */
function SplitLayout({
  side,
  maximized,
  page,
  row,
  session,
}: {
  side: SplitSide;
  /** The session pane takes the whole split; the page stays mounted, hidden. */
  maximized: boolean;
  page: (dragging: boolean) => ReactNode;
  /** Over the page. */
  row: ReactNode;
  /** Null leaves the page at full size. */
  session: ReactNode;
}) {
  const { storageKey, size, separator, cursor, growKey, shrinkKey } = SPLIT_SIDES[side];
  const [fractions, setFractions] = useState(() => ({ below: loadSplit("below"), beside: loadSplit("beside") }));
  const fraction = fractions[side];
  // The side being dragged: a window resized across the breakpoint mid-drag ends the drag instead of resizing the other side.
  const [dragged, setDragged] = useState<SplitSide | null>(null);
  const dragging = dragged === side;
  const ref = useRef<HTMLDivElement>(null);

  /** `next` within what fits: beside a sidebar the smallest share can be too narrow for the pane's header. */
  const fit = useCallback(
    (next: number) => {
      const width = side === "beside" && ref.current?.clientWidth;
      return clampSplit(next, width ? Math.max(MIN_SPLIT, MIN_BESIDE_WIDTH / width) : MIN_SPLIT);
    },
    [side],
  );
  const settle = (next: number) => {
    setFractions((f) => ({ ...f, [side]: next }));
    safeSetItem(storageKey, String(next));
    // Terminals re-fit on resize.
    window.dispatchEvent(new Event("resize"));
  };
  const percent = Math.round(fraction * 100);
  const keySteps: Record<string, number> = {
    [growKey]: fraction + SPLIT_STEP,
    [shrinkKey]: fraction - SPLIT_STEP,
    Home: MIN_SPLIT,
    End: MAX_SPLIT,
  };

  useEffect(() => {
    if (!dragging) return;
    let latest: number | null = null;
    const onMove = (e: MouseEvent) => {
      const rect = ref.current?.getBoundingClientRect();
      if (!rect?.[size]) return;
      const next = fit(
        size === "width" ? (rect.right - e.clientX) / rect.width : (rect.bottom - e.clientY) / rect.height,
      );
      latest = next;
      setFractions((f) => ({ ...f, [side]: next }));
    };
    const onUp = () => {
      setDragged(null);
      window.dispatchEvent(new Event("resize"));
    };
    document.addEventListener("mousemove", onMove);
    document.addEventListener("mouseup", onUp);
    document.body.style.cursor = cursor;
    document.body.style.userSelect = "none";
    return () => {
      document.removeEventListener("mousemove", onMove);
      document.removeEventListener("mouseup", onUp);
      document.body.style.cursor = "";
      document.body.style.userSelect = "";
      setDragged(null);
      if (latest !== null) safeSetItem(storageKey, String(latest));
    };
  }, [dragging, side, size, storageKey, cursor, fit]);

  // Terminals re-fit on resize.
  useEffect(() => {
    window.dispatchEvent(new Event("resize"));
  }, [maximized, side]);

  return (
    <div ref={ref} className={`flex-1 min-h-0 flex ${side === "below" ? "flex-col" : ""}`}>
      <div className={maximized ? "hidden" : "relative flex-1 min-w-0 min-h-0 flex flex-col"}>
        {page(dragging)}
        {row}
      </div>
      {session && (
        <>
          <div
            hidden={maximized}
            role="separator"
            aria-orientation={separator}
            aria-label="Resize split"
            aria-valuemin={MIN_SPLIT * 100}
            aria-valuemax={MAX_SPLIT * 100}
            aria-valuenow={percent}
            tabIndex={0}
            data-testid="plugin-page-split-resize"
            onMouseDown={(e) => {
              e.preventDefault();
              setDragged(side);
            }}
            onKeyDown={(e) => {
              const next = keySteps[e.key];
              if (next === undefined) return;
              e.preventDefault();
              settle(fit(next));
            }}
            className={`${side === "below" ? "h-1 cursor-row-resize" : "w-1 cursor-col-resize"} shrink-0 bg-surface-700/60 hover:bg-brand-600/50 transition-colors duration-75 focus-visible:outline-none focus-visible:bg-brand-500`}
          />
          <div
            className="shrink-0 min-h-0 flex flex-col overflow-hidden"
            style={{
              [size]: maximized ? "100%" : `${percent}%`,
              minWidth: side === "beside" ? MIN_BESIDE_WIDTH : undefined,
            }}
            data-testid="plugin-page-split-session"
          >
            {session}
          </div>
        </>
      )}
    </div>
  );
}

function Empty({ title, detail, children }: { title: string; detail: string; children?: ReactNode }) {
  return (
    <div className="px-4 py-10 text-center" data-testid="plugin-page-empty">
      <p className="text-sm font-medium text-text-secondary">{title}</p>
      <p className="mt-1 text-[13px] md:text-body text-text-muted">{detail}</p>
      {children}
    </div>
  );
}

const PANE_BUTTON =
  "w-6 h-6 shrink-0 flex items-center justify-center rounded cursor-pointer text-text-muted hover:text-text-primary hover:bg-surface-700/50";

function SessionPane({
  session,
  side,
  onToggleSide,
  maximized,
  onToggleMaximized,
  onOpenFull,
  onClose,
}: {
  session: { title: string; view: ReactNode } | null;
  side: SplitSide;
  /** Null without room beside the page, or while the pane covers it. */
  onToggleSide: (() => void) | null;
  maximized: boolean;
  onToggleMaximized: () => void;
  onOpenFull: () => void;
  onClose: () => void;
}) {
  const MaxIcon = maximized ? Minimize2 : Maximize2;
  const maxLabel = maximized ? "Restore split" : "Maximize session";
  const SideIcon = side === "beside" ? Rows2 : Columns2;
  const sideLabel = side === "beside" ? "Show session below" : "Show session beside";
  const maxButton = useRef<HTMLButtonElement>(null);
  // A narrowed window removes the side button; focus on it moves to its neighbour, not the document body.
  const keepFocus = useCallback((button: HTMLButtonElement) => {
    return () => {
      if (document.activeElement === button) maxButton.current?.focus();
    };
  }, []);
  return (
    <>
      <div className="shrink-0 flex items-center gap-1 pl-3 pr-2 h-8 border-b border-surface-700/60 bg-surface-850">
        <span
          className="flex-1 min-w-0 truncate text-xs md:text-meta font-mono text-text-bright"
          data-testid="plugin-page-split-title"
        >
          {session?.title}
        </span>
        {onToggleSide && (
          <button
            ref={keepFocus}
            onClick={onToggleSide}
            className={PANE_BUTTON}
            aria-label={sideLabel}
            title={sideLabel}
          >
            <SideIcon size={14} aria-hidden="true" />
          </button>
        )}
        <button
          ref={maxButton}
          onClick={onToggleMaximized}
          className={PANE_BUTTON}
          aria-label={maxLabel}
          aria-pressed={maximized}
          title={maxLabel}
        >
          <MaxIcon size={14} aria-hidden="true" />
        </button>
        <button onClick={onOpenFull} className={PANE_BUTTON} aria-label="Open full" title="Open full">
          <ExternalLink size={14} aria-hidden="true" />
        </button>
        <button onClick={onClose} className={PANE_BUTTON} aria-label="Close session" title="Close session">
          <X size={14} aria-hidden="true" />
        </button>
      </div>
      {session?.view ?? <Empty title="Session not found" detail="It may have been deleted." />}
    </>
  );
}
