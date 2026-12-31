// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { DiffFileViewer } from "../DiffFileViewer";
import { __resetFileContentsCache } from "../../../hooks/useFileContents";
import * as api from "../../../lib/api";
import type { RichFileContentsResponse } from "../../../lib/types";

vi.mock("../../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark" }),
}));

vi.mock("../pierre/DiffWorkerPoolProvider", () => ({
  DiffWorkerPoolProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

vi.mock("@pierre/diffs", () => ({
  processFile: () => ({ name: "parsed" }),
}));

vi.mock("@pierre/diffs/react", () => ({
  FileDiff: () => <div data-testid="pierre-diff" />,
  Virtualizer: ({ children }: { children: React.ReactNode }) => <div>{children}</div>,
}));

const contents: RichFileContentsResponse = {
  file: { path: "a.ts", old_path: null, status: "modified", additions: 1, deletions: 1 },
  old_content: "old\n",
  new_content: "new\n",
  patch: "--- a/a.ts\n+++ b/a.ts\n@@ -1 +1 @@\n-old\n+new\n",
  is_binary: false,
  truncated: false,
};

beforeEach(() => {
  __resetFileContentsCache();
  class WideRO {
    constructor(private cb: ResizeObserverCallback) {}
    observe() {
      this.cb([{ contentRect: { width: 1000 } } as ResizeObserverEntry], this as unknown as ResizeObserver);
    }
    unobserve() {}
    disconnect() {}
  }
  vi.stubGlobal("ResizeObserver", WideRO);
});

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("DiffFileViewer load failure", () => {
  it("offers the way back, and Retry refetches the contents", async () => {
    const spy = vi.spyOn(api, "getSessionFileContents").mockResolvedValueOnce(null).mockResolvedValueOnce(contents);

    const onClose = vi.fn();
    render(<DiffFileViewer sessionId="s1" filePath="a.ts" onClose={onClose} />);

    const alert = await screen.findByRole("alert");
    expect(alert.textContent).toContain("Failed to load file contents");
    expect(screen.queryByTestId("pierre-diff")).toBeNull();
    fireEvent.click(screen.getByRole("button", { name: "Back to terminal" }));
    expect(onClose).toHaveBeenCalledOnce();

    fireEvent.click(screen.getByRole("button", { name: "Retry" }));

    await waitFor(() => expect(screen.getByTestId("pierre-diff")).toBeTruthy());
    expect(screen.queryByRole("alert")).toBeNull();
    expect(spy).toHaveBeenCalledTimes(2);
  });
});
