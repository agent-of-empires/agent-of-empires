// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { FilesPane } from "../FilesPane";
import * as api from "../../lib/api";
import { toastBus, type ToastApi } from "../../lib/toastBus";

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
  toastBus.handler = null;
});

const editingOn = () => window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true }));
const deferred = () => {
  let resolve!: (listing: api.DirListing) => void;
  return { promise: new Promise<api.DirListing>((r) => (resolve = r)), resolve };
};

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

  it("creates in the folder a typed path names, and asks before a delete reaches the Daemon", async () => {
    editingOn();
    const create = vi.spyOn(api, "createSessionEntry").mockResolvedValue({ ok: true });
    const del = vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
    const onOpenFile = vi.fn();
    const onBeforeChange = vi.fn().mockReturnValueOnce(false).mockReturnValue(true);
    const onEntryDeleted = vi.fn();
    render(
      <FilesPane
        sessionId="s4"
        onOpenFile={onOpenFile}
        onBeforeChange={onBeforeChange}
        onEntryDeleted={onEntryDeleted}
      />,
    );
    fireEvent.click(await screen.findByRole("button", { name: "New file" }));
    const input = screen.getByRole("textbox", { name: "File name" });
    fireEvent.change(input, { target: { value: "src//lib.rs" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onOpenFile).toHaveBeenCalledWith("src/lib.rs"));
    expect(create).toHaveBeenCalledWith("s4", "src/lib.rs", "file");
    // The new file's own folder reloads, not the one the input sat in.
    expect(api.listSessionDir).toHaveBeenCalledWith("s4", "src");

    const deleteEnv = async () => {
      fireEvent.keyDown(screen.getByRole("button", { name: ".env" }), { key: "Delete" });
      fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Delete" }));
    };
    // Declined, e.g. keeping unsaved edits: nothing is deleted.
    await deleteEnv();
    expect(del).not.toHaveBeenCalled();
    await deleteEnv();
    await waitFor(() => expect(onEntryDeleted).toHaveBeenCalledWith(".env"));
    expect(del).toHaveBeenCalledWith("s4", ".env");
  });

  it("shows the Daemon's refusal", async () => {
    editingOn();
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ message: "Cannot change a .git folder" }), { status: 403 }),
    );
    render(<FilesPane sessionId="s5" onOpenFile={vi.fn()} />);
    fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(error).toHaveBeenCalledWith("Couldn't delete .env: Cannot change a .git folder"));
  });

  it("keeps the newest listing when an older one arrives late", async () => {
    render(<FilesPane sessionId="s6" onOpenFile={vi.fn()} />);
    await screen.findByRole("button", { name: ".env" });
    const [older, newer] = [deferred(), deferred()];
    vi.mocked(api.listSessionDir).mockReturnValueOnce(older.promise).mockReturnValueOnce(newer.promise);
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    newer.resolve(listing([{ name: "src", kind: "dir" }]));
    await waitFor(() => expect(screen.queryByRole("button", { name: ".env" })).toBeNull());
    older.resolve(listing([{ name: ".env", kind: "file" }]));
    await new Promise((r) => setTimeout(r, 0));
    expect(screen.queryByRole("button", { name: ".env" })).toBeNull();
  });

  it("marks a folder that failed to load, retries it, and says when it is capped", async () => {
    vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) =>
      path === "" ? listing([{ name: "src", kind: "dir" }]) : null,
    );
    render(<FilesPane sessionId="s7" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    expect(await screen.findByText("Could not load this folder")).toBeTruthy();

    vi.mocked(api.listSessionDir).mockResolvedValue({ entries: [{ name: "a.rs", kind: "file" }], truncated: true });
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByText("Showing the first 5,000 entries")).toBeTruthy();
  });

  it("distinguishes a failed fetch from an empty project, and retries", async () => {
    vi.mocked(api.listSessionDir).mockResolvedValueOnce(null).mockResolvedValueOnce(listing([]));
    render(<FilesPane sessionId="s3" onOpenFile={vi.fn()} />);

    // Must not read as "this session has no files".
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No files in this session")).toBeTruthy();
  });
});
