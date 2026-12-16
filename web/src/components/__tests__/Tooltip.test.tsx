// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import { Tooltip } from "../Tooltip";

afterEach(cleanup);

describe("Tooltip", () => {
  it("portals the popup to document.body on hover and removes it on leave", () => {
    const { container } = render(
      <Tooltip text="New session">
        <button type="button">+</button>
      </Tooltip>,
    );
    const trigger = screen.getByRole("button").parentElement!;
    expect(screen.queryByRole("tooltip")).toBeNull();

    fireEvent.mouseEnter(trigger);

    const tooltip = screen.getByRole("tooltip");
    expect(tooltip.textContent).toBe("New session");
    // Portaled directly under body, not nested inside the trigger / render tree.
    expect(tooltip.parentElement).toBe(document.body);
    expect(container.contains(tooltip)).toBe(false);
    // Fixed positioning is what lets it escape the overflow ancestor.
    expect(tooltip.classList.contains("fixed")).toBe(true);

    fireEvent.mouseLeave(trigger);
    expect(screen.queryByRole("tooltip")).toBeNull();
  });
});
