// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { CommandPalette } from "../CommandPalette";
import type { CommandAction, PluginSearchGroup } from "../types";
import type { PluginPage } from "../../../lib/api";
import { NAVIGATE_EVENT } from "../../../lib/sessionRoute";
import { buildPluginSearchGroups } from "../../../lib/pluginPages";

function action(over: Partial<CommandAction> = {}): CommandAction {
  return { id: "a1", title: "Do thing", group: "Actions", perform: () => {}, ...over };
}

const mixed = [
  action({ id: "a1", title: "Run thing", group: "Actions" }),
  action({ id: "s1", title: "Save setting", group: "Settings" }),
  action({ id: "sess1", title: "Some session", group: "Sessions" }),
];

function open(actions: CommandAction[], props: Partial<Parameters<typeof CommandPalette>[0]> = {}) {
  return render(<CommandPalette open onClose={() => {}} actions={actions} {...props} />);
}

/** One result of a plugin's page. */
function pluginGroup(title: string, pluginId: string): PluginSearchGroup {
  const id = `plugin:${pluginId}/p` as const;
  const hit = action({ id: `${id}:1`, title: `From ${title}`, group: id });
  return { id, title, pluginId, total: 1, failed: false, stale: false, actions: [hit] };
}

const type = (value: string) =>
  fireEvent.change(screen.getByPlaceholderText("Search actions, sessions, settings…"), { target: { value } });

afterEach(cleanup);

