// @vitest-environment jsdom

import { act, render, screen, waitFor } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import type { PluginPage } from "../../../lib/api";
import { PluginPageView } from "../PluginPageView";
import { makePopup } from "../../__tests__/popupFixture";

const h = vi.hoisted(() => ({
  pages: null as PluginPage[] | null,
  mint: vi.fn<(url: string) => Promise<string | null>>(),
  openLink: vi.fn(),
}));
vi.mock("../../../hooks/useIsWideViewport", () => ({ useIsWideViewport: () => true }));
vi.mock("../../../lib/sessionRoute", () => ({
  NAVIGATE_EVENT: "aoe-navigate",
  requestOpenSession: vi.fn(),
  openSessionTab: vi.fn(),
}));
vi.mock("../../../lib/pluginUiContext", () => ({ usePluginPages: () => h.pages, usePluginUiRead: () => vi.fn() }));
vi.mock("../../../lib/toastBus", () => ({
  reportOpenLink: (message: string, href: string) => h.openLink(message, href),
}));
vi.mock("../../../lib/api", () => ({
  mintPluginPageTicket: (url: string) => h.mint(url),
  fetchPluginSessions: vi.fn(),
  fetchPluginUiState: vi.fn(),
  invokePluginAction: vi.fn(),
  setSessionArchive: vi.fn(),
  trashSession: vi.fn(),
}));

const board: PluginPage = {
  plugin_id: "acme.kit",
  id: "board",
  title: "Board",
  icon: null,
  url: "/api/plugins/acme.kit/pages/board",
  capabilities: ["browser_open"],
};

function Host() {
  return (
    <PluginPageView
      pluginId="acme.kit"
      pageId="board"
      onBack={() => {}}
      readOnly={false}
      cityhall={false}
      theme={null}
      link={null}
      selectedSessionId={null}
      onSelectSession={() => {}}
      renderSession={() => null}
      renderSessionMenu={() => null}
    />
  );
}

async function readyFrame() {
  h.mint.mockResolvedValue(board.url);
  const utils = render(<Host />);
  const frame = (await screen.findByTestId("plugin-page-frame")) as HTMLIFrameElement;
  const port = { postMessage: vi.fn(), close: vi.fn(), onmessage: null as ((e: { data: unknown }) => void) | null };
  const nonce = new URL(frame.src).hash.slice(1);
  act(() => {
    const event = new MessageEvent("message", {
      data: { aoeBridge: 1, id: "r", method: "ready", params: { nonce } },
      source: frame.contentWindow,
      origin: "null",
    });
    // jsdom's MessageEvent rejects foreign ports, so attach the transferred port after construction.
    Object.defineProperty(event, "ports", { value: [port] });
    window.dispatchEvent(event);
  });
  const request = (id: number, url: string) =>
    act(() => port.onmessage?.({ data: { aoeBridge: 1, id, method: "openUrl", params: { url } } }));
  return { ...utils, frame, port, request };
}

const lastReply = (port: { postMessage: ReturnType<typeof vi.fn> }) => port.postMessage.mock.calls.at(-1)?.[0];

let open: ReturnType<typeof vi.spyOn>;

beforeEach(() => {
  h.pages = [board];
  h.mint.mockReset();
  h.openLink.mockReset();
  open = vi.spyOn(window, "open").mockReturnValue({} as Window);
});

afterEach(() => open.mockRestore());

describe("PluginPageView web links", () => {
  it("lets a page with browser_open open its own links, and tells it so", async () => {
    const { frame, port } = await readyFrame();
    expect(frame.getAttribute("sandbox")).toBe(
      "allow-scripts allow-downloads allow-popups allow-popups-to-escape-sandbox",
    );
    const context = port.postMessage.mock.calls.map(([m]) => m).find((m) => m.event === "context");
    expect(context.data.webLinks).toBe(true);
  });
});

describe("PluginPageView openUrl", () => {
  it("opens the link in a new tab cut off from the dashboard", async () => {
    const tab = makePopup();
    open.mockReturnValue(tab);
    const { port, request } = await readyFrame();
    await request(2, "https://example.org/a");
    // Not `noopener`: with it window.open returns null even when the tab opens, hiding a blocked tab.
    expect(open.mock.calls).toEqual([["https://example.org/a", "_blank"]]);
    expect(tab.opener).toBeNull();
    await waitFor(() => expect(lastReply(port)).toEqual(expect.objectContaining({ id: 2, result: { opened: true } })));
    expect(h.openLink).not.toHaveBeenCalled();
  });

  it("offers a click-to-open toast for the same link when the browser blocks the tab", async () => {
    open.mockReturnValue(null);
    const { port, request } = await readyFrame();
    await request(2, "https://example.org/b");
    await waitFor(() => expect(lastReply(port)).toEqual(expect.objectContaining({ id: 2, result: { opened: false } })));
    expect(h.openLink.mock.calls).toEqual([[expect.any(String), "https://example.org/b"]]);
  });

  it("opens the parsed link, not the raw string window.open would resolve against the dashboard", async () => {
    const { request } = await readyFrame();
    await request(2, "https:example.org/e");
    expect(open.mock.calls).toEqual([["https://example.org/e", "_blank"]]);
  });

  it("refuses a link on the dashboard's own origin, opening nothing", async () => {
    const { port, request } = await readyFrame();
    await request(2, `${window.location.origin}/session/s`);
    expect(lastReply(port)).toEqual(
      expect.objectContaining({ id: 2, error: expect.objectContaining({ code: "invalid_params" }) }),
    );
    expect(open).not.toHaveBeenCalled();
    expect(h.openLink).not.toHaveBeenCalled();
  });

  it("refuses a page without browser_open, opening nothing", async () => {
    h.pages = [{ ...board, capabilities: [] }];
    const { port, request } = await readyFrame();
    await request(2, "https://example.org/d");
    expect(lastReply(port)).toEqual(
      expect.objectContaining({ id: 2, error: expect.objectContaining({ code: "capability_denied" }) }),
    );
    expect(open).not.toHaveBeenCalled();
  });
});
