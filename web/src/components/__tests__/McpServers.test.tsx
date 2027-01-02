// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/react";

import type { McpMutationResult, McpServerInput, McpServersResponse, McpResolveResult } from "../../lib/api";

const fetchMcpServers = vi.fn<[string?], Promise<McpServersResponse | null>>();
const resolveMcpConflict = vi.fn<[string, string, string, "aoe" | "native", string], Promise<McpResolveResult>>();
const keepMcpServer = vi.fn<[string, string, string], Promise<McpResolveResult>>();
const dropMcpServer = vi.fn<[string, string, string], Promise<McpResolveResult>>();
const createMcpServer = vi.fn<[string, McpServerInput], Promise<McpMutationResult>>();
const updateMcpServer = vi.fn<[string, McpServerInput], Promise<McpMutationResult>>();
const deleteMcpServer = vi.fn<[string], Promise<McpMutationResult>>();

vi.mock("../../lib/api", () => ({
  fetchMcpServers: (agent?: string) => fetchMcpServers(agent),
  resolveMcpConflict: (name: string, agent: string, store: string, winner: "aoe" | "native", fingerprint: string) =>
    resolveMcpConflict(name, agent, store, winner, fingerprint),
  keepMcpServer: (name: string, agent: string, store: string) => keepMcpServer(name, agent, store),
  dropMcpServer: (name: string, agent: string, store: string) => dropMcpServer(name, agent, store),
  createMcpServer: (name: string, input: McpServerInput) => createMcpServer(name, input),
  updateMcpServer: (name: string, input: McpServerInput) => updateMcpServer(name, input),
  deleteMcpServer: (name: string) => deleteMcpServer(name),
  fetchMcpToggles: () => Promise.resolve({ rows: [], plugins: [] }),
  fetchMcpLogins: () => Promise.resolve([]),
}));

// Imported after the mock is registered.
import { McpServers } from "../McpServers";

function response(overrides: Partial<McpServersResponse> = {}): McpServersResponse {
  return {
    agent: "claude",
    effective: [],
    keptOnRemoval: [],
    disabled: [],
    conflicts: [],
    driftPaused: false,
    nativeStore: "/h/.claude.json",
    ...overrides,
  };
}

beforeEach(() => {
  fetchMcpServers.mockReset();
  resolveMcpConflict.mockReset();
  keepMcpServer.mockReset();
  dropMcpServer.mockReset();
  createMcpServer.mockReset();
  updateMcpServer.mockReset();
  deleteMcpServer.mockReset();
});

const CONFLICT = {
  name: "fs",
  agent: "claude",
  previous: "fs (stdio): old",
  current: "fs (stdio): new",
  fingerprint: "fp-123",
};

const SERVER = { name: "docs", transport: "stdio", command: "d", provenance: "global" };

async function openConflictModal() {
  fetchMcpServers.mockResolvedValue(response({ conflicts: [CONFLICT] }));
  render(<McpServers />);
  const resolveBtn = await screen.findByLabelText("resolve fs");
  fireEvent.click(resolveBtn);
  return screen.findByRole("dialog");
}

