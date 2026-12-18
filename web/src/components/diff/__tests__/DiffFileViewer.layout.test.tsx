// @vitest-environment jsdom

import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { DiffFileViewer } from "../DiffFileViewer";
import type { RichFileContentsResponse } from "../../../lib/types";

const contents: RichFileContentsResponse = {
  file: { path: "a.ts", old_path: null, status: "modified", additions: 1, deletions: 1 },
  old_content: "ctx\nold\n",
  new_content: "ctx\nnew\n",
  // Server-computed unified diff (similar-crate format).
  patch: "--- a/a.ts\n+++ b/a.ts\n@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n",
  is_binary: false,
  truncated: false,
};

vi.mock("../../../hooks/useFileContents", () => ({
  useFileContents: () => ({
    contents,
    loading: false,
    error: null,
    refresh: vi.fn(),
  }),
}));

// Stand in for the Pierre renderer: surface the diffStyle on a data attribute
// and render the file name so the header assertions still resolve.
vi.mock("@pierre/diffs/react", () => ({
  FileDiff: ({ options, fileDiff }: { options: { diffStyle: string }; fileDiff: { name: string } }) => (
    <div data-testid="pierre-diff" data-diff-style={options.diffStyle}>
      {fileDiff.name}
    </div>
  ),
  Virtualizer: ({ children }: { children: React.ReactNode }) => <div data-testid="virtualizer">{children}</div>,
  WorkerPoolContextProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

beforeEach(() => {
  window.localStorage.clear();
  class WideRO {
    cb: ResizeObserverCallback;
    constructor(cb: ResizeObserverCallback) {
      this.cb = cb;
    }
    observe() {
      this.cb([{ contentRect: { width: 1000 } } as ResizeObserverEntry], this as unknown as ResizeObserver);
    }
    unobserve() {}
    disconnect() {}
  }
  vi.stubGlobal("ResizeObserver", WideRO);
});

afterEach(() => {
  vi.unstubAllGlobals();
  window.localStorage.clear();
});

const splitButton = () => screen.getByRole("button", { name: "Split" });

describe("DiffFileViewer split layout", () => {
  it("defaults to unified with no markdown toggle, then switches to split and persists it", async () => {
    render(<DiffFileViewer sessionId="s1" filePath="a.ts" />);
    await screen.findByText(/Modified/i);
    expect(splitButton().getAttribute("aria-pressed")).toBe("false");
    expect(screen.getByTestId("pierre-diff").getAttribute("data-diff-style")).toBe("unified");
    expect(screen.queryByRole("button", { name: "Rendered" })).toBeNull();

    fireEvent.click(splitButton());

    await waitFor(() => expect(splitButton().getAttribute("aria-pressed")).toBe("true"));
    expect(screen.getByTestId("pierre-diff").getAttribute("data-diff-style")).toBe("split");
    expect(JSON.parse(window.localStorage.getItem("aoe-web-settings") ?? "{}").diffViewLayout).toBe("split");
  });
});
