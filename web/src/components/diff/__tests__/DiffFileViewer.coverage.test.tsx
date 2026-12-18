// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { DiffFileViewer } from "../DiffFileViewer";
import type { RichFileContentsResponse } from "../../../lib/types";
import type { UseDiffCommentsResult } from "../../../hooks/useDiffComments";

const mock = vi.hoisted(() => ({
  contents: undefined as RichFileContentsResponse | undefined,
  anchored: [] as Array<{ status: "active" | "stale"; comment: Record<string, unknown> }>,
}));

vi.mock("../../../hooks/useFileContents", () => ({
  useFileContents: () => ({
    contents: mock.contents,
    loading: false,
    error: null,
    refresh: vi.fn(),
  }),
}));

vi.mock("../../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "dark" }),
}));

vi.mock("../comments/anchorToContents", () => ({
  anchorCommentsToContents: () => mock.anchored,
}));

vi.mock("../comments/extractSnippetFromContents", () => ({
  extractSnippetFromContents: () => "captured",
}));

vi.mock("../comments/language", () => ({
  extensionToLanguage: () => "typescript",
}));

vi.mock("../comments/CommentCard", () => ({
  CommentCard: ({ anchored }: { anchored: { comment: { id: string } } }) => (
    <div data-testid="comment-card">card:{anchored.comment.id}</div>
  ),
}));

vi.mock("../comments/CommentForm", () => ({
  CommentForm: ({ onSave, onCancel }: { onSave: (b: string) => void; onCancel: () => void }) => (
    <div data-testid="comment-form">
      <button onClick={() => onSave("hi")}>form-save</button>
      <button onClick={onCancel}>form-cancel</button>
    </div>
  ),
}));

vi.mock("../find/FindBar", () => ({
  FindBar: ({ onClose }: { onClose: () => void }) => (
    <div data-testid="find-bar">
      <button onClick={onClose}>close-find</button>
    </div>
  ),
}));

vi.mock("../find/changedLines", () => ({
  changedLines: () => [],
}));

vi.mock("../pierre/DiffWorkerPoolProvider", () => ({
  DiffWorkerPoolProvider: ({ children }: { children: React.ReactNode }) => <>{children}</>,
}));

vi.mock("@pierre/diffs", () => ({
  processFile: () => ({ name: "parsed" }),
}));

// Renders the annotations it gets and a button that starts a draft selection.
type Ann = { metadata: { kind: "card" | "form"; anchored?: { comment: { id: string } } } };
vi.mock("@pierre/diffs/react", () => ({
  FileDiff: ({
    options,
    lineAnnotations,
    renderAnnotation,
  }: {
    options: { diffStyle: string; onLineSelected: (r: unknown) => void; enableLineSelection: boolean };
    lineAnnotations: Ann[];
    renderAnnotation: (a: Ann) => React.ReactNode;
  }) => (
    <div
      data-testid="pierre-diff"
      data-diff-style={options.diffStyle}
      data-selection={String(options.enableLineSelection)}
    >
      <button
        data-testid="select-line"
        onClick={() => options.onLineSelected({ start: 2, end: 3, side: "additions", endSide: "additions" })}
      >
        select
      </button>
      {lineAnnotations.map((a, i) => (
        <div key={i}>{renderAnnotation(a)}</div>
      ))}
    </div>
  ),
  Virtualizer: ({ children }: { children: React.ReactNode }) => <div data-testid="virtualizer">{children}</div>,
}));

const baseContents: RichFileContentsResponse = {
  file: { path: "a.ts", old_path: null, status: "modified", additions: 2, deletions: 1 },
  old_content: "ctx\nold\n",
  new_content: "ctx\nnew\n",
  patch: "--- a/a.ts\n+++ b/a.ts\n@@ -1,2 +1,2 @@\n ctx\n-old\n+new\n",
  is_binary: false,
  truncated: false,
};

function commentsStore(): UseDiffCommentsResult {
  return {
    comments: [],
    addComment: vi.fn(),
    updateComment: vi.fn(),
    deleteComment: vi.fn(),
    clearAfterSend: false,
    setClearAfterSend: vi.fn(),
    introDraft: "",
    outroDraft: "",
    setIntroDraft: vi.fn(),
    setOutroDraft: vi.fn(),
    clearAll: vi.fn(),
  } as unknown as UseDiffCommentsResult;
}

beforeEach(() => {
  window.localStorage.clear();
  mock.contents = baseContents;
  mock.anchored = [];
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
  cleanup();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
  window.localStorage.clear();
});

describe("DiffFileViewer comments", () => {
  it("renders the stale-comments block with a count", () => {
    mock.anchored = [
      { status: "stale", comment: { id: "c1", side: "new", endLine: 1 } },
      { status: "stale", comment: { id: "c2", side: "new", endLine: 2 } },
    ];
    render(<DiffFileViewer sessionId="s1" filePath="a.ts" commentsEnabled commentsStore={commentsStore()} />);
    expect(screen.getByText(/2 stale comments/)).toBeTruthy();
    expect(screen.getAllByTestId("comment-card").length).toBe(2);
  });

  it("renders active annotations, starts a draft on line selection, then saves it through the store", () => {
    mock.anchored = [{ status: "active", comment: { id: "c9", side: "new", endLine: 3 } }];
    const store = commentsStore();
    render(<DiffFileViewer sessionId="s1" filePath="a.ts" commentsEnabled commentsStore={store} />);
    expect(screen.getByText("card:c9")).toBeTruthy();
    expect(screen.getByTestId("pierre-diff").getAttribute("data-selection")).toBe("true");
    fireEvent.click(screen.getByTestId("select-line"));
    expect(screen.getByTestId("comment-form")).toBeTruthy();
    fireEvent.click(screen.getByText("form-save"));
    expect(store.addComment).toHaveBeenCalledWith(
      expect.objectContaining({ filePath: "a.ts", side: "new", startLine: 2, endLine: 3, body: "hi" }),
    );
  });
});
