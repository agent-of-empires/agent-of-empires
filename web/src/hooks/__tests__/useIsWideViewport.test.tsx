// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { renderHook, act } from "@testing-library/react";

import { useIsWideViewport } from "../useIsWideViewport";
import { stubMatchMedia } from "./fixtures";

afterEach(() => {
  vi.restoreAllMocks();
});

describe("useIsWideViewport", () => {
  it("updates on a viewport resize when the browser skips the media-query event", () => {
    const ctl = stubMatchMedia(false, "(min-width: 768px)");
    const { result } = renderHook(() => useIsWideViewport());

    ctl.setWithoutEvent(true);
    act(() => window.dispatchEvent(new Event("resize")));

    expect(result.current).toBe(true);
  });
});
