// The page bridge's call runner: runs a call resolveRequest allowed. See docs/plugin-api.md#page-bridge.

import {
  callPluginWorker,
  fetchPluginSessions,
  invokePluginAction,
  setSessionArchive,
  trashSession,
  type PluginUiState,
} from "../../lib/api";
import { BridgeRefusal, type BridgeCall, type PageTabs } from "../../lib/pluginBridge";
import { openExternalHref } from "../../lib/pluginHref";
import { readOnceMore, sendOnce } from "../../lib/readRetry";
import type { SessionMenuRequest } from "./PluginSessionMenu";
import type { PageSpeechCalls } from "./usePageSpeech";
import { toastBus } from "../../lib/toastBus";

export type MenuArgs = Omit<SessionMenuRequest, "key" | "onClose">;

/** How many `request` calls one page may have running. The worker answers them over a single pipe. */
const MAX_WORKER_REQUESTS = 4;

export interface PageHost {
  /** The page's running `request` calls. One object per open page, so a poll does not reset the count. */
  workerRequests: { running: number };
  readUiState: () => Promise<PluginUiState | null>;
  /** `newTab` opens the session page in a new browser tab, split view or not. */
  openSession: (id: string, newTab: boolean) => void;
  /** Resolves with the picked page item's id, or null. */
  openMenu: (request: Omit<MenuArgs, "source">) => Promise<string | null>;
  setTabs: (tabs: PageTabs) => void;
  /** Another version of the page's file is installed. */
  pageUpdated: boolean;
  /** Swaps the frame for one with the page's installed version; rejects and keeps it when that can't be done. */
  reload: () => Promise<void>;
  speech: PageSpeechCalls;
}

export async function runCall(call: BridgeCall, pluginId: string, host: PageHost): Promise<unknown> {
  switch (call.method) {
    case "ready":
      return null;
    case "sessions.list": {
      const reply = await fetchPluginSessions(pluginId);
      if (!reply) throw new Error("sessions unavailable");
      return reply.sessions;
    }
    case "plugins.uiState": {
      const reply = await readOnceMore(host.readUiState);
      if (!reply) throw new Error("ui state unavailable");
      // `hidden` reveals one of a plugin's settings, so only that plugin's pages get it.
      const pages = reply.pages?.map(({ hidden, ...page }) =>
        page.plugin_id === pluginId ? { ...page, hidden } : page,
      );
      return { ...reply, pages };
    }
    case "action": {
      // Always the frame's own plugin: a page can never reach another plugin's worker.
      const reply = await invokePluginAction(pluginId, call.action, call.sessionId, call.params);
      if (!reply) throw new Error("action refused");
      return reply;
    }
    case "request": {
      const { workerRequests } = host;
      if (workerRequests.running >= MAX_WORKER_REQUESTS) {
        throw new BridgeRefusal("busy", `At most ${MAX_WORKER_REQUESTS} requests can run at a time.`);
      }
      workerRequests.running += 1;
      try {
        // As with `action`, always the frame's own plugin.
        const reply = await callPluginWorker(pluginId, call.name, call.params);
        if (!reply.ok) throw new BridgeRefusal("failed", reply.message ?? "request failed.");
        return reply.result;
      } finally {
        workerRequests.running -= 1;
      }
    }
    case "openSession":
      host.openSession(call.sessionId, call.newTab);
      return null;
    case "openUrl":
      return { opened: openExternalHref(call.url) };
    case "header.tabs":
      host.setTabs({ tabs: call.tabs, selected: call.selected });
      return null;
    case "reload":
      // Only for a new version, so a faulty page cannot reload in a loop.
      if (!host.pageUpdated) throw new BridgeRefusal("failed", "No other version of this page is installed.");
      await host.reload();
      return null;
    // Null, not the session row, which is wider than the summary sessions.list hands a page.
    case "session.archive":
      await requireListed(pluginId, call.sessionId, sendOnce());
      if (!(await setSessionArchive(call.sessionId, true))) throw new Error("archive failed");
      return null;
    case "session.trash": {
      await requireListed(pluginId, call.sessionId, sendOnce());
      const result = await trashSession(call.sessionId);
      if (!result) throw new Error("trash failed");
      // The Session is in Trash, so the page gets success and the user gets what was left behind.
      result.warnings?.forEach((warning) => toastBus.handler?.info(warning));
      return null;
    }
    case "session.contextMenu": {
      await requireListed(pluginId, call.sessionId);
      const { sessionId, x, y, items } = call;
      return host.openMenu({ sessionId, x, y, items });
    }
    case "speech.start":
      return { id: host.speech.start(call.hints, call.send) };
    case "speech.place":
      host.speech.place(call.recording, call.strip);
      return null;
    case "speech.stop":
      host.speech.stop(call.recording);
      return null;
    case "speech.cancel":
      host.speech.cancel(call.recording);
      return null;
    case "input.touch":
    case "input.key":
    case "input.focus":
      return null;
  }
}

/** Only an exact id from sessions.list, which is scoped to the plugin host's profile, reaches the lifecycle API. */
async function requireListed(pluginId: string, sessionId: string, init?: RequestInit) {
  const reply = await fetchPluginSessions(pluginId, init);
  if (!reply) throw new Error("sessions unavailable");
  if (!reply.sessions.some((s) => s.id === sessionId)) {
    throw new BridgeRefusal("invalid_params", `No session ${sessionId} in this profile.`);
  }
}
