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
  it("saves a recovered draft manually using its original version", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };

    vi.spyOn(api, "getSessionFile").mockResolvedValue(original);
    const save = vi.spyOn(api, "saveSessionFile").mockResolvedValue({
      ok: true,
      status: 204,
      error: undefined,
    });

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    const key = fileDraftKey("s1", "/repo/a.ts");

    setFileDraft(key, {
      original,
      text: "recovered edit",
      pendingSave: null,
      restored: true,
    });

    const editor = await (async () => {
      render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);
      return screen.findByRole("textbox");
    })();

    expect((editor as HTMLTextAreaElement).value).toBe("recovered edit");
    expect(save).not.toHaveBeenCalled();

    fireEvent.click(screen.getByRole("button", { name: "Save", exact: true }));

    await screen.findByText("File saved.");

    expect(save).toHaveBeenCalledExactlyOnceWith("s1", "/repo/a.ts", "v1", "recovered edit");
    expect(sessionStorage.getItem("aoe:file-draft:v1:" + key)).toBeNull();
  });

  it("blocks saving a recovered draft with a known version conflict", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };

    const get = vi.spyOn(api, "getSessionFile").mockResolvedValueOnce({
      ...original,
      content: "new disk content",
      version: "v2",
    });

    // Keep the later version poll pending so the initial read must detect the conflict.
    get.mockImplementation(() => new Promise(() => {}));

    const save = vi.spyOn(api, "saveSessionFile");

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    setFileDraft(fileDraftKey("s1", "/repo/a.ts"), {
      original,
      text: "recovered edit",
      pendingSave: null,
      restored: true,
    });

    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);

    const editor = await screen.findByRole("textbox");
    const button = screen.getByRole("button", { name: "Save", exact: true });

    expect((editor as HTMLTextAreaElement).value).toBe("recovered edit");
    expect((button as HTMLButtonElement).disabled).toBe(true);

    expect(screen.getByText("File changed on disk. Copy your edits or reload before saving.")).toBeTruthy();

    fireEvent.click(button);
    fireEvent.keyDown(editor, { key: "s", ctrlKey: true });

    expect(save).not.toHaveBeenCalled();
  });

  it("uses the current file version after discarding a recovered draft", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };
    const current = { ...original, content: "new disk content", version: "v2" };

    vi.spyOn(api, "getSessionFile").mockResolvedValue(current);
    vi.spyOn(window, "confirm").mockReturnValue(true);

    const save = vi.spyOn(api, "saveSessionFile").mockResolvedValue({
      ok: true,
      status: 204,
      error: undefined,
    });

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    const key = fileDraftKey("s1", "/repo/a.ts");

    setFileDraft(key, {
      original,
      text: "recovered edit",
      pendingSave: null,
      restored: true,
    });

    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);

    await screen.findByRole("textbox");

    fireEvent.click(screen.getByRole("button", { name: "Reload from disk", exact: true }));

    const edit = await screen.findByRole("button", { name: "Edit", exact: true });

    expect(sessionStorage.getItem("aoe:file-draft:v1:" + key)).toBeNull();
    expect(save).not.toHaveBeenCalled();

    fireEvent.click(edit);

    const editor = await screen.findByRole("textbox");

    expect((editor as HTMLTextAreaElement).value).toBe("new disk content");

    fireEvent.change(editor, { target: { value: "fresh edit" } });
    fireEvent.click(screen.getByRole("button", { name: "Save", exact: true }));

    await screen.findByText("File saved.");

    expect(save).toHaveBeenCalledExactlyOnceWith("s1", "/repo/a.ts", "v2", "fresh edit");
  });

  it("checks editing eligibility again before reopening a recovered draft", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };

    const get = vi.spyOn(api, "getSessionFile").mockResolvedValue(original);
    const save = vi.spyOn(api, "saveSessionFile");

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    const key = fileDraftKey("s1", "/repo/a.ts");

    setFileDraft(key, {
      original,
      text: "recovered edit",
      pendingSave: null,
      restored: true,
    });

    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);

    await screen.findByRole("textbox");

    act(() => settings.result.current.update({ fileEditing: false }));

    expect(screen.queryByRole("textbox")).toBeNull();

    await screen.findByTestId("full-file");

    get.mockResolvedValue({
      ...original,
      edit_disabled_reason: "Editing unavailable",
    });

    act(() => settings.result.current.update({ fileEditing: true }));

    expect(screen.queryByRole("textbox")).toBeNull();

    const edit = await screen.findByRole("button", { name: "Edit", exact: true });

    expect((edit as HTMLButtonElement).disabled).toBe(true);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(save).not.toHaveBeenCalled();
    expect(sessionStorage.getItem("aoe:file-draft:v1:" + key)).not.toBeNull();
  });

  it.each([
    { is_binary: true },
    { truncated: true },
    { version: null },
    { edit_disabled_reason: "Editing unavailable" },
  ])("does not reopen a recovered draft when the file is not editable: %j", async (override) => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };

    vi.spyOn(api, "getSessionFile").mockResolvedValue({ ...original, ...override });
    const save = vi.spyOn(api, "saveSessionFile");

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    setFileDraft(fileDraftKey("s1", "/repo/a.ts"), {
      original,
      text: "recovered private edit",
      pendingSave: null,
      restored: true,
    });

    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);

    const edit = await screen.findByRole("button", { name: "Edit", exact: true });

    expect((edit as HTMLButtonElement).disabled).toBe(true);
    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.queryByText("recovered private edit")).toBeNull();
    expect(save).not.toHaveBeenCalled();
  });

  it("does not expose a recovered draft when the server read fails", async () => {
    const original = { content: "original", version: "v1", is_binary: false, truncated: false };

    vi.spyOn(api, "getSessionFile").mockResolvedValue(null);
    const save = vi.spyOn(api, "saveSessionFile");

    const settings = renderHook(() => useWebSettings());
    act(() => settings.result.current.update({ fileEditing: true }));

    setFileDraft(fileDraftKey("s1", "/repo/a.ts"), {
      original,
      text: "recovered private edit",
      pendingSave: null,
      restored: true,
    });

    render(<FileContentViewer sessionId="s1" filePath="/repo/a.ts" />);

    await screen.findByText("Failed to load file");

    expect(screen.queryByRole("textbox")).toBeNull();
    expect(screen.queryByText("recovered private edit")).toBeNull();
    expect(save).not.toHaveBeenCalled();
  });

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
