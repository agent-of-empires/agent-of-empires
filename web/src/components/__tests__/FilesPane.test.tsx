// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { FilesPane } from "../FilesPane";
import * as api from "../../lib/api";
import { toastBus, type ToastApi } from "../../lib/toastBus";
import { openingGate } from "../files/treeSelection";
import { fileDraftKey, getFileDraft, setFileDraft, startFileSave } from "../../lib/fileEditGuard";

const listing = (entries: api.DirEntry[]): api.DirListing => ({ entries, truncated: false });
/** The project index the filter searches for folders not opened yet; a test may change it, as the agent would. */
let indexed: string[] = [];
const indexResponse = () => new Response(JSON.stringify({ files: indexed }));
/** An unsaved edit of `path`, as the editor leaves it, open or not; `treePath` is the file it resolved to. */
const draft = (session: string, path: string, treePath: string | null = path) => {
  const key = fileDraftKey(session, path);
  setFileDraft(key, {
    original: { content: "", version: "v1", is_binary: false, truncated: false, tree_path: treePath },
    text: "unsaved",
    pendingSave: null,
  });
  return key;
};

beforeEach(() => {
  window.localStorage.clear();
  vi.spyOn(api, "listSessionDir").mockImplementation(async (_id, path) =>
    path === ""
      ? listing([
          { name: "docs", kind: "dir" },
          { name: "src", kind: "dir" },
          { name: ".env", kind: "file" },
        ])
      : listing([{ name: "main.rs", kind: "file" }]),
  );
  indexed = ["docs/guide.md", "src/new.rs"];
  vi.spyOn(globalThis, "fetch").mockImplementation(async () => indexResponse());
});
afterEach(() => {
  vi.restoreAllMocks();
  toastBus.handler = null;
});

const editingOn = () => window.localStorage.setItem("aoe-web-settings", JSON.stringify({ fileEditing: true }));

