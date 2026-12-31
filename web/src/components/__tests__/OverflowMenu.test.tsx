// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";

import { OverflowMenu } from "../OverflowMenu";
import { closeOtherContextMenus } from "../../lib/menuBus";

afterEach(cleanup);

describe("OverflowMenu", () => {
  it("opens on trigger click, fires the item handler, and closes on selection", () => {
    const onClick = vi.fn();
    render(<OverflowMenu items={[{ label: "Delete", onClick }]} />);
    const trigger = screen.getByRole("button", { name: "More options" });
    expect(trigger.getAttribute("aria-expanded")).toBe("false");
    fireEvent.click(trigger);
    expect(trigger.getAttribute("aria-expanded")).toBe("true");
    fireEvent.click(screen.getByRole("menuitem", { name: "Delete" }));
    expect(onClick).toHaveBeenCalledOnce();
    expect(screen.queryByRole("menu")).toBeNull();
  });

  it("closes for a context menu that opens", () => {
    render(<OverflowMenu items={[{ label: "Delete", onClick: () => {} }]} />);
    fireEvent.click(screen.getByRole("button", { name: "More options" }));
    expect(screen.queryByRole("menu")).not.toBeNull();
    act(() => closeOtherContextMenus());
    expect(screen.queryByRole("menu")).toBeNull();
  });
});
