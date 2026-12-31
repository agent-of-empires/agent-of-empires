// @vitest-environment jsdom

import { renderHook, act, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { useTips } from "../useTips";
import type { TipsResponse } from "../../lib/api";

vi.mock("../../lib/api", () => ({
  fetchTips: vi.fn(),
  markTipSeen: vi.fn(),
  setShowTips: vi.fn(),
}));

import { fetchTips, markTipSeen } from "../../lib/api";

const mockFetch = vi.mocked(fetchTips);
const mockMarkSeen = vi.mocked(markTipSeen);

afterEach(() => {
  vi.clearAllMocks();
  vi.restoreAllMocks();
});

function resp(over: Partial<TipsResponse> = {}): TipsResponse {
  return {
    enabled: true,
    tips: [
      { id: "a", title: "A", body: "ba", seen: true },
      { id: "b", title: "B", body: "bb", seen: false },
    ],
    sessions_created: 7,
    ...over,
  };
}

describe("useTips", () => {
  it("opens on the first unseen tip, marks it seen, and closes", async () => {
    mockFetch.mockResolvedValue(resp());
    mockMarkSeen.mockResolvedValue(true);
    const { result } = renderHook(() => useTips());
    await waitFor(() => expect(result.current.loaded).toBe(true));

    act(() => result.current.open());
    expect(result.current.isOpen).toBe(true);
    expect(result.current.startIndex).toBe(1); // first unseen
    expect(result.current.tips.find((t) => t.id === "b")?.seen).toBe(true);
    expect(mockMarkSeen).toHaveBeenCalledWith("b");

    act(() => result.current.close());
    expect(result.current.isOpen).toBe(false);
  });

  it.each([
    { where: "the native app", ua: "AoEApp/1", shown: ["a", "b"], opensOn: "b" },
    {
      where: "a browser",
      ua: "Version/26.1 Safari/604.1",
      shown: ["a", "install-dashboard-pwa", "b"],
      opensOn: "install-dashboard-pwa",
    },
  ])("in $where opens on $opensOn", async ({ ua, shown, opensOn }) => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(`Mozilla/5.0 (iPhone) ${ua}`);
    const [a, b] = resp().tips;
    mockFetch.mockResolvedValue(
      resp({ tips: [a!, { id: "install-dashboard-pwa", title: "Install", body: "bi", seen: false }, b!] }),
    );
    const { result } = renderHook(() => useTips());
    await waitFor(() => expect(result.current.loaded).toBe(true));
    expect(result.current.tips.map((t) => t.id)).toEqual(shown);

    act(() => result.current.open());
    expect(shown[result.current.startIndex]).toBe(opensOn);
    expect(mockMarkSeen.mock.calls).toEqual([[opensOn]]);
    // In the app the install tip is still unseen, but it must not make an empty or wrong tip open by itself.
    act(() => result.current.markSeen("b"));
    expect(result.current.hasUnseen).toBe(false);
  });
});
