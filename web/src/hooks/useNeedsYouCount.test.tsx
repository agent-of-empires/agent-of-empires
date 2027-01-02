// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import type { ReactNode } from "react";

import { useNeedsYouCount, usePhoneNeedsYou } from "./useNeedsYouCount";
import { UnreadIndicatorContext } from "../lib/unreadIndicator";
import type { PluginPage, PluginUiEntry } from "../lib/api";
import type { SessionResponse } from "../lib/types";

const plugins = vi.hoisted(() => ({ pages: [] as PluginPage[], entries: [] as PluginUiEntry[] }));
vi.mock("../lib/pluginUiContext", async (original) => ({
  ...(await original<typeof import("../lib/pluginUiContext")>()),
  usePluginPageCountEntries: () => plugins.entries,
  usePluginPages: () => plugins.pages,
}));

const session = (overrides: Partial<SessionResponse>) => ({ id: "s", status: "Idle", ...overrides }) as SessionResponse;

const withUnread = (enabled: boolean) =>
  function wrapper({ children }: { children: ReactNode }) {
    return <UnreadIndicatorContext.Provider value={enabled}>{children}</UnreadIndicatorContext.Provider>;
  };

describe("useNeedsYouCount", () => {
  const sessions = [
    session({ id: "waiting", status: "Waiting" }),
    session({ id: "error", status: "Error" }),
    session({ id: "urgent", status: "Running", urgent: true }),
    session({ id: "unread", unread: true }),
    session({ id: "calm" }),
    session({ id: "snoozed", status: "Waiting", snoozed_until: "2026-01-01T00:00:00Z" }),
    session({ id: "hidden", status: "Waiting", hidden: true }),
  ];

  it("counts Waiting, Error, urgent and, with the unread indicator on, unread Sessions, as the headers do", () => {
    for (const [enabled, count] of [
      [true, 4],
      [false, 3],
    ] as const) {
      const { result } = renderHook(() => useNeedsYouCount(sessions), { wrapper: withUnread(enabled) });
      expect(result.current, `unread ${enabled}`).toBe(count);
    }
  });

  it("counts a hidden Session only for a focus-mode window, which counts its own", () => {
    const { result } = renderHook(() => useNeedsYouCount(sessions, true), { wrapper: withUnread(false) });
    expect(result.current).toBe(4);
  });
});

it("counts each thing once on a phone's ☰, a Session a page covers with the page", () => {
  const sessions = [session({ id: "own", status: "Waiting" }), session({ id: "desk", status: "Waiting" })];
  const phone = () => renderHook(() => usePhoneNeedsYou(sessions)).result.current;
  expect(phone()).toEqual({ count: 2, text: "2 need you", pageWaits: false });

  const page = { plugin_id: "acme.kit", id: "desks", title: "Desks", icon: null, url: "", capabilities: [] };
  plugins.pages = [page as PluginPage];
  const push = (aoe: unknown) =>
    (plugins.entries = [{ plugin_id: "acme.kit", id: "desks", slot: "page", payload: { aoe } }]);
  push({ count: 3, label: "3 need you", sessions: ["desk", "elsewhere"] });
  expect(phone()).toEqual({ count: 4, text: "1 needs you; Desks, 3 need you", pageWaits: true });
  push({ count: 0, sessions: ["desk"] });
  expect(phone()).toEqual({ count: 1, text: "1 needs you", pageWaits: false });
  push({ sessions: ["desk"] });
  expect(phone()).toMatchObject({ count: 2 });

  // two pages that name the same Session: either may name it although nothing there waits
  plugins.pages = [page, { ...page, id: "board" }] as PluginPage[];
  plugins.entries = [
    { plugin_id: "acme.kit", id: "desks", slot: "page", payload: { aoe: { count: 1, sessions: ["desk"] } } },
    { plugin_id: "acme.kit", id: "board", slot: "page", payload: { aoe: { count: 2, sessions: ["desk", "x"] } } },
  ];
  expect(phone()).toMatchObject({ count: 4, pageWaits: true });
});
