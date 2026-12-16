// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { ThemeSwatchGrid } from "../ThemeSwatchGrid";

vi.mock("../../lib/api", () => ({ fetchResolvedTheme: () => Promise.resolve(null) }));

afterEach(cleanup);

const themes = (...names: string[]) => names.map((name) => ({ name, label: name.toUpperCase() }));

function mount(names: string[], value: string) {
  const onChange = vi.fn();
  const utils = render(
    <>
      <span id="theme-label">Theme</span>
      <ThemeSwatchGrid themes={themes(...names)} value={value} onChange={onChange} labelledBy="theme-label" />
    </>,
  );
  return { ...utils, onChange };
}

const radio = (label: string) => screen.getByRole("radio", { name: label });

describe("ThemeSwatchGrid", () => {
  it("picks a theme on click, and a click on the checked one picks nothing", () => {
    const { onChange } = mount(["click-a", "click-b"], "click-a");
    fireEvent.click(radio("CLICK-A"));
    expect(onChange).not.toHaveBeenCalled();
    fireEvent.click(radio("CLICK-B"));
    expect(onChange).toHaveBeenCalledWith("click-b");
  });
});
