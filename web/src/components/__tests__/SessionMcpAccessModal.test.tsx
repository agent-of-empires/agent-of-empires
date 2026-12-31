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
  it("saves the picked level and closes", async () => {
    const { field, save, onSave, onClose } = setup("inherit");
    fireEvent.change(field, { target: { value: "full" } });
    fireEvent.click(save);
    await waitFor(() => expect(onClose).toHaveBeenCalled());
    expect(onSave).toHaveBeenCalledWith("full");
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

  it("stays open with an error when the save fails", async () => {
    const { field, save, onClose } = setup("inherit", vi.fn().mockResolvedValue(false));
    fireEvent.change(field, { target: { value: "profile" } });
    fireEvent.click(save);
    await waitFor(() => expect(screen.getByTestId("session-mcp-access-modal-error")).toBeTruthy());
    expect(onClose).not.toHaveBeenCalled();
  });
});
