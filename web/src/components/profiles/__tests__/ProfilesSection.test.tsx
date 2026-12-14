// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, waitFor, within } from "@testing-library/react";
import { MemoryRouter, useLocation } from "react-router-dom";
import { ProfilesSection } from "../ProfilesSection";
import { DESCRIPTION_SAVE_DELAY_MS } from "../ProfileDescriptionField";
import { profileScopedPages, settingsPage, type TabId } from "../../settings/settingsRoutes";

const jsonResponse = (body: unknown, status = 200) =>
  new Response(JSON.stringify(body), { status, headers: { "content-type": "application/json" } });

const fetchSpy = vi.fn<typeof fetch>();
const SETTINGS_URL = /^\/api\/profiles\/[^/]+\/settings$/;
const TWO_PROFILES = [
  { name: "main", is_default: true },
  { name: "work", is_default: false, description: "" },
];
let profileList: unknown[] = TWO_PROFILES;

function route(url: string, init?: RequestInit): Response {
  const method = init?.method ?? "GET";
  if (url === "/api/profiles" && method === "GET") return jsonResponse(profileList);
  if (SETTINGS_URL.test(url) && method === "GET") {
    return jsonResponse({ description: "", hooks: { on_create: ["echo seeded"] } });
  }
  // Inherited hooks come from the machine-wide layer, not the effective view.
  if (url === "/api/settings?layer=machine") {
    return jsonResponse({ hooks: { on_launch: ["echo global"] } });
  }
  if (url.startsWith("/api/mcp/toggles?") && method === "GET") {
    return jsonResponse({
      rows: [
        {
          key: "docs",
          plugin_id: null,
          enabled: false,
          decided_by: "profile",
          shadowed_by: null,
          unknown: false,
          plugin_status: null,
        },
      ],
      plugins: [],
    });
  }
  if (method !== "GET") return jsonResponse({ ok: true });
  return new Response("", { status: 404 });
}

const calls = (url: string, method: string) =>
  fetchSpy.mock.calls.filter(([u, init]) => String(u) === url && init?.method === method);

const callIndex = (url: string, method: string) =>
  fetchSpy.mock.calls.findIndex(([u, init]) => String(u) === url && init?.method === method);

async function expectBody(url: string, method: string, body?: unknown) {
  await waitFor(
    () => {
      const call = calls(url, method)[0];
      expect(call).toBeTruthy();
      if (body !== undefined) expect(JSON.parse(call![1]!.body as string)).toEqual(body);
    },
    { timeout: 3000 },
  );
}

beforeEach(() => {
  profileList = TWO_PROFILES;
  fetchSpy.mockReset();
  fetchSpy.mockImplementation((input, init) => Promise.resolve(route(String(input), init)));
  vi.stubGlobal("fetch", fetchSpy);
  // The page must confirm in place: the artifact viewer and some embeds refuse window.confirm.
  vi.stubGlobal(
    "confirm",
    vi.fn(() => {
      throw new Error("window.confirm used");
    }),
  );
});

afterEach(() => {
  vi.unstubAllGlobals();
  vi.restoreAllMocks();
});

// What profileScopedPages gives for today's schema.
const EDIT_TABS: readonly TabId[] = [
  "theme",
  "notifications",
  "mcp-servers",
  "defaults",
  "worktrees",
  "sandbox",
  "trash",
  "tmux",
  "updates",
];

function LocationProbe() {
  const loc = useLocation();
  return <div data-testid="loc">{loc.pathname + loc.search}</div>;
}

function mount(readOnly?: boolean, onRenamed: () => void = () => {}, editTabs: readonly TabId[] = EDIT_TABS) {
  return render(
    <MemoryRouter initialEntries={["/settings/profiles"]}>
      <ProfilesSection readOnly={readOnly} onRenamed={onRenamed} editTabs={editTabs} />
      <LocationProbe />
    </MemoryRouter>,
  );
}

type Api = ReturnType<typeof mount>;

async function selectWork(api: Api) {
  const list = await api.findByRole("group", { name: "Profiles" });
  fireEvent.click(within(list).getByRole("button", { name: "work" }));
  await waitFor(() => api.getByText("echo global"));
}

async function mountAndSelectWork(readOnly?: boolean, onRenamed?: () => void) {
  const api = mount(readOnly, onRenamed);
  await selectWork(api);
  return api;
}

const description = (api: Api) => api.getByLabelText("Description") as HTMLInputElement;

function renameTo(api: Api, name: string) {
  fireEvent.click(api.getByRole("button", { name: "Rename work" }));
  const input = api.getByLabelText("Profile name");
  fireEvent.change(input, { target: { value: name } });
  fireEvent.keyDown(input, { key: "Enter" });
}

