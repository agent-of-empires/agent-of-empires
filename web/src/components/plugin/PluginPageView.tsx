import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";
import { ChevronLeft } from "lucide-react";
import {
  fetchPluginUiState,
  fetchPluginSessions,
  invokePluginAction,
  mintPluginPageTicket,
  setSessionArchive,
  trashSession,
} from "../../lib/api";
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
} from "../../lib/pluginBridge";
import { isDeepLinkValue } from "../../lib/pluginHref";
import { usePluginPages } from "../../lib/pluginUiContext";
import type { SessionMenuRequest } from "./PluginSessionMenu";
import { openSessionTab, requestOpenSession } from "../../lib/sessionRoute";
import { getResolvedTheme, subscribeTheme, type ResolvedTheme } from "../../lib/theme";
import { useHeaderPageSlot } from "../../lib/headerSlot";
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
  /** The host session menu for `session.contextMenu`. */
  renderSessionMenu: (request: SessionMenuRequest) => ReactNode;
  /** The app's banners on a phone, under the page's header. */
  banner?: ReactNode;
}

type MenuArgs = Omit<SessionMenuRequest, "key" | "onClose">;

interface PageHost {
  /** `newTab` opens the session page in a new browser tab. */
  openSession: (id: string, newTab: boolean) => void;
  /** Resolves with the picked page item's id, or null. */
  openMenu: (request: Omit<MenuArgs, "source">) => Promise<string | null>;
}

// A frame still loading after this is shown as failed rather than left blank.
const FRAME_LOAD_TIMEOUT_MS = 15_000;

/** The `context` push: sent after `ready`, and again when `readOnly` or `cityhall` changes. */
function contextPush(readOnly: boolean, cityhall: boolean, pluginId: string, pageId: string, link: string | null) {
  return bridgePush("context", { readOnly, cityhall, pluginId, pageId, bridgeVersion: BRIDGE_VERSION, link });
}

/** Sends a `context` push on the open port unless the page already has these modes. */
function pushChangedModes(
  port: { current: MessagePort | null },
  pushed: { current: string | null },
  context: { readOnly: boolean; cityhall: boolean; pluginId: string; pageId: string; link: string | null },
) {
  const modes = `${context.readOnly}:${context.cityhall}`;
  if (!port.current || pushed.current === modes) return;
  pushed.current = modes;
  const { readOnly, cityhall, pluginId, pageId, link } = context;
  port.current.postMessage(contextPush(readOnly, cityhall, pluginId, pageId, link));
}

function closePort(port: { current: MessagePort | null }) {
  port.current?.close();
  port.current = null;
}

function newNonce(): string {
  // getRandomValues, unlike randomUUID, also works on a plain-HTTP dashboard.
  return Array.from(crypto.getRandomValues(new Uint8Array(16)), (b) => b.toString(16).padStart(2, "0")).join("");
}

async function runCall(call: BridgeCall, pluginId: string, host: PageHost): Promise<unknown> {
  switch (call.method) {
    case "ready":
      return null;
    case "sessions.list": {
      const reply = await fetchPluginSessions(pluginId);
      if (!reply) throw new Error("sessions unavailable");
      return reply.sessions;
    }
    case "plugins.uiState": {
      const reply = await fetchPluginUiState();
      if (!reply) throw new Error("ui state unavailable");
      return reply;
    }
    case "action": {
      // Always the frame's own plugin: a page can never reach another plugin's worker.
      const reply = await invokePluginAction(pluginId, call.action, call.sessionId, call.params);
      if (!reply) throw new Error("action refused");
      return reply;
    }
    case "openSession":
      host.openSession(call.sessionId, call.newTab);
      return null;
    // Null, not the session row, which is wider than the summary sessions.list hands a page.
    case "session.archive":
      await requireListed(pluginId, call.sessionId);
      if (!(await setSessionArchive(call.sessionId, true))) throw new Error("archive failed");
      return null;
    case "session.trash":
      await requireListed(pluginId, call.sessionId);
      if (!(await trashSession(call.sessionId))) throw new Error("trash failed");
      return null;
    case "session.contextMenu": {
      await requireListed(pluginId, call.sessionId);
      const { sessionId, x, y, items } = call;
      return host.openMenu({ sessionId, x, y, items });
    }
  }
}

