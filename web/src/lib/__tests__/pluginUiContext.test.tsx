// @vitest-environment jsdom

import { useLayoutEffect, useState } from "react";
import { act, cleanup, render, renderHook } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import type { PluginPage, PluginUiEntry } from "../api";
import {
  PluginUiProvider,
  usePluginAttention,
  usePluginPaneEntries,
  usePluginSidebarSortEntries,
} from "../pluginUiContext";
import { usePluginPanes } from "../pluginPanes";
import { SessionPluginPaneBody } from "../../components/plugin/PluginPane";
import { PluginRowBadges } from "../../components/plugin/PluginSlots";
import { usePhoneNeedsYou } from "../../hooks/useNeedsYouCount";
import { useSessionSurfaces, useSurfaceCapabilityReader } from "../../hooks/useSessionSurfaces";

afterEach(cleanup);

const { stateRef } = vi.hoisted(() => ({
  stateRef: { current: [] as PluginUiEntry[] },
}));
const pages: PluginPage[] = [{ plugin_id: "gh", id: "board", title: "Board", icon: null, url: "", capabilities: [] }];
// Each render hands back freshly copied entries, as a poll with any changed entry does.
vi.mock("../../hooks/usePluginUiState", () => ({
  usePluginUiState: () => ({
    entries: structuredClone(stateRef.current),
    revisions: {},
    generation: 0,
    pages,
    isRefreshing: false,
    poke: () => {},
  }),
}));

const toned = (sessionId: string, tone: string): PluginUiEntry => ({
  plugin_id: "gh",
  slot: "row-column",
  id: "pr",
  session_id: sessionId,
  payload: { text: "PR", tone },
});

const pane = (title: string, body: string): PluginUiEntry => ({
  plugin_id: "gh",
  slot: "pane",
  id: "main",
  session_id: "a",
  payload: { title, body },
});

function mountAttention(entries: PluginUiEntry[]) {
  stateRef.current = entries;
  return renderHook(() => usePluginAttention(), { wrapper: PluginUiProvider });
}

describe("usePluginAttention (#4446)", () => {
  it("changes when a tone appears and again when it clears", () => {
    const { result, rerender } = mountAttention([]);
    const none = result.current;

    stateRef.current = [toned("a", "warn")];
    rerender();
    const warned = result.current;
    expect(warned).not.toBe(none);
    expect([...warned]).toEqual(["a"]);

    stateRef.current = [toned("a", "warn"), toned("b", "danger")];
    rerender();
    expect([...result.current]).toEqual(["a", "b"]);

    stateRef.current = [];
    rerender();
    expect(result.current.size).toBe(0);
  });
});

