// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { FilesPane } from "../FilesPane";
import * as api from "../../lib/api";

const listing = (entries: api.DirEntry[]): api.DirListing => ({ entries, truncated: false });

beforeEach(() => {
  window.localStorage.clear();
  vi.spyOn(api, "listSessionDir").mockImplementation(async (_id, path) =>
    path === ""
      ? listing([
          { name: "src", kind: "dir" },
          { name: ".env", kind: "file" },
        ])
      : listing([{ name: "main.rs", kind: "file" }]),
  );
});
afterEach(() => {
  vi.restoreAllMocks();
});

// Each case uses its own session: expanded folders are remembered per session for the page load.
describe("FilesPane", () => {
  it("loads folders as they expand and opens files in the main area", async () => {
    const onOpenFile = vi.fn();
    render(<FilesPane sessionId="s1" onOpenFile={onOpenFile} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.click(await screen.findByRole("button", { name: "main.rs" }));

    expect(api.listSessionDir).toHaveBeenCalledWith("s1", "src");
    expect(onOpenFile).toHaveBeenCalledWith("src/main.rs");
  });

  it("offers changes only with editing on, and renames through the Daemon", async () => {
    const { unmount } = render(<FilesPane sessionId="s2" onOpenFile={vi.fn()} />);
    fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
    expect(screen.queryByRole("menuitem", { name: "Rename" })).toBeNull();
    unmount();

    window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true }));
    const move = vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s2" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Rename" }));
    const input = screen.getByRole("textbox", { name: "New name" });
    fireEvent.change(input, { target: { value: ".env.local" } });
    fireEvent.keyDown(input, { key: "Enter" });

    await waitFor(() => expect(onEntryMoved).toHaveBeenCalledWith(".env", ".env.local"));
    expect(move).toHaveBeenCalledWith("s2", ".env", ".env.local");
  });

  it("distinguishes a failed fetch from an empty project, and retries", async () => {
    vi.mocked(api.listSessionDir).mockResolvedValueOnce(null).mockResolvedValueOnce(listing([]));
    render(<FilesPane sessionId="s3" onOpenFile={vi.fn()} />);

    // Must not read as "this session has no files".
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No files in this session")).toBeTruthy();
  });
});
