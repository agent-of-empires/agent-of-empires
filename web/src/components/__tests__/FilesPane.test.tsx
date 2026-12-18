// @vitest-environment jsdom

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { FilesPane } from "../FilesPane";
import * as api from "../../lib/api";

const filesMock = vi.hoisted(() => ({
  files: ["docs/plan.md", "src/main.rs", "notes.md"],
  loading: false,
  error: false,
  reload: vi.fn(),
}));

vi.mock("../acp/useFilesIndex", () => ({
  useFilesIndex: () => filesMock,
  fuzzyFilter: <T,>(items: T[]) => items,
}));

vi.mock("../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "github-dark", appearance: "dark" }),
}));
vi.mock("../../lib/snippetHighlighter", () => ({
  peekHighlight: () => undefined,
  highlightSnippet: vi.fn().mockResolvedValue(null),
}));

beforeEach(() => {
  window.localStorage.clear();
});
afterEach(() => {
  vi.restoreAllMocks();
});

describe("FilesPane", () => {
  // Preload the lazy markdown view so the first case does not race a cold import against waitFor's timeout.
  beforeAll(() => import("../diff/MarkdownFileView"));

  it("opens a file in the viewer and returns focus to its row on close", async () => {
    vi.spyOn(api, "getSessionFile").mockResolvedValue({
      content: "# Plan",
      is_binary: false,
      truncated: false,
    });
    const { container } = render(<FilesPane sessionId="s1" />);
    fireEvent.click(screen.getByRole("button", { name: "docs/plan.md" }));
    await waitFor(() => {
      expect(container.querySelector("h1")?.textContent).toBe("Plan");
    });
    expect(api.getSessionFile).toHaveBeenCalledWith("s1", "docs/plan.md", { editing: false });

    fireEvent.click(screen.getByRole("button", { name: "Back to files" }));
    // The row the user opened regains focus, not the top of the pane.
    await waitFor(() => {
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "docs/plan.md" }));
    });
  });
});
