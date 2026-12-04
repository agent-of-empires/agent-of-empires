// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { McpToggleList, McpToggleRow } from "../../lib/api";
import { installFetchErrorToasts } from "../../lib/fetchInterceptor";
import { ElevationPrompt } from "../ElevationPrompt";
import type { McpToggleScope } from "../../hooks/useMcpToggles";
import { McpToggles } from "../McpToggles";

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

function row(overrides: Partial<McpToggleRow> & { key: string }): McpToggleRow {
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

interface Recorded {
  queries: URLSearchParams[];
  writes: { layer: string; body: unknown }[];
}

function serve(
  rows: () => McpToggleRow[],
  write: () => Response = () => new HttpResponse(null, { status: 204 }),
  plugins: McpToggleList["plugins"] = [],
) {
  const recorded: Recorded = { queries: [], writes: [] };
  server.use(
    http.get("/api/mcp/toggles", ({ request }) => {
      recorded.queries.push(new URL(request.url).searchParams);
      return HttpResponse.json({ rows: rows(), plugins });
    }),
    http.put("/api/mcp/toggles/:layer", async ({ params, request }) => {
      recorded.writes.push({ layer: String(params.layer), body: await request.json() });
      return write();
    }),
  );
  return recorded;
}

const rowOf = (key: string) => screen.findByTestId(`mcp-toggle-${key}`);

describe("McpToggles", () => {
  it("shows each server's state at this layer and which layer decided it", async () => {
    serve(() => [
      row({ key: "docs", enabled: false, decided_by: "global" }),
      row({ key: "fs", enabled: true, decided_by: "profile" }),
      row({ key: "web", enabled: true, decided_by: "default" }),
    ]);
    render(<McpToggles scope={{ layer: "profile", profile: "work" }} />);

    const docs = await rowOf("docs");
    expect(within(docs).getByRole("button", { name: "Inherit" }).getAttribute("aria-pressed")).toBe("true");
    expect(docs.textContent).toContain("Off, from global");

    const fs = await rowOf("fs");
    expect(within(fs).getByRole("button", { name: "On" }).getAttribute("aria-pressed")).toBe("true");
    expect(fs.textContent).toContain("On, set here");

    const web = await rowOf("web");
    expect(within(web).getByRole("button", { name: "Inherit" }).getAttribute("aria-pressed")).toBe("true");
    expect(web.textContent).toContain("On, by default");
  });

  it("shows what a layer's own value overrides", async () => {
    serve(() => [
      row({
        key: "docs",
        enabled: true,
        decided_by: "session",
        inherited: { enabled: false, decided_by: "global" },
      }),
      row({ key: "fs", enabled: false, decided_by: "session", inherited: { enabled: true, decided_by: "default" } }),
    ]);
    render(<McpToggles scope={{ layer: "session", session: "s-1" }} />);

    expect((await rowOf("docs")).textContent).toContain("On, set here (inherits Off from global)");
    expect((await rowOf("fs")).textContent).toContain("Off, set here (inherits On by default)");
  });

  it("keeps a stored override resettable while a fail-closed row reads Off", async () => {
    const recorded = serve(() => [
      row({
        key: "docs",
        enabled: false,
        decided_by: "default",
        stored: { enabled: true, decided_by: "profile" },
        inherited: { enabled: false, decided_by: "default" },
      }),
    ]);
    render(<McpToggles scope={{ layer: "profile", profile: "work" }} />);

    const docs = await rowOf("docs");
    expect(docs.textContent).toContain("On, set here");
    expect(docs.textContent).toContain("Not applied: a toggle setting could not be read");
    expect(within(docs).getByRole("button", { name: "On" }).getAttribute("aria-pressed")).toBe("true");
    fireEvent.click(within(docs).getByRole("button", { name: "Inherit" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    expect(recorded.writes[0]).toEqual({
      layer: "profile",
      body: { key: "docs", enabled: null, profile: "work" },
    });
    await waitFor(() => expect(recorded.queries).toHaveLength(2));
  });

  it.each<[McpToggleScope, Record<string, string>, Record<string, unknown>]>([
    [{ layer: "global" }, {}, {}],
    [{ layer: "profile", profile: "work" }, { profile: "work" }, { profile: "work" }],
    [
      { layer: "project", project: "/repo/app", profile: "work" },
      { project: "/repo/app", profile: "work" },
      { project: "/repo/app", profile: "work" },
    ],
    [{ layer: "session", session: "s-1" }, { session: "s-1" }, { session: "s-1" }],
  ])("reads and writes the %o layer", async (scope, query, target) => {
    const recorded = serve(() => [row({ key: "docs" })]);
    render(<McpToggles scope={scope} />);

    fireEvent.click(within(await rowOf("docs")).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));

    expect(Object.fromEntries(recorded.queries[0]!)).toEqual(query);
    expect(recorded.writes[0]).toEqual({ layer: scope.layer, body: { key: "docs", enabled: false, ...target } });
    await waitFor(() => expect(recorded.queries).toHaveLength(2));
  });

  it("resets to inherit with enabled null", async () => {
    const recorded = serve(() => [row({ key: "docs", enabled: false, decided_by: "session" })]);
    render(<McpToggles scope={{ layer: "session", session: "s-1" }} />);

    fireEvent.click(within(await rowOf("docs")).getByRole("button", { name: "Inherit" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    expect(recorded.writes[0]!.body).toEqual({ key: "docs", enabled: null, session: "s-1" });
    await waitFor(() => expect(recorded.queries).toHaveLength(2));
  });

  it("marks plugin servers and their listing state", async () => {
    serve(() => [
      row({ key: "plugin:acme.tools/search", plugin_id: "acme.tools", plugin_status: "offered" }),
      row({ key: "plugin:acme.quiet/docs", plugin_id: "acme.quiet", plugin_status: "no_answer", enabled: false }),
      row({ key: "plugin:acme.idle/docs", plugin_id: "acme.idle", plugin_status: "not_running", enabled: false }),
    ]);
    render(<McpToggles scope={{ layer: "global" }} />);

    expect((await rowOf("plugin:acme.tools/search")).textContent).toContain("from plugin acme.tools");
    const quiet = await rowOf("plugin:acme.quiet/docs");
    expect(quiet.textContent).toContain("No answer from plugin");
    expect(quiet.textContent).toContain("not currently offered");
    expect((await rowOf("plugin:acme.idle/docs")).textContent).toContain("Plugin not running");
  });

  it("labels the built-in aoe server and writes its key", async () => {
    const recorded = serve(() => [row({ key: "aoe", builtin: true })]);
    render(<McpToggles scope={{ layer: "session", session: "s-1" }} />);

    const aoe = await rowOf("aoe");
    expect(aoe.textContent).toContain("Built-in aoe server");
    fireEvent.click(within(aoe).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    expect(recorded.writes[0]!.body).toEqual({ key: "aoe", enabled: false, session: "s-1" });
    await waitFor(() => expect(recorded.queries).toHaveLength(2));
  });

  it("names a plugin that listed no servers", async () => {
    serve(
      () => [row({ key: "plugin:acme.tools/search", plugin_id: "acme.tools", plugin_status: "offered" })],
      undefined,
      [
        { plugin_id: "acme.tools", status: "offered" },
        { plugin_id: "acme.quiet", status: "no_answer" },
        { plugin_id: "acme.idle", status: "not_running" },
      ],
    );
    render(<McpToggles scope={{ layer: "global" }} />);

    const silent = await screen.findByTestId("mcp-toggle-plugins");
    expect(silent.textContent).toContain("acme.quiet: no answer from plugin");
    expect(silent.textContent).toContain("acme.idle: plugin not running");
    expect(silent.textContent).not.toContain("acme.tools");
  });

  it("lists silent plugins even with no servers to toggle", async () => {
    serve(() => [], undefined, [{ plugin_id: "acme.quiet", status: "no_answer" }]);
    render(<McpToggles scope={{ layer: "global" }} />);

    expect((await screen.findByTestId("mcp-toggle-plugins")).textContent).toContain(
      "acme.quiet: no answer from plugin",
    );
  });

  it("offers removal of an unknown key stored at this layer", async () => {
    const recorded = serve(() => [row({ key: "gone", enabled: false, decided_by: "project", unknown: true })]);
    render(<McpToggles scope={{ layer: "project", project: "/repo/app" }} />);

    const gone = await rowOf("gone");
    expect(gone.textContent).toContain("Unknown server");
    fireEvent.click(within(gone).getByRole("button", { name: "Remove gone" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));
    expect(recorded.writes[0]).toEqual({
      layer: "project",
      body: { key: "gone", enabled: null, project: "/repo/app" },
    });
    await waitFor(() => expect(recorded.queries).toHaveLength(2));
  });

  it("notes a name still supplied by a layer the toggle cannot reach", async () => {
    serve(() => [row({ key: "docs", enabled: false, decided_by: "global", shadowed_by: "agent-native:claude" })]);
    render(<McpToggles scope={{ layer: "global" }} />);

    expect((await rowOf("docs")).textContent).toContain("Off here, same name still comes from agent-native:claude");
  });

  it("notes a plugin server that loses a key collision", async () => {
    serve(() => [
      row({ key: "plugin:acme.a/acme_a__docs", plugin_id: "acme.a", plugin_status: "offered", loses_collision: true }),
    ]);
    render(<McpToggles scope={{ layer: "global" }} />);

    expect((await rowOf("plugin:acme.a/acme_a__docs")).textContent).toContain("Loses a key collision");
  });

  it("tells a running Session that changes apply at the next agent start", async () => {
    serve(() => [row({ key: "docs" })]);
    const { rerender } = render(<McpToggles scope={{ layer: "session", session: "s-1", running: true }} />);
    expect(await screen.findByText("Applies at next agent start.")).toBeTruthy();

    rerender(<McpToggles scope={{ layer: "session", session: "s-1", running: false }} />);
    expect(screen.queryByText("Applies at next agent start.")).toBeNull();
  });

  it("asks for the passphrase when the write needs elevation", async () => {
    serve(
      () => [row({ key: "docs" })],
      () => HttpResponse.json({ error: "elevation_required", message: "elevate" }, { status: 403 }),
    );
    render(
      <>
        <McpToggles scope={{ layer: "global" }} />
        <ElevationPrompt />
      </>,
    );

    fireEvent.click(within(await rowOf("docs")).getByRole("button", { name: "Off" }));
    expect(await screen.findByRole("dialog", { name: "Confirm passphrase" })).toBeTruthy();
    expect(await screen.findByText("Confirm your passphrase, then pick again.")).toBeTruthy();
  });

  it("shows the Daemon's refusal message", async () => {
    serve(
      () => [row({ key: "docs" })],
      () => HttpResponse.json({ error: "cityhall_mode", message: "managed by CityHall" }, { status: 403 }),
    );
    render(<McpToggles scope={{ layer: "global" }} />);

    fireEvent.click(within(await rowOf("docs")).getByRole("button", { name: "Off" }));
    expect(await screen.findByText("managed by CityHall")).toBeTruthy();
  });

  it("is read-only without controls", async () => {
    serve(() => [row({ key: "docs", enabled: false, decided_by: "global" })]);
    render(<McpToggles scope={{ layer: "global" }} readOnly />);

    const docs = await rowOf("docs");
    expect(docs.textContent).toContain("Off, set here");
    expect(within(docs).queryByRole("button")).toBeNull();
  });

  it("says when the toggles cannot be read", async () => {
    server.use(http.get("/api/mcp/toggles", () => HttpResponse.json({ error: "x" }, { status: 500 })));
    render(<McpToggles scope={{ layer: "global" }} />);
    expect(await screen.findByTestId("mcp-toggles-failed")).toBeTruthy();
    expect(screen.getByRole("button", { name: "Retry" })).toBeTruthy();
  });

  it("moves focus to the next row after removing an unknown key", async () => {
    let rows = [row({ key: "gone", enabled: false, decided_by: "global", unknown: true }), row({ key: "docs" })];
    serve(
      () => rows,
      () => {
        rows = rows.filter((r) => r.key !== "gone");
        return new HttpResponse(null, { status: 204 });
      },
    );
    render(<McpToggles scope={{ layer: "global" }} />);

    const remove = await screen.findByRole("button", { name: "Remove gone" });
    remove.focus();
    fireEvent.click(remove);

    await waitFor(() => expect(screen.queryByTestId("mcp-toggle-gone")).toBeNull());
    await waitFor(() => expect(document.activeElement).toBe(screen.getByTestId("mcp-toggle-docs")));
  });
});