describe("McpServers conflict resolution", () => {
  it.each([
    ["Keep AoE version", "aoe"],
    ["Accept native", "native"],
  ] as [string, "aoe" | "native"][])(
    "'%s' posts its winner with the fingerprint and reloads",
    async (button, winner) => {
      resolveMcpConflict.mockResolvedValue("applied");
      const dialog = await openConflictModal();
      // After an applied resolution the surface reloads with no conflict.
      fetchMcpServers.mockResolvedValue(response());
      fireEvent.click(within(dialog).getByText(button));
      await waitFor(() =>
        expect(resolveMcpConflict).toHaveBeenCalledWith("fs", "claude", "/h/.claude.json", winner, "fp-123"),
      );
      await waitFor(() => expect(screen.queryByLabelText("resolve fs")).toBeNull());
    },
  );

  it("does not offer to save over a different global server, even a masked one", async () => {
    const conflict = { ...CONFLICT, shadowedBy: "profile:work", globalEntry: "differs" };
    fetchMcpServers.mockResolvedValue(response({ conflicts: [conflict] }));
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("resolve fs"));
    const dialog = await screen.findByRole("dialog");
    expect(within(dialog).getByText(/A global server named "fs" has different settings/)).toBeTruthy();
    expect(within(dialog).queryByText(/saves the old one/)).toBeNull();
    expect((within(dialog).getByText("Keep AoE version") as HTMLButtonElement).disabled).toBe(true);
  });

  it("sends the agent and store the dialog opened with after the list refreshes", async () => {
    // A pending login check makes the surface reload itself.
    const checking = { ...SERVER, loginSupportReason: "pending" };
    fetchMcpServers.mockResolvedValue(response({ conflicts: [CONFLICT], effective: [checking] }));
    resolveMcpConflict.mockResolvedValue("applied");
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("resolve fs"));
    const moved = { ...SERVER, name: "moved" };
    fetchMcpServers.mockResolvedValue(response({ agent: "codex", nativeStore: "/other", effective: [moved] }));
    await screen.findByText("moved", undefined, { timeout: 4000 });
    fireEvent.click(within(screen.getByRole("dialog")).getByText("Accept native"));
    await waitFor(() =>
      expect(resolveMcpConflict).toHaveBeenCalledWith("fs", "claude", "/h/.claude.json", "native", "fp-123"),
    );
  });

  it("keeps the dialog open and says nothing when the passphrase is needed", async () => {
    resolveMcpConflict.mockResolvedValue("elevation");
    const dialog = await openConflictModal();
    const keep = within(dialog).getByText("Keep AoE version") as HTMLButtonElement;
    fireEvent.click(keep);
    await waitFor(() => expect(resolveMcpConflict).toHaveBeenCalled());
    await waitFor(() => expect(keep.disabled).toBe(false));
    expect(screen.queryByText(/changed since this list|Could not/)).toBeNull();
    expect(screen.getByRole("dialog")).toBeTruthy();
  });

  it.each([
    ["stale", /"fs" changed since this list was loaded\. Nothing was applied\./],
    ["error", /Could not resolve "fs"/],
    [{ refused: "A global server named fs already exists." }, /already exists/],
  ] as [McpResolveResult, RegExp][])("a %s result shows its notice", async (result, notice) => {
    resolveMcpConflict.mockResolvedValue(result);
    const dialog = await openConflictModal();
    fireEvent.click(within(dialog).getByText("Keep AoE version"));
    expect(await screen.findByText(notice)).toBeTruthy();
  });
});

describe("McpServers without the agent's own servers", () => {
  it("names the plugin that failed instead of blaming the config", async () => {
    fetchMcpServers.mockResolvedValue(response({ driftPaused: true, nativePluginFailed: "Claude" }));
    render(<McpServers />);
    expect(await screen.findByText(/disable the Claude plugin and enable it again/)).toBeTruthy();
    expect(screen.queryByText(/Drift detection is paused/)).toBeNull();
  });
});

