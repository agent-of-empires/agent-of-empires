// @vitest-environment jsdom
import { cleanup, fireEvent, render } from "@testing-library/react";
import { createRef } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { ContextMenu } from "../ContextMenu";

afterEach(cleanup);

describe("ContextMenu on a desktop", () => {
  it("closes on Escape while focus is outside, and nothing behind it sees the key", () => {
    const onClose = vi.fn();
    const behind = vi.fn();
    window.addEventListener("keydown", behind);
    render(
      <ContextMenu menu={{ x: 0, y: 0 }} menuRef={createRef<HTMLDivElement>()} onClose={onClose}>
        <button type="button">Rename</button>
      </ContextMenu>,
    );
    fireEvent.keyDown(document.body, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(behind).not.toHaveBeenCalled();
    fireEvent.keyDown(document.body, { key: "a" });
    expect(behind).toHaveBeenCalledTimes(1);
    window.removeEventListener("keydown", behind);
  });
});
