import { useEffect, useRef } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import type { PluginPage } from "../lib/api";
import { isStandalone } from "../lib/platform";
import { listedPluginPages, pluginPagePath } from "../lib/pluginPages";
import { safeGetItem, safeRemoveItem, safeSetItem } from "../lib/safeStorage";

/** Holds a session id, or the path of a plugin page. */
export const LAST_SESSION_KEY = "aoe-last-session-id";

const PLUGIN_PAGE_PREFIX = "/plugins/";

const isListedPage = (pages: PluginPage[] | null, path: string | null) =>
  listedPluginPages(pages).some((page) => pluginPagePath(page) === path);

/** Restore only in a standalone PWA, and only until the first navigation. */
export function useLastSessionRestore(params: {
  activeSessionId: string | null;
  /** The routed plugin page. Once it is known to be listed, it is remembered instead of the session in its split pane. */
  activePluginPagePath: string | null;
  sessions: readonly { id: string }[];
  sessionsLoaded: boolean;
  /** The list omits the trash; a saved session that is not in it may be trashed rather than deleted. */
  trashedCount: number;
  trashLoaded: boolean;
  loadTrash: () => void;
  /** `null` only before the first plugin UI snapshot; a failed poll keeps the last one. */
  pluginPages: PluginPage[] | null;
}): void {
  const {
    activeSessionId,
    activePluginPagePath,
    sessions,
    sessionsLoaded,
    trashedCount,
    trashLoaded,
    loadTrash,
    pluginPages,
  } = params;
  const navigate = useNavigate();
  const location = useLocation();
  const open = isListedPage(pluginPages, activePluginPagePath) ? activePluginPagePath : activeSessionId;

  // Still on the entry the app started with. The key alone does not tell: Back to that entry has "default" again.
  const launching = useRef(true);
  /** What was stored when the app started. */
  const launchedWith = useRef<string | null>(null);

  useEffect(() => {
    if (location.pathname !== "/" || location.key !== "default") launching.current = false;
    if (open) {
      safeSetItem(LAST_SESSION_KEY, open);
    } else if (location.pathname === "/" && !launching.current) {
      safeRemoveItem(LAST_SESSION_KEY);
    }
  }, [open, location.pathname, location.key]);

  useEffect(() => {
    /* eslint-disable react-you-might-not-need-an-effect/no-event-handler */
    if (!launching.current || !isStandalone()) return;
    const forget = () => {
      launching.current = false;
      safeRemoveItem(LAST_SESSION_KEY);
    };
    const saved = safeGetItem(LAST_SESSION_KEY);
    launchedWith.current ??= saved;
    if (!saved || saved !== launchedWith.current) {
      // Ends the launch: what another window stores must neither open here nor be deleted.
      launching.current = false;
      return;
    }
    if (saved.startsWith(PLUGIN_PAGE_PREFIX)) {
      if (pluginPages === null) return;
      if (isListedPage(pluginPages, saved)) {
        navigate(saved, { replace: true });
      } else {
        forget();
      }
      return;
    }
    if (!sessionsLoaded) return;
    /* eslint-enable react-you-might-not-need-an-effect/no-event-handler */
    // eslint-disable-next-line react-you-might-not-need-an-effect/no-pass-data-to-parent
    if (sessions.some((s) => s.id === saved)) {
      navigate(`/session/${encodeURIComponent(saved)}`, { replace: true });
    } else if (trashedCount > 0 && !trashLoaded) {
      // Kept while the trash lookup is pending or failing; the rows landing re-run this effect.
      loadTrash();
    } else {
      forget();
    }
  }, [
    location.key,
    location.pathname,
    open,
    sessionsLoaded,
    sessions,
    trashedCount,
    trashLoaded,
    loadTrash,
    pluginPages,
    navigate,
  ]);
}
