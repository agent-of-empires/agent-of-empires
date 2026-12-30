// @vitest-environment jsdom

import { afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, renderHook, screen, waitFor } from "@testing-library/react";
import { FileContentViewer } from "../FileContentViewer";
import * as api from "../../../lib/api";
import { useWebSettings } from "../../../hooks/useWebSettings";
import { fileDraftKey, setFileDraft } from "../../../lib/fileEditGuard";

vi.mock("../../../hooks/useShikiTheme", () => ({
  useShikiTheme: () => ({ theme: "github-dark", appearance: "dark" }),
}));

// Stubbed: the whole-file view renders through `@pierre/diffs`, which needs a
// real DOM and workers. This spec is about which branch is chosen, not paint.
vi.mock("../FullFileViewer", () => ({
  FullFileViewer: ({ content, filePath }: { content: string; filePath: string }) => (
    <div data-testid="full-file" data-path={filePath}>
      {content}
    </div>
  ),
}));

beforeEach(() => {
  window.localStorage.clear();
});
afterEach(() => {
  cleanup();
  setFileDraft(fileDraftKey("s1", "/repo/a.ts"), null);
  vi.restoreAllMocks();
  window.localStorage.clear();
});

describe("FileContentViewer", () => {
  // Preload the lazy markdown view so the first case does not race a cold import against findBy's timeout.
  beforeAll(() => import("../MarkdownFileView"));

  it("renders a .md file as formatted markdown by default and toggles to raw", async () => {
    vi.spyOn(api, "getSessionFile").mockResolvedValue({
      content: "# Plan\n\nstep one",
      is_binary: false,
      truncated: false,
    });

    const { container } = render(<FileContentViewer sessionId="s1" filePath="/tmp/plan.md" />);
    await waitFor(() => {
      expect(container.querySelector("h1")?.textContent).toBe("Plan");
    });
    expect(screen.getByRole("button", { name: "Rendered" }).getAttribute("aria-pressed")).toBe("true");

    fireEvent.click(screen.getByRole("button", { name: "Raw" }));
    await waitFor(() => {
      // Raw mode renders the whole-file view, which shows the literal source
      // including the "#".
      expect(container.textContent).toContain("# Plan");
    });
    expect(container.querySelector("h1")).toBeNull();
  });

  const read = (content: string, tree_path: string) => ({ content, is_binary: false, truncated: false, tree_path });

  it("tells where a file opened through a symlink sits in the Files tree, read once per opening", async () => {
    const get = vi
      .spyOn(api, "getSessionFile")
      .mockResolvedValueOnce(read("a", "src/a.ts"))
      .mockResolvedValue(read("a", "lib/a.ts"));
    const onTreePath = vi.fn();
    const [first, again] = [{}, {}];
    const viewer = (opening: object) => (
      <FileContentViewer
        sessionId="s1"
        filePath="link/a.ts"
        opening={opening}
        onTreePath={onTreePath}
        treeEdits={() => 0}
      />
    );
    const { rerender } = render(viewer(first));
    await waitFor(() => expect(onTreePath).toHaveBeenCalledWith("src/a.ts", first));
    expect(get).toHaveBeenCalledTimes(1);
    // The same link opened again, after its target changed, reads again and reports for that opening.
    rerender(viewer(again));
    await waitFor(() => expect(onTreePath).toHaveBeenCalledWith("lib/a.ts", again));
    expect(onTreePath).toHaveBeenCalledTimes(2);
  });

  it.each([
    ["moved", read("moved text", "lib/a.ts")],
    ["deleted", null],
  ])("reads again when the tree's target is %s during the read, never showing what it read before", async (_, then) => {
    const held = Promise.withResolvers<api.SessionFileResponse | null>();
    const get = vi.spyOn(api, "getSessionFile").mockReturnValueOnce(held.promise).mockResolvedValue(then);
    let edits = 0;
    const [opening, onTreePath] = [{}, vi.fn()];
    const { container } = render(
      <FileContentViewer
        sessionId="s1"
        filePath="link/a.ts"
        opening={opening}
        onTreePath={onTreePath}
        treeEdits={() => edits}
      />,
    );
    await waitFor(() => expect(get).toHaveBeenCalledTimes(1));
    edits += 1;
    held.resolve(read("old text", "src/a.ts"));
    if (then) await waitFor(() => expect(onTreePath).toHaveBeenCalledWith("lib/a.ts", opening));
    else await screen.findByText("Failed to load file");
    expect(get).toHaveBeenCalledTimes(2);
    expect(onTreePath).not.toHaveBeenCalledWith("src/a.ts", opening);
    expect(container.textContent).not.toContain("old text");
  });

  it("parks a draft while editing is disabled and restores its opened version on re-enable", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };
    const get = vi.spyOn(api, "getSessionFile").mockResolvedValue(original);
    const save = vi.spyOn(api, "saveSessionFile").mockResolvedValue({ ok: true, status: 204, error: undefined });
    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));
    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);
    fireEvent.click(await screen.findByRole("button", { name: "Edit", exact: true }));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "parked draft" } });
    get.mockResolvedValue({ ...original, content: "changed on disk", version: "v2" });
    act(() => settings.result.current.update({ fileEditing: false }));
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.queryByRole("button", { name: "Save", exact: true })).toBeNull();
    expect(screen.queryByRole("button", { name: "Edit", exact: true })).toBeNull();
    await screen.findByText("changed on disk");
    fireEvent.keyDown(window, { key: "s", ctrlKey: true });
    expect(save).not.toHaveBeenCalled();
    act(() => settings.result.current.update({ fileEditing: true }));
    const editor = screen.getByRole("textbox");
    expect((editor as HTMLTextAreaElement).value).toBe("parked draft");
    fireEvent.keyDown(editor, { key: "s", ctrlKey: true });
    await screen.findByText("File saved.");
    expect(save).toHaveBeenCalledWith("s1", "/repo/a.ts", "v1", "parked draft");
  });

  it("keeps a draft on screen read-only when the Session turns read-only, and opens no new editor", async () => {
    vi.spyOn(api, "getSessionFile").mockResolvedValue({
      content: "a",
      version: "v1",
      is_binary: false,
      truncated: false,
    });
    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));
    const { rerender } = render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);
    fireEvent.click(await screen.findByRole("button", { name: "Edit", exact: true }));
    fireEvent.change(screen.getByRole("textbox"), { target: { value: "typed before archiving" } });

    // Archived meanwhile: the text stays on screen, read-only, to copy or save once restored.
    rerender(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" readOnly="Archived" />);
    const shown = () => screen.getByRole("textbox") as HTMLTextAreaElement;
    expect([shown().value, shown().readOnly]).toEqual(["typed before archiving", true]);
    expect(screen.getByRole("button", { name: "Save", exact: true }).hasAttribute("disabled")).toBe(true);
    // A viewer mounted later on the parked draft shows it the same way.
    cleanup();
    const { rerender: again } = render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" readOnly="Archived" />);
    expect([shown().value, shown().readOnly]).toEqual(["typed before archiving", true]);

    setFileDraft(fileDraftKey("s1", "/repo/a.ts"), null);
    again(<FileContentViewer sessionId="s1" filePath="/repo/b.ts" readOnly="Archived" />);
    expect((await screen.findByRole("button", { name: "Edit", exact: true })).hasAttribute("disabled")).toBe(true);
  });

  it("uses a late parked draft's opened version instead of the viewer's newer snapshot", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };
    vi.spyOn(api, "getSessionFile").mockResolvedValue({ ...original, content: "new disk content", version: "v2" });
    const save = vi.spyOn(api, "saveSessionFile").mockResolvedValue({ ok: true, status: 204, error: undefined });
    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));
    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);
    const edit = await screen.findByRole("button", { name: "Edit", exact: true });
    setFileDraft(fileDraftKey("s1", "/repo/a.ts"), { original, text: "parked edit", pendingSave: null });
    fireEvent.click(edit);
    expect((screen.getByRole("textbox") as HTMLTextAreaElement).value).toBe("parked edit");
    fireEvent.click(screen.getByRole("button", { name: "Save", exact: true }));
    await screen.findByText("File saved.");
    expect(save).toHaveBeenCalledWith("s1", "/repo/a.ts", "v1", "parked edit");
  });
});
