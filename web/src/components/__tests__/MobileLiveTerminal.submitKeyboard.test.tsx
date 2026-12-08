// @vitest-environment jsdom
// In an agent's chat a plain Enter puts the soft keyboard away; a hardware keyboard, which never occludes, and a
// paired shell keep focus for the next line.

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent } from "@testing-library/react";
import { installResizeObserver, renderLiveTerminal } from "./liveTerminalHarness";

vi.mock("../../hooks/useWebSettings", () => ({
  useWebSettings: () => ({ settings: { mobileFontSize: 14, desktopFontSize: 14 }, update: vi.fn() }),
}));
vi.mock("../../hooks/useIsCoarsePointer", () => ({ useIsCoarsePointer: () => true }));
installResizeObserver();

const settle = () => act(() => new Promise((resolve) => setTimeout(resolve, 0)));

afterEach(() => {
  for (const el of document.querySelectorAll("[data-keyboard-proxy], [data-other]")) el.remove();
});

describe("MobileLiveTerminal Enter and the keyboard", () => {
  it.each([
    ["the soft keyboard is put away", true, true, false],
    ["a hardware keyboard keeps focus", true, false, true],
    ["a paired shell keeps the soft keyboard", false, true, true],
  ])("%s", async (_name, chatStyle, keyboardOpen, keepsFocus) => {
    const { scroller, input } = renderLiveTerminal({ chatStyle, keyboardOpen, sendData: vi.fn(() => true) });
    fireEvent.click(scroller);
    fireEvent.keyDown(input(), { key: "Enter", code: "Enter" });
    await settle();
    expect(document.activeElement === input()).toBe(keepsFocus);
  });

  // App's persistent proxy keeps focus after a session tap, so its Enter is the agent's submit too.
  it.each([
    ["the agent puts the proxy's keyboard away", true, false],
    ["a paired shell keeps the proxy's keyboard", false, true],
  ])("%s", async (_name, chatStyle, keepsFocus) => {
    const proxy = document.createElement("textarea");
    proxy.setAttribute("data-keyboard-proxy", "");
    document.body.appendChild(proxy);
    renderLiveTerminal({ chatStyle, keyboardOpen: true, sendData: vi.fn(() => true) });
    act(() => proxy.focus());
    fireEvent.keyDown(proxy, { key: "Enter", code: "Enter" });
    await settle();
    expect(document.activeElement === proxy).toBe(keepsFocus);
  });

  it("leaves focus that moved on before the deferred dismissal", async () => {
    const { scroller, input } = renderLiveTerminal({ keyboardOpen: true, sendData: vi.fn(() => true) });
    const other = document.createElement("input");
    other.setAttribute("data-other", "");
    document.body.appendChild(other);
    fireEvent.click(scroller);
    fireEvent.keyDown(input(), { key: "Enter", code: "Enter" });
    act(() => other.focus());
    await settle();
    expect(document.activeElement).toBe(other);
  });
});
