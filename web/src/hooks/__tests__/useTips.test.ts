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

import { fetchTips, markTipSeen, setShowTips } from "../../lib/api";

const mockFetch = vi.mocked(fetchTips);
const mockMarkSeen = vi.mocked(markTipSeen);
const mockSetShow = vi.mocked(setShowTips);

afterEach(() => {
  vi.clearAllMocks();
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

  it("markSeen and setEnabled flip local state and persist it", async () => {
    mockFetch.mockResolvedValue(resp());
    mockMarkSeen.mockResolvedValue(true);
    mockSetShow.mockResolvedValue(true);
    const { result } = renderHook(() => useTips());
    await waitFor(() => expect(result.current.loaded).toBe(true));

    act(() => result.current.markSeen("b"));
    expect(result.current.tips.find((t) => t.id === "b")?.seen).toBe(true);
    expect(result.current.hasUnseen).toBe(false);
    expect(mockMarkSeen).toHaveBeenCalledWith("b");

    act(() => result.current.setEnabled(false));
    expect(result.current.enabled).toBe(false);
    expect(mockSetShow).toHaveBeenCalledWith(false);
  });
});
