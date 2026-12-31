// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { renderHook, act } from "@testing-library/react";

import { useQueuedCounts } from "../useAcpQueueCount";
import { setLiveQueueCount } from "../../lib/acpStateStorage";
import type { SessionResponse } from "../../lib/types";

const row = (id: string, queued_count?: number) => ({ id, queued_count }) as SessionResponse;

const render = (initial: SessionResponse[]) =>
  renderHook(({ sessions }) => useQueuedCounts(sessions), { initialProps: { sessions: initial } });

afterEach(() => {
  for (const id of ["a", "b"]) setLiveQueueCount(id, null);
});

describe("useQueuedCounts", () => {
  it("takes this browser's count while it holds the live queue, and the Daemon's again once it doesn't", () => {
    const { result } = render([row("a", 1), row("b", 3)]);
    // Live, with an optimistic row the Daemon hasn't confirmed yet.
    act(() => setLiveQueueCount("a", 2));
    expect(result.current).toEqual([2, 3]);
    // The connection closes: nothing stays stuck at the live value.
    act(() => setLiveQueueCount("a", null));
    expect(result.current).toEqual([1, 3]);
    // A reconnect that lists the queue again is live again.
    act(() => setLiveQueueCount("a", 0));
    expect(result.current).toEqual([0, 3]);
  });
});
