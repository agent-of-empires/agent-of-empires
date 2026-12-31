// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";

import { useProjectPicker } from "../steps/projectPicker";
import type { ProjectInfo } from "../../../lib/types";

const fetchProjects = vi.fn();

vi.mock("../../../lib/api", () => ({
  fetchSessions: vi.fn().mockResolvedValue({ sessions: [] }),
  fetchRecentProjects: vi.fn().mockResolvedValue({ projects: [] }),
  fetchProjects: (...args: unknown[]) => fetchProjects(...args),
}));

const project = (name: string): ProjectInfo => ({
  name,
  path: `/repo/${name}`,
  scope: "global",
  pinned: false,
});

describe("useProjectPicker profile", () => {
  beforeEach(() => {
    vi.clearAllMocks();
  });

  it("reports loading, not the previous profile's projects, until the new profile's list lands", async () => {
    let resolveB!: (projects: ProjectInfo[]) => void;
    fetchProjects.mockImplementation(({ profile }: { profile: string }) =>
      profile === "b" ? new Promise((resolve) => (resolveB = resolve)) : Promise.resolve([project("alpha")]),
    );
    const { result, rerender } = renderHook(({ profile }) => useProjectPicker(profile), {
      initialProps: { profile: "a" },
    });
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.saved.map((p) => p.name)).toEqual(["alpha"]);

    rerender({ profile: "b" });
    await waitFor(() => expect(fetchProjects).toHaveBeenCalledWith({ profile: "b" }));
    expect(result.current.loading).toBe(true);

    await act(async () => resolveB([project("beta")]));
    await waitFor(() => expect(result.current.loading).toBe(false));
    expect(result.current.saved.map((p) => p.name)).toEqual(["beta"]);
  });
});