describe("plugin shell subscriptions", () => {
  it("caches scoped snapshots across repeated reads and equivalent provider polls", () => {
    const committed = vi.fn<(panes: PluginUiEntry[], sort: PluginUiEntry[]) => void>();
    let reread!: () => void;
    function Shell() {
      const [, setRead] = useState(0);
      reread = () => setRead((read) => read + 1);
      const panes = usePluginPaneEntries("a");
      const sort = usePluginSidebarSortEntries({ pluginId: "gh", entryId: "sort" });
      useLayoutEffect(() => {
        committed(panes, sort);
      });
      return null;
    }
    const initial = [
      pane("GitHub", "Body"),
      { plugin_id: "gh", slot: "sort-key", id: "sort", payload: { label: "PR", column: "pr" } },
      { ...toned("a", "neutral"), payload: { sort_value: 1 } },
    ] as PluginUiEntry[];
    stateRef.current = initial;
    const child = <Shell />;
    const view = render(<PluginUiProvider>{child}</PluginUiProvider>);
    const first = committed.mock.lastCall!;
    act(reread);
    expect(committed.mock.lastCall![0]).toBe(first[0]);
    expect(committed.mock.lastCall![1]).toBe(first[1]);
    committed.mockClear();

    stateRef.current = structuredClone(initial);
    view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    expect(committed).not.toHaveBeenCalled();
    act(reread);
    expect(committed.mock.lastCall![0]).toBe(first[0]);
    expect(committed.mock.lastCall![1]).toBe(first[1]);
  });

  it("ignores inactive and other-column sorts while publishing selected declaration and value changes", () => {
    const inactive = vi.fn();
    const selected = vi.fn<(entries: PluginUiEntry[]) => void>();
    function Inactive() {
      const entries = usePluginSidebarSortEntries(null);
      useLayoutEffect(() => {
        inactive(entries);
      });
      return null;
    }
    function Selected() {
      const entries = usePluginSidebarSortEntries({ pluginId: "gh", entryId: "sort" });
      useLayoutEffect(() => {
        selected(entries);
      });
      return null;
    }
    const declaration = (column = "pr", label = "PR", direction = "asc"): PluginUiEntry => ({
      plugin_id: "gh",
      slot: "sort-key",
      id: "sort",
      payload: { column, label, direction },
    });
    const column = (id: string, value: number, plugin_id = "gh"): PluginUiEntry => ({
      plugin_id,
      slot: "row-column",
      id,
      session_id: "a",
      payload: { sort_value: value },
    });
    stateRef.current = [declaration(), column("pr", 1), column("other", 2), column("pr", 3, "other")];
    const child = (
      <>
        <Inactive />
        <Selected />
      </>
    );
    const view = render(<PluginUiProvider>{child}</PluginUiProvider>);
    inactive.mockClear();
    selected.mockClear();
    const publish = (...entries: PluginUiEntry[]) => {
      stateRef.current = entries;
      view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    };
    publish(declaration(), column("pr", 1), column("other", 4), column("pr", 5, "other"), {
      plugin_id: "gh",
      slot: "sort-key",
      id: "unused",
      payload: { label: "Unused", column: "other" },
    });
    expect(inactive).not.toHaveBeenCalled();
    expect(selected).not.toHaveBeenCalled();

    publish(declaration(), column("pr", 7));
    expect(selected).toHaveBeenCalledTimes(1);
    expect(selected.mock.lastCall![0][1]!.payload.sort_value).toBe(7);
    publish(declaration("other", "Changed", "desc"), column("pr", 7), column("other", 8));
    expect(selected).toHaveBeenCalledTimes(2);
    expect(selected.mock.lastCall![0][0]!.payload).toEqual({
      column: "other",
      label: "Changed",
      direction: "desc",
    });
    expect(selected.mock.lastCall![0][1]!.payload.sort_value).toBe(8);
    publish(declaration("other", "Changed", "desc"), column("pr", 9), column("other", 8));
    expect(selected).toHaveBeenCalledTimes(2);
    publish(column("other", 8));
    expect(selected.mock.lastCall![0]).toEqual([]);
    expect(selected).toHaveBeenCalledTimes(3);
    publish(declaration(), column("pr", 10));
    expect(selected).toHaveBeenCalledTimes(4);
    expect(inactive).not.toHaveBeenCalled();
  });

  it("skips shell commits for badge and body updates but delivers page, plugin set and layout changes", () => {
    const committed = vi.fn<(readCapability: () => string, capability: string) => void>();
    function Shell() {
      const panes = usePluginPanes("a");
      const sort = usePluginSidebarSortEntries({ pluginId: "gh", entryId: "sort" });
      const phone = usePhoneNeedsYou([]);
      const readCapability = useSurfaceCapabilityReader();
      const { capability } = useSessionSurfaces(null);
      useLayoutEffect(() => {
        committed(readCapability, capability);
      });
      return (
        <>
          <h1>{panes[0]?.title ?? "No pane"}</h1>
          <output aria-label="Sort value">
            {String(sort.find((entry) => entry.slot === "row-column")?.payload.sort_value ?? "")}
          </output>
          <output aria-label="Phone count">{phone.count}</output>
          <PluginRowBadges sessionId="a" />
          {panes[0] && <SessionPluginPaneBody paneId={panes[0].id} sessionId="a" />}
        </>
      );
    }
    const badge = (text: string, plugin_id = "gh"): PluginUiEntry => ({
      plugin_id,
      slot: "row-badge",
      id: "board",
      session_id: "a",
      payload: { text, aoe: { count: 99 } },
    });
    const pageCount = (count: number): PluginUiEntry => ({
      plugin_id: "gh",
      slot: "page",
      id: "board",
      payload: { aoe: { count } },
    });
    const column = (value: number): PluginUiEntry => ({ ...toned("a", "neutral"), payload: { sort_value: value } });
    const child = <Shell />;
    const tree = <PluginUiProvider>{child}</PluginUiProvider>;
    const initialPane = pane("GitHub", "First body");
    const declaration: PluginUiEntry = {
      plugin_id: "gh",
      slot: "sort-key",
      id: "sort",
      payload: { label: "PR", column: "pr" },
    };
    stateRef.current = [declaration, badge("Old badge"), initialPane, column(1), pageCount(2)];
    const view = render(tree);
    const publish = (...entries: PluginUiEntry[]) => {
      stateRef.current = [declaration, ...entries];
      view.rerender(<PluginUiProvider>{child}</PluginUiProvider>);
    };
    expect(committed).toHaveBeenCalledTimes(1);
    const [readCapability, initialCapability] = committed.mock.lastCall!;
    expect(view.getByRole("status", { name: "Phone count" }).textContent).toBe("2");

    publish(badge("New badge"), initialPane, column(1), pageCount(2));
    expect(view.getByText("New badge")).toBeTruthy();
    expect(committed).toHaveBeenCalledTimes(1);

    const freshPane = pane("GitHub", "Fresh body");
    publish(badge("New badge"), freshPane, column(1), pageCount(2));
    expect(view.getByText("Fresh body")).toBeTruthy();
    expect(view.queryByText("First body")).toBeNull();
    expect(committed).toHaveBeenCalledTimes(1);

    publish(badge("New badge"), freshPane, column(1), pageCount(3));
    expect(view.getByRole("status", { name: "Phone count" }).textContent).toBe("3");
    expect(committed).toHaveBeenCalledTimes(2);
    expect(readCapability()).toBe(initialCapability);

    const newPluginBadge = badge("New plugin", "other");
    publish(newPluginBadge, badge("New badge"), freshPane, column(1), pageCount(3));
    expect(committed).toHaveBeenCalledTimes(3);
    expect(readCapability()).not.toBe(initialCapability);
    expect(committed.mock.lastCall).toEqual([readCapability, readCapability()]);

    publish(newPluginBadge, pane("Pull requests", "Fresh body"), column(2), pageCount(3));
    expect(view.getByRole("heading").textContent).toBe("Pull requests");
    expect(view.getByRole("status", { name: "Sort value" }).textContent).toBe("2");
    expect(committed).toHaveBeenCalledTimes(4);
    publish(newPluginBadge, column(2), pageCount(3));
    expect(view.getByRole("heading").textContent).toBe("No pane");
    expect(view.queryByTestId("plugin-pane-body")).toBeNull();
    expect(committed).toHaveBeenCalledTimes(5);
  });
});
