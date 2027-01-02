// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";

import { useProjectActions } from "../app/useProjectActions";
import { createProject, updateProject } from "../../lib/api";
import type * as Api from "../../lib/api";
import { toastBus } from "../../lib/toastBus";
import { repoGroupToSidebarGroup } from "../../lib/sidebarGroups";
import { makeToast } from "../../components/__tests__/toastFixture";
import { repoGroup } from "./fixtures";
import type { ProjectInfo } from "../../lib/types";

vi.mock("../../lib/api", async (original) => ({
  ...(await original<typeof Api>()),
  createProject: vi.fn(),
  updateProject: vi.fn(),
}));

const error = vi.fn();
const project = { name: "alpha", path: "/repo/alpha", scope: "profile", pinned: true } as ProjectInfo;
const group = repoGroupToSidebarGroup(repoGroup({ registeredProjects: [project] }));

beforeEach(() => {
  vi.resetAllMocks();
  toastBus.handler = makeToast({ error });
});
afterEach(() => {
  toastBus.handler = null;
});

function setup(projects: ProjectInfo[]) {
  const refresh = vi.fn(async () => {});
  const hook = renderHook(() => useProjectActions(projects, () => "work", refresh));
  return { hook, refresh };
}

describe("useProjectActions", () => {
  it("registers an unknown folder pinned, and pins a registered one", async () => {
    vi.mocked(createProject).mockResolvedValue({ ok: true });
    vi.mocked(updateProject).mockResolvedValue({ ok: true });
    const missing = setup([]);
    await act(() => missing.hook.result.current.pinProject("/repo/alpha"));
    expect(createProject).toHaveBeenCalledWith({
      path: "/repo/alpha",
      scope: "global",
      profile: "work",
      pinned: true,
    });
    const registered = setup([project]);
    await act(() => registered.hook.result.current.pinProject("/repo/alpha/"));
    expect(updateProject).toHaveBeenCalledWith("/repo/alpha", { scope: "profile", profile: "work" }, { pinned: true });
    expect(registered.refresh).toHaveBeenCalledOnce();
    expect(createProject).toHaveBeenCalledOnce();
  });

  it("says why a pin or unpin was refused", async () => {
    vi.mocked(createProject).mockResolvedValue({ ok: false, error: "Read-only" });
    const pin = setup([]);
    await act(() => pin.hook.result.current.pinProject("/repo/alpha"));
    expect(error).toHaveBeenLastCalledWith("Read-only");
    expect(pin.refresh).not.toHaveBeenCalled();

    vi.mocked(updateProject).mockResolvedValue({ ok: false });
    const unpin = setup([project]);
    await act(() => unpin.hook.result.current.unpinProject(group));
    expect(updateProject).toHaveBeenCalledWith("/repo/alpha", { scope: "profile", profile: "work" }, { pinned: false });
    expect(error).toHaveBeenLastCalledWith("Failed to unpin project");
    expect(unpin.refresh).toHaveBeenCalled();
  });
});
