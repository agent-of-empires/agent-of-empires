// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, renderHook, waitFor } from "@testing-library/react";
import { useProjects } from "../useProjects";
import { noteDaemonChanged } from "../../lib/connectionState";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

describe("served project registry", () => {
  it("keeps machine-default projects out of a pinned daemon and refreshes a renamed identity", async () => {
    let served = "alpha";
    const registries = {
      alpha: [{ name: "alpha-project", path: "/alpha", scope: "profile", pinned: true }],
      renamed: [{ name: "renamed-project", path: "/renamed", scope: "profile", pinned: false }],
      main: [{ name: "wrong-project", path: "/main", scope: "profile", pinned: true }],
    };
    vi.stubGlobal(
      "fetch",
      vi.fn(
        async (url: string) =>
          new Response(
            JSON.stringify(
              url === "/api/about"
                ? { profile: served }
                : url === "/api/profiles"
                  ? [
                      { name: "main", is_default: true },
                      { name: served, is_default: false },
                    ]
                  : registries[new URL(url, "http://localhost").searchParams.get("profile") as keyof typeof registries],
            ),
            { status: 200 },
          ),
      ),
    );
    const { result } = renderHook(() => useProjects());
    await waitFor(() => expect(result.current.ready).toBe(true));
    expect(result.current.projects.map((p) => p.path)).toEqual(["/alpha"]);
    served = "renamed";
    await act(async () => {
      await result.current.refresh();
    });
    expect(result.current.profile).toBe("renamed");
    expect(result.current.projects.map((p) => p.path)).toEqual(["/renamed"]);
  });

  it("retries a read that failed after the daemon changed", async () => {
    vi.useFakeTimers();
    let fail = false;
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) =>
        url === "/api/about"
          ? new Response(JSON.stringify({ profile: "alpha" }), { status: fail ? 503 : 200 })
          : new Response("[]", { status: 200 }),
      ),
    );
    const { result } = renderHook(() => useProjects());
    await act(() => vi.advanceTimersByTimeAsync(0));
    expect(result.current.ready).toBe(true);

    fail = true;
    await act(async () => {
      noteDaemonChanged();
      await vi.advanceTimersByTimeAsync(0);
    });
    expect(result.current.ready).toBe(false);

    fail = false;
    await act(() => vi.advanceTimersByTimeAsync(5000));
    expect(result.current.ready).toBe(true);
    vi.useRealTimers();
  });

  it("rejects superseded profile reads and retains an acknowledged registry until the profile changes", async () => {
    let release!: (value: Response) => void;
    let served = "alpha";
    let fail = false;
    let failProjects = false;
    const old = new Promise<Response>((resolve) => {
      release = resolve;
    });
    vi.stubGlobal(
      "fetch",
      vi.fn(async (url: string) => {
        if (url === "/api/about")
          return new Response(JSON.stringify({ profile: served }), { status: fail ? 503 : 200 });
        if (new URL(url, "http://localhost").searchParams.get("profile") === "alpha") return old;
        if (failProjects) return new Response("", { status: 503 });
        return new Response(JSON.stringify([{ name: "current", path: "/current", scope: "profile", pinned: true }]), {
          status: 200,
        });
      }),
    );
    const { result } = renderHook(() => useProjects());
    await waitFor(() => expect(result.current.profile).toBe("alpha"));
    expect(result.current.ready).toBe(false);
    served = "renamed";
    await act(async () => {
      await result.current.refresh();
    });
    await act(async () => {
      release(
        new Response(JSON.stringify([{ name: "stale", path: "/stale", scope: "profile", pinned: true }]), {
          status: 200,
        }),
      );
    });
    expect(result.current.projects.map((p) => p.path)).toEqual(["/current"]);
    expect(result.current.profile).toBe("renamed");
    fail = true;
    await act(async () => {
      await result.current.refresh();
    });
    expect(result.current.ready).toBe(true);
    expect(result.current.profile).toBe("renamed");
    fail = false;
    failProjects = true;
    served = "third";
    await act(async () => {
      await result.current.refresh();
    });
    expect(result.current.profile).toBe("third");
    expect(result.current.projects).toEqual([]);
    expect(result.current.ready).toBe(false);
  });
});
