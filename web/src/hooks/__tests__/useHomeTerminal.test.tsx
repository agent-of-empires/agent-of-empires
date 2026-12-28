// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { useLayoutEffect } from "react";
import { beforeEach, expect, it, vi } from "vitest";

import { HOME_OWNER } from "../../lib/panes";
import { useHomeTerminal } from "../useHomeTerminal";

vi.mock("../../lib/api", () => ({ fetchHomeTerminals: async () => null, killTerminal: vi.fn() }));

beforeEach(() => localStorage.clear());

type Row = { trashed_at?: string | null };

/** `list` renders the panel on a Session list. The `unread` ones were just created, so no read has held them. */
function mount(first: Record<string, Row>, listed = true) {
  const props = (rows: Record<string, Row>, listed = true, unread: string[] = []) => ({
    enabled: true,
    onPage: true,
    listed,
    sessions: new Map(Object.entries(rows)),
    observedById: Object.fromEntries(Object.keys(rows).flatMap((id) => (unread.includes(id) ? [] : [[id, {}]]))),
  });
  let beforeEffects: (() => void) | undefined;
  const { result, rerender, unmount } = renderHook(
    (args: Parameters<typeof useHomeTerminal>[0]) => {
      useLayoutEffect(() => {
        beforeEffects?.();
        beforeEffects = undefined;
      });
      return useHomeTerminal(args);
    },
    { initialProps: props(first, listed) },
  );
  return {
    /** Runs `write` between the next render and its effects, as another browser tab can. */
    interleave: (write: () => void) => (beforeEffects = write),
    list: (...args: Parameters<typeof props>) => rerender(props(...args)),
    open: (session: string) => act(() => result.current.open(`terminal:${session}:0`)),
    close: (session: string) => act(() => result.current.close(`terminal:${session}:0`)),
    shown: () => result.current.shown,
    unmount,
  };
}

it("closes with the last tab it can show, and a restored Session does not open it", () => {
  const panel = mount({ s1: {}, s2: {} });
  panel.open("s1");
  panel.open("s2");
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(true);
  panel.list({});
  panel.list({ s1: {}, s2: {} });
  expect(panel.shown()).toBe(false);

  // A tab opened while the list is incomplete counts too.
  panel.list({});
  panel.list({ s1: {} }, false);
  panel.open("s1");
  panel.list({});
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(false);

  // Another window restores s1 and opens it before this list holds it again.
  panel.list({});
  panel.open("s1");
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(true);
  panel.unmount();

  // After a reload no Session is known until the list is read.
  const reloaded = mount({}, false);
  reloaded.list({ s1: {} });
  expect(reloaded.shown()).toBe(true);
  reloaded.unmount();
  const trashed = mount({});
  trashed.list({ s1: {} });
  expect(trashed.shown()).toBe(false);
});

it("closes for a trashed Session that stays in the list", () => {
  const panel = mount({ s1: {} });
  panel.open("s1");
  panel.list({ s1: { trashed_at: "2026-01-01T00:00:00Z" } });
  expect(panel.shown()).toBe(false);
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(false);
});

it("closes with its last tab although another was opened on a Session already in the trash", () => {
  const trashed = { trashed_at: "2026-01-01T00:00:00Z" };
  const panel = mount({ s1: {}, s2: trashed });
  panel.open("s2");
  panel.open("s1");
  panel.list({ s1: trashed, s2: trashed });
  panel.list({ s1: {}, s2: {} });
  expect(panel.shown()).toBe(false);
});

it("closes for a just created Session trashed before a list read held it", () => {
  const panel = mount({});
  panel.list({ s1: {} }, true, ["s1"]);
  panel.open("s1");
  panel.list({});
  panel.list({ s1: { trashed_at: "2026-01-01T00:00:00Z" } });
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(false);
});

it("stays open on a Session another window created, which this list does not hold yet", async () => {
  const panel = mount({ s1: {} });
  panel.open("s1");
  const other = mount({ s1: {}, s2: {} });
  other.open("s2");
  await other.close("s1");
  panel.list({ s1: {}, s2: {} });
  expect(panel.shown()).toBe(true);
});

it("stays open on a just created Session that a list read already under way leaves out", () => {
  const panel = mount({});
  panel.list({ s1: {} }, true, ["s1"]);
  panel.open("s1");
  panel.list({});
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(true);
});

it.each(["before", "after"])("keeps the panel another browser tab opened just %s this one closed it", (when) => {
  const panel = mount({ s1: {} });
  panel.open("s1");
  const stored = { ...localStorage };
  panel.open(HOME_OWNER);
  const elsewhere = { ...localStorage };
  Object.assign(localStorage, stored);
  panel.list({ s1: {} });

  const write = () => void Object.assign(localStorage, elsewhere);
  if (when === "before") panel.interleave(write);
  else {
    const setItem = Storage.prototype.setItem;
    vi.spyOn(Storage.prototype, "setItem").mockImplementationOnce(function (this: Storage, ...args) {
      setItem.apply(this, args);
      write();
    });
  }
  panel.list({});
  panel.list({});
  expect(panel.shown()).toBe(true);
  expect({ ...localStorage }).toEqual(elsewhere);
});

it("closes on the next read when another browser tab changed only a Session's layout meanwhile", () => {
  const panel = mount({ s1: {} });
  panel.open("s1");
  const [key, value] = Object.entries(localStorage)[0]!;
  panel.interleave(() => localStorage.setItem(key, JSON.stringify({ ...JSON.parse(value), sessions: { s2: {} } })));
  panel.list({});
  panel.list({});
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(false);
});

it("closes for a just created Session this browser trashed, which no list read ever held", () => {
  const panel = mount({});
  panel.list({ s1: {} }, true, ["s1"]);
  panel.open("s1");
  // The answer counts too while the list cannot be read.
  panel.list({ s1: { trashed_at: "2026-01-01T00:00:00Z" } }, false, ["s1"]);
  panel.list({});
  panel.list({ s1: {} });
  expect(panel.shown()).toBe(false);
});