/** Only an exact id from sessions.list, which is scoped to the plugin host's profile, reaches the lifecycle API. */
async function requireListed(pluginId: string, sessionId: string) {
  const reply = await fetchPluginSessions(pluginId);
  if (!reply) throw new Error("sessions unavailable");
  if (!reply.sessions.some((s) => s.id === sessionId)) {
    throw new BridgeRefusal("invalid_params", `No session ${sessionId} in this profile.`);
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
  renderSessionMenu,
  banner,
}: Props) {
  const pages = usePluginPages();
  const page = pages?.find((p) => p.plugin_id === pluginId && p.id === pageId);
  const link = page?.deep_link && isDeepLinkValue(rawLink) ? rawLink : null;
  const linkRef = useRef(link);
  const [attempt, setAttempt] = useState(0);
  // Keyed by URL, not the page object, which a poll replaces whenever any plugin's pages change.
  const pageUrl = page?.url;
  const [minted, setMinted] = useState<{ url: string; attempt: number; ok: boolean; nonce: string } | null>(null);
  const [lost, setLost] = useState(false);
  // Each keyed by attempt, so a retry starts hidden and unexpired.
  const [loadedAttempt, setLoadedAttempt] = useState<number | null>(null);
  const [stalledAttempt, setStalledAttempt] = useState<number | null>(null);
  const loaded = loadedAttempt === attempt;
  const stalled = stalledAttempt === attempt;
  const frameRef = useRef<HTMLIFrameElement | null>(null);
  // A frame's second load is a new document behind the same window, so it no longer holds the handshake.
  const loads = useRef(0);
  // Transferred by the page with `ready`; a later document can never reach it, so nothing crosses a navigation.
  const port = useRef<MessagePort | null>(null);
  // The modes the page last heard in `context`, so a re-render with the same ones sends nothing.
  const pushedModes = useRef<string | null>(null);
  // Rides the frame URL's fragment, which never reaches the server; `ready` must echo it, so a document the page navigates to cannot take its identity.
  const nonce = useRef<string | null>(null);

  const ticket = page && minted?.url === page.url && minted.attempt === attempt ? minted : null;
  const framing = !lost && !stalled && !!ticket?.ok;
  // A page opened while the modes were unsettled, such as before /api/about answered, learns the new ones.
  useEffect(
    () => pushChangedModes(port, pushedModes, { readOnly, cityhall, pluginId, pageId, link: linkRef.current }),
    [readOnly, cityhall, pluginId, pageId],
  );
  // A second link while the page is open arrives here instead of remounting it.
  useEffect(() => {
    linkRef.current = link;
    port.current?.postMessage(bridgePush("link", { link }));
  }, [link]);

  // The last request stays mounted after its menu closes, so a picker it opened can finish.
  const [menuRequest, setMenuRequest] = useState<SessionMenuRequest | null>(null);
  const menuResolve = useRef<((picked: string | null) => void) | null>(null);
  const menuKey = useRef(0);
  const [host] = useState(() => ({
    // The route, not just the id: a session the dashboard has not loaded, such as one in Trash, still opens.
    openSession: (id: string, newTab: boolean) =>
      newTab ? openSessionTab(id) : requestOpenSession(id, `/session/${encodeURIComponent(id)}`),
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

  const attachFrame = useCallback((frame: HTMLIFrameElement | null) => {
    frameRef.current = frame;
    loads.current = 0;
    closePort(port);
  }, []);

  // The frame load authenticates with the ticket this sets, so mint before rendering it.
  useEffect(() => {
    if (!pageUrl) return;
    let cancelled = false;
    void mintPluginPageTicket(pageUrl).then((ok) => {
      if (cancelled) return;
      nonce.current = newNonce();
      setMinted({ url: pageUrl, attempt, ok, nonce: nonce.current });
    });
    return () => {
      cancelled = true;
    };
  }, [pageUrl, attempt]);

  useEffect(() => {
    if (!framing || loaded) return;
    const timer = setTimeout(() => setStalledAttempt(attempt), FRAME_LOAD_TIMEOUT_MS);
    return () => clearTimeout(timer);
  }, [framing, loaded, attempt]);

  // Installed before the frame exists, so a page's handshake cannot beat it.
  useEffect(() => {
    if (!page) return;
    const grants = { capabilities: page.capabilities, readOnly, cityhall };
    const serve = (channel: MessagePort) => (e: MessageEvent) => {
      const call = parseRequest(e.data);
      if (!call) return;
      const resolved = resolveRequest(call, grants);
      if ("error" in resolved) {
        channel.postMessage(bridgeError(call.id, resolved.error, resolved.message));
        return;
      }
      // A call that outlives its frame must not open a menu over the next one.
      const live: PageHost = {
        openSession: host.openSession,
        openMenu: (r) =>
          port.current === channel ? host.openMenu({ ...r, source: page.title }) : Promise.resolve(null),
      };
      runCall(resolved.call, page.plugin_id, live).then(
        (result) => channel.postMessage(bridgeReply(call.id, result)),
        (e: unknown) =>
          channel.postMessage(
            e instanceof BridgeRefusal
              ? bridgeError(call.id, e.code, e.message)
              : bridgeError(call.id, "failed", `${call.method} failed.`),
          ),
      );
    };
    // An open channel resolves against the current modes, not those at its handshake.
    if (port.current) port.current.onmessage = serve(port.current);
    const onMessage = (event: MessageEvent) => {
      // `event.origin` is "null" for the sandboxed frame; only the window identifies it.
      const frame = frameRef.current?.contentWindow;
      if (!frame || event.source !== frame || loads.current > 1 || port.current) return;
      const req = parseRequest(event.data);
      const channel = event.ports[0];
      if (req?.method !== "ready" || !channel || !nonce.current || req.params.nonce !== nonce.current) return;
      port.current = channel;
      channel.onmessage = serve(channel);
      channel.postMessage(bridgeReply(req.id, null));
      pushedModes.current = null;
      pushChangedModes(port, pushedModes, { readOnly, cityhall, pluginId, pageId, link: linkRef.current });
      if (theme) channel.postMessage(bridgePush("theme", themePayload(theme)));
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [page, pluginId, pageId, readOnly, cityhall, theme, host]);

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
    if (loads.current === 1) setLoadedAttempt(attempt);
    if (loads.current > 1) {
      closePort(port);
      menuResolve.current?.(null);
      setMenuRequest(null);
      setLost(true);
    }
  };

  const reopen = () => {
    setLost(false);
    setAttempt((a) => a + 1);
  };

  let body = null;
  if (pages !== null && !page) {
    body = <Empty title="Page not found" detail={`No active plugin ${pluginId} declares a page ${pageId}.`} />;
  } else if (page && ticket?.ok === false) {
    body = <Empty title="This page could not be opened" detail="Reload the dashboard to try again." />;
  } else if (stalled) {
    body = (
      <Empty title="This page did not load" detail="It took too long to answer.">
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
  } else if (page && ticket?.ok) {
    body = (
      <iframe
        key={attempt}
        ref={attachFrame}
        title={page.title}
        src={`${page.url}#${ticket.nonce}`}
        sandbox="allow-scripts allow-downloads"
        // The dashboard URL carries `?link=`, which the page must not read from `document.referrer`.
        referrerPolicy="no-referrer"
        onLoad={onFrameLoad}
        // Invisible until loaded: WebKit paints a loading frame white over any background.
        className={`flex-1 min-h-0 w-full border-0 bg-surface-900 ${loaded ? "" : "invisible"}`}
        data-testid="plugin-page-frame"
      />
    );
  }

  return (
    <div className="flex-1 flex flex-col overflow-hidden bg-surface-900" data-testid="plugin-page-view">
      <PageHeader title={page?.title ?? pageId} onBack={onBack} />
      {banner && <div className={`md:hidden mx-4 mb-3 ${PHONE_BANNER_CARD}`}>{banner}</div>}
      {body}
      {menuRequest && renderSessionMenu(menuRequest)}
    </div>
  );
}

/** A wide screen has no row of its own, the app header showing Back and the title; a phone gets a round back button beside a large title. */
function PageHeader({ title, onBack }: { title: string; onBack: () => void }) {
  const slot = useHeaderPageSlot();
  if (slot) return null;
  return (
    <div data-testid="plugin-page-header" className="shrink-0 bg-surface-900 flex items-center gap-3 px-4 py-3">
      <button
        type="button"
        onClick={onBack}
        aria-label="Back"
        className="w-10 h-10 shrink-0 flex items-center justify-center rounded-full float-control text-text-secondary cursor-pointer active:scale-95 transition-transform"
      >
        <ChevronLeft className="size-5" strokeWidth={1.75} aria-hidden />
      </button>
      <h1 className="min-w-0 truncate text-[22px] font-semibold text-text-primary">{title}</h1>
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
