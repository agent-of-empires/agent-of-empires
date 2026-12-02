// @vitest-environment jsdom

import { act, renderHook, waitFor } from "@testing-library/react";
import { createElement, useLayoutEffect } from "react";
import { createRoot } from "react-dom/client";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useFileContents, __resetFileContentsCache } from "./useFileContents";
import * as api from "../lib/api";
import type { RichFileContentsResponse } from "../lib/types";

const contents = (path: string, body: string): RichFileContentsResponse => ({
  file: { path, old_path: null, status: "modified", additions: 1, deletions: 0 },
  old_content: "",
  new_content: body,
  patch: `@@ -0,0 +1 @@\n+${body}`,
  is_binary: false,
  truncated: false,
});

let spy: ReturnType<typeof vi.spyOn<typeof api, "getSessionFileContents">>;

type Rerender = { path: string | null; rev: number | undefined; unrelated?: number };

/** Render on `path`, wait for `body`, and return helpers to switch files. */
async function mount(path: string | null, body?: string, rev?: number) {
  if (body !== undefined && path) spy.mockResolvedValueOnce(contents(path, body));
  const hook = renderHook(({ path, rev }: Rerender) => useFileContents("s1", path, undefined, rev), {
    initialProps: { path, rev },
  });
  const shown = () => hook.result.current.contents?.new_content;
  if (body !== undefined) await waitFor(() => expect(shown()).toBe(body));
  const open = async (next: string, nextBody: string, nextRev = rev) => {
    spy.mockResolvedValueOnce(contents(next, nextBody));
    hook.rerender({ path: next, rev: nextRev });
    // Boolean compare: a failed `toBe` on the 33 MB body builds a huge diff each poll and starves the fetch.
    await waitFor(() => expect(shown() === nextBody).toBe(true));
  };
  return { ...hook, shown, open };
}

