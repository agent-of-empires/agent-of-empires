// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook, waitFor } from "@testing-library/react";

import { useFilesIndex } from "./useFilesIndex";

describe("useFilesIndex hook", () => {
  let fetchSpy: ReturnType<typeof vi.fn>;

  beforeEach(() => {
    fetchSpy = vi.fn();
    vi.stubGlobal("fetch", fetchSpy);
  });

  afterEach(() => {
    cleanup();
    vi.unstubAllGlobals();
  });

  it("uses the container file path for mentions without changing the Files pane path", async () => {
    fetchSpy.mockImplementation(async (url: string) => ({
      ok: true,
      json: async () => ({
        files: [url.endsWith("?agent_paths=true") ? "/workspace/external/a.txt" : "/home/user/repo/a.txt"],
      }),
    }));
    const { result } = renderHook(() => ({
      browse: useFilesIndex("session"),
      mentions: useFilesIndex("session", true),
    }));
    await waitFor(() => {
      expect(result.current.browse.files).toEqual(["/home/user/repo/a.txt"]);
      expect(result.current.mentions.files).toEqual(["/workspace/external/a.txt"]);
    });
  });

  it.each(["success", "failure"] as const)("ignores a superseded session's late %s", async (outcome) => {
    let resolveFetch!: (value: Response) => void;
    let rejectFetch!: (reason: Error) => void;
    const pending = new Promise<Response>((resolve, reject) => {
      resolveFetch = resolve;
      rejectFetch = reject;
    });
    fetchSpy.mockReturnValueOnce(pending).mockResolvedValueOnce({
      ok: true,
      json: async () => ({ files: ["current.txt"] }),
    });
    const { result, rerender } = renderHook(({ id }) => useFilesIndex(id), {
      initialProps: { id: "old-session" },
    });
    rerender({ id: "current-session" });
    await waitFor(() => expect(result.current.files).toEqual(["current.txt"]));

    await act(async () => {
      if (outcome === "success") {
        resolveFetch(new Response(JSON.stringify({ files: ["stale.txt"] })));
      } else {
        rejectFetch(new Error("old session unavailable"));
      }
    });
    expect(result.current.files).toEqual(["current.txt"]);
    expect(result.current.error).toBe(false);
    expect(result.current.loading).toBe(false);
  });
});
