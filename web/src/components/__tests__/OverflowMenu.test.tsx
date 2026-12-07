// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { OverflowMenu, REPEAT_ANNOUNCE_GAP_MS } from "../OverflowMenu";

afterEach(cleanup);

describe("OverflowMenu", () => {
  it("opens on trigger click, fires the item handler, and closes on selection", () => {
    const onClick = vi.fn();
    render(<OverflowMenu items={[{ label: "Delete", onClick }]} />);
    const trigger = screen.getByRole("button", { name: "More options" });
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(trigger);
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    expect(onClick).toHaveBeenCalledOnce();
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("closes on an outside pointer down, which a tap on plain content also fires, and on Escape", () => {
    render(<OverflowMenu items={[{ label: "X", onClick: () => {} }]} />);
    fireEvent.click(screen.getByRole("button", { name: "More options" }));
    expect(screen.getByRole("menu")).toBeTruthy();
    fireEvent.pointerDown(document.body);
    expect(screen.queryByRole("menu")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "More options" }));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("opens on its window event, as a phone's left swipe sends it", () => {
    render(<OverflowMenu items={[{ label: "X", onClick: () => {} }]} openOn="test:open" />);
    expect(screen.queryByRole("menu")).toBeNull();
    act(() => void window.dispatchEvent(new Event("test:open")));
    expect(screen.getByRole("menu")).toBeTruthy();
  });

  it("keeps the menu open for a kept-open item and announces its detail once it changes", () => {
    const onClick = vi.fn();
    const items = (detail?: string) => [
      { label: "Cycle mode", detail, keepOpen: true, onClick },
      { label: "Pin", onClick: () => {} },
    ];
    const { rerender } = render(<OverflowMenu items={items("Now: auto mode")} />);
    const live = screen.getByTestId("overflow-menu-live-region");
    fireEvent.click(screen.getByRole("button", { name: "More options" }));
    // A change before any tap isn't the tap's result, so it stays quiet.
    rerender(<OverflowMenu items={items("Now: plan mode")} />);
    expect(live.textContent).toBe("");
    fireEvent.click(screen.getByRole("menuitem", { name: "Cycle mode" }));
    expect(onClick).toHaveBeenCalledOnce();
    expect(screen.getByRole("menu")).toBeTruthy();
    expect(live.textContent).toBe("");
    rerender(<OverflowMenu items={items("Now: accept edits")} />);
    expect(live.textContent).toBe("Now: accept edits");
    fireEvent.click(screen.getByRole("menuitem", { name: "Pin" }));
    expect(screen.queryByRole("menu")).toBeNull();
    expect(live.textContent).toBe("");
  });

  describe("a kept-open item's feedback", () => {
    const cycle = (session: string, detail?: string, onClick: () => void | string = () => {}) => ({
      label: "Cycle mode",
      id: `cycle:${session}`,
      detail,
      keepOpen: true,
      detailClearedText: "Cycle mode: current mode not shown",
      onClick,
    });
    const openMenu = () => fireEvent.click(screen.getByRole("button", { name: "More options" }));
    const live = () => screen.getByTestId("overflow-menu-live-region").textContent;
    const item = () => screen.getByRole("menuitem", { name: /Cycle mode/ });

    it("announces the cleared text when the tapped item loses its detail", () => {
      const { rerender } = render(<OverflowMenu items={[cycle("a", "Now: plan mode")]} />);
      openMenu();
      fireEvent.click(item());
      rerender(<OverflowMenu items={[cycle("a")]} />);
      expect(live()).toBe("Cycle mode: current mode not shown");
    });

    it("compares each detail with the last one announced, so A, B, then A again announces A", () => {
      const { rerender } = render(<OverflowMenu items={[cycle("a", "Now: plan mode")]} />);
      openMenu();
      fireEvent.click(item());
      rerender(<OverflowMenu items={[cycle("a", "Now: auto mode")]} />);
      expect(live()).toBe("Now: auto mode");
      rerender(<OverflowMenu items={[cycle("a", "Now: plan mode")]} />);
      expect(live()).toBe("Now: plan mode");
    });

    it("announces an item's spoken text instead of its detail, and nothing for a null one", () => {
      const spoken = (detail: string, said: string | null) => ({ ...cycle("a", detail), spoken: said });
      const { rerender } = render(<OverflowMenu items={[spoken("Now: plan mode · hint", "Now: plan mode")]} />);
      openMenu();
      fireEvent.click(item());
      rerender(<OverflowMenu items={[spoken("Now: switching…", null)]} />);
      expect(live()).toBe("");
      rerender(<OverflowMenu items={[spoken("Now: auto mode · hint", "Now: auto mode")]} />);
      expect(live()).toBe("Now: auto mode");
    });

    it("drops a pending tap when the Session changes, so the next Session's detail isn't its result", () => {
      const { rerender } = render(<OverflowMenu items={[cycle("a", "Now: plan mode")]} />);
      openMenu();
      fireEvent.click(item());
      rerender(<OverflowMenu items={[cycle("b", "Now: auto mode")]} />);
      expect(live()).toBe("");
      rerender(<OverflowMenu items={[cycle("b", "Now: accept edits")]} />);
      expect(live()).toBe("");
    });

    it("blanks the live region, then restores it, when a tap repeats the note it holds", () => {
      vi.useFakeTimers();
      try {
        const refused = "Not sent: the terminal isn't connected";
        render(<OverflowMenu items={[cycle("a", "Now: plan mode", () => refused)]} />);
        openMenu();
        fireEvent.click(item());
        expect(live()).toBe(refused);
        fireEvent.click(item());
        expect(live()).toBe("");
        expect(item().textContent).toContain(refused);
        act(() => vi.advanceTimersByTime(REPEAT_ANNOUNCE_GAP_MS - 1));
        expect(live()).toBe("");
        act(() => vi.advanceTimersByTime(1));
        expect(live()).toBe(refused);
      } finally {
        vi.useRealTimers();
      }
    });

    it("lets a different note inside the gap win, and its own repeat keeps a full gap", () => {
      vi.useFakeTimers();
      try {
        let note = "Not sent: the terminal isn't connected";
        render(<OverflowMenu items={[cycle("a", "Now: plan mode", () => note)]} />);
        openMenu();
        fireEvent.click(item());
        fireEvent.click(item());
        expect(live()).toBe("");
        note = "Not sent: another window has control";
        act(() => vi.advanceTimersByTime(REPEAT_ANNOUNCE_GAP_MS / 2));
        fireEvent.click(item());
        expect(live()).toBe(note);
        // Repeating the new note starts its own gap; the first gap's timer doesn't cut it short.
        fireEvent.click(item());
        expect(live()).toBe("");
        act(() => vi.advanceTimersByTime(REPEAT_ANNOUNCE_GAP_MS / 2));
        expect(live()).toBe("");
        act(() => vi.advanceTimersByTime(REPEAT_ANNOUNCE_GAP_MS / 2));
        expect(live()).toBe(note);
      } finally {
        vi.useRealTimers();
      }
    });

    it("shows and announces a returned note until a tap without one, or a Session change", () => {
      let note: string | undefined = "Not sent: the terminal isn't connected";
      const tap = () => note;
      const { rerender } = render(<OverflowMenu items={[cycle("a", "Now: plan mode", tap)]} />);
      openMenu();
      fireEvent.click(item());
      expect(item().textContent).toContain("Not sent: the terminal isn't connected");
      expect(live()).toBe("Not sent: the terminal isn't connected");
      note = undefined;
      fireEvent.click(item());
      expect(item().textContent).toContain("Now: plan mode");
      expect(live()).toBe("");

      note = "Not sent: another window has control";
      fireEvent.click(item());
      expect(item().textContent).toContain("Not sent: another window has control");
      rerender(<OverflowMenu items={[cycle("b", "Now: auto mode", tap)]} />);
      expect(item().textContent).toContain("Now: auto mode");
      expect(live()).toBe("");
    });
  });
});
