// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { CommandPalette } from "../CommandPalette";
import type { CommandAction } from "../types";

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

  it("falls back to the view when the control a focus primer names is gone", () => {
    const primer = document.body.appendChild(document.createElement("button"));
    primer.dataset.focusPrimer = "gone";
    const view = document.body.appendChild(document.createElement("div"));
    view.dataset.focusFallback = "transcript";
    view.tabIndex = -1;
    primer.focus();
    const { rerender } = open([action()]);
    rerender(<CommandPalette open={false} onClose={() => {}} actions={[]} />);
    expect(document.activeElement).toBe(view);
    primer.remove();
    view.remove();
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
