// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { McpServersResponse, McpServerView, McpToggleRow } from "../../lib/api";
import { installFetchErrorToasts } from "../../lib/fetchInterceptor";
import { ElevationPrompt } from "../ElevationPrompt";
import { McpServers } from "../McpServers";

const server = setupServer();
beforeAll(() => {
  installFetchErrorToasts();
  server.listen({ onUnhandledRequest: "error" });
});
afterAll(() => server.close());
afterEach(() => {
  cleanup();
  server.resetHandlers();
});

function toggle(overrides: Partial<McpToggleRow> & { key: string }): McpToggleRow {
  return {
    plugin_id: null,
    enabled: true,
    decided_by: "default",
    shadowed_by: null,
    unknown: false,
    plugin_status: null,
    ...overrides,
  };
}

const stdio = (name: string, provenance: string): McpServerView => ({
  name,
  transport: "stdio",
  command: name,
  provenance,
});

function serve({
  servers,
  rows,
  globalRows,
}: {
  servers: Partial<McpServersResponse>;
  rows: McpToggleRow[];
  globalRows?: McpToggleRow[];
}) {
  const recorded = {
    serverReads: 0,
    toggleReads: 0,
    writes: [] as { layer: string; body: unknown }[],
  };
  server.use(
    http.get("/api/mcp/servers", () => {
      recorded.serverReads += 1;
      return HttpResponse.json({
        agent: "claude",
        effective: [],
        keptOnRemoval: [],
        disabled: [],
        conflicts: [],
        driftPaused: false,
        nativeStore: "/h/.claude.json",
        ...servers,
      });
    }),
    http.get("/api/mcp/toggles", ({ request }) => {
      recorded.toggleReads += 1;
      const scoped = new URL(request.url).searchParams.has("profile");
      return HttpResponse.json({
        rows: globalRows && !scoped ? globalRows : rows,
        plugins: [],
        layers_unreadable: false,
      });
    }),
    http.put("/api/mcp/toggles/:layer", async ({ params, request }) => {
      recorded.writes.push({ layer: String(params.layer), body: await request.json() });
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return recorded;
}

async function serverRow(name: string) {
  const label = await screen.findByText(name, { selector: "span" });
  return label.closest("[data-testid='mcp-server-row']") as HTMLElement;
}

const choices = (row: HTMLElement, name: string) => within(row).queryByRole("group", { name: `${name} at this layer` });

describe("McpServers inline default toggle", () => {
  it.each<[string, McpToggleRow, boolean | null]>([
    ["Off", toggle({ key: "fs" }), false],
    ["On", toggle({ key: "fs" }), true],
    ["Inherit", toggle({ key: "fs", enabled: false, decided_by: "global" }), null],
  ])("%s writes the global layer and reloads servers and toggles", async (button, row, enabled) => {
    const recorded = serve({
      servers: row.enabled ? { effective: [stdio("fs", "global")] } : { disabled: [stdio("fs", "global")] },
      rows: [row],
    });
    render(<McpServers />);
    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());

    fireEvent.click(within(choices(fs, "fs")!).getByRole("button", { name: button }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    expect(recorded.writes[0]).toEqual({ layer: "global", body: { key: "fs", enabled } });
    await waitFor(() => expect(recorded.serverReads).toBe(2));
    await waitFor(() => expect(recorded.toggleReads).toBe(2));
  });

  it("shows the state without controls when read-only", async () => {
    serve({
      servers: { disabled: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs", enabled: false, decided_by: "global" })],
    });
    render(<McpServers readOnly />);

    const fs = await serverRow("fs");
    await waitFor(() => expect(fs.textContent).toContain("Off, set here"));
    expect(within(fs).queryByRole("button")).toBeNull();
  });

  it("asks for the passphrase on a 403 and applies the same pick once it is allowed", async () => {
    let allowed = false;
    const recorded = serve({ servers: { effective: [stdio("fs", "global")] }, rows: [toggle({ key: "fs" })] });
    server.use(
      http.put("/api/mcp/toggles/:layer", async ({ params, request }) => {
        if (!allowed) return HttpResponse.json({ error: "elevation_required", message: "elevate" }, { status: 403 });
        recorded.writes.push({ layer: String(params.layer), body: await request.json() });
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(
      <>
        <McpServers />
        <ElevationPrompt />
      </>,
    );
    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());

    fireEvent.click(within(choices(fs, "fs")!).getByRole("button", { name: "Off" }));
    expect(await screen.findByRole("dialog", { name: "Confirm passphrase" })).toBeTruthy();
    expect(await screen.findByText("Confirm your passphrase, then pick again.")).toBeTruthy();
    expect(recorded.writes).toHaveLength(0);

    allowed = true;
    const reads = recorded.serverReads;
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());
    fireEvent.click(within(choices(fs, "fs")!).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(recorded.writes).toEqual([{ layer: "global", body: { key: "fs", enabled: false } }]));
    await waitFor(() => expect(recorded.serverReads).toBeGreaterThan(reads));
  });

  it("keeps the stored global choice editable when a profile decides the row", async () => {
    const recorded = serve({
      servers: { profile: "work", disabled: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs", enabled: true, decided_by: "profile" })],
      globalRows: [toggle({ key: "fs", enabled: false, decided_by: "global" })],
    });
    render(<McpServers />);

    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());
    await waitFor(() => expect(fs.textContent).toContain("On, from profile"));
    const group = choices(fs, "fs")!;
    await waitFor(() =>
      expect(within(group).getByRole("button", { name: "Off" }).getAttribute("aria-pressed")).toBe("true"),
    );

    fireEvent.click(within(group).getByRole("button", { name: "Inherit" }));
    await waitFor(() => expect(recorded.writes).toEqual([{ layer: "global", body: { key: "fs", enabled: null } }]));
  });

  it("drops the choices and offers a retry when the refresh after a write fails", async () => {
    let failing = false;
    const recorded = serve({ servers: { effective: [stdio("fs", "global")] }, rows: [toggle({ key: "fs" })] });
    server.use(
      http.get("/api/mcp/toggles", () =>
        failing
          ? new HttpResponse(null, { status: 500 })
          : HttpResponse.json({ rows: [toggle({ key: "fs" })], plugins: [], layers_unreadable: false }),
      ),
    );
    render(<McpServers />);
    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());

    failing = true;
    fireEvent.click(within(choices(fs, "fs")!).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    const alert = await screen.findByTestId("mcp-toggles-failed");
    await waitFor(() => expect(choices(fs, "fs")).toBeNull());

    failing = false;
    fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());
    expect(screen.queryByTestId("mcp-toggles-failed")).toBeNull();
  });
});
