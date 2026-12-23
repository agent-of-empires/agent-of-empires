// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type { McpToggleRow } from "../../lib/api";
import type { McpToggleScope } from "../../hooks/useMcpToggles";
import { McpToggles } from "../McpToggles";

const server = setupServer();
beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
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

function serve(rows: () => McpToggleRow[]) {
  const recorded: Recorded = { queries: [], writes: [] };
  server.use(
    http.get("/api/mcp/toggles", ({ request }) => {
      recorded.queries.push(new URL(request.url).searchParams);
      return HttpResponse.json({ rows: rows(), plugins: [] });
    }),
    http.put("/api/mcp/toggles/:layer", async ({ params, request }) => {
      recorded.writes.push({ layer: String(params.layer), body: await request.json() });
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return recorded;
}

const rowOf = (key: string) => screen.findByTestId(`mcp-toggle-${key}`);

describe("McpToggles", () => {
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

  it("writes tool and group switches for the listed server", async () => {
    const recorded = serve(() => [row({ key: "docs" })]);
    const off = { enabled: false, decided_by: "session", own: false };
    const on = { enabled: true, decided_by: "default", own: null };
    const listings: unknown[] = [];
    server.use(
      http.post("/api/mcp/tools", async ({ request }) => {
        listings.push(((await request.json()) as { known?: unknown }).known);
        const tools = [{ name: "search", read_only: true, ...off }];
        return HttpResponse.json({ read: on, write: on, tools, error: null });
      }),
    );
    render(<McpToggles scope={{ layer: "session", session: "s-1" }} />);

    fireEvent.click(within(await rowOf("docs")).getByRole("button", { name: "Tools of docs" }));
    const tool = await screen.findByRole("group", { name: "search of docs at this layer" });
    fireEvent.click(within(tool).getByRole("button", { name: "Inherit" }));
    const group = screen.getByRole("group", { name: "write tools of docs at this layer" });
    await waitFor(() =>
      expect(within(group).getByRole("button", { name: "Off" })).toHaveProperty("ariaDisabled", "false"),
    );
    fireEvent.click(within(group).getByRole("button", { name: "Off" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(2));

    expect(recorded.writes.map((write) => write.body)).toEqual([
      { key: "docs", enabled: null, session: "s-1", tool: "search" },
      { key: "docs", enabled: false, session: "s-1", group: "write" },
    ]);
    // Only opening the list may start the server.
    await waitFor(() => expect(listings).toHaveLength(3));
    expect(listings.slice(1)).toEqual([[{ name: "search", read_only: true }], [{ name: "search", read_only: true }]]);
  });

  it("removes a stored key that only has tool switches", async () => {
    const recorded = serve(() => [row({ key: "gone", unknown: true, own_tool_switches: true })]);
    render(<McpToggles scope={{ layer: "global" }} />);

    fireEvent.click(within(await rowOf("gone")).getByRole("button", { name: "Remove gone" }));
    await waitFor(() => expect(recorded.writes).toHaveLength(1));

    expect(recorded.writes[0]!.body).toEqual({ key: "gone", enabled: null, clear_tools: true });
  });

  it("is read-only without controls", async () => {
    serve(() => [row({ key: "docs", enabled: false, decided_by: "global" })]);
    render(<McpToggles scope={{ layer: "global" }} readOnly />);

    const docs = await rowOf("docs");
    expect(docs.textContent).toContain("Off, set here");
    expect(within(docs).queryByRole("button")).toBeNull();
  });
});
