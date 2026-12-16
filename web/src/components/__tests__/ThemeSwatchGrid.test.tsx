// @vitest-environment jsdom

import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { ThemeSwatchGrid } from "../ThemeSwatchGrid";

const projection = (background: string, accent: string) => ({
  web: { cssVars: { "--color-surface-900": background, "--color-brand-500": accent, "--color-surface-800": "#000" } },
});
// A name's length picks its background, which stays a valid colour up to nine characters; longer names get their own.
const BACKGROUND: Record<string, string> = { "line\nbreak": "#0a7d5c" };
const fetchResolvedTheme = vi.fn((name: string) =>
  Promise.resolve(
    name.startsWith("broken")
      ? null
      : projection(BACKGROUND[name] ?? `#${name.length}0${name.length}0${name.length}0`, "#f59e0b"),
  ),
);
vi.mock("../../lib/api", () => ({ fetchResolvedTheme: (name: string) => fetchResolvedTheme(name) }));

afterEach(() => {
  cleanup();
  fetchResolvedTheme.mockClear();
});

// The swatch cache lives for the page, so each test uses its own theme names.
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
const swatch = (name: string) => document.querySelector<HTMLElement>(`[data-theme-swatch="${name}"]`)!;

describe("ThemeSwatchGrid", () => {
  it("is one radio group named by its heading, with the picked theme checked and the only Tab stop", () => {
    mount(["sel-a", "sel-b", "sel-c"], "sel-b");
    expect(screen.getByRole("radiogroup", { name: "Theme" })).toBeTruthy();
    expect(
      screen.getAllByRole("radio").map((r) => [r.textContent, r.getAttribute("aria-checked"), r.tabIndex]),
    ).toEqual([
      ["SEL-A", "false", -1],
      ["SEL-B", "true", 0],
      ["SEL-C", "false", -1],
    ]);
  });

  it("makes the first theme the Tab stop when the value matches none", () => {
    mount(["none-a", "none-b"], "gone");
    expect(screen.getAllByRole("radio").map((r) => r.tabIndex)).toEqual([0, -1]);
    expect(screen.queryByRole("radio", { checked: true })).toBeNull();
  });

  it("picks a theme on click, and a click on the checked one picks nothing", () => {
    const { onChange } = mount(["click-a", "click-b"], "click-a");
    fireEvent.click(radio("CLICK-A"));
    expect(onChange).not.toHaveBeenCalled();
    fireEvent.click(radio("CLICK-B"));
    expect(onChange).toHaveBeenCalledWith("click-b");
  });

  it.each([
    ["ArrowRight", "key-c"],
    ["ArrowDown", "key-c"],
    ["ArrowLeft", "key-a"],
    ["ArrowUp", "key-a"],
    ["Home", "key-a"],
    ["End", "key-d"],
  ])("%s moves focus and picks %s", (key, picked) => {
    const { onChange } = mount(["key-a", "key-b", "key-c", "key-d"], "key-b");
    radio("KEY-B").focus();
    // fireEvent returns false once the handler has prevented the default.
    expect(fireEvent.keyDown(radio("KEY-B"), { key }), "default prevented").toBe(false);
    expect(document.activeElement).toBe(radio(picked.toUpperCase()));
    expect(onChange).toHaveBeenCalledWith(picked);
  });

  it.each([
    ["wrap-c", "ArrowRight", "wrap-a"],
    ["wrap-a", "ArrowLeft", "wrap-c"],
  ])("from %s, %s wraps to %s", (from, key, picked) => {
    const { onChange } = mount(["wrap-a", "wrap-b", "wrap-c"], from);
    radio(from.toUpperCase()).focus();
    fireEvent.keyDown(radio(from.toUpperCase()), { key });
    expect(document.activeElement).toBe(radio(picked.toUpperCase()));
    expect(onChange).toHaveBeenCalledWith(picked);
  });

  it.each([
    ["altKey", "ArrowLeft"],
    ["metaKey", "ArrowLeft"],
    ["ctrlKey", "ArrowRight"],
    ["altKey", "ArrowUp"],
    ["metaKey", "Home"],
    ["ctrlKey", "End"],
  ])("with %s held, %s is left to the browser: no pick, no focus move, default kept", (modifier, key) => {
    const { onChange } = mount(["mod-a", "mod-b", "mod-c"], "mod-b");
    radio("MOD-B").focus();
    expect(fireEvent.keyDown(radio("MOD-B"), { key, [modifier]: true }), "default kept").toBe(true);
    expect(onChange).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(radio("MOD-B"));
  });

  it("leaves other keys alone", () => {
    const { onChange } = mount(["other-a", "other-b"], "other-a");
    radio("OTHER-A").focus();
    fireEvent.keyDown(radio("OTHER-A"), { key: "a" });
    expect(onChange).not.toHaveBeenCalled();
    expect(document.activeElement).toBe(radio("OTHER-A"));
  });

  it("paints each swatch from its theme's background and accent, holding its size while it loads", async () => {
    mount(["paint"], "paint");
    const box = swatch("paint");
    expect(box.dataset.loading).toBe("true");
    expect(box.className).toContain("h-10");
    await waitFor(() => expect(box.dataset.loading).toBeUndefined());
    expect([box.style.getPropertyValue("--swatch-bg"), box.style.getPropertyValue("--swatch-accent")]).toEqual([
      "#505050",
      "#f59e0b",
    ]);
    expect(box.className).toContain("h-10");
    expect(fetchResolvedTheme).toHaveBeenCalledWith("paint");
  });

  it("fetches and paints a theme whose name holds a newline by its whole name", async () => {
    mount(["line\nbreak", "solo"], "solo");
    const box = Array.from(document.querySelectorAll<HTMLElement>("[data-theme-swatch]")).find(
      (b) => b.dataset.themeSwatch === "line\nbreak",
    )!;
    await waitFor(() => expect(box.dataset.loading).toBeUndefined());
    expect([box.style.getPropertyValue("--swatch-bg"), box.style.getPropertyValue("--swatch-accent")]).toEqual([
      "#0a7d5c",
      "#f59e0b",
    ]);
    expect(fetchResolvedTheme.mock.calls.map(([name]) => name).sort()).toEqual(["line\nbreak", "solo"]);
  });

  it("fetches a theme's colors once across renders and grids, and retries one that failed", async () => {
    const first = mount(["cache-a", "broken-cache"], "cache-a");
    await waitFor(() => expect(swatch("cache-a").dataset.loading).toBeUndefined());
    first.rerender(
      <>
        <span id="theme-label">Theme</span>
        <ThemeSwatchGrid
          themes={themes("cache-a", "broken-cache")}
          value="cache-a"
          onChange={vi.fn()}
          labelledBy="theme-label"
        />
      </>,
    );
    first.unmount();
    mount(["cache-a", "broken-cache"], "cache-a");
    await waitFor(() => expect(fetchResolvedTheme.mock.calls.filter(([n]) => n === "broken-cache")).toHaveLength(2));
    expect(fetchResolvedTheme.mock.calls.filter(([n]) => n === "cache-a")).toHaveLength(1);
    expect(swatch("broken-cache").dataset.loading).toBe("true");
  });
});