describe("useFileContents", () => {
  beforeEach(() => {
    __resetFileContentsCache();
    spy = vi.spyOn(api, "getSessionFileContents");
  });
  afterEach(() => vi.restoreAllMocks());

  it("serves a revisit from cache without re-fetching", async () => {
    const { result, rerender, open, shown } = await mount("a.ts", "alpha");
    await open("b.ts", "beta");
    rerender({ path: "a.ts", rev: undefined });
    expect(shown()).toBe("alpha");
    expect(result.current.loading).toBe(false);
    expect(spy).toHaveBeenCalledTimes(2);
  });

  it.each([
    ["a bumped revision", async (m: Awaited<ReturnType<typeof mount>>) => m.open("a.ts", "v2", 2)],
    [
      "an exceeded byte budget",
      async (m: Awaited<ReturnType<typeof mount>>) => {
        await m.open("big.ts", "x".repeat(33 * 1024 * 1024));
        await m.open("a.ts", "v2");
      },
    ],
    [
      "refresh()",
      async (m: Awaited<ReturnType<typeof mount>>) => {
        spy.mockResolvedValueOnce(contents("a.ts", "v2"));
        await act(async () => m.result.current.refresh());
        await waitFor(() => expect(m.shown()).toBe("v2"));
      },
    ],
  ])("re-fetches a cached file after %s", async (_label, invalidate) => {
    const m = await mount("a.ts", "v1", 1);
    await invalidate(m);
    expect(m.shown()).toBe("v2");
  });

  it("keeps stale contents under a loading flag while an uncached file loads", async () => {
    const { result, rerender, shown } = await mount("a.ts", "alpha");
    let resolve: (v: RichFileContentsResponse | null) => void = () => {};
    spy.mockImplementationOnce(() => new Promise((r) => (resolve = r)));
    rerender({ path: "b.ts", rev: undefined });
    expect(shown()).toBe("alpha");
    expect(result.current.loading).toBe(true);

    await waitFor(() => expect(spy).toHaveBeenCalledTimes(2));
    resolve(contents("b.ts", "beta"));
    await waitFor(() => expect(shown()).toBe("beta"));
    expect(result.current.loading).toBe(false);
  });

  it("surfaces an error when the fetch returns no contents", async () => {
    spy.mockResolvedValue(null);
    const { result } = await mount("a.ts");
    await waitFor(() => expect(result.current.error).toBe("Failed to load file contents"));
    expect(result.current).toMatchObject({ contents: null, loading: false });
  });

  it("does not fetch while filePath is null", async () => {
    const { result, open } = await mount(null);
    await act(() => new Promise((r) => setTimeout(r, 5)));
    expect(spy).not.toHaveBeenCalled();
    expect(result.current).toMatchObject({ contents: null, loading: false });
    await open("a.ts", "alpha");
    expect(spy).toHaveBeenCalledTimes(1);
  });

  it("drops a superseded in-flight response when switching files rapidly", async () => {
    let resolveA: (v: RichFileContentsResponse | null) => void = () => {};
    spy.mockImplementationOnce(() => new Promise((r) => (resolveA = r)));
    const { open, shown } = await mount("a.ts");
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(1));
    await open("b.ts", "beta");
    await act(async () => {
      resolveA(contents("a.ts", "alpha-late"));
      await new Promise((r) => setTimeout(r, 5));
    });
    expect(shown()).toBe("beta");
  });

  it("drops an in-flight request for another file once a cached file is shown", async () => {
    const { rerender, shown } = await mount("a.ts", "alpha");
    let resolveB: (v: RichFileContentsResponse | null) => void = () => {};
    spy.mockImplementationOnce(() => new Promise((r) => (resolveB = r)));
    rerender({ path: "b.ts", rev: undefined });
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(2));

    // Run the fetch effect for the cached file before b's response lands.
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      rerender({ path: "a.ts", rev: undefined });
      await act(() => vi.advanceTimersByTimeAsync(0));
    } finally {
      vi.useRealTimers();
    }
    await act(async () => {
      resolveB(contents("b.ts", "beta-late"));
    });
    expect(shown()).toBe("alpha");
  });

  it("drops an in-flight response that lands before the cached file's fetch effect runs", async () => {
    const { rerender, shown, result } = await mount("a.ts", "alpha");
    let resolveB: (v: RichFileContentsResponse | null) => void = () => {};
    spy.mockImplementationOnce(() => new Promise((r) => (resolveB = r)));
    rerender({ path: "b.ts", rev: undefined });
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(2));

    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      rerender({ path: "a.ts", rev: undefined });
      // a's zero-delay timer has not fired yet.
      await act(async () => {
        resolveB(contents("b.ts", "beta-late"));
      });
      expect(shown()).toBe("alpha");
      expect(result.current.loading).toBe(false);
      await act(() => vi.advanceTimersByTimeAsync(0));
    } finally {
      vi.useRealTimers();
    }
    expect(shown()).toBe("alpha");
  });

  it("re-fetches when the open file returns to an earlier revision", async () => {
    const { rerender, shown, open } = await mount("a.ts", "state-a-stale", 1);
    await open("a.ts", "state-b", 2);
    await open("a.ts", "state-a-fresh", 1);
    expect(shown()).toBe("state-a-fresh");
    expect(spy).toHaveBeenCalledTimes(3);
    rerender({ path: "a.ts", rev: 1, unrelated: 1 });
    expect(shown()).toBe("state-a-fresh");
    expect(spy).toHaveBeenCalledTimes(3);
  });

  it("keeps other files cached when a file's revision changes", async () => {
    const { rerender, shown, open } = await mount("a.ts", "alpha", 1);
    await open("b.ts", "beta", 1);
    await open("a.ts", "alpha-2", 2);
    rerender({ path: "b.ts", rev: 1 });
    expect(shown()).toBe("beta");
    expect(spy).toHaveBeenCalledTimes(3);
  });

  it("re-fetches when the file returns to a cached revision while a newer one is still loading", async () => {
    const { rerender, shown, open } = await mount("b.ts", "beta", 1);
    await open("a.ts", "rev1-stale", 1);
    let resolveRev2: (v: RichFileContentsResponse | null) => void = () => {};
    spy.mockImplementationOnce(() => new Promise((r) => (resolveRev2 = r)));
    rerender({ path: "a.ts", rev: 2 });
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(3));

    spy.mockResolvedValueOnce(contents("a.ts", "rev1-fresh"));
    rerender({ path: "a.ts", rev: 1 });
    await waitFor(() => expect(spy).toHaveBeenCalledTimes(4));
    await act(async () => resolveRev2(contents("a.ts", "rev2-late")));
    await waitFor(() => expect(shown()).toBe("rev1-fresh"));
    rerender({ path: "b.ts", rev: 1 });
    expect(shown()).toBe("beta");
    expect(spy).toHaveBeenCalledTimes(4);
  });

  it("drops a superseded response that resolves between the commit and the passive effects", async () => {
    const env = globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean };
    let resolveB: (v: RichFileContentsResponse | null) => void = () => {};
    let latest: ReturnType<typeof useFileContents> | null = null;
    const seen: (string | undefined)[] = [];
    const marks: number[] = [];
    // Resolves the old request during the commit of the switch to the cached file.
    let onCommitA = () => {};
    function Probe({ path, mark = 0 }: { path: string; mark?: number }) {
      latest = useFileContents("s1", path, undefined);
      seen.push(latest.contents?.new_content);
      marks.push(mark);
      useLayoutEffect(() => {
        if (path === "a.ts") onCommitA();
      }, [path]);
      return null;
    }
    spy.mockResolvedValueOnce(contents("a.ts", "alpha"));
    const root = createRoot(document.createElement("div"));
    env.IS_REACT_ACT_ENVIRONMENT = false;
    try {
      root.render(createElement(Probe, { path: "a.ts" }));
      await waitFor(() => expect(latest?.contents?.new_content).toBe("alpha"));
      spy.mockImplementationOnce(() => new Promise((r) => (resolveB = r)));
      root.render(createElement(Probe, { path: "b.ts" }));
      await waitFor(() => expect(spy).toHaveBeenCalledTimes(2));

      // The hook's `await` is registered before this one, so its continuation has run once this resolves.
      const lateB = contents("b.ts", "beta-late");
      let resolved = false;
      onCommitA = () => {
        resolved = true;
        resolveB(lateB);
      };
      root.render(createElement(Probe, { path: "a.ts" }));
      await waitFor(() => expect(resolved).toBe(true));
      await lateB;
      // A render queued after the response commits any state update the stale response made.
      root.render(createElement(Probe, { path: "a.ts", mark: 1 }));
      await waitFor(() => expect(marks).toContain(1));
      expect(seen).not.toContain("beta-late");
    } finally {
      root.unmount();
      env.IS_REACT_ACT_ENVIRONMENT = true;
    }
  });
});
