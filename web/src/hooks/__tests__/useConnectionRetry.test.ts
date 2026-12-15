// @vitest-environment jsdom
import { describe, expect, it } from "vitest";
import { renderHook } from "@testing-library/react";

import { useConnectionRetry } from "../useConnectionRetry";

describe("useConnectionRetry", () => {
  it("redials the status stream, then reads the list now", () => {
    const calls: string[] = [];
    const { result } = renderHook(() =>
      useConnectionRetry(
        () => calls.push("redial"),
        () => calls.push("read"),
      ),
    );
    result.current();
    expect(calls).toEqual(["redial", "read"]);
  });
});