describe("McpServers keep / drop", () => {
  function keptResponse() {
    return response({
      keptOnRemoval: [
        {
          name: "gone",
          transport: "stdio",
          command: "g",
          provenance: "kept-on-removal:claude",
        },
      ],
    });
  }

  it.each([
    ["keep", keepMcpServer],
    ["drop", dropMcpServer],
  ] as [string, typeof keepMcpServer][])("%s applies to the server and reloads on success", async (action, call) => {
    fetchMcpServers.mockResolvedValue(keptResponse());
    call.mockResolvedValue("applied");
    render(<McpServers />);
    const button = await screen.findByLabelText(`${action} gone`);
    fetchMcpServers.mockResolvedValue(response());
    fireEvent.click(button);
    await waitFor(() => expect(call).toHaveBeenCalledWith("gone", "claude", "/h/.claude.json"));
    await waitFor(() => expect(screen.queryByLabelText(`${action} gone`)).toBeNull());
  });

  it.each([
    ["keep", keepMcpServer],
    ["drop", dropMcpServer],
  ] as [string, typeof keepMcpServer][])("a stale %s says so and reloads the list", async (action, call) => {
    fetchMcpServers.mockResolvedValue(keptResponse());
    call.mockResolvedValue("stale");
    render(<McpServers />);
    const button = await screen.findByLabelText(`${action} gone`);
    fetchMcpServers.mockResolvedValue(response());
    fireEvent.click(button);
    expect(await screen.findByText(/"gone" changed since this list was loaded\. Nothing was applied\./)).toBeTruthy();
    await waitFor(() => expect(screen.queryByLabelText(`${action} gone`)).toBeNull());
  });

  it("shows the Daemon's sentence when keep is refused", async () => {
    fetchMcpServers.mockResolvedValue(keptResponse());
    keepMcpServer.mockResolvedValue({ refused: "A global server named gone already exists." });
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("keep gone"));
    expect(await screen.findByText(/already exists/)).toBeTruthy();
  });
});

