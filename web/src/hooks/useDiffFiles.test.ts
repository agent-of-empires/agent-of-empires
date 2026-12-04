// @vitest-environment jsdom

import { renderHook, act, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { useDiffFiles } from "./useDiffFiles";
import type { RichDiffFile, RichDiffFilesResponse } from "../lib/types";

vi.mock("../lib/api", () => ({
  getSessionDiffFiles: vi.fn(),
  reportTelemetrySeen: vi.fn(),
}));

import { getSessionDiffFiles, reportTelemetrySeen } from "../lib/api";

const mockGetFiles = vi.mocked(getSessionDiffFiles);
const mockReportSeen = vi.mocked(reportTelemetrySeen);

const file = (path = "src/a.ts"): RichDiffFile => ({
  path,
  old_path: null,
  status: "modified",
  additions: 1,
  deletions: 0,
});

const resp = (over: Partial<RichDiffFilesResponse> = {}): RichDiffFilesResponse => ({
  files: [file()],
  per_repo_bases: [{ base_branch: "main" }],
  warning: null,
  ...over,
});

beforeEach(() => {
  mockGetFiles.mockReset();
  mockReportSeen.mockReset();
});

afterEach(() => vi.useRealTimers());

async function mountLoaded(first: RichDiffFilesResponse, enabled = true) {
  mockGetFiles.mockResolvedValueOnce(first);
  const hook = renderHook(() => useDiffFiles("s1", enabled));
  await waitFor(() => expect(hook.result.current.revision).toBe(1));
  const refetch = async (next: RichDiffFilesResponse) => {
    mockGetFiles.mockResolvedValueOnce(next);
    await act(() => hook.result.current.refresh());
  };
  return { ...hook, refetch };
}

describe("useDiffFiles", () => {
  it("returns defaults and does not fetch without a session", () => {
    const { result } = renderHook(() => useDiffFiles(null, false));
    expect(result.current).toMatchObject({
      files: [],
      perRepoBases: [{ base_branch: "main", repo_path: "" }],
      warning: null,
      loading: false,
      revision: 0,
    });
    expect(mockGetFiles).not.toHaveBeenCalled();
  });

  it("reports diff_panel once per session, and only while the panel is enabled", async () => {
    const enabled = await mountLoaded(resp());
    await enabled.refetch(resp({ files: [file("b.ts")] }));
    expect(mockReportSeen.mock.calls).toEqual([["diff_panel"]]);

    mockReportSeen.mockReset();
    await mountLoaded(resp(), false);
    expect(mockReportSeen).not.toHaveBeenCalled();
  });

  it("revalidates a prefetched diff on open and reports it once", async () => {
    mockGetFiles.mockResolvedValueOnce(resp());
    const { result, rerender } = renderHook(({ enabled }) => useDiffFiles("s1", enabled), {
      initialProps: { enabled: false },
    });
    await waitFor(() => expect(result.current.revision).toBe(1));
    expect(mockReportSeen).not.toHaveBeenCalled();

    const revalidation = Promise.withResolvers<RichDiffFilesResponse>();
    mockGetFiles.mockReturnValueOnce(revalidation.promise);
    rerender({ enabled: true });
    expect(mockReportSeen).not.toHaveBeenCalled();
    expect(mockGetFiles).toHaveBeenCalledTimes(2);
    rerender({ enabled: false });
    rerender({ enabled: true });
    expect(mockGetFiles).toHaveBeenCalledTimes(2);
    await act(async () => revalidation.resolve(resp()));
    expect(mockReportSeen.mock.calls).toEqual([["diff_panel"]]);
  });

  it("lets a load already in flight report when the panel opens, instead of superseding it", async () => {
    const load = Promise.withResolvers<RichDiffFilesResponse>();
    mockGetFiles.mockReturnValueOnce(load.promise);
    const { rerender, result } = renderHook(({ on }) => useDiffFiles("s1", on), { initialProps: { on: false } });
    await waitFor(() => expect(mockGetFiles).toHaveBeenCalledTimes(1));

    rerender({ on: true });
    await act(async () => load.resolve(resp()));
    await waitFor(() => expect(result.current.revision).toBe(1));
    expect(mockGetFiles).toHaveBeenCalledTimes(1);
    expect(mockReportSeen.mock.calls).toEqual([["diff_panel"]]);
  });

  it("keeps revision 0 on a null response, but counts an empty list", async () => {
    mockGetFiles.mockResolvedValue(null);
    const { result } = renderHook(() => useDiffFiles("s1", true));
    await waitFor(() => expect(mockGetFiles).toHaveBeenCalled());
    expect(result.current).toMatchObject({ files: [], revision: 0 });
    expect(mockReportSeen).not.toHaveBeenCalled();

    await mountLoaded(resp({ files: [] }));
  });

  it("bumps revision for bases, warning and scope but not for a list-only change (#3329)", async () => {
    const files = [file("same.ts")];
    const { result, refetch } = await mountLoaded(resp({ files }));

    await refetch(resp({ files }));
    expect(result.current.revision).toBe(1);

    const override = {
      repo_name: "api",
      base_branch: "epic/checkout",
      repo_path: "/ws/api",
      base_override: "epic/checkout",
    };
    await refetch(resp({ files, per_repo_bases: [override] }));
    expect(result.current.perRepoBases).toEqual([override]);

    await refetch(resp({ files, per_repo_bases: [override], warning: "api: no merge base" }));
    expect(result.current.warning).toBe("api: no merge base");

    await refetch(resp({ files: [file("two.ts")], per_repo_bases: [override], warning: "api: no merge base" }));
    expect(result.current.revision).toBe(3);
    expect(result.current.files[0]!.path).toBe("two.ts");
  });

  it("does not bump revision when only another file's entry changes", async () => {
    const a = file("a.ts");
    const b = file("b.ts");
    const { result, refetch } = await mountLoaded(resp({ files: [a, b] }));

    for (let n = 2; n < 7; n++) {
      await refetch(resp({ files: [{ ...a, additions: n }, b] }));
    }
    expect(result.current.files[0]!.additions).toBe(6);
    expect(result.current.revision).toBe(1);
  });

  it("polls every 10s while enabled and stops once disabled", async () => {
    vi.useFakeTimers();
    mockGetFiles.mockResolvedValue(resp());
    const { rerender } = renderHook(({ enabled }) => useDiffFiles("s1", enabled), { initialProps: { enabled: true } });
    const tick = (ms: number) => act(() => vi.advanceTimersByTimeAsync(ms));

    await tick(0);
    expect(mockGetFiles).toHaveBeenCalledTimes(1);
    await tick(10_000);
    expect(mockGetFiles).toHaveBeenCalledTimes(2);
    rerender({ enabled: false });
    await tick(30_000);
    expect(mockGetFiles).toHaveBeenCalledTimes(2);
  });

  it("clears on a null session and reloads on a new one", async () => {
    mockGetFiles.mockResolvedValue(resp({ files: [file("a.ts")] }));
    const { result, rerender } = renderHook(({ id }: { id: string | null }) => useDiffFiles(id, true), {
      initialProps: { id: "s1" as string | null },
    });
    await waitFor(() => expect(result.current.files[0]?.path).toBe("a.ts"));

    mockGetFiles.mockResolvedValue(resp({ files: [file("b.ts")] }));
    rerender({ id: "s2" });
    expect(result.current.loading).toBe(true);
    await waitFor(() => expect(result.current.files[0]?.path).toBe("b.ts"));
    expect(result.current.loading).toBe(false);

    rerender({ id: null });
    expect(result.current).toMatchObject({ files: [], revision: 0, loading: false });
  });

  it("drops the previous session's repository state while the next session loads (#4847)", async () => {
    mockGetFiles.mockResolvedValueOnce(
      resp({ files: [], per_repo_bases: [{ outside_repository: true, repo_path: "/plain" }], warning: "stale" }),
    );
    const { result, rerender } = renderHook(({ id }: { id: string }) => useDiffFiles(id, true), {
      initialProps: { id: "a" },
    });
    await waitFor(() => expect(result.current.perRepoBases[0]?.outside_repository).toBe(true));

    let release: (r: RichDiffFilesResponse) => void = () => {};
    mockGetFiles.mockReturnValueOnce(new Promise((r) => (release = r)));
    rerender({ id: "b" });
    await waitFor(() => expect(mockGetFiles).toHaveBeenCalledTimes(2));
    expect(result.current).toMatchObject({
      loading: true,
      files: [],
      warning: null,
      perRepoBases: [{ base_branch: "main", repo_path: "" }],
    });

    release(resp({ files: [file("b.ts")], per_repo_bases: [{ base_branch: "dev", repo_path: "/repo" }] }));
    await waitFor(() => expect(result.current.files[0]?.path).toBe("b.ts"));
    expect(result.current.perRepoBases).toEqual([{ base_branch: "dev", repo_path: "/repo" }]);
  });

  it("ignores a refresh bound to the previous session after a switch (#4847)", async () => {
    mockGetFiles.mockResolvedValueOnce(resp({ files: [file("a.ts")] }));
    const { result, rerender } = renderHook(({ id }: { id: string }) => useDiffFiles(id, true), {
      initialProps: { id: "a" },
    });
    await waitFor(() => expect(result.current.files[0]?.path).toBe("a.ts"));
    const staleRefresh = result.current.refresh;

    let release: (r: RichDiffFilesResponse) => void = () => {};
    mockGetFiles.mockReturnValueOnce(new Promise((r) => (release = r)));
    rerender({ id: "b" });
    await waitFor(() => expect(mockGetFiles).toHaveBeenCalledTimes(2));

    await act(() => staleRefresh());
    expect(mockGetFiles).toHaveBeenCalledTimes(2);
    expect(result.current).toMatchObject({ files: [], loading: true });

    release(resp({ files: [file("b.ts")] }));
    await waitFor(() => expect(result.current.files[0]?.path).toBe("b.ts"));
    expect(result.current.loading).toBe(false);
  });
});

describe("useDiffFiles scope", () => {
  it("asks for the picked scope and keeps it when a request fails", async () => {
    mockGetFiles.mockImplementation(async (_id, scope) => resp({ files: [file(`${scope}.ts`)] }));
    const { result, rerender } = renderHook(({ scope }) => useDiffFiles("s1", true, scope), {
      initialProps: { scope: "branch" as "branch" | "uncommitted" },
    });
    await waitFor(() => expect(result.current.files[0]?.path).toBe("branch.ts"));
    rerender({ scope: "uncommitted" });
    await waitFor(() => expect(result.current.files[0]?.path).toBe("uncommitted.ts"));
    expect(result.current.scope).toBe("uncommitted");
    mockGetFiles.mockResolvedValueOnce(null);
    await act(() => result.current.refresh());
    expect([result.current.scope, result.current.files[0]?.path]).toEqual(["uncommitted", "uncommitted.ts"]);
    expect(mockGetFiles.mock.calls.map((c) => c[1])).toEqual(["branch", "uncommitted", "uncommitted"]);
  });
});
