// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cycleModeItem } from "./cycleMode";
import { SEND_TERMINAL_KEYS_EVENT } from "./terminalKeys";

const session = { id: "s1", view: "terminal" as const, status: "Running" as const };

afterEach(() => vi.restoreAllMocks());

describe("cycleModeItem", () => {
  it.each([
    ["Claude's mode line", "plan mode on", "Now: plan mode · same as Shift+Tab"],
    ["another mode", "accept edits on", "Now: accept edits · same as Shift+Tab"],
    // Claude's default mode draws no mode line, and other agents have none: no line, not a stale one.
    ["no mode line", undefined, undefined],
  ])("%s: detail %s", (_, agent_mode, detail) => {
    expect(cycleModeItem({ ...session, agent_mode })?.detail).toBe(detail);
  });

  it.each([
    ["a structured Session", { view: "structured" as const }],
    ["a stopped Session", { status: "Stopped" as const }],
    ["a starting Session", { status: "Starting" as const }],
  ])("is absent for %s", (_, patch) => {
    expect(cycleModeItem({ ...session, ...patch })).toBeUndefined();
  });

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

  it("announces only the mode, and while a sent tap is pending shows switching and announces nothing", () => {
    expect(cycleModeItem({ ...session, agent_mode: "plan mode on" })?.spoken).toBe("Now: plan mode");
    const pending = cycleModeItem({ ...session, agent_mode: "plan mode on" }, { pending: true })!;
    expect(pending.detail).toBe("Now: switching…");
    expect(pending.spoken).toBeNull();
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