describe("McpServers add / edit / delete", () => {
  const OWNED = {
    name: "fs",
    transport: "stdio",
    command: "mcp-fs",
    args: ["--root", "."],
    envNames: ["TOKEN"],
    provenance: "global",
  };
  const NATIVE = { name: "native", transport: "stdio", command: "n", provenance: "agent-native:claude" };

  it("offers edit and delete only on global rows, and nothing when read-only", async () => {
    fetchMcpServers.mockResolvedValue(response({ effective: [OWNED, NATIVE] }));
    const { unmount } = render(<McpServers />);
    await screen.findByLabelText("edit fs");
    expect(screen.getByLabelText("delete fs")).toBeTruthy();
    expect(screen.queryByLabelText("edit native")).toBeNull();
    expect(screen.queryByLabelText("delete native")).toBeNull();
    unmount();

    render(<McpServers readOnly />);
    await screen.findByText("fs");
    expect(screen.queryByText("Add server")).toBeNull();
    expect(screen.queryByLabelText("edit fs")).toBeNull();
  });

  it("adds a stdio server with its env value and reloads", async () => {
    fetchMcpServers.mockResolvedValue(response());
    createMcpServer.mockResolvedValue({ ok: true, status: 201 });
    render(<McpServers />);
    fireEvent.click(await screen.findByText("Add server"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "fs" } });
    fireEvent.change(within(dialog).getByLabelText("Command"), { target: { value: "mcp-fs" } });
    fireEvent.click(within(dialog).getByText("Add argument"));
    fireEvent.change(within(dialog).getByLabelText("argument 1"), { target: { value: "--root" } });
    fireEvent.click(within(dialog).getByText("Add argument"));
    fireEvent.change(within(dialog).getByLabelText("argument 2"), { target: { value: "." } });
    fireEvent.click(within(dialog).getByText("Add env"));
    fireEvent.change(within(dialog).getByLabelText("env name 1"), { target: { value: "TOKEN" } });
    fireEvent.change(within(dialog).getByLabelText("env value 1"), { target: { value: "s3cret" } });
    fireEvent.click(within(dialog).getByText("Save"));
    await waitFor(() =>
      expect(createMcpServer).toHaveBeenCalledWith("fs", {
        transport: "stdio",
        command: "mcp-fs",
        args: ["--root", "."],
        env: [{ name: "TOKEN", value: "s3cret" }],
      }),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("adds an http server with its URL and header values", async () => {
    fetchMcpServers.mockResolvedValue(response());
    createMcpServer.mockResolvedValue({ ok: true, status: 201 });
    render(<McpServers />);
    fireEvent.click(await screen.findByText("Add server"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "docs" } });
    fireEvent.change(within(dialog).getByLabelText("Transport"), { target: { value: "http" } });
    fireEvent.change(within(dialog).getByLabelText("URL"), { target: { value: "https://docs.example/mcp" } });
    fireEvent.click(within(dialog).getByText("Add header"));
    fireEvent.change(within(dialog).getByLabelText("header name 1"), { target: { value: "Authorization" } });
    fireEvent.change(within(dialog).getByLabelText("header value 1"), { target: { value: "Bearer token" } });
    fireEvent.click(within(dialog).getByText("Save"));
    await waitFor(() =>
      expect(createMcpServer).toHaveBeenCalledWith("docs", {
        transport: "http",
        url: "https://docs.example/mcp",
        headers: [{ name: "Authorization", value: "Bearer token" }],
      }),
    );
    await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  });

  it("an untouched stored secret is sent without a value; a typed one replaces it; a removed one is omitted", async () => {
    const twoSecrets = { ...OWNED, envNames: ["KEEP", "SWAP", "DROP"] };
    fetchMcpServers.mockResolvedValue(response({ effective: [twoSecrets] }));
    updateMcpServer.mockResolvedValue({ ok: true, status: 200 });
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("edit fs"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.change(within(dialog).getByLabelText("env value 2"), { target: { value: "new" } });
    fireEvent.click(within(dialog).getByLabelText("remove env 3"));
    fireEvent.click(within(dialog).getByText("Save"));
    await waitFor(() =>
      expect(updateMcpServer).toHaveBeenCalledWith("fs", {
        transport: "stdio",
        command: "mcp-fs",
        args: ["--root", "."],
        env: [{ name: "KEEP" }, { name: "SWAP", value: "new" }],
      }),
    );
  });

  it("saves empty and multiline arguments unchanged", async () => {
    const args = ["--label", "", "--root", ".", "line1\nline2"];
    fetchMcpServers.mockResolvedValue(response({ effective: [{ ...OWNED, args, envNames: [] }] }));
    updateMcpServer.mockResolvedValue({ ok: true, status: 200 });
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("edit fs"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.click(within(dialog).getByText("Save"));
    await waitFor(() =>
      expect(updateMcpServer).toHaveBeenCalledWith("fs", {
        transport: "stdio",
        command: "mcp-fs",
        args,
        env: [],
      }),
    );
  });

  it("keeps the form open and shows the server's message when saving fails", async () => {
    fetchMcpServers.mockResolvedValue(response());
    createMcpServer.mockResolvedValue({ ok: false, status: 409, error: "already exists" });
    render(<McpServers />);
    fireEvent.click(await screen.findByText("Add server"));
    const dialog = await screen.findByRole("dialog");
    fireEvent.change(within(dialog).getByLabelText("Name"), { target: { value: "fs" } });
    fireEvent.click(within(dialog).getByText("Save"));
    expect((await within(dialog).findByRole("alert")).textContent).toBe("already exists");
    expect(screen.getByRole("dialog")).toBeTruthy();
  });

  it("deletes after confirmation and not when declined", async () => {
    fetchMcpServers.mockResolvedValue(response({ effective: [OWNED] }));
    deleteMcpServer.mockResolvedValue({ ok: true, status: 204 });
    const confirm = vi.spyOn(window, "confirm").mockReturnValue(false);
    render(<McpServers />);
    fireEvent.click(await screen.findByLabelText("delete fs"));
    expect(deleteMcpServer).not.toHaveBeenCalled();

    confirm.mockReturnValue(true);
    fetchMcpServers.mockResolvedValue(response());
    fireEvent.click(screen.getByLabelText("delete fs"));
    await waitFor(() => expect(deleteMcpServer).toHaveBeenCalledWith("fs"));
    await waitFor(() => expect(screen.queryByLabelText("delete fs")).toBeNull());
    confirm.mockRestore();
  });
});