// Each case uses its own session: expanded folders are remembered per session for the page load.
describe("FilesPane", () => {
  it("loads folders as they expand and opens files in the main area", async () => {
    const onOpenFile = vi.fn();
    render(<FilesPane sessionId="s1" onOpenFile={onOpenFile} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.click(await screen.findByRole("button", { name: "main.rs" }));

    expect(api.listSessionDir).toHaveBeenCalledWith("s1", "src");
    expect(onOpenFile).toHaveBeenCalledWith("src/main.rs");

    // The filter also finds files in folders not opened yet, and, once Refresh reloads the index, ones added to a
    // folder opened and closed before.
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "guide" } });
    expect(await screen.findByRole("button", { name: "docs/guide.md" })).toBeTruthy();
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "new" } });
    expect(await screen.findByRole("button", { name: "src/new.rs" })).toBeTruthy();
  });

  it("offers changes only with editing on, and renames through the Daemon", async () => {
    const { unmount } = render(<FilesPane sessionId="s2" onOpenFile={vi.fn()} />);
    fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
    expect(screen.queryByRole("menuitem", { name: "Rename" })).toBeNull();
    unmount();

    editingOn();
    const move = vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    const onEntryMoved = vi.fn();
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    vi.mocked(api.listSessionDir).mockImplementation(async (id, path) => {
      const shown = await base(id, path);
      return path === "" ? listing([...shown!.entries, { name: "notes ", kind: "file" }]) : shown;
    });
    render(<FilesPane sessionId="s2" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Rename" }));
    const input = screen.getByRole("textbox", { name: "New name" });
    fireEvent.change(input, { target: { value: ".env.local" } });
    // Enter that confirms an IME candidate is not the user submitting the name.
    fireEvent.keyDown(input, { key: "Enter", isComposing: true });
    expect(move).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: "Enter" });

    await waitFor(() => expect(onEntryMoved).toHaveBeenCalledWith(".env", ".env.local"));
    expect(move).toHaveBeenCalledWith("s2", ".env", ".env.local");
    // A leading "/" names the project root too.
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    fireEvent.keyDown(await screen.findByRole("button", { name: "main.rs" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "/main.rs" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(move).toHaveBeenCalledWith("s2", "src/main.rs", "main.rs"));

    // A name left as it was is no rename, even one the trimming would change.
    fireEvent.keyDown(screen.getByRole("button", { name: "notes" }), { key: "F2" });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    expect(move).toHaveBeenCalledTimes(2);

    // A trailing "/" is a slip, not a path from the root.
    fireEvent.keyDown(screen.getByRole("button", { name: "main.rs" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "lib.rs/" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(move).toHaveBeenCalledWith("s2", "src/main.rs", "src/lib.rs"));
  });

  it("asks again for edits typed while a move is in flight, and keeps them when declined", async () => {
    editingOn();
    const move = vi.spyOn(api, "moveSessionEntry");
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s13" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    // Consent covers the text confirmed, not what is typed while the move is in flight: declining keeps that.
    let settle!: (result: { ok: boolean }) => void;
    move.mockReturnValueOnce(new Promise((r) => (settle = r)));
    vi.spyOn(window, "confirm").mockReturnValueOnce(true).mockReturnValueOnce(false);
    const key = draft("s13", ".env");
    fireEvent.keyDown(await screen.findByRole("button", { name: ".env" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "moved" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    setFileDraft(key, { ...getFileDraft(key)!, text: "typed meanwhile" });
    settle({ ok: true });
    await waitFor(() => expect(window.confirm).toHaveBeenCalledTimes(2));
    expect(getFileDraft(key)?.text).toBe("typed meanwhile");
    expect(onEntryMoved).not.toHaveBeenCalled();
    setFileDraft(key, null);
  });

  it.each([
    ["at the root", "alias/new.txt"],
    ["in a folder never opened", "a/alias/new.txt"],
  ])("lists nothing through a link to a folder %s, whose entries no draft is keyed by", async (_, typed) => {
    editingOn();
    const folder = typed.slice(0, typed.lastIndexOf("/"));
    vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) =>
      path === ""
        ? listing([
            { name: "alias", kind: "symlink" },
            { name: "a", kind: "dir" },
            { name: "docs", kind: "dir" },
          ])
        : listing([{ name: "notes.txt", kind: "file" }]),
    );
    vi.spyOn(api, "createSessionEntry").mockResolvedValue({ ok: true });
    indexed = ["docs/notes.txt"];
    const onOpenFile = vi.fn();
    render(<FilesPane sessionId="s30" onOpenFile={onOpenFile} />);
    fireEvent.click(await screen.findByRole("button", { name: "New file" }));
    fireEvent.change(screen.getByRole("textbox", { name: "File name" }), { target: { value: typed } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "File name" }), { key: "Enter" });
    // Opened once created, in the same step that would list its folder.
    await waitFor(() => expect(onOpenFile).toHaveBeenCalledWith(typed));
    expect(api.listSessionDir).not.toHaveBeenCalledWith("s30", folder);
    fireEvent.change(screen.getByLabelText("Filter files"), { target: { value: "notes" } });
    expect(await screen.findByRole("button", { name: "docs/notes.txt" })).toBeTruthy();
    expect(screen.queryByRole("button", { name: `${folder}/notes.txt` })).toBeNull();
  });

  it("does not carry an open folder moved through a link to a folder, whose entries no draft is keyed by", async () => {
    editingOn();
    vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) =>
      path === ""
        ? listing([
            { name: "link", kind: "symlink" },
            { name: "a", kind: "dir" },
          ])
        : listing([{ name: "f.txt", kind: "file" }]),
    );
    vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s36" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    fireEvent.click(await screen.findByRole("button", { name: "a" }));
    fireEvent.keyDown(await screen.findByRole("button", { name: "a" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "link/a" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(onEntryMoved).toHaveBeenCalledWith("a", "link/a"));
    expect(api.listSessionDir).not.toHaveBeenCalledWith("s36", "link/a");
  });

  it("finds a file created by a typed path in a folder never opened", async () => {
    editingOn();
    vi.spyOn(api, "createSessionEntry").mockResolvedValue({ ok: true });
    render(<FilesPane sessionId="s38" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "New file" }));
    indexed = ["docs/guide.md", "docs/new.txt"];
    fireEvent.change(screen.getByRole("textbox", { name: "File name" }), { target: { value: "docs/new.txt" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "File name" }), { key: "Enter" });
    await waitFor(() => expect(api.createSessionEntry).toHaveBeenCalled());
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "new.txt" } });
    expect(await screen.findByRole("button", { name: "docs/new.txt" })).toBeTruthy();
  });

  it("offers no action on a row a finished change has replaced while its folder lists again", async () => {
    editingOn();
    let roots = 0;
    vi.mocked(api.listSessionDir).mockImplementation((_id, path) =>
      path === "" && ++roots > 1
        ? new Promise(() => {})
        : Promise.resolve(
            listing([
              { name: "a", kind: "file" },
              { name: "b", kind: "file" },
            ]),
          ),
    );
    const second = Promise.withResolvers<{ ok: boolean }>();
    const move = vi
      .spyOn(api, "moveSessionEntry")
      .mockResolvedValueOnce({ ok: true })
      .mockReturnValueOnce(second.promise);
    const del = vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
    render(<FilesPane sessionId="s39" onOpenFile={vi.fn()} />);
    const rename = (row: string, to: string) => {
      fireEvent.keyDown(screen.getByRole("button", { name: row }), { key: "F2" });
      fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: to } });
      fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    };
    await screen.findByRole("button", { name: "a" });
    // `a → c` is answered while the root's new listing is held, so the old `a` row still shows; then `b → a`.
    rename("a", "c");
    await waitFor(() => expect(roots).toBeGreaterThan(1));
    rename("b", "a");
    await waitFor(() => expect(move).toHaveBeenCalledTimes(2));
    fireEvent.keyDown(screen.getByRole("button", { name: "a" }), { key: "Delete" });
    expect(screen.queryByRole("dialog")).toBeNull();
    await act(async () => second.resolve({ ok: true }));
    fireEvent.keyDown(screen.getByRole("button", { name: "a" }), { key: "Delete" });
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(del).not.toHaveBeenCalled();
  });

  it.each([
    ["a dialog", false],
    ["a menu", true],
  ])(
    "sends no delete from %s left open across a change on its entry, also once its folder lists again",
    async (_, menu) => {
      editingOn();
      let roots = 0;
      vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) =>
        listing(path === "" && ++roots > 1 ? [{ name: "c", kind: "file" }] : [{ name: "a", kind: "file" }]),
      );
      const moved = Promise.withResolvers<{ ok: boolean }>();
      vi.spyOn(api, "moveSessionEntry").mockReturnValueOnce(moved.promise);
      const del = vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
      const error = vi.fn();
      toastBus.handler = { error } as unknown as ToastApi;
      render(<FilesPane sessionId={menu ? "s43" : "s42"} onOpenFile={vi.fn()} />);
      fireEvent.keyDown(await screen.findByRole("button", { name: "a" }), { key: "F2" });
      fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "c" } });
      fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
      // Picked while `a → c` has no answer yet, confirmed once it has and the root listed `c`.
      if (menu) fireEvent.contextMenu(screen.getByRole("button", { name: "a" }));
      else fireEvent.keyDown(screen.getByRole("button", { name: "a" }), { key: "Delete" });
      await act(async () => moved.resolve({ ok: true }));
      await screen.findByRole("button", { name: "c" });
      if (menu) fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
      fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
      expect(error).toHaveBeenCalledWith("a changed since you picked it. Check it and try again.");
      expect(del).not.toHaveBeenCalled();
    },
  );

  it("keeps a folder's actions after a change inside it", async () => {
    editingOn();
    vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s41" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.keyDown(await screen.findByRole("button", { name: "main.rs" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "lib.rs" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(onEntryMoved).toHaveBeenCalled());
    fireEvent.keyDown(screen.getByRole("button", { name: "src" }), { key: "F2" });
    expect(screen.getByRole("textbox", { name: "New name" })).toBeTruthy();
  });

  it("queues a change behind the one before it, and refuses one on what that change moves in or away", async () => {
    editingOn();
    const first = Promise.withResolvers<{ ok: boolean }>();
    const move = vi.spyOn(api, "moveSessionEntry").mockReturnValueOnce(first.promise).mockResolvedValue({ ok: true });
    const del = vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s31" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    const rename = (row: string, to: string) => {
      fireEvent.keyDown(screen.getByRole("button", { name: row }), { key: "F2" });
      fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: to } });
      fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    };
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });
    rename("main.rs", "lib.rs");
    await waitFor(() => expect(move).toHaveBeenCalledTimes(1));
    // Its folder, a move onto it, and a delete of the row still shown all wait for it.
    rename("src", "lib");
    rename(".env", "/src/main.rs");
    fireEvent.keyDown(screen.getByRole("button", { name: "main.rs" }), { key: "Delete" });
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
    expect(error).toHaveBeenCalledTimes(3);
    expect(error).toHaveBeenCalledWith("Wait for the change to src/main.rs to finish, then try again.");
    expect(del).not.toHaveBeenCalled();
    // Elsewhere, it waits its turn, so App follows both in the Daemon's order.
    rename(".env", ".env.local");
    expect(move).toHaveBeenCalledTimes(1);
    first.resolve({ ok: true });
    await waitFor(() => expect(onEntryMoved).toHaveBeenCalledTimes(2));
    expect(onEntryMoved.mock.calls).toEqual([
      ["src/main.rs", "src/lib.rs"],
      [".env", ".env.local"],
    ]);
  });

  it.each([
    ["a file opens", { ok: false, status: 400 }, null],
    ["a folder is refused in plain words", { ok: true, status: 200 }, "links to a folder"],
    ["one the listing refuses opens, for the viewer to read or explain", { ok: false, status: 403 }, null],
    ["an unanswered check says so", { ok: false }, "no answer came back"],
  ])("checks what a link leads to before opening it: %s", async (_, probe, toast) => {
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    vi.mocked(api.listSessionDir).mockImplementation(async (id, path) =>
      path === "" ? listing([{ name: "link", kind: "symlink" }]) : base(id, path),
    );
    vi.spyOn(api, "probeSessionDir").mockResolvedValue(probe);
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    const onOpenFile = vi.fn();
    render(<FilesPane sessionId="s33" onOpenFile={onOpenFile} />);
    fireEvent.click(await screen.findByRole("button", { name: "link" }));
    if (!toast) await waitFor(() => expect(onOpenFile).toHaveBeenCalledWith("link"));
    else await waitFor(() => expect(error).toHaveBeenCalledWith(expect.stringContaining(toast)));
    expect(onOpenFile).toHaveBeenCalledTimes(toast ? 0 : 1);
  });

  const refused = { ok: false, status: 409, error: "gone" };
  it("does not open a link whose check answered after something else was opened", async () => {
    vi.mocked(api.listSessionDir).mockImplementation(async () => listing([{ name: "link", kind: "symlink" }]));
    const probe = Promise.withResolvers<{ ok: boolean; status?: number }>();
    vi.spyOn(api, "probeSessionDir").mockReturnValue(probe.promise);
    const gate = openingGate();
    const onOpen = vi.fn();
    render(<FilesPane sessionId="s37" onOpenFile={vi.fn()} deferOpen={() => gate.defer(() => true, onOpen)} />);
    fireEvent.click(await screen.findByRole("button", { name: "link" }));
    await waitFor(() => expect(api.probeSessionDir).toHaveBeenCalled());
    gate.opened();
    await act(async () => probe.resolve({ ok: false, status: 400 }));
    expect(onOpen).not.toHaveBeenCalled();
  });

  it.each([
    ["saved, the open file follows unasked", { ok: true, status: 204, error: undefined }, false, null],
    ["refused while it runs, it is asked about", refused, false, "did not go through"],
    ["refused before the move lands, it is asked about", refused, true, "meanwhile"],
  ])("lets a save sent while a move is in flight settle first: %s", async (_, result, refusedFirst, question) => {
    editingOn();
    const moved = Promise.withResolvers<{ ok: boolean }>();
    const move = vi.spyOn(api, "moveSessionEntry").mockReturnValueOnce(moved.promise);
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s32" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    vi.spyOn(window, "confirm").mockReturnValueOnce(true).mockReturnValue(false);
    const key = draft("s32", ".env");
    fireEvent.keyDown(await screen.findByRole("button", { name: ".env" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "moved" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(move).toHaveBeenCalled());
    // Pressed on the very text agreed to be discarded.
    const saved = Promise.withResolvers<typeof result>();
    startFileSave(key, getFileDraft(key)!, saved.promise);
    if (refusedFirst) {
      saved.resolve(result);
      await saved.promise;
      // As the editor does with a refusal: the draft stays, with no save attached.
      setFileDraft(key, { ...getFileDraft(key)!, pendingSave: null });
    }
    // The move's answer is taken in while the save still runs.
    await act(async () => moved.resolve({ ok: true }));
    saved.resolve(result);
    if (!question) await waitFor(() => expect(onEntryMoved).toHaveBeenCalledWith(".env", "moved"));
    else await waitFor(() => expect(window.confirm).toHaveBeenLastCalledWith(expect.stringContaining(question)));
    expect(window.confirm).toHaveBeenCalledTimes(question ? 2 : 1);
    expect(onEntryMoved).toHaveBeenCalledTimes(question ? 0 : 1);
    if (question) expect(getFileDraft(key)?.text).toBe("unsaved");
    setFileDraft(key, null);
  });

  it("asks about a save pressed during a move once it is overdue, instead of waiting on it", async () => {
    vi.useFakeTimers({ shouldAdvanceTime: true });
    editingOn();
    const moved = Promise.withResolvers<{ ok: boolean }>();
    const move = vi.spyOn(api, "moveSessionEntry").mockReturnValueOnce(moved.promise);
    const onEntryMoved = vi.fn();
    render(<FilesPane sessionId="s40" onOpenFile={vi.fn()} onEntryMoved={onEntryMoved} />);
    vi.spyOn(window, "confirm").mockReturnValueOnce(true).mockReturnValue(false);
    const key = draft("s40", ".env");
    fireEvent.keyDown(await screen.findByRole("button", { name: ".env" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "moved" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });
    await waitFor(() => expect(move).toHaveBeenCalled());
    startFileSave(key, getFileDraft(key)!, new Promise(() => {}));
    await act(async () => moved.resolve({ ok: true }));
    await act(async () => vi.advanceTimersByTime(api.WRITE_RECEIPT_DEADLINE_MS));
    await waitFor(() =>
      expect(window.confirm).toHaveBeenLastCalledWith(expect.stringContaining("has not been answered")),
    );
    expect(onEntryMoved).not.toHaveBeenCalled();
    expect(getFileDraft(key)?.text).toBe("unsaved");
    setFileDraft(key, null);
    vi.useRealTimers();
  });

  it("creates in the folder a typed path names, and asks before a change loses unsaved edits", async () => {
    editingOn();
    const create = vi.spyOn(api, "createSessionEntry").mockResolvedValue({ ok: true });
    const move = vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    const del = vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
    const onOpenFile = vi.fn();
    const onEntryDeleted = vi.fn();
    render(<FilesPane sessionId="s4" onOpenFile={onOpenFile} onEntryDeleted={onEntryDeleted} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });
    fireEvent.click(screen.getByRole("button", { name: "New file" }));
    const input = screen.getByRole("textbox", { name: "File name" });
    fireEvent.change(input, { target: { value: "src//lib.rs" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => expect(onOpenFile).toHaveBeenCalledWith("src/lib.rs"));
    expect(create).toHaveBeenCalledWith("s4", "src/lib.rs", "file");
    // The new file's own folder reloads, not the one the input sat in.
    expect(vi.mocked(api.listSessionDir).mock.calls.filter(([, path]) => path === "src")).toHaveLength(2);

    const key = draft("s4", ".env");
    vi.spyOn(window, "confirm").mockReturnValue(false);
    fireEvent.keyDown(screen.getByRole("button", { name: ".env" }), { key: "F2" });
    const rename = screen.getByRole("textbox", { name: "New name" });
    fireEvent.change(rename, { target: { value: ".env.local" } });
    fireEvent.keyDown(rename, { key: "Enter" });
    expect(window.confirm).toHaveBeenCalledOnce();
    expect(move).not.toHaveBeenCalled();
    expect(getFileDraft(key)).toBeDefined();

    // The delete dialog says the edits go too, and they go only once the Daemon deleted the file.
    // Cmd+Backspace too, since a Mac laptop's delete key sends Backspace.
    // Drafts opened under another spelling or through a symlinked folder are the same file.
    const aliases = [draft("s4", ".//.env", null), draft("s4", "link/env", ".env")];
    const outside = draft("s4", "/.env/notes.md", "docs/notes.md");
    fireEvent.keyDown(screen.getByRole("button", { name: ".env" }), { key: "Backspace", metaKey: true });
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText(/Unsaved changes to its files are discarded too/)).toBeTruthy();
    fireEvent.click(within(dialog).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(onEntryDeleted).toHaveBeenCalledWith(".env"));
    expect(del).toHaveBeenCalledWith("s4", ".env", "file");
    for (const k of [key, ...aliases]) expect(getFileDraft(k)).toBeUndefined();
    // An absolute path's first folder is not the tree's entry of that name.
    expect(getFileDraft(outside)).toBeDefined();
    setFileDraft(outside, null);
  });

  it("drops an index match that a folder listed after the index no longer has", async () => {
    indexed = ["src/old.rs", "src/gone/old.rs", "src/main.rs/old.rs", "docs/guide.md"];
    render(<FilesPane sessionId="s15" onOpenFile={vi.fn()} />);
    const filter = await screen.findByRole("textbox", { name: "Filter files" });
    fireEvent.change(filter, { target: { value: "old" } });
    // Before `src` is listed, only the index knows it.
    await screen.findByRole("button", { name: "src/old.rs" });

    // The agent deleted them since: the newer listing of `src` answers for it, for the `gone` it lacks, and for
    // `main.rs`, now a file.
    fireEvent.change(filter, { target: { value: "" } });
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });
    fireEvent.change(filter, { target: { value: "old" } });
    expect(screen.getByText("No matching files")).toBeTruthy();
  });

  it("drops an index match that a folder listed while the index was still loading no longer has", async () => {
    indexed = ["src/old.rs"];
    let release!: () => void;
    vi.mocked(globalThis.fetch).mockImplementation(() => new Promise((r) => (release = () => r(indexResponse()))));
    render(<FilesPane sessionId="s21" onOpenFile={vi.fn()} />);
    // The agent deleted it after the index was asked for: `src` lists without it before the old index lands.
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });
    await act(async () => release());
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "old" } });
    expect(await screen.findByText("No matching files")).toBeTruthy();
  });

  it("never changes a file found only through the project index", async () => {
    editingOn();
    render(<FilesPane sessionId="s14" onOpenFile={vi.fn()} />);
    await screen.findByRole("button", { name: ".env" });
    // The index may carry a lossy name, so a file found only through it is never changed.
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "guide" } });
    const found = await screen.findByRole("button", { name: "docs/guide.md" });
    fireEvent.keyDown(found, { key: "Delete" });
    fireEvent.contextMenu(found);
    expect(screen.queryByRole("dialog")).toBeNull();
    expect(screen.queryByRole("menuitem", { name: "Delete" })).toBeNull();
  });

  it("drops a listing that arrives after its folder was deleted", async () => {
    editingOn();
    vi.spyOn(api, "deleteSessionEntry").mockResolvedValue({ ok: true });
    const onEntryDeleted = vi.fn();
    render(<FilesPane sessionId="s8" onOpenFile={vi.fn()} onEntryDeleted={onEntryDeleted} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });

    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    let late!: (listing: api.DirListing) => void;
    vi.mocked(api.listSessionDir).mockImplementation((id, path) =>
      path === "src" ? new Promise((r) => (late = r)) : base(id, path),
    );
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));
    fireEvent.contextMenu(screen.getByRole("button", { name: "src" }));
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
    await waitFor(() => expect(onEntryDeleted).toHaveBeenCalledWith("src"));

    await act(async () => late(listing([{ name: "ghost.rs", kind: "file" }])));
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "ghost" } });
    expect(screen.getByText("No matching files")).toBeTruthy();
  });

  it("updates the tree mounted when a change lands, not the one that started it", async () => {
    editingOn();
    let settle!: (result: { ok: boolean }) => void;
    vi.spyOn(api, "deleteSessionEntry").mockReturnValue(new Promise((r) => (settle = r)));
    const { unmount } = render(<FilesPane sessionId="s16" onOpenFile={vi.fn()} />);
    fireEvent.keyDown(await screen.findByRole("button", { name: ".env" }), { key: "Delete" });
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));

    // The sheet closes and reopens while the Daemon works; the new tree lists the file before it goes.
    unmount();
    render(<FilesPane sessionId="s16" onOpenFile={vi.fn()} />);
    await screen.findByRole("button", { name: ".env" });
    vi.mocked(api.listSessionDir).mockResolvedValue(listing([{ name: "src", kind: "dir" }]));
    await act(async () => settle({ ok: true }));
    await waitFor(() => expect(screen.queryByRole("button", { name: ".env" })).toBeNull());
  });

  it("reloads an open folder whose first listing the remounted tree still waits for when a change lands", async () => {
    editingOn();
    let settle!: (result: { ok: boolean }) => void;
    vi.spyOn(api, "deleteSessionEntry").mockReturnValue(new Promise((r) => (settle = r)));
    const { unmount } = render(<FilesPane sessionId="s35" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.keyDown(await screen.findByRole("button", { name: "main.rs" }), { key: "Delete" });
    fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));

    // Reopened while the Daemon deletes, the new tree's listing of src is from before the delete.
    unmount();
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    let before!: (listing: api.DirListing) => void;
    vi.mocked(api.listSessionDir)
      .mockImplementationOnce(base)
      .mockImplementationOnce(() => new Promise((r) => (before = r)))
      .mockImplementation(async (id, path) => (path === "src" ? listing([]) : base(id, path)));
    render(<FilesPane sessionId="s35" onOpenFile={vi.fn()} />);
    await screen.findByRole("button", { name: "src" });
    await act(async () => settle({ ok: true }));
    await act(async () => before(listing([{ name: "main.rs", kind: "file" }])));
    expect(screen.queryByRole("button", { name: "main.rs" })).toBeNull();
  });

  it("reloads the remounted pane's project index when a move lands", async () => {
    editingOn();
    let settle!: (result: { ok: boolean }) => void;
    vi.spyOn(api, "moveSessionEntry").mockReturnValue(new Promise((r) => (settle = r)));
    const { unmount } = render(<FilesPane sessionId="s18" onOpenFile={vi.fn()} />);
    fireEvent.keyDown(await screen.findByRole("button", { name: "src" }), { key: "F2" });
    fireEvent.change(screen.getByRole("textbox", { name: "New name" }), { target: { value: "lib" } });
    fireEvent.keyDown(screen.getByRole("textbox", { name: "New name" }), { key: "Enter" });

    // The sheet closes and reopens while the Daemon moves the closed folder.
    unmount();
    render(<FilesPane sessionId="s18" onOpenFile={vi.fn()} />);
    await screen.findByRole("button", { name: "src" });
    vi.mocked(api.listSessionDir).mockResolvedValue(listing([{ name: "lib", kind: "dir" }]));
    indexed = ["lib/new.rs"];
    await act(async () => settle({ ok: true }));
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "new" } });
    expect(await screen.findByRole("button", { name: "lib/new.rs" })).toBeTruthy();
  });

  it("ignores a listing an unmounted pane started, so it keeps the new pane's open folders", async () => {
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    let late!: (listing: api.DirListing) => void;
    vi.mocked(api.listSessionDir).mockImplementationOnce(() => new Promise((r) => (late = r)));
    const { unmount } = render(<FilesPane sessionId="s19" onOpenFile={vi.fn()} />);
    unmount();
    vi.mocked(api.listSessionDir).mockImplementation(base);

    const second = render(<FilesPane sessionId="s19" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    await screen.findByRole("button", { name: "main.rs" });
    await act(async () => late(listing([{ name: ".env", kind: "file" }])));
    second.unmount();

    render(<FilesPane sessionId="s19" onOpenFile={vi.fn()} />);
    expect((await screen.findByRole("button", { name: "src" })).getAttribute("aria-expanded")).toBe("true");
  });

  it("drops a listing still loading for a folder a refresh closed", async () => {
    render(<FilesPane sessionId="s10" onOpenFile={vi.fn()} />);
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    let late!: (listing: api.DirListing) => void;
    vi.mocked(api.listSessionDir).mockImplementation((id, path) =>
      path === "src" ? new Promise((r) => (late = r)) : base(id, path),
    );
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    fireEvent.click(screen.getByRole("button", { name: "Refresh" }));

    await act(async () => late(listing([{ name: "ghost.rs", kind: "file" }])));
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "ghost" } });
    expect(screen.getByText("No matching files")).toBeTruthy();
  });

  it("drops a closed subfolder's cached files once its parent lists it gone", async () => {
    const tree: Record<string, api.DirEntry[]> = {
      "": [{ name: "src", kind: "dir" }],
      src: [{ name: "lib", kind: "dir" }],
      "src/lib": [{ name: "x.ts", kind: "file" }],
    };
    vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) => listing(tree[path] ?? []));
    render(<FilesPane sessionId="s17" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.click(await screen.findByRole("button", { name: "lib" }));
    await screen.findByRole("button", { name: "x.ts" });
    fireEvent.click(screen.getByRole("button", { name: "src" }));

    // The agent moves `src/lib` away; reopening `src` lists it without `lib`.
    tree.src = [];
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    await waitFor(() => expect(screen.queryByRole("button", { name: "lib" })).toBeNull());
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "x.ts" } });
    expect(await screen.findByText("No matching files")).toBeTruthy();

    // Recreated later, it comes back closed rather than open on a listing nobody requests.
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "" } });
    tree.src = [{ name: "lib", kind: "dir" }];
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    fireEvent.click(screen.getByRole("button", { name: "src" }));
    expect((await screen.findByRole("button", { name: "lib" })).getAttribute("aria-expanded")).toBe("false");
  });

  it("focuses the row App names once it is listed, or the filter when it is gone", async () => {
    const onFocused = vi.fn();
    const { rerender } = render(
      <FilesPane sessionId="s9" onOpenFile={vi.fn()} focusPath=".env" onFocused={onFocused} />,
    );
    const row = await screen.findByRole("button", { name: ".env" });
    await waitFor(() => expect(document.activeElement).toBe(row));
    expect(onFocused).toHaveBeenCalledOnce();

    row.blur();
    rerender(<FilesPane sessionId="s9" onOpenFile={vi.fn()} focusPath="gone.txt" onFocused={onFocused} />);
    expect(document.activeElement).toBe(screen.getByRole("textbox", { name: "Filter files" }));
  });

  it("waits for the project index before giving a filtered row's focus to the filter", async () => {
    const { unmount } = render(<FilesPane sessionId="s20" onOpenFile={vi.fn()} />);
    fireEvent.change(await screen.findByRole("textbox", { name: "Filter files" }), { target: { value: "new" } });
    await screen.findByRole("button", { name: "src/new.rs" });
    unmount();

    // Back remounts the pane, whose root lists before its index answers.
    let release!: () => void;
    vi.mocked(globalThis.fetch).mockImplementation(() => new Promise((r) => (release = () => r(indexResponse()))));
    const onFocused = vi.fn();
    render(<FilesPane sessionId="s20" onOpenFile={vi.fn()} focusPath="src/new.rs" onFocused={onFocused} />);
    await act(async () => {});
    expect(onFocused).not.toHaveBeenCalled();
    await act(async () => release());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: "src/new.rs" })));
  });

  it("waits for every open folder above the row, not only its parent", async () => {
    const tree: Record<string, api.DirEntry[]> = {
      "": [{ name: "src", kind: "dir" }],
      src: [{ name: "lib", kind: "dir" }],
      "src/lib": [{ name: "x.ts", kind: "file" }],
    };
    vi.mocked(api.listSessionDir).mockImplementation(async (_id, path) => listing(tree[path] ?? []));
    const { unmount } = render(<FilesPane sessionId="s11" onOpenFile={vi.fn()} />);
    fireEvent.click(await screen.findByRole("button", { name: "src" }));
    fireEvent.click(await screen.findByRole("button", { name: "lib" }));
    await screen.findByRole("button", { name: "x.ts" });
    unmount();

    // Remounted, as a reopened sheet is: the root lists first while `src` is still on its way.
    const base = vi.mocked(api.listSessionDir).getMockImplementation()!;
    let src!: () => void;
    vi.mocked(api.listSessionDir).mockImplementation((id, path) =>
      path === "src" ? new Promise((r) => (src = () => r(base(id, path) as never))) : base(id, path),
    );
    render(<FilesPane sessionId="s11" onOpenFile={vi.fn()} focusPath="src/lib/x.ts" />);
    await screen.findByRole("button", { name: "src" });
    expect(document.activeElement).toBe(document.body);
    await act(async () => src());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByRole("button", { name: "x.ts" })));
  });

  it("moves only an entry this page started dragging, whatever a drop's payload names", async () => {
    editingOn();
    const move = vi.spyOn(api, "moveSessionEntry").mockResolvedValue({ ok: true });
    render(<FilesPane sessionId="s12" onOpenFile={vi.fn()} />);
    const folder = await screen.findByRole("button", { name: "src" });
    const env = screen.getByRole("button", { name: ".env" });
    let payload = "";
    const own = {
      types: ["application/x-aoe-project-path"],
      getData: () => payload,
      setData: (_type: string, value: string) => void (payload = value),
      effectAllowed: "",
    };
    // Another dashboard page sets the same drag type and can name the same path, also while a drag of this page
    // never ended (its row unmounted).
    const forged = { types: own.types, getData: () => ".env" };
    for (const started of [false, true]) {
      if (started) fireEvent.dragStart(env, { dataTransfer: own });
      fireEvent.dragOver(folder, { dataTransfer: forged });
      fireEvent.drop(folder, { dataTransfer: forged });
    }
    expect(move).not.toHaveBeenCalled();

    fireEvent.dragStart(env, { dataTransfer: own });
    fireEvent.drop(folder, { dataTransfer: own });
    await waitFor(() => expect(move).toHaveBeenCalledWith("s12", ".env", "src/.env"));
  });

  it("shows the Daemon's refusal and keeps the unsaved edits", async () => {
    editingOn();
    const error = vi.fn();
    toastBus.handler = { error } as unknown as ToastApi;
    let reply = async () => new Response(JSON.stringify({ message: "Cannot change a .git folder" }), { status: 403 });
    vi.mocked(globalThis.fetch).mockImplementation(async (url) =>
      String(url).endsWith("/acp/files") ? indexResponse() : reply(),
    );
    const key = draft("s5", ".env");
    render(<FilesPane sessionId="s5" onOpenFile={vi.fn()} />);
    const remove = async (toast: string) => {
      fireEvent.contextMenu(await screen.findByRole("button", { name: ".env" }));
      fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
      fireEvent.click(within(screen.getByRole("dialog")).getByRole("button", { name: "Delete" }));
      await waitFor(() => expect(error).toHaveBeenLastCalledWith(toast));
    };
    await remove("Couldn't delete .env: Cannot change a .git folder");
    expect(getFileDraft(key)).toBeDefined();
    // A refusal without a message still says it failed; only a request with no answer may have happened.
    reply = async () => new Response("forbidden", { status: 403 });
    await remove("Couldn't delete .env: it was refused.");
    reply = async () => new Response("<html>Bad gateway</html>", { status: 502 });
    await remove(
      "No answer came back, so .env may have been deleted. The tree was reloaded; check it before trying again.",
    );
    reply = () => Promise.reject(new TypeError("Failed to fetch"));
    await remove(
      "No answer came back, so .env may have been deleted. The tree was reloaded; check it before trying again.",
    );
    setFileDraft(key, null);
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
    vi.mocked(globalThis.fetch).mockResolvedValueOnce(new Response(null, { status: 500 }));
    render(<FilesPane sessionId="s3" onOpenFile={vi.fn()} />);

    // Must not read as "this session has no files".
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));
    expect(await screen.findByText("No files in this session")).toBeTruthy();

    // Nor a failed project index as no match in the folders not opened yet.
    fireEvent.change(screen.getByRole("textbox", { name: "Filter files" }), { target: { value: "guide" } });
    expect(screen.getByText("Could not search unopened folders")).toBeTruthy();
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    expect(await screen.findByRole("button", { name: "docs/guide.md" })).toBeTruthy();
  });
});
