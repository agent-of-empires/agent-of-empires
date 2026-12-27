// @vitest-environment jsdom
import { describe, expect, it, vi } from "vitest";

import { appMenuItems, DOCS_URL } from "./appMenu";

describe("appMenuItems", () => {
  it("lists the app's items, with Add a device and Sign out only where they apply, each wired to its handler", () => {
    const open = vi.spyOn(window, "open").mockReturnValue(null);
    for (const loginRequired of [false, true]) {
      const h = {
        onOpenHelp: vi.fn(),
        onOpenLegend: vi.fn(),
        onOpenTips: vi.fn(),
        onOpenAbout: vi.fn(),
        onAddDevice: loginRequired ? vi.fn() : undefined,
        onLogout: vi.fn(),
        loginRequired,
      };
      const items = appMenuItems(h);
      expect(items.map((i) => i.label)).toEqual([
        "Help",
        "Docs",
        "Symbol legend",
        "Tips",
        "About",
        ...(loginRequired ? ["Add a device", "Sign out"] : []),
      ]);
      for (const item of items) item.onClick();
      const fired = [h.onOpenHelp, h.onOpenLegend, h.onOpenTips, h.onOpenAbout, h.onAddDevice, h.onLogout];
      expect(fired.map((f) => f?.mock.calls.length ?? 0)).toEqual([1, 1, 1, 1, ...(loginRequired ? [1, 1] : [0, 0])]);
    }
    expect(open).toHaveBeenCalledWith(DOCS_URL, "_blank", "noopener,noreferrer");
    open.mockRestore();
  });
});
