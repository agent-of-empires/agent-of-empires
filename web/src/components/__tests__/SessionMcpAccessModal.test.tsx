// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import type { McpAccessChoice } from "../../lib/types";
import { SessionMcpAccessModal } from "../SessionMcpAccessModal";

function setup(current: McpAccessChoice = "inherit", onSave = vi.fn().mockResolvedValue(true)) {
  const onClose = vi.fn();
  render(<SessionMcpAccessModal sessionTitle="alpha" current={current} onSave={onSave} onClose={onClose} />);
  return {
    onSave,
    onClose,
    field: screen.getByTestId("session-mcp-access-modal-field") as HTMLSelectElement,
    save: screen.getByTestId("session-mcp-access-modal-save"),
  };
}

afterEach(cleanup);

describe("SessionMcpAccessModal", () => {
  it("opens on the current level and offers the four choices", () => {
    const { field } = setup("tree");
    expect(field.value).toBe("tree");
    expect([...field.options].map((o) => o.value)).toEqual(["inherit", "tree", "profile", "full"]);
    expect(screen.getByRole("dialog").textContent).toContain("alpha");
  });

  it("saves the picked level and closes", async () => {
    const { field, save, onSave, onClose } = setup("inherit");
    fireEvent.change(field, { target: { value: "full" } });
    fireEvent.click(save);
    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(onSave).toHaveBeenCalledWith("full");
  });

  it("takes focus on open and closes on Escape only while idle and owning focus", async () => {
    const { field, save, onClose } = setup(
      "inherit",
      vi.fn(() => new Promise<boolean>(() => {})),
    );
    expect(document.activeElement).toBe(field);
    const overlay = document.createElement("div");
    overlay.setAttribute("aria-modal", "true");
    const prompt = document.createElement("button");
    overlay.appendChild(prompt);
    document.body.appendChild(overlay);
    prompt.focus();
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
    overlay.remove();
    field.focus();
    fireEvent.change(field, { target: { value: "full" } });
    fireEvent.click(save);
    await waitFor(() => expect(field.disabled).toBe(true));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes on Escape when idle", () => {
    const { onClose } = setup("inherit");
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("hands focus back to the return target when it closes", () => {
    const opener = document.createElement("button");
    document.body.appendChild(opener);
    const onClose = vi.fn();
    const { unmount } = render(
      <SessionMcpAccessModal
        sessionTitle="alpha"
        current="inherit"
        onSave={vi.fn().mockResolvedValue(true)}
        onClose={onClose}
        returnFocusTo={{ current: opener }}
      />,
    );
    expect(document.activeElement).not.toBe(opener);
    unmount();
    expect(document.activeElement).toBe(opener);
    opener.remove();
  });

  it("ignores a save that finishes after the dialog unmounted", async () => {
    let finish: (saved: boolean) => void = () => {};
    const onSave = vi.fn(() => new Promise<boolean>((resolve) => (finish = resolve)));
    const onClose = vi.fn();
    const { unmount } = render(
      <SessionMcpAccessModal sessionTitle="alpha" current="inherit" onSave={onSave} onClose={onClose} />,
    );
    fireEvent.change(screen.getByTestId("session-mcp-access-modal-field"), { target: { value: "full" } });
    fireEvent.click(screen.getByTestId("session-mcp-access-modal-save"));
    await waitFor(() => expect(onSave).toHaveBeenCalled());
    unmount();
    finish(true);
    await Promise.resolve();
    await Promise.resolve();
    expect(onClose).not.toHaveBeenCalled();
  });

  it("closes without a request when nothing changed", () => {
    const { save, onSave, onClose } = setup("profile");
    fireEvent.click(save);
    expect(onSave).not.toHaveBeenCalled();
    expect(onClose).toHaveBeenCalled();
  });

  it("ignores Escape while a save is in flight, and closes as soon as the error shows", async () => {
    let finish!: (saved: boolean) => void;
    const { field, save, onClose } = setup(
      "inherit",
      vi.fn(() => new Promise<boolean>((resolve) => (finish = resolve))),
    );
    fireEvent.change(field, { target: { value: "full" } });
    fireEvent.click(save);
    await waitFor(() => expect(field.disabled).toBe(true));
    fireEvent.keyDown(document, { key: "Escape" });
    expect(onClose).not.toHaveBeenCalled();

    finish(false);
    await waitFor(() => {
      screen.getByRole("alert");
      fireEvent.keyDown(document, { key: "Escape" });
    });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("lists linked sessions and removes one on request", async () => {
    const onRemoveLink = vi.fn().mockResolvedValue(true);
    render(
      <SessionMcpAccessModal
        sessionTitle="alpha"
        current="tree"
        links={["76fe33cbeb82417e"]}
        onSave={vi.fn().mockResolvedValue(true)}
        onRemoveLink={onRemoveLink}
        onClose={vi.fn()}
      />,
    );
    const unlink = screen.getByTestId("session-mcp-access-modal-unlink-76fe33cbeb82417e");
    unlink.focus();
    expect(document.activeElement).toBe(unlink);
    fireEvent.click(unlink);
    await waitFor(() => expect(onRemoveLink).toHaveBeenCalledWith("76fe33cbeb82417e"));
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("session-mcp-access-modal-field")));
  });

  it("shows an error when a link cannot be removed and offers no list without links", async () => {
    render(
      <SessionMcpAccessModal
        sessionTitle="alpha"
        current="tree"
        links={["76fe33cbeb82417e"]}
        onSave={vi.fn().mockResolvedValue(true)}
        onRemoveLink={vi.fn().mockResolvedValue(false)}
        onClose={vi.fn()}
      />,
    );
    fireEvent.click(screen.getByTestId("session-mcp-access-modal-unlink-76fe33cbeb82417e"));
    await waitFor(() => expect(screen.getByTestId("session-mcp-access-modal-error")).toBeTruthy());
    cleanup();
    setup("tree");
    expect(screen.queryByTestId("session-mcp-access-modal-links")).toBeNull();
  });

  it("stays open with an error when the save fails", async () => {
    const { field, save, onClose } = setup("inherit", vi.fn().mockResolvedValue(false));
    fireEvent.change(field, { target: { value: "profile" } });
    fireEvent.click(save);
    await waitFor(() => expect(screen.getByTestId("session-mcp-access-modal-error")).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();
  });
});
