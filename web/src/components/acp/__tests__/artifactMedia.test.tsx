// @vitest-environment jsdom
//
// openInNewTab fetches session files through the authed global fetch and opens or
// saves the blob (see #2587).

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup } from "@testing-library/react";
import { openInNewTab, openWebTab } from "../../../lib/openInNewTab";

const URL_ANY = "/api/sessions/s1/artifacts/shot.png";
const APP = "Mozilla/5.0 (iPhone) Mobile/15E148 AoEApp/1";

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

describe("openWebTab", () => {
  it.each([
    ["the app opened a web address", APP, "https://example.org/", true],
    ["the app ignored another scheme", APP, "data:text/html,x", false],
    ["the app may still ask about this server's own address", APP, `${window.location.origin}/session/1`, false],
    ["a browser blocked the tab", "Mozilla/5.0 (iPhone) Safari/604.1", "https://example.org/", false],
  ])("tells whether %s when window.open answers null", (_, userAgent, url, opened) => {
    vi.unstubAllGlobals();
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(userAgent);
    vi.stubGlobal(
      "open",
      vi.fn(() => null),
    );
    expect(openWebTab(url)).toBe(opened);
  });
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

  it("saves a file under its own name in the phone app, which has no tab to show it", async () => {
    vi.spyOn(navigator, "userAgent", "get").mockReturnValue(APP);
    vi.stubGlobal("fetch", vi.fn().mockResolvedValue(new Response("x")));
    const open = vi.fn(() => null);
    vi.stubGlobal("open", open);
    const click = vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
    expect(await openInNewTab("/api/sessions/s1/acp/attachments/7f3a", "plan.txt")).toEqual({ ok: true });
    expect((click.mock.contexts[0] as HTMLAnchorElement).download).toBe("plan.txt");
    expect(open.mock.calls).toEqual([["about:blank", "_blank"]]);
  });
});
