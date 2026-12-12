// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { McpServersResponse, McpServerView, McpToggleList, McpToggleRow } from "../../lib/api";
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
  plugins = [],
  layersUnreadable = false,
}: {
  servers: Partial<McpServersResponse>;
  rows: McpToggleRow[];
  globalRows?: McpToggleRow[];
  layersUnreadable?: boolean;
  plugins?: McpToggleList["plugins"];
}) {
  const recorded = {
    serverReads: 0,
    toggleReads: 0,
    toggleQueries: [] as string[],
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
        ...servers,
      });
    }),
    http.get("/api/mcp/toggles", ({ request }) => {
      recorded.toggleReads += 1;
      recorded.toggleQueries.push(new URL(request.url).search);
      const scoped = new URL(request.url).searchParams.has("profile");
      return HttpResponse.json({
        rows: globalRows && !scoped ? globalRows : rows,
        plugins,
        layers_unreadable: layersUnreadable,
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
  it("puts the control on own servers only and repeats none of them below", async () => {
    serve({
      servers: {
        effective: [
          stdio("fs", "global"),
          stdio("work", "profile:work"),
          stdio("native", "agent-native:claude"),
          stdio("repo", "project-local"),
        ],
      },
      rows: [toggle({ key: "fs" }), toggle({ key: "work" })],
    });
    render(<McpServers />);

    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());
    expect(fs.textContent).toContain("On, by default");
    expect(choices(await serverRow("work"), "work")).not.toBeNull();
    expect(choices(await serverRow("native"), "native")).toBeNull();
    expect(choices(await serverRow("repo"), "repo")).toBeNull();
    expect(screen.queryByTestId("mcp-toggles-unlisted")).toBeNull();
    expect(screen.queryByTestId("mcp-toggle-fs")).toBeNull();
  });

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

  it("notes a switched-off server another layer still supplies", async () => {
    serve({
      servers: { effective: [stdio("docs", "agent-native:claude")], disabled: [stdio("docs", "global")] },
      rows: [toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })],
    });
    render(<McpServers />);

    const rows = await screen.findAllByTestId("mcp-server-row");
    await waitFor(() => expect(rows.find((r) => choices(r, "docs"))).toBeTruthy());
    const off = rows.find((r) => choices(r, "docs"))!;
    expect(within(off).getByText("Off", { selector: ":not(button)" })).toBeTruthy();
    expect(off.textContent).toContain("Off here, same name still comes from agent-native:claude");
    expect(rows.filter((r) => choices(r, "docs"))).toHaveLength(1);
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

  it("lists plugin servers, unknown keys and silent plugins below, and nothing listed above", async () => {
    const recorded = serve({
      servers: { effective: [stdio("fs", "global")] },
      rows: [
        toggle({ key: "fs" }),
        toggle({ key: "aoe", builtin: true }),
        toggle({ key: "plugin:acme.tools/search", plugin_id: "acme.tools", plugin_status: "offered" }),
        toggle({ key: "gone", enabled: false, decided_by: "global", unknown: true }),
      ],
      plugins: [
        { plugin_id: "acme.tools", status: "offered" },
        { plugin_id: "acme.idle", status: "not_running" },
      ],
    });
    render(<McpServers />);

    const unlisted = await screen.findByTestId("mcp-toggles-unlisted");
    expect(within(unlisted).getByRole("heading", { name: "Built-in, plugin and unknown servers" })).toBeTruthy();
    expect(within(unlisted).getByTestId("mcp-toggle-aoe").textContent).toContain("Built-in aoe server");
    expect(within(unlisted).getByTestId("mcp-toggle-plugin:acme.tools/search").textContent).toContain(
      "from plugin acme.tools",
    );
    expect(within(unlisted).getByTestId("mcp-toggle-plugins").textContent).toContain("acme.idle: plugin not running");
    expect(within(unlisted).queryByTestId("mcp-toggle-fs")).toBeNull();

    fireEvent.click(within(unlisted).getByRole("button", { name: "Remove gone" }));
    await waitFor(() => expect(recorded.writes).toEqual([{ layer: "global", body: { key: "gone", enabled: null } }]));
    await waitFor(() => expect(recorded.serverReads).toBe(2));
    await waitFor(() => expect(recorded.toggleReads).toBe(2));
  });

  it("reloads the toggles after a server is deleted so its row does not move below", async () => {
    const recorded = serve({ servers: { effective: [stdio("fs", "global")] }, rows: [toggle({ key: "fs" })] });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(true);
    render(<McpServers />);
    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());

    server.use(
      http.delete("/api/mcp/servers/:name", () => new HttpResponse(null, { status: 204 })),
      http.get("/api/mcp/toggles", () => {
        recorded.toggleReads += 1;
        return HttpResponse.json({ rows: [], plugins: [] });
      }),
      http.get("/api/mcp/servers", () =>
        HttpResponse.json({
          agent: "claude",
          effective: [],
          keptOnRemoval: [],
          disabled: [],
          conflicts: [],
          driftPaused: false,
        }),
      ),
    );
    expect(recorded.toggleReads).toBe(1);
    fireEvent.click(within(fs).getByRole("button", { name: "delete fs" }));

    expect(await screen.findByText("No servers forwarded.")).toBeTruthy();
    await waitFor(() => expect(recorded.toggleReads).toBe(2));
    expect(screen.queryByTestId("mcp-toggles-unlisted")).toBeNull();
    confirm.mockRestore();
  });

  it("keeps the section for silent plugins alone", async () => {
    serve({
      servers: { effective: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs" })],
      plugins: [{ plugin_id: "acme.quiet", status: "no_answer" }],
    });
    render(<McpServers />);

    const unlisted = await screen.findByTestId("mcp-toggles-unlisted");
    expect(unlisted.textContent).toContain("acme.quiet: no answer from plugin");
    expect(within(unlisted).queryByTestId("mcp-toggle-fs")).toBeNull();
  });

  it("reads the served profile so the control agrees with the Off badge, and still writes the global layer", async () => {
    const recorded = serve({
      servers: { profile: "work", disabled: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs", enabled: false, decided_by: "profile" })],
    });
    render(<McpServers />);

    const fs = await serverRow("fs");
    await waitFor(() => expect(choices(fs, "fs")).not.toBeNull());
    await waitFor(() => expect(fs.textContent).toContain("Off, from profile"));
    await waitFor(() => expect(recorded.toggleQueries).toContain("?profile=work"));

    fireEvent.click(within(choices(fs, "fs")!).getByRole("button", { name: "On" }));
    await waitFor(() => expect(recorded.writes).toEqual([{ layer: "global", body: { key: "fs", enabled: true } }]));
  });

  it("keeps rows that match no listed plugin or unknown key out of the lower section", async () => {
    serve({
      servers: { profile: "work", effective: [stdio("repo", "project-local")] },
      rows: [toggle({ key: "repo" }), toggle({ key: "elsewhere" })],
    });
    render(<McpServers />);

    await serverRow("repo");
    await waitFor(() => expect(screen.queryByTestId("mcp-toggles-unlisted")).toBeNull());
    expect(screen.queryByTestId("mcp-toggle-repo")).toBeNull();
    expect(screen.queryByTestId("mcp-toggle-elsewhere")).toBeNull();
  });

  it("shows the list error inline and still renders the unlisted toggles", async () => {
    serve({
      servers: {},
      rows: [toggle({ key: "plugin:acme.tools/search", plugin_id: "acme.tools", plugin_status: "offered" })],
    });
    server.use(http.get("/api/mcp/servers", () => new HttpResponse(null, { status: 500 })));
    render(<McpServers />);

    expect(await screen.findByText("Could not load MCP servers")).toBeTruthy();
    const unlisted = await screen.findByTestId("mcp-toggles-unlisted");
    expect(within(unlisted).getByTestId("mcp-toggle-plugin:acme.tools/search")).toBeTruthy();
  });

  it("applies only the newest servers response", async () => {
    let reads = 0;
    let release: () => void = () => {};
    const gate = new Promise<void>((resolve) => (release = resolve));
    const base = { agent: "claude", keptOnRemoval: [], conflicts: [], driftPaused: false };
    const both = { ...base, effective: [stdio("a", "global"), stdio("b", "global")], disabled: [] };
    serve({ servers: {}, rows: [toggle({ key: "a" }), toggle({ key: "b" })] });
    server.use(
      http.get("/api/mcp/servers", async () => {
        reads += 1;
        if (reads === 2) {
          await gate;
          return HttpResponse.json(both);
        }
        if (reads === 3) {
          return HttpResponse.json({ ...base, effective: [], disabled: [stdio("a", "global"), stdio("b", "global")] });
        }
        return HttpResponse.json(both);
      }),
    );
    let handledStale = 0;
    const realJson = Response.prototype.json;
    const json = vi.spyOn(Response.prototype, "json").mockImplementation(async function (this: Response) {
      const body = await realJson.call(this);
      if (Array.isArray(body?.effective) && body.effective.length === 2) handledStale += 1;
      return body;
    });
    render(<McpServers />);

    const a = await serverRow("a");
    const b = await serverRow("b");
    await waitFor(() => expect(choices(a, "a")).not.toBeNull());
    fireEvent.click(within(choices(a, "a")!).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(reads).toBe(2));
    fireEvent.click(within(choices(b, "b")!).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(reads).toBe(3));
    const badges = () => screen.queryAllByText("Off", { selector: "span" }).length;
    await waitFor(() => expect(badges()).toBe(2));

    const settled = handledStale;
    release();
    await gate;
    await waitFor(() => expect(handledStale).toBe(settled + 1));
    await act(async () => {});
    expect(badges()).toBe(2);
    json.mockRestore();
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

  it("locks the global choices and offers a retry when the separate global read fails", async () => {
    let globalFails = true;
    serve({
      servers: { profile: "work", disabled: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs", enabled: true, decided_by: "profile" })],
    });
    const scopedRows = [toggle({ key: "fs", enabled: true, decided_by: "profile" })];
    const globalRows = [toggle({ key: "fs", enabled: false, decided_by: "global" })];
    server.use(
      http.get("/api/mcp/toggles", ({ request }) => {
        if (new URL(request.url).searchParams.has("profile")) {
          return HttpResponse.json({ rows: scopedRows, plugins: [], layers_unreadable: false });
        }
        return globalFails
          ? new HttpResponse(null, { status: 500 })
          : HttpResponse.json({ rows: globalRows, plugins: [], layers_unreadable: false });
      }),
    );
    render(<McpServers />);

    const alert = await screen.findByTestId("mcp-own-toggles-failed");
    const fs = await serverRow("fs");
    const locked = choices(fs, "fs")!;
    expect(within(locked).getByRole("button", { name: "Inherit" }).hasAttribute("disabled")).toBe(true);

    globalFails = false;
    fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
    await waitFor(() =>
      expect(within(choices(fs, "fs")!).getByRole("button", { name: "Off" }).getAttribute("aria-pressed")).toBe("true"),
    );
    expect(within(choices(fs, "fs")!).getByRole("button", { name: "Inherit" }).hasAttribute("disabled")).toBe(false);
    expect(screen.queryByTestId("mcp-own-toggles-failed")).toBeNull();
  });

  it("says when a toggle layer could not be read", async () => {
    serve({
      servers: { effective: [stdio("fs", "global")] },
      rows: [toggle({ key: "fs", enabled: false })],
      layersUnreadable: true,
    });
    render(<McpServers />);

    expect((await screen.findByTestId("mcp-toggles-unreadable")).textContent).toContain("stay off");
  });

  it("shows the toggle failure and its retry when the server list itself failed to load", async () => {
    let toggleFails = true;
    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", () => new HttpResponse(null, { status: 500 })),
      http.get("/api/mcp/toggles", () =>
        toggleFails
          ? new HttpResponse(null, { status: 500 })
          : HttpResponse.json({ rows: [], plugins: [], layers_unreadable: true }),
      ),
    );
    render(<McpServers />);

    const alert = await screen.findByTestId("mcp-toggles-failed");
    toggleFails = false;
    fireEvent.click(within(alert).getByRole("button", { name: "Retry" }));
    expect(await screen.findByTestId("mcp-toggles-unreadable")).toBeTruthy();
    expect(screen.queryByTestId("mcp-toggles-failed")).toBeNull();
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

  it.each<{
    label: string;
    initialEffective: McpServerView[];
    initialDisabled: McpServerView[];
    initialRow: McpToggleRow;
    button: "Off" | "On";
    nextEffective: McpServerView[];
    nextDisabled: McpServerView[];
    nextRow: McpToggleRow;
  }>([
    {
      label: "On to Off when a same-named native server becomes effective",
      initialEffective: [stdio("docs", "global")],
      initialDisabled: [],
      initialRow: toggle({ key: "docs" }),
      button: "Off",
      nextEffective: [stdio("docs", "agent-native:claude")],
      nextDisabled: [stdio("docs", "global")],
      nextRow: toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" }),
    },
    {
      label: "Off to On when a same-named native server is shadowed again",
      initialEffective: [stdio("docs", "agent-native:claude")],
      initialDisabled: [stdio("docs", "global")],
      initialRow: toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" }),
      button: "On",
      nextEffective: [stdio("docs", "global")],
      nextDisabled: [],
      nextRow: toggle({ key: "docs", enabled: true, decided_by: "global" }),
    },
  ])(
    "restores focus to the managed row choice from $label",
    async ({ initialEffective, initialDisabled, initialRow, button, nextEffective, nextDisabled, nextRow }) => {
      let toggled = false;
      serve({ servers: {}, rows: [] });
      server.use(
        http.get("/api/mcp/servers", () =>
          HttpResponse.json({
            agent: "claude",
            effective: toggled ? nextEffective : initialEffective,
            keptOnRemoval: [],
            disabled: toggled ? nextDisabled : initialDisabled,
            conflicts: [],
            driftPaused: false,
          }),
        ),
        http.get("/api/mcp/toggles", () =>
          HttpResponse.json({
            rows: [toggled ? nextRow : initialRow],
            plugins: [],
            layers_unreadable: false,
          }),
        ),
        http.put("/api/mcp/toggles/:layer", () => {
          toggled = true;
          return new HttpResponse(null, { status: 204 });
        }),
      );
      render(<McpServers />);

      const managedRow = () => screen.getAllByTestId("mcp-server-row").find((row) => choices(row, "docs") !== null);
      await waitFor(() => expect(managedRow()).toBeTruthy());

      const target = within(choices(managedRow()!, "docs")!).getByRole("button", { name: button });
      target.focus();
      expect(document.activeElement).toBe(target);
      fireEvent.click(target);

      await waitFor(() => {
        const row = managedRow();
        expect(row).toBeTruthy();
        const pressed = within(choices(row!, "docs")!).getByRole("button", { name: button });
        expect(pressed.getAttribute("aria-pressed")).toBe("true");
        expect(document.activeElement).toBe(pressed);
      });
    },
  );

  it("does not steal focus when the user moves focus before the toggled rows refresh", async () => {
    let toggled = false;
    let serverReads = 0;
    let releaseServers: () => void = () => {};
    const serversGate = new Promise<void>((resolve) => (releaseServers = resolve));
    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", async () => {
        serverReads += 1;
        if (serverReads === 2) await serversGate;
        return HttpResponse.json({
          agent: "claude",
          effective: toggled ? [stdio("docs", "agent-native:claude")] : [stdio("docs", "global")],
          keptOnRemoval: [],
          disabled: toggled ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        });
      }),
      http.get("/api/mcp/toggles", () =>
        HttpResponse.json({
          rows: [
            toggled
              ? toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })
              : toggle({ key: "docs" }),
          ],
          plugins: [],
          layers_unreadable: false,
        }),
      ),
      http.put("/api/mcp/toggles/:layer", () => {
        toggled = true;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(<McpServers />);

    const docs = await serverRow("docs");
    await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());

    const off = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
    off.focus();
    fireEvent.click(off);
    await waitFor(() => expect(serverReads).toBe(2));

    const addButton = screen.getByRole("button", { name: "Add server" });
    addButton.focus();
    expect(document.activeElement).toBe(addButton);

    releaseServers();
    await waitFor(() => {
      const rows = screen.getAllByTestId("mcp-server-row");
      expect(rows).toHaveLength(2);
      const managed = rows.find((row) => choices(row, "docs") !== null);
      expect(managed).toBeTruthy();
      expect(within(choices(managed!, "docs")!).getByRole("button", { name: "Off" }).getAttribute("aria-pressed")).toBe(
        "true",
      );
    });
    expect(document.activeElement).toBe(addButton);
  });

  it("waits for the refreshed toggle list when servers commit first", async () => {
    let toggled = false;
    let toggleReads = 0;
    let releaseToggles: () => void = () => {};
    const togglesGate = new Promise<void>((resolve) => (releaseToggles = resolve));
    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", () =>
        HttpResponse.json({
          agent: "claude",
          effective: toggled ? [stdio("docs", "agent-native:claude")] : [stdio("docs", "global")],
          keptOnRemoval: [],
          disabled: toggled ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        }),
      ),
      http.get("/api/mcp/toggles", async () => {
        toggleReads += 1;
        if (toggleReads === 2) await togglesGate;
        return HttpResponse.json({
          rows: [
            toggled
              ? toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })
              : toggle({ key: "docs" }),
          ],
          plugins: [],
          layers_unreadable: false,
        });
      }),
      http.put("/api/mcp/toggles/:layer", () => {
        toggled = true;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(<McpServers />);

    const docs = await serverRow("docs");
    await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());

    const off = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
    off.focus();
    fireEvent.click(off);

    await waitFor(() => {
      expect(toggleReads).toBe(2);
      const rows = screen.getAllByTestId("mcp-server-row");
      expect(rows).toHaveLength(2);
      const managed = rows.find((row) => choices(row, "docs") !== null);
      expect(managed).toBeTruthy();
      expect(
        within(choices(managed!, "docs")!).getByRole("button", { name: "Inherit" }).getAttribute("aria-pressed"),
      ).toBe("true");
    });
    expect(document.activeElement).toBe(document.body);

    releaseToggles();
    await waitFor(() => {
      const managed = screen.getAllByTestId("mcp-server-row").find((row) => choices(row, "docs") !== null);
      expect(managed).toBeTruthy();
      const pressed = within(choices(managed!, "docs")!).getByRole("button", { name: "Off" });
      expect(pressed.getAttribute("aria-pressed")).toBe("true");
      expect(document.activeElement).toBe(pressed);
    });
  });

  it("does not restore focus after the user moves to another row that remounts on refresh", async () => {
    let toggled = false;
    let serverReads = 0;
    let releaseServers: () => void = () => {};
    const serversGate = new Promise<void>((resolve) => (releaseServers = resolve));
    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", async () => {
        serverReads += 1;
        if (serverReads === 2) await serversGate;
        return HttpResponse.json({
          agent: "claude",
          effective: toggled
            ? [stdio("docs", "agent-native:claude"), stdio("other", "global")]
            : [stdio("docs", "global"), stdio("other", "global")],
          keptOnRemoval: [],
          disabled: toggled ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        });
      }),
      http.get("/api/mcp/toggles", () =>
        HttpResponse.json({
          rows: [
            toggled
              ? toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })
              : toggle({ key: "docs" }),
            toggle({ key: "other" }),
          ],
          plugins: [],
          layers_unreadable: false,
        }),
      ),
      http.put("/api/mcp/toggles/:layer", () => {
        toggled = true;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(<McpServers />);

    const docs = await serverRow("docs");
    const other = await serverRow("other");
    await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());
    await waitFor(() => expect(choices(other, "other")).not.toBeNull());

    const docsOff = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
    docsOff.focus();
    fireEvent.click(docsOff);
    await waitFor(() => expect(serverReads).toBe(2));

    const otherOff = within(choices(other, "other")!).getByRole("button", { name: "Off" });
    await waitFor(() => expect(otherOff.hasAttribute("disabled")).toBe(false));
    otherOff.focus();
    expect(document.activeElement).toBe(otherOff);

    releaseServers();
    await waitFor(() => {
      const rows = screen.getAllByTestId("mcp-server-row");
      expect(rows).toHaveLength(3);
      const managed = rows.find((row) => choices(row, "docs") !== null);
      expect(managed).toBeTruthy();
      expect(within(choices(managed!, "docs")!).getByRole("button", { name: "Off" }).getAttribute("aria-pressed")).toBe(
        "true",
      );
    });
    expect(otherOff.isConnected).toBe(false);
    const managed = screen.getAllByTestId("mcp-server-row").find((row) => choices(row, "docs") !== null)!;
    const remountedDocsOff = within(choices(managed, "docs")!).getByRole("button", { name: "Off" });
    expect(document.activeElement).not.toBe(remountedDocsOff);
  });

  it("ignores a settle-poll reload that lands while the toggle write is in flight", async () => {
    let toggled = false;
    let serverReads = 0;
    let toggleReads = 0;
    let putStarted = false;
    let releasePut: () => void = () => {};
    const putGate = new Promise<void>((resolve) => (releasePut = resolve));
    let releaseToggleServers: () => void = () => {};
    const toggleServersGate = new Promise<void>((resolve) => (releaseToggleServers = resolve));
    const pendingDocs = (): McpServerView => ({
      ...stdio("docs", "global"),
      loginAction: "check_login",
      loginSupport: "unknown",
      loginSupportReason: "pending",
    });

    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", async () => {
        serverReads += 1;
        if (serverReads === 3) await toggleServersGate;
        return HttpResponse.json({
          agent: "claude",
          effective: toggled
            ? [stdio("docs", "agent-native:claude")]
            : serverReads === 1
              ? [pendingDocs()]
              : [stdio("docs", "global"), stdio("polled", "global")],
          keptOnRemoval: [],
          disabled: toggled ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        });
      }),
      http.get("/api/mcp/toggles", () => {
        toggleReads += 1;
        return HttpResponse.json({
          rows: toggled
            ? [toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })]
            : toggleReads === 1
              ? [toggle({ key: "docs" })]
              : [toggle({ key: "docs" }), toggle({ key: "polled" })],
          plugins: [],
          layers_unreadable: false,
        });
      }),
      http.put("/api/mcp/toggles/:layer", async () => {
        putStarted = true;
        await putGate;
        toggled = true;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(<McpServers />);

    const docs = await serverRow("docs");
    await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());

    const off = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
    off.focus();
    fireEvent.click(off);

    await waitFor(
      () => {
        expect(putStarted).toBe(true);
        expect(serverReads).toBe(2);
        expect(toggleReads).toBe(2);
        const polled = screen.getAllByTestId("mcp-server-row").find((row) => choices(row, "polled") !== null);
        expect(polled).toBeTruthy();
      },
      { timeout: 4000 },
    );

    releasePut();
    await waitFor(() => {
      expect(serverReads).toBe(3);
      expect(toggleReads).toBe(3);
    });

    releaseToggleServers();
    await waitFor(() => {
      const rows = screen.getAllByTestId("mcp-server-row");
      expect(rows).toHaveLength(2);
      const managed = rows.find((row) => choices(row, "docs") !== null);
      expect(managed).toBeTruthy();
      const pressed = within(choices(managed!, "docs")!).getByRole("button", { name: "Off" });
      expect(pressed.getAttribute("aria-pressed")).toBe("true");
      expect(document.activeElement).toBe(pressed);
    });
  });

  it("clears pending focus restore when the post-toggle server refresh fails", async () => {
    let toggled = false;
    let serverReads = 0;
    const pendingDocs = (): McpServerView => ({
      ...stdio("docs", "global"),
      loginAction: "check_login",
      loginSupport: "unknown",
      loginSupportReason: "pending",
    });

    serve({ servers: {}, rows: [] });
    server.use(
      http.get("/api/mcp/servers", () => {
        serverReads += 1;
        if (serverReads === 2) {
          return new HttpResponse(null, { status: 500 });
        }
        return HttpResponse.json({
          agent: "claude",
          effective: toggled ? [stdio("docs", "agent-native:claude")] : [pendingDocs()],
          keptOnRemoval: [],
          disabled: toggled ? [stdio("docs", "global")] : [],
          conflicts: [],
          driftPaused: false,
        });
      }),
      http.get("/api/mcp/toggles", () =>
        HttpResponse.json({
          rows: [
            toggled
              ? toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })
              : toggle({ key: "docs" }),
          ],
          plugins: [],
          layers_unreadable: false,
        }),
      ),
      http.put("/api/mcp/toggles/:layer", () => {
        toggled = true;
        return new HttpResponse(null, { status: 204 });
      }),
    );
    render(<McpServers />);

    const docs = await serverRow("docs");
    await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());

    const off = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
    off.focus();
    fireEvent.click(off);

    expect(await screen.findByText("Could not load MCP servers")).toBeTruthy();

    await waitFor(
      () => {
        expect(serverReads).toBeGreaterThanOrEqual(3);
        const rows = screen.getAllByTestId("mcp-server-row");
        expect(rows).toHaveLength(2);
        const managed = rows.find((row) => choices(row, "docs") !== null);
        expect(managed).toBeTruthy();
        expect(
          within(choices(managed!, "docs")!).getByRole("button", { name: "Off" }).getAttribute("aria-pressed"),
        ).toBe("true");
      },
      { timeout: 4000 },
    );
    expect(document.activeElement).toBe(document.body);
  });

  it("restores focus when a newer settle-poll refresh supersedes the toggle server refresh", async () => {
    let toggled = false;
    let serverReads = 0;
    let supersededStarted = false;
    let replacementStarted = false;
    let releaseSuperseded: () => void = () => {};
    const supersededGate = new Promise<void>((resolve) => (releaseSuperseded = resolve));
    let releaseReplacement: () => void = () => {};
    const replacementGate = new Promise<void>((resolve) => (releaseReplacement = resolve));
    let markSupersededResolved: () => void = () => {};
    const supersededClientResolved = new Promise<void>((resolve) => (markSupersededResolved = resolve));
    const pendingDocs = (): McpServerView => ({
      ...stdio("docs", "global"),
      loginAction: "check_login",
      loginSupport: "unknown",
      loginSupportReason: "pending",
    });

    const origFetch = globalThis.fetch;
    let clientServerFetches = 0;
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockImplementation((input, init) => {
      const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
      const promise = origFetch(input, init);
      if (url.includes("/api/mcp/servers")) {
        clientServerFetches += 1;
        if (clientServerFetches === 2) {
          void promise.finally(() => markSupersededResolved());
        }
      }
      return promise;
    });

    try {
      serve({ servers: {}, rows: [] });
      server.use(
        http.get("/api/mcp/servers", async () => {
          serverReads += 1;
          const read = serverReads;
          if (read === 2) {
            supersededStarted = true;
            await supersededGate;
            return HttpResponse.json({
              agent: "claude",
              effective: [stdio("docs", "agent-native:claude"), stdio("stale", "global")],
              keptOnRemoval: [],
              disabled: [stdio("docs", "global")],
              conflicts: [],
              driftPaused: false,
            });
          }
          if (read === 3) {
            replacementStarted = true;
            await replacementGate;
          }
          return HttpResponse.json({
            agent: "claude",
            effective: toggled ? [stdio("docs", "agent-native:claude")] : [pendingDocs()],
            keptOnRemoval: [],
            disabled: toggled ? [stdio("docs", "global")] : [],
            conflicts: [],
            driftPaused: false,
          });
        }),
        http.get("/api/mcp/toggles", () =>
          HttpResponse.json({
            rows: [
              toggled
                ? toggle({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })
                : toggle({ key: "docs" }),
            ],
            plugins: [],
            layers_unreadable: false,
          }),
        ),
        http.put("/api/mcp/toggles/:layer", () => {
          toggled = true;
          return new HttpResponse(null, { status: 204 });
        }),
      );
      render(<McpServers />);

      const docs = await serverRow("docs");
      await waitFor(() => expect(choices(docs, "docs")).not.toBeNull());

      const off = within(choices(docs, "docs")!).getByRole("button", { name: "Off" });
      off.focus();
      fireEvent.click(off);

      await waitFor(
        () => {
          expect(supersededStarted).toBe(true);
          expect(replacementStarted).toBe(true);
        },
        { timeout: 4000 },
      );

      releaseSuperseded();
      await supersededClientResolved;
      await new Promise((resolve) => setTimeout(resolve, 0));

      expect(screen.getAllByTestId("mcp-server-row")).toHaveLength(1);
      expect(screen.queryByText("stale")).toBeNull();

      releaseReplacement();
      await waitFor(() => {
        const rows = screen.getAllByTestId("mcp-server-row");
        expect(rows).toHaveLength(2);
        const managed = rows.find((row) => choices(row, "docs") !== null);
        expect(managed).toBeTruthy();
        const pressed = within(choices(managed!, "docs")!).getByRole("button", { name: "Off" });
        expect(pressed.getAttribute("aria-pressed")).toBe("true");
        expect(document.activeElement).toBe(pressed);
      });
    } finally {
      fetchSpy.mockRestore();
    }
  });
});