// Lets every queued promise settle, so a request the code would send without waiting has been sent.
const settle = () => new Promise((resolve) => setTimeout(resolve, 0));

/** Routes the description PATCH through `patch`, everything else as usual. */
function patchWith(patch: (body: { description: string | null }) => Promise<Response>) {
  fetchSpy.mockImplementation((input, init) => {
    const url = String(input);
    if (url === "/api/profiles/work/settings" && init?.method === "PATCH") {
      return patch(JSON.parse(init.body as string));
    }
    return Promise.resolve(route(url, init));
  });
}

describe("ProfilesSection", () => {
  it("lists the Profiles with the default tagged, and New Profile creates one", async () => {
    const api = mount();
    const list = await api.findByRole("group", { name: "Profiles" });
    expect(within(within(list).getByRole("button", { name: /main/ })).getByText("Opens by default")).toBeTruthy();
    expect(within(within(list).getByRole("button", { name: "work" })).queryByText("Opens by default")).toBeNull();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "qa" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "qa" });
  });

  it("renames the selected Profile from its name's Rename button", async () => {
    const onRenamed = vi.fn();
    const api = await mountAndSelectWork(false, onRenamed);
    fireEvent.click(api.getByRole("button", { name: "Rename work" }));
    const input = api.getByLabelText("Profile name");
    fireEvent.change(input, { target: { value: "clients" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
    await waitFor(() => expect(onRenamed).toHaveBeenCalledTimes(1));
  });

  it("makes the selected Profile the default", async () => {
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Make default" }));
    await expectBody("/api/default-profile", "PATCH", { name: "work" });
  });

  it("deletes only after the in-page confirm, and Cancel sends nothing", async () => {
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    const confirmStep = api.getByRole("group", { name: "Delete work" });
    expect(confirmStep.textContent).toContain("can't be undone");
    fireEvent.click(within(confirmStep).getByRole("button", { name: "Cancel" }));
    expect(api.queryByRole("group", { name: "Delete work" })).toBeNull();

    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    expect(calls("/api/profiles/work", "DELETE")).toHaveLength(0);
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    expect(window.confirm).not.toHaveBeenCalled();
  });

  it.each([
    ["Cancel", false],
    ["a failed delete", true],
  ])("puts focus back on Delete after %s closes the confirm", async (_, fail) => {
    if (fail) {
      fetchSpy.mockImplementation((input, init) => {
        const url = String(input);
        if (url === "/api/profiles/work" && init?.method === "DELETE") {
          return Promise.resolve(jsonResponse({ error: "busy" }, 500));
        }
        return Promise.resolve(route(url, init));
      });
    }
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    const confirmStep = api.getByRole("group", { name: "Delete work" });
    fireEvent.click(within(confirmStep).getByRole("button", { name: fail ? "Delete work" : "Cancel" }));
    if (fail) await waitFor(() => api.getByText("Couldn't delete work."));
    await waitFor(() => expect(document.activeElement).toBe(api.getByRole("button", { name: "Delete" })));
  });

  it("leaves focus on the row picked after a Cancel, though that Profile has a Delete", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(within(api.getByRole("group", { name: "Delete work" })).getByRole("button", { name: "Cancel" }));
    await waitFor(() => expect(document.activeElement).toBe(api.getByRole("button", { name: "Delete" })));
    const list = api.getByRole("group", { name: "Profiles" });
    for (const name of ["main", "qa"]) {
      const row = within(list).getByRole("button", { name: new RegExp(`^${name}`) });
      row.focus();
      fireEvent.click(row);
      await waitFor(() => expect(row.getAttribute("aria-current")).toBe("true"));
    }
    await waitFor(() => api.getByRole("button", { name: "Delete" }));
    expect(document.activeElement).toBe(within(list).getByRole("button", { name: /^qa/ }));
  });

  it("selects the default Profile when Try again loads the list after a failed first load", async () => {
    let fail = true;
    fetchSpy.mockImplementation((input, init) => {
      const url = String(input);
      if (url === "/api/profiles" && (init?.method ?? "GET") === "GET" && fail) {
        return Promise.resolve(new Response("", { status: 500 }));
      }
      return Promise.resolve(route(url, init));
    });
    const api = mount();
    await waitFor(() => api.getByText("Couldn't load your Profiles."));
    fail = false;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => api.getByText("echo global"));
    expect(api.getByRole("heading", { name: "main" })).toBeTruthy();
  });

  it("offers neither Make default nor Delete on the default Profile", async () => {
    const api = mount();
    await waitFor(() => api.getByText("echo global"));
    expect(api.getByRole("heading", { name: "main" })).toBeTruthy();
    expect(api.queryByRole("button", { name: "Make default" })).toBeNull();
    expect(api.queryByRole("button", { name: "Delete" })).toBeNull();
  });

  it("saves the description once typing pauses, with only `description` in the body", async () => {
    const api = await mountAndSelectWork();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      fireEvent.change(description(api), { target: { value: "c" } });
      await vi.advanceTimersByTimeAsync(DESCRIPTION_SAVE_DELAY_MS - 100);
      fireEvent.change(description(api), { target: { value: "client repos" } });
      // Past the first edit's deadline but not the second's: more typing restarts the wait.
      await vi.advanceTimersByTimeAsync(DESCRIPTION_SAVE_DELAY_MS - 100);
      expect(calls("/api/profiles/work/settings", "PATCH")).toHaveLength(0);
      await vi.advanceTimersByTimeAsync(100);
    } finally {
      vi.useRealTimers();
    }
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    await waitFor(() => api.getByText("Saved"));
    expect(calls("/api/profiles/work/settings", "PATCH")).toHaveLength(1);
  });

  it("shows a refused description save, and Try again resends it", async () => {
    let refuse = true;
    fetchSpy.mockImplementation((input, init) => {
      const url = String(input);
      if (url === "/api/profiles/work/settings" && init?.method === "PATCH" && refuse) {
        return Promise.resolve(jsonResponse({ error: "invalid" }, 400));
      }
      return Promise.resolve(route(url, init));
    });
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    refuse = false;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    expect(document.activeElement, "the field keeps the keyboard while Try again goes away").toBe(description(api));
    await waitFor(() => api.getByText("Saved"));
    expect(calls("/api/profiles/work/settings", "PATCH")).toHaveLength(2);
  });

  it("clears Saved on the next edit, and an earlier save finishing doesn't bring it back", async () => {
    const releases: Array<() => void> = [];
    patchWith(() => new Promise((resolve) => releases.push(() => resolve(jsonResponse({ ok: true })))));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => expect(releases).toHaveLength(1), { timeout: 3000 });
    releases[0]!();
    await waitFor(() => api.getByText("Saved"));

    fireEvent.change(description(api), { target: { value: "client repos and docs" } });
    expect(api.queryByText("Saved"), "the edit isn't saved yet").toBeNull();
    await waitFor(() => expect(releases).toHaveLength(2), { timeout: 3000 });
    fireEvent.change(description(api), { target: { value: "client repos, docs" } });
    releases[1]!();
    await settle();
    expect(api.queryByText("Saved"), "that save was of older text").toBeNull();
    await waitFor(() => expect(releases).toHaveLength(3), { timeout: 3000 });
    releases[2]!();
    await waitFor(() => api.getByText("Saved"));
  });

  it("waits for a description save already sent before it renames", async () => {
    let release: () => void = () => {};
    const sent = new Promise<void>((resolve) => {
      release = resolve;
    });
    patchWith(() => sent.then(() => jsonResponse({ ok: true })));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    renameTo(api, "clients");
    await settle();
    expect(calls("/api/profiles/work/rename", "PATCH"), "renamed while the save was in flight").toHaveLength(0);
    release();
    await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
  });

  it.each([
    ["the save before the rename is refused", false],
    ["an earlier save was refused and is refused again", true],
  ])("doesn't rename, and keeps the description and Try again, when %s", async (_, earlier) => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    if (earlier) await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    renameTo(api, "clients");
    await waitFor(() => api.getByText("The description didn't save, so work wasn't renamed."));
    expect(calls("/api/profiles/work/settings", "PATCH"), "the rename resends it").toHaveLength(earlier ? 2 : 1);
    expect(calls("/api/profiles/work/rename", "PATCH")).toHaveLength(0);
    expect(description(api).value).toBe("client repos");
    expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
  });

  it("resends an earlier refused save before it renames", async () => {
    let refuse = true;
    patchWith(() => Promise.resolve(refuse ? jsonResponse({ error: "invalid" }, 400) : jsonResponse({ ok: true })));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    refuse = false;
    renameTo(api, "clients");
    await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
    const saves = fetchSpy.mock.calls.flatMap(([u, init], i) =>
      String(u) === "/api/profiles/work/settings" && init?.method === "PATCH" ? [i] : [],
    );
    expect(saves).toHaveLength(2);
    expect(saves[1]).toBeLessThan(callIndex("/api/profiles/work/rename", "PATCH"));
  });

  it.each<[string, (api: Api) => void, string, string]>([
    [
      "rename",
      (api) => {
        fireEvent.click(api.getByRole("button", { name: "Rename work" }));
        const input = api.getByLabelText("Profile name");
        fireEvent.change(input, { target: { value: "clients" } });
        fireEvent.keyDown(input, { key: "Enter" });
      },
      "/api/profiles/work/rename",
      "PATCH",
    ],
    [
      "delete",
      (api) => {
        fireEvent.click(api.getByRole("button", { name: "Delete" }));
        fireEvent.click(api.getByRole("button", { name: "Delete work" }));
      },
      "/api/profiles/work",
      "DELETE",
    ],
  ])("sends a waiting description save before a %s", async (_, act, url, method) => {
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(api);
    await expectBody(url, method);
    const save = callIndex("/api/profiles/work/settings", "PATCH");
    expect(save).toBeGreaterThanOrEqual(0);
    expect(save).toBeLessThan(callIndex(url, method));
  });

  it("keeps a description typed while the Profile still loads", async () => {
    let releaseLoad: () => void = () => {};
    const gate = new Promise<void>((resolve) => {
      releaseLoad = resolve;
    });
    fetchSpy.mockImplementation((input, init) => {
      const url = String(input);
      if (url === "/api/profiles/work/settings" && (init?.method ?? "GET") === "GET") {
        return gate.then(() => jsonResponse({ description: "from-server", hooks: {} }));
      }
      return Promise.resolve(route(url, init));
    });
    const api = mount();
    const list = await api.findByRole("group", { name: "Profiles" });
    fireEvent.click(within(list).getByRole("button", { name: "work" }));
    fireEvent.change(description(api), { target: { value: "client repos" } });

    releaseLoad();
    // "echo global" renders only after the load's `.then` has applied.
    await waitFor(() => api.getByText("echo global"));
    expect(description(api).value).toBe("client repos");
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
  });

  it("with one Profile shows its name and New Profile, and nothing to pick, rename or delete", async () => {
    profileList = [{ name: "main", is_default: true }];
    const api = mount();
    await waitFor(() => api.getByText(/You have one Profile/));
    expect(api.getByRole("heading", { name: "main" })).toBeTruthy();
    expect(api.getByRole("button", { name: "New Profile" })).toBeTruthy();
    expect(api.queryByRole("group", { name: "Profiles" })).toBeNull();
    for (const name of ["Rename main", "Make default", "Delete"]) {
      expect(api.queryByRole("button", { name })).toBeNull();
    }
    expect(api.queryByLabelText("Description")).toBeNull();
  });

  it("toggles MCP servers in the selected Profile's layer", async () => {
    const api = await mountAndSelectWork();
    const docs = await api.findByTestId("mcp-toggle-docs");
    expect(fetchSpy.mock.calls.some(([u]) => String(u) === "/api/mcp/toggles?profile=work")).toBe(true);
    expect(docs.textContent).toContain("Off, set here");
    fireEvent.click(within(docs).getByRole("button", { name: "Inherit" }));
    await expectBody("/api/mcp/toggles/profile", "PUT", { key: "docs", enabled: null, profile: "work" });
  });

  it("shows the selected Profile's hooks", async () => {
    const api = await mountAndSelectWork();
    expect(api.getByText("echo seeded")).toBeTruthy();
  });

  it.each(EDIT_TABS.map((tab) => [settingsPage(tab).label, tab]))(
    "opens %s scoped to the selected Profile",
    async (label, tab) => {
      const api = await mountAndSelectWork();
      const edit = api.getByRole("heading", { name: "Edit configuration" }).nextElementSibling as HTMLElement;
      expect(
        within(edit)
          .getAllByRole("button")
          .map((b) => b.textContent),
        "one button per page",
      ).toEqual(EDIT_TABS.map((t) => `${settingsPage(t).label} \u2192`));
      fireEvent.click(within(edit).getByRole("button", { name: `${label} \u2192` }));
      await waitFor(() => expect(api.getByTestId("loc").textContent).toBe(`/settings/${tab}?profile=work`));
    },
  );

  it("shows no Edit configuration heading while no page has a field a Profile can override", async () => {
    const api = mount(false, undefined, profileScopedPages([]));
    await selectWork(api);
    expect(api.queryByRole("heading", { name: "Edit configuration" })).toBeNull();
  });

  it("hides every change in read-only mode", async () => {
    const api = await mountAndSelectWork(true);
    for (const name of ["New Profile", "Rename work", "Make default", "Delete"]) {
      expect(api.queryByRole("button", { name })).toBeNull();
    }
    expect(description(api).disabled).toBe(true);
  });
});