describe("CommandPalette", () => {
  it("closes and performs the action on select", async () => {
    const onClose = vi.fn();
    const perform = vi.fn();
    open([action({ title: "Launch", perform })], { onClose });
    fireEvent.click(screen.getByText("Launch"));
    expect(onClose).toHaveBeenCalledOnce();
    await Promise.resolve();
    expect(perform).toHaveBeenCalledOnce();
  });

  it("closes when the backdrop is clicked", () => {
    const onClose = vi.fn();
    open([action()], { onClose });
    fireEvent.click(screen.getByTestId("command-palette-backdrop"));
    expect(onClose).toHaveBeenCalledOnce();
  });

  it("keeps conversation hits even when the query does not match their text", () => {
    open([
      action({ id: "session:s1", title: "Some Title", group: "Sessions" }),
      action({ id: "conversation:s2", title: "Hit session", group: "Conversations" }),
    ]);
    type("zzzznomatch");
    expect(screen.getByText("Hit session")).toBeTruthy();
    expect(screen.queryByText("Some Title")).toBeNull();
  });

  it("marks the typed words in the title and the line below, and says the state", () => {
    open([
      action({
        id: "conversation:s2",
        title: "Cafè (v2) index",
        detail: "one café per profile",
        meta: "2 matches",
        state: { text: "Idle", at: new Date(Date.now() - 3 * 86_400_000).toISOString() },
        group: "Conversations",
      }),
    ]);
    type("CAFE (v2");
    const row = screen.getByRole("option");
    expect([...row.querySelectorAll("mark")].map((mark) => mark.textContent)).toEqual(["Cafè", "(v2", "café"]);
    expect(row.textContent).toBe("Cafè (v2) indexIdle · 3done café per profile2 matches");
  });

  it("names the plugin in a tab that is called like another group", () => {
    open([], { plugins: [pluginGroup("settings", "acme.a"), pluginGroup("Notes", "acme.b")] });
    const tabs = screen.getAllByRole("tab").map((tab) => tab.textContent);
    expect(tabs).toEqual(["All", "settings · acme.a", "Notes"]);
  });

  it("marks a Greek word by either s, and no half of a Korean syllable", () => {
    open([action({ id: "conversation:s2", title: "ΟΔΟΣ 가낙", group: "Conversations" })]);
    const marks = () => [...screen.getByRole("option").querySelectorAll("mark")].map((mark) => mark.textContent);
    type("οδος 가나");
    expect(marks()).toEqual(["ΟΔΟΣ"]);
    type("ΟΔΟΣ 가낙");
    expect(marks()).toEqual(["ΟΔΟΣ", "가낙"]);
    type("가낙".normalize("NFD"));
    expect(marks()).toEqual(["가낙"]);
  });

  it("marks a whole Korean syllable that the text writes as separate letters", () => {
    const title = "가낙".normalize("NFD");
    open([action({ id: "conversation:s2", title, group: "Conversations" })]);
    type("가낙");
    expect(screen.getByRole("option").querySelector("mark")?.textContent).toBe(title);
    type("가나".normalize("NFD"));
    expect(screen.getByRole("option").querySelector("mark")).toBeNull();
  });

  it("lists three results of a plugin, leads to the rest, and says when one gave no answer", () => {
    const id = "plugin:acme.notes/notes" as const;
    const hits = [0, 1, 2, 3].map((n) => action({ id: `${id}:${n}`, title: `Note ${n}`, group: id }));
    const notes = { id, title: "Notes", pluginId: "acme.notes", total: 23, failed: false, stale: false, actions: hits };
    const failed = {
      ...notes,
      id: "plugin:acme.wiki/wiki" as const,
      title: "Wiki",
      pluginId: "acme.wiki",
      total: 0,
      failed: true,
      actions: [],
    };
    const loose = "Copy all chats here";
    const actions = [
      action({ id: "a", title: loose, group: "Actions" }),
      action({ id: "session:s1", title: "Cache", group: "Sessions" }),
      action({ id: "conversation:s2", title: "Talk", group: "Conversations" }),
    ];
    open(actions, { plugins: [notes, failed] });
    type("cache");
    const options = () => screen.getAllByRole("option").map((option) => option.textContent);
    const list = ["Note 0", "Note 1", "Note 2", "All 23 on Notes"];
    const silent = "No answer from Wiki. Change the text to ask again.";
    expect(options()).toEqual(["Cache", ...list, silent, "Talk", loose]);
    expect(screen.getByRole("option", { selected: true }).textContent).toBe("Cache");
    const headings = [...document.querySelectorAll("[cmdk-group-heading]")].map((heading) => heading.textContent);
    expect(headings).toContain("Notes · acme.notes");
    type("copy here");
    expect(options()[0]).toBe(loose);

    fireEvent.pointerMove(screen.getByText("All 23 on Notes"));
    fireEvent.click(screen.getByText("All 23 on Notes"));
    expect(screen.getByRole("tab", { name: "Notes" }).getAttribute("aria-selected")).toBe("true");
    expect(options()).toEqual(["Note 0", "Note 1", "Note 2", "Note 3"]);
    expect(screen.getByRole("option", { selected: true }).textContent).toBe("Note 0");
    expect(screen.getByText("The first 4 of 23")).toBeTruthy();
  });

  describe("a plugin's results while the user types on", () => {
    const page = { plugin_id: "acme.notes", id: "notes", title: "Notes" } as PluginPage;
    const answer = (links: string[], stale: boolean) => {
      const results = links.map((link) => ({ title: "Zebra", link }));
      return { plugins: buildPluginSearchGroups([{ page, found: { total: 1, results }, stale }]) };
    };
    const selected = () => screen.queryByRole("option", { selected: true })?.textContent;
    const press = (key: string, init = {}) =>
      fireEvent.keyDown(screen.getByPlaceholderText("Search actions, sessions, settings…"), { key, ...init });

    it("opens no result of an earlier text, and the new one by Enter", async () => {
      const went = vi.fn();
      window.addEventListener(NAVIGATE_EVENT, (event) => went((event as CustomEvent).detail), { once: true });
      const props = { open: true, onClose: vi.fn(), actions: [] };
      const { rerender } = render(<CommandPalette {...props} {...answer(["n.90"], false)} />);
      type("90");
      rerender(<CommandPalette {...props} {...answer(["n.90"], true)} />);
      type("901");
      press("ArrowDown");
      press("Enter");
      fireEvent.click(screen.getByText("Zebra"));
      expect(props.onClose).not.toHaveBeenCalled();

      const command = action({ id: "a", title: "Mode 901" });
      rerender(<CommandPalette {...props} actions={[command]} {...answer(["n.90"], true)} />);
      expect(screen.getAllByRole("option").map((option) => option.textContent)).toEqual(["Mode 901", "Zebra"]);
      expect(selected()).toBe("Mode 901");

      rerender(<CommandPalette {...props} {...answer(["n.901"], false)} />);
      expect(selected()).toBe("Zebra");
      press("Enter");
      await Promise.resolve();
      expect(JSON.stringify(went.mock.calls)).toContain("/plugins/acme.notes/notes?link=n.901");
    });

    it("puts only the settings whose title has the typed word above a plugin's results", () => {
      const settings = ["Theme", "Unused sessions"].map((title) =>
        action({ id: title, title, group: "Settings", keywords: ["session"] }),
      );
      render(<CommandPalette open onClose={() => {}} actions={settings} plugins={[pluginGroup("Notes", "acme.a")]} />);
      type("session");
      const rows = screen.getAllByRole("option").map((option) => option.textContent);
      expect(rows).toEqual(["Unused sessions", "From Notes", "Theme"]);
    });

    it("keeps the highlight on a setting that is named, and on a result, when another answer comes", () => {
      const [notes, tasks] = [pluginGroup("Notes", "acme.a"), pluginGroup("Tasks", "acme.b")];
      const props = { open: true, onClose: () => {} };
      const settings = [action({ id: "s", title: "Open settings", group: "Settings" })];
      const { rerender } = render(<CommandPalette {...props} actions={settings} />);
      type("settings");
      rerender(<CommandPalette {...props} actions={settings} plugins={[tasks]} />);
      expect(selected()).toBe("Open settings");

      rerender(<CommandPalette {...props} actions={[]} plugins={[tasks]} />);
      type("90");
      expect(selected()).toBe("From Tasks");
      rerender(<CommandPalette {...props} actions={[]} plugins={[notes, tasks]} />);
      expect(selected()).toBe("From Tasks");
      type("901");
      expect(selected()).toBe("From Notes");
    });

    it.each([["ArrowDown"], ["End"], ["n", { ctrlKey: true }], ["j", { ctrlKey: true }]])(
      "keeps the row chosen with %s when an answer comes",
      (key, init = {}) => {
        // Neither has the typed word, so the answer comes in above them.
        const [one, two] = ["Copy all chats here", "Copy all chats hence"];
        const actions = [action({ id: "a", title: one }), action({ id: "b", title: two })];
        const { rerender } = open(actions);
        type("cache");
        expect(selected()).toBe(one);
        press(key, init);
        expect(selected()).toBe(two);
        rerender(<CommandPalette open onClose={() => {}} actions={actions} {...answer(["n.1"], false)} />);
        expect(selected()).toBe(two);
        type("cache ");
        expect(selected()).toBe("Zebra");
      },
    );
  });

  describe("category tabs", () => {
    it("scopes the list and footer count to the clicked tab, with no tab for empty groups", () => {
      open([...mixed, action({ id: "s2", title: "Other setting", group: "Settings" })]);
      expect(screen.queryByRole("tab", { name: "Conversations" })).toBeNull();
      fireEvent.click(screen.getByRole("tab", { name: "Settings" }));
      expect(screen.getByText("Save setting")).toBeTruthy();
      expect(screen.queryByText("Run thing")).toBeNull();
      expect(screen.queryByText("Some session")).toBeNull();
      expect(screen.getByText("2 results")).toBeTruthy();
    });

    it("excludes scatter-only fuzzy matches while keeping real matches", () => {
      open([
        action({
          id: "action:new-session",
          title: "New session",
          group: "Actions",
          keywords: ["create", "start", "agent", "worktree"],
        }),
        action({ id: "session:x", title: "plugin-host-test", group: "Sessions" }),
      ]);
      type("test");
      expect(screen.queryByText("New session")).toBeNull();
      expect(screen.getByRole("option", { name: "plugin-host-test" })).toBeTruthy();
      expect(screen.getByText("1 result")).toBeTruthy();
    });
  });

  describe("focus fallback", () => {
    const surface = (host: HTMLElement) => {
      const element = document.createElement("div");
      element.setAttribute("data-focus-fallback", "transcript");
      element.tabIndex = 0;
      host.appendChild(element);
      return element;
    };

    it("focuses the active surface, not a retained inert one", () => {
      const retainedHost = document.createElement("div");
      retainedHost.setAttribute("inert", "");
      document.body.appendChild(retainedHost);
      const retained = surface(retainedHost);
      const active = surface(document.body);
      const launcher = document.createElement("button");
      document.body.appendChild(launcher);
      launcher.focus();

      const { rerender } = open([action({ id: "action:cards", title: "Show cards" })]);
      // The action replaced the pane the launcher lived in.
      launcher.remove();
      rerender(<CommandPalette open={false} onClose={() => {}} actions={[]} />);

      expect(document.activeElement).toBe(active);
      expect(document.activeElement).not.toBe(retained);
      retainedHost.remove();
      active.remove();
    });
  });
});
