// @vitest-environment jsdom
//
// openInNewTab fetches session files through the authed global fetch and opens or
// saves the blob (see #2587).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup } from "@testing-library/react";
import { openInNewTab } from "../../../lib/openInNewTab";

const URL_ANY = "/api/sessions/s1/artifacts/shot.png";

beforeEach(() => {
  vi.stubGlobal("URL", {
    createObjectURL: vi.fn(() => "blob:mock-url"),
    revokeObjectURL: vi.fn(),
  });
});

afterEach(() => {
  cleanup();
  vi.useRealTimers();
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

describe("openInNewTab", () => {
  it("opens the tab synchronously, then points it at the blob URL", async () => {
    let resolveFetch!: (response: Response) => void;
    const pendingFetch = new Promise<Response>((resolve) => {
      resolveFetch = resolve;
    });
    vi.stubGlobal("fetch", vi.fn().mockReturnValue(pendingFetch));
    const tab = { location: { href: "" }, close: vi.fn() };
    const open = vi.fn(() => tab);
    vi.stubGlobal("open", open);
    const opening = openInNewTab(URL_ANY);
    try {
      expect(open).toHaveBeenCalledWith("about:blank", "_blank");
      expect(fetch).toHaveBeenCalledWith(URL_ANY);
      expect(tab.location.href).toBe("");
    } finally {
      resolveFetch(new Response("x"));
      await opening;
    }
    expect(tab.location.href).toBe("blob:mock-url");
    expect(tab.close).not.toHaveBeenCalled();
  });

  it("closes the pre-opened tab when the fetch fails", async () => {
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue({ ok: false, status: 500 }));
    const tab = { location: { href: "" }, close: vi.fn() };
    const open = vi.fn(() => tab);
    vi.stubGlobal("open", open);
    await openInNewTab(URL_ANY);
    expect(tab.close).toHaveBeenCalled();
    expect(tab.location.href).toBe("");
  });

  it("saves a file that the server does not have yet without a fetch, which the content policy refuses", async () => {
    vi.stubGlobal("fetch", vi.fn());
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    expect(await openInNewTab("data:application/zip;base64,eA==", "cells.zip")).toEqual({ ok: true });
    const link = click.mock.contexts[0] as HTMLAnchorElement;
    expect([link.href, link.download]).toEqual(["data:application/zip;base64,eA==", "cells.zip"]);
    expect(fetch).not.toHaveBeenCalled();
  });

  it.each([
    ["the given name", "report.html", "report.html"],
    ["the URL's file name", undefined, "status page.html"],
  ])("saves an attachment under %s and closes the pre-opened tab", async (_, name, expected) => {
    vi.useFakeTimers({ toFake: ["setTimeout"] });
    const response = new Response("<h1>hi</h1>", { headers: { "Content-Disposition": "attachment" } });
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(response));
    const tab = { location: { href: "" }, close: vi.fn() };
    const open = vi.fn(() => tab);
    vi.stubGlobal("open", open);
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    expect(await openInNewTab("/api/sessions/s1/artifacts/sub/status%20page.html", name)).toEqual({ ok: true });
    expect(tab.close).toHaveBeenCalled();
    expect(tab.location.href).toBe("");
    const link = click.mock.contexts[0] as HTMLAnchorElement;
    expect(link.href).toBe("blob:mock-url");
    expect(link.download).toBe(expected);
    // Revoked later, so the browser can still read the blob for the download.
    expect(URL.revokeObjectURL).not.toHaveBeenCalled();
    vi.runAllTimers();
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:mock-url");
  });
});
