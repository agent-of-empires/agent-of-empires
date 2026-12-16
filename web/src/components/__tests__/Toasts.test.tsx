// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, within } from "@testing-library/react";
import { ToastBusBridge, ToastProvider } from "../Toasts";
import { toastBus } from "../../lib/toastBus";
import { OPEN_SESSION_EVENT } from "../../lib/sessionRoute";

// jsdom ships no navigator.serviceWorker; the ToastProvider effect bails out without one.
const swTarget = new EventTarget();
Object.defineProperty(navigator, "serviceWorker", {
  value: swTarget,
  configurable: true,
});

function dispatchPush(data: unknown) {
  act(() => {
    swTarget.dispatchEvent(new MessageEvent("message", { data }));
  });
}

// Render the provider with the bridge so the module-level toastBus.handler
// is wired to the live React context, matching the real app composition.
function renderProvider() {
  return render(
    <ToastProvider>
      <ToastBusBridge />
    </ToastProvider>,
  );
}

beforeEach(() => {
  vi.useFakeTimers();
});

afterEach(() => {
  act(() => {
    vi.runOnlyPendingTimers();
  });
  vi.useRealTimers();
  toastBus.handler = null;
});

describe("ToastProvider", () => {
  it("keeps an action toast usable when its action returns false", () => {
    renderProvider();
    const reopen = vi.fn().mockReturnValueOnce(false).mockReturnValueOnce(true);
    act(() => toastBus.handler?.action("Session was not created", "Reopen", reopen));
    fireEvent.click(screen.getByRole("button", { name: "Reopen" }));
    expect(screen.getByRole("alert").textContent).toContain("Session was not created");
    fireEvent.click(screen.getByRole("button", { name: "Reopen" }));
    expect(reopen).toHaveBeenCalledTimes(2);
    expect(screen.queryByRole("alert")).toBeNull();
  });

  it("keeps an action toast past a plain toast's lifetime until it is dismissed", () => {
    renderProvider();
    act(() => {
      toastBus.handler?.error("plain");
      toastBus.handler?.action("Session was not created", "Reopen", vi.fn());
    });
    act(() => vi.advanceTimersByTime(60_000));
    expect(screen.getAllByRole("alert").map((a) => a.textContent)).toEqual([
      expect.stringContaining("Session was not created"),
    ]);
    fireEvent.click(screen.getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("alert")).toBeNull();
  });
});

// #5344: a linked toast opened only through the outer div's pointer handler.
describe("linked toasts from the keyboard", () => {
  it("open through a focusable button once, before Dismiss in tab order; Dismiss never navigates", () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    const onOpen = vi.fn();
    window.addEventListener(OPEN_SESSION_EVENT, onOpen);
    renderProvider();
    // (how the toast arrives, its message, what opening it must do)
    const cases: [() => void, string, () => void][] = [
      [
        () => dispatchPush({ type: "aoe-push", payload: { title: "Done", session_id: "sess-1" } }),
        "Done",
        () => expect((onOpen.mock.calls.at(-1)![0] as CustomEvent).detail).toEqual({ sessionId: "sess-1" }),
      ],
      [
        () => act(() => toastBus.handler?.openLink("Review PR", "https://example.com/pr/1")),
        "Review PR",
        () => expect(open).toHaveBeenLastCalledWith("https://example.com/pr/1", "_blank", "noopener,noreferrer"),
      ],
    ];
    for (const [arrive, message, opened] of cases) {
      const before = onOpen.mock.calls.length + open.mock.calls.length;
      arrive();
      const toast = screen.getByText(message).closest("[role]") as HTMLElement;
      const buttons = within(toast).getAllByRole("button");
      const opener = within(toast).getByRole("button", { name: message });
      expect(buttons.indexOf(opener), message).toBe(0);
      expect(buttons.at(-1)?.getAttribute("aria-label"), message).toBe("Dismiss");
      opener.focus();
      expect(document.activeElement, message).toBe(opener);
      // Enter or Space on a native button is a click.
      act(() => fireEvent.click(opener));
      expect(onOpen.mock.calls.length + open.mock.calls.length - before, message).toBe(1);
      opened();
      expect(screen.queryByText(message), message).toBeNull();

      arrive();
      const again = screen.getByText(message).closest("[role]") as HTMLElement;
      act(() => fireEvent.click(within(again).getByRole("button", { name: "Dismiss" })));
      expect(onOpen.mock.calls.length + open.mock.calls.length - before, `${message}: Dismiss`).toBe(1);
      expect(screen.queryByText(message), message).toBeNull();
    }
    window.removeEventListener(OPEN_SESSION_EVENT, onOpen);
    open.mockRestore();
  });
});

describe("timed toast lifetime", () => {
  const GRACE = 2000;

  const toastFor = (message: string) => screen.getByText(message).closest("[role]") as HTMLElement;
  const advance = (ms: number) => act(() => void vi.advanceTimersByTime(ms));
  const present = (message: string) => screen.queryByText(message) !== null;

  it("pauses while hovered and resumes with a grace period", () => {
    renderProvider();
    act(() => toastBus.handler?.info("hover"));
    advance(5000);
    fireEvent.pointerEnter(toastFor("hover"));
    advance(60_000);
    expect(present("hover")).toBe(true);
    fireEvent.pointerLeave(toastFor("hover"));
    advance(GRACE - 1);
    expect(present("hover")).toBe(true);
    advance(1);
    expect(present("hover")).toBe(false);
  });
});
