// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { beforeEach, expect, it, vi } from "vitest";

import { useHomeTerminal } from "../useHomeTerminal";

vi.mock("../../lib/api", () => ({ fetchHomeTerminals: async () => null, killTerminal: vi.fn() }));

beforeEach(() => localStorage.clear());

const mount = (sessions: string[], listed: boolean) =>
  renderHook(
    (p) =>
      useHomeTerminal({
        enabled: true,
        onPage: true,
        listed: p.listed,
        tabAvailable: (id) => p.sessions.some((s) => id.startsWith(`terminal:${s}:`)),
      }),
    { initialProps: { sessions, listed } },
  );

it("closes with the last tab it can show, and a restored Session does not open it", () => {
  const { result, rerender, unmount } = mount(["s1", "s2"], true);
  act(() => result.current.open("terminal:s1:0"));
  act(() => result.current.open("terminal:s2:0"));
  rerender({ sessions: ["s1"], listed: true });
  expect(result.current.shown).toBe(true);
  rerender({ sessions: [], listed: true });
  rerender({ sessions: ["s1", "s2"], listed: true });
  expect(result.current.shown).toBe(false);
  // Another window opens it on a Session this list does not hold yet.
  rerender({ sessions: [], listed: true });
  act(() => result.current.open("terminal:s1:0"));
  rerender({ sessions: ["s1"], listed: true });
  expect(result.current.shown).toBe(true);
  unmount();

  // After a reload no Session is known until the list is read.
  const reloaded = mount([], false);
  reloaded.rerender({ sessions: ["s1"], listed: true });
  expect(reloaded.result.current.shown).toBe(true);
  reloaded.unmount();
  const trashed = mount([], true);
  trashed.rerender({ sessions: ["s1"], listed: true });
  expect(trashed.result.current.shown).toBe(false);
});
