// @vitest-environment jsdom

import { fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { PushState } from "../../hooks/usePushSubscription";
import type { PushHealth } from "../../lib/pushHealth";

const enable = vi.fn();
let hook: { state: PushState; health: PushHealth };

vi.mock("../../hooks/usePushSubscription", () => ({
  usePushSubscription: () => ({ ...hook, enable }),
}));

import { PushHealthBanner } from "../PushHealthBanner";

beforeEach(() => {
  localStorage.clear();
  enable.mockClear();
  hook = { state: { kind: "off" }, health: "revoked" };
  // jsdom has no layout; all controls are visible unless a test hides one with CSS.
  vi.spyOn(Element.prototype, "getClientRects").mockImplementation(function (this: Element) {
    const rects = getComputedStyle(this).display === "none" ? [] : [new DOMRect(0, 0, 1, 1)];
    return Object.assign(rects, { item: (i: number) => rects[i] ?? null }) as unknown as DOMRectList;
  });
});

afterEach(() => vi.restoreAllMocks());

const reEnable = () => screen.queryByRole("button", { name: "Re-enable" });

describe("PushHealthBanner", () => {
  it.each<[PushHealth, boolean]>([
    ["revoked", true],
    ["key-mismatch", true],
    ["delivery-failed", true],
    ["permission-denied", true],
    ["healthy", false],
    ["server-forgot", false],
    ["not-wanted", false],
    ["unknown", false],
  ])("health %s shows the banner: %s", (health, shown) => {
    hook.health = health;
    render(<PushHealthBanner />);
    expect(screen.queryByRole("alert") !== null).toBe(shown);
  });

  it("runs enable() synchronously from the Re-enable click", () => {
    render(<PushHealthBanner />);
    fireEvent.click(reEnable()!);
    expect(enable).toHaveBeenCalledTimes(1);
  });

  it("offers settings guidance instead of a button when permission is denied", () => {
    hook.health = "permission-denied";
    render(<PushHealthBanner />);
    expect(screen.getByRole("alert").textContent).toContain("Notifications are blocked");
    expect(reEnable()).toBeNull();
  });

  it("stays dismissed for the same failure but returns for a different one", () => {
    const { rerender } = render(<PushHealthBanner />);
    expect(screen.getByRole("alert").className).toContain("text-text-primary");
    expect(screen.getByRole("alert").className).not.toContain("text-status-waiting");
    const dismiss = screen.getByRole("button", { name: "Dismiss notifications notice" });
    expect(dismiss.className).toContain("text-text-subtle");
    expect(dismiss.className).not.toMatch(/text-text-(muted|secondary)/);
    expect(reEnable()!.className).not.toContain("hover:opacity");
    fireEvent.click(dismiss);
    expect(screen.queryByRole("alert")).toBeNull();

    rerender(<PushHealthBanner />);
    expect(screen.queryByRole("alert")).toBeNull();

    hook.health = "key-mismatch";
    rerender(<PushHealthBanner />);
    expect(screen.queryByRole("alert")).not.toBeNull();
  });

  it.each(["Re-enable", "Dismiss notifications notice"])(
    "moves focus from %s to the next surviving control when recovery removes the banner",
    (name) => {
      const view = () => (
        <>
          <button type="button">Before</button>
          <PushHealthBanner />
          <button type="button">After</button>
        </>
      );
      const { rerender } = render(view());
      screen.getByRole("button", { name }).focus();
      hook.health = "healthy";
      rerender(view());
      expect(document.activeElement).toBe(screen.getByRole("button", { name: "After" }));
    },
  );

  it("leaves outside focus alone when recovery removes the banner", () => {
    const view = () => (
      <>
        <button type="button">Before</button>
        <PushHealthBanner />
      </>
    );
    const { rerender } = render(view());
    const before = screen.getByRole("button", { name: "Before" });
    before.focus();
    hook.health = "healthy";
    rerender(view());
    expect(document.activeElement).toBe(before);
  });

  it("hands focus to a page control outside a banner-only container", () => {
    const view = () => (
      <div>
        <div data-phone-banner>
          <PushHealthBanner />
        </div>
        <button type="button">Page action</button>
      </div>
    );
    const { rerender } = render(view());
    reEnable()!.focus();
    hook.health = "healthy";
    rerender(view());
    expect(document.activeElement).toBe(screen.getByRole("button", { name: "Page action" }));
  });

  it("shows a recurrence after the dismissed failure recovered", () => {
    const { rerender } = render(<PushHealthBanner />);
    fireEvent.click(screen.getByRole("button", { name: "Dismiss notifications notice" }));
    expect(screen.queryByRole("alert")).toBeNull();

    hook.health = "healthy";
    rerender(<PushHealthBanner />);
    hook.health = "revoked";
    rerender(<PushHealthBanner />);
    expect(screen.queryByRole("alert")).not.toBeNull();
  });
});
