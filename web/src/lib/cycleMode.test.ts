// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cycleModeItem } from "./cycleMode";
import { SEND_TERMINAL_KEYS_EVENT } from "./terminalKeys";

const session = { id: "s1", view: "terminal" as const, status: "Running" as const };

afterEach(() => vi.restoreAllMocks());

describe("cycleModeItem", () => {
  it("stays open and sends one Shift+Tab to its Session per tap", () => {
    const seen: unknown[] = [];
    const listener = (e: Event) => seen.push((e as CustomEvent).detail);
    window.addEventListener(SEND_TERMINAL_KEYS_EVENT, listener);
    const item = cycleModeItem(session)!;
    expect(item.keepOpen).toBe(true);
    // Its identity names the Session, so a tap's feedback can't carry over to another Session's item.
    expect(item.id).toBe("cycle-mode:s1");
    item.onClick();
    window.removeEventListener(SEND_TERMINAL_KEYS_EVENT, listener);
    expect(seen).toEqual([{ sessionId: "s1", data: "\x1b[Z" }]);
  });

  it("reports a tap as sent only when its terminal took it", () => {
    const onSent = vi.fn();
    expect(cycleModeItem(session, { onSent })!.onClick()).toBe("Not sent: the agent's terminal isn't open");
    expect(onSent).not.toHaveBeenCalled();
    const take = (e: Event) => void ((e as CustomEvent).detail.result = true);
    window.addEventListener(SEND_TERMINAL_KEYS_EVENT, take);
    try {
      expect(cycleModeItem(session, { onSent })!.onClick()).toBeUndefined();
    } finally {
      window.removeEventListener(SEND_TERMINAL_KEYS_EVENT, take);
    }
    expect(onSent).toHaveBeenCalledOnce();
  });
});
