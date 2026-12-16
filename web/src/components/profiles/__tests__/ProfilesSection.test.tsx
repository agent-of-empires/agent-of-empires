// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, waitFor, within } from "@testing-library/react";
import { useEffect, useLayoutEffect } from "react";
import { MemoryRouter, Route, Routes, useLocation, useNavigate, type NavigateFunction } from "react-router-dom";
import { ProfilesSection } from "../ProfilesSection";
import { DESCRIPTION_SAVE_DELAY_MS, ProfileDescriptionField } from "../ProfileDescriptionField";
import { newestSave, profileNamed, refusedDraft, setRefusedDraft } from "../refusedDrafts";
import { profileScopedPages, settingsPage, type TabId } from "../../settings/settingsRoutes";
import { onSettingsChanged } from "../../../lib/settingsEvents";
import type { SaveOutcome } from "../../../lib/api";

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
  // The refused-drafts store outlives the page on purpose, and the last test's unmount can resend into it, so each
  // test starts it empty.
  for (const name of ["main", "work", "qa", "clients"]) profileNamed(name);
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

let navigateTo: NavigateFunction = () => {};
function Navigator() {
  const navigate = useNavigate();
  useEffect(() => {
    navigateTo = navigate;
  }, [navigate]);
  return null;
}

/** The history entry a phone pushes for a Profile's page; it names the Profile shown at any width. */
const profileEntry = (profile: string) => ({
  state: { settingsSubPage: { label: profile, back: "Profiles", profile } },
});

function mount(readOnly?: boolean, onRenamed: () => void = () => {}, editTabs: readonly TabId[] = EDIT_TABS) {
  return render(
    <MemoryRouter initialEntries={["/settings/profiles"]}>
      <ProfilesSection readOnly={readOnly} onRenamed={onRenamed} editTabs={editTabs} />
      <LocationProbe />
      <Navigator />
    </MemoryRouter>,
  );
}

type Api = ReturnType<typeof mount>;

async function selectWork(api: Api) {
  const list = await api.findByRole("group", { name: "Profiles" });
  const work = within(list).getByRole("button", { name: "work" });
  fireEvent.click(work);
  // A click first waits for the description save, so the switch lands a tick later.
  await waitFor(() => expect(work.getAttribute("aria-current")).toBe("true"));
  await waitFor(() => api.getByText("echo global"));
}

async function mountAndSelectWork(readOnly?: boolean, onRenamed?: () => void) {
  const api = mount(readOnly, onRenamed);
  await selectWork(api);
  return api;
}

// The shown Profile's field; one kept for a Profile no longer shown is hidden.
const description = (api: Api) => api.getByRole("textbox", { name: "Description" }) as HTMLInputElement;

function renameTo(api: Api, name: string) {
  fireEvent.click(api.getByRole("button", { name: "Rename work" }));
  const input = api.getByLabelText("Profile name");
  fireEvent.change(input, { target: { value: name } });
  fireEvent.keyDown(input, { key: "Enter" });
}

const sentDescriptions = () =>
  calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string).description);

/** Records, for each request to `url`, whether `released()` held when it was sent. */
function watchRequests(url: string, released: () => boolean) {
  const sentAfter: boolean[] = [];
  const others = fetchSpy.getMockImplementation()!;
  fetchSpy.mockImplementation((input, init) => {
    if (String(input) === url) sentAfter.push(released());
    return others(input, init);
  });
  return sentAfter;
}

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
    let commits = 0;
    const stop = onSettingsChanged(() => commits++);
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
    await waitFor(() => expect(commits, "the older save committed").toBe(2));
    await act(async () => {});
    expect(api.queryByText("Saved"), "that save was of older text").toBeNull();
    stop();
    await waitFor(() => expect(releases).toHaveLength(3), { timeout: 3000 });
    releases[2]!();
    await waitFor(() => api.getByText("Saved"));
  });

  it("waits for a description save already sent before it renames", async () => {
    let release: () => void = () => {};
    let released = false;
    const sent = new Promise<void>((resolve) => {
      release = resolve;
    });
    patchWith(() => sent.then(() => jsonResponse({ ok: true })));
    const renames = watchRequests("/api/profiles/work/rename", () => released);
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    renameTo(api, "clients");
    await waitFor(() => expect(description(api).disabled, "the rename has started").toBe(true));
    released = true;
    release();
    await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
    expect(renames, "renamed only once the save came back").toEqual([true]);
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

  it.each([
    ["commits", true],
    ["is refused", false],
  ])("renames on a newer description save, not an earlier refused one, when that save %s", async (_, commits) => {
    const refused = () => Promise.resolve(jsonResponse({ error: "invalid" }, 400));
    let finish: (ok: boolean) => void = () => {};
    let finished = false;
    patchWith((body) =>
      body.description === "client repos"
        ? refused()
        : new Promise((resolve) => {
            finish = (ok) => void (ok ? resolve(jsonResponse({ ok: true })) : refused().then(resolve));
          }),
    );
    const renames = watchRequests("/api/profiles/work/rename", () => finished);
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.change(description(api), { target: { value: "client repos and docs" } });
    await waitFor(() => expect(sentDescriptions()).toHaveLength(2), { timeout: 3000 });
    renameTo(api, "clients");
    await waitFor(() => expect(description(api).disabled, "the rename has started").toBe(true));
    finished = true;
    finish(commits);
    if (commits) {
      await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
      expect(renames, "renamed only once the newer save came back").toEqual([true]);
    } else {
      await waitFor(() => api.getByText("The description didn't save, so work wasn't renamed."));
      expect(renames).toEqual([]);
      expect(description(api).value).toBe("client repos and docs");
      expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
    }
    expect(sentDescriptions(), "the refused text isn't sent again").toEqual(["client repos", "client repos and docs"]);
  });

  it.each([
    ["commits", true],
    ["is refused", false],
  ])("opens another Profile only once the description save %s", async (_, commits) => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    let finish: (ok: boolean) => void = () => {};
    let finished = false;
    patchWith(
      () =>
        new Promise((resolve) => {
          finish = (ok) => resolve(ok ? jsonResponse({ ok: true }) : jsonResponse({ error: "invalid" }, 400));
        }),
    );
    const loads = watchRequests("/api/profiles/qa/settings", () => finished);
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    const row = (name: string) => within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name });
    fireEvent.click(row("qa"));
    // Anything the click would do without waiting for the save happens here.
    await act(async () => {});
    expect(row("qa").getAttribute("aria-current"), "qa opened before the save came back").toBeNull();
    finished = true;
    finish(commits);
    if (commits) {
      await waitFor(() => expect(row("qa").getAttribute("aria-current")).toBe("true"));
      // The load starts in an effect, which can run after the row shows as current.
      await waitFor(() => expect(loads, "qa loaded only once the save came back").toEqual([true]));
    } else {
      await waitFor(() => api.getByText("The description didn't save, so work is still open."));
      expect(row("work").getAttribute("aria-current")).toBe("true");
      expect(loads).toEqual([]);
      expect(description(api).value).toBe("client repos");
      expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
    }
  });

  it("shows none of the last Profile's settings while the next one's load is out", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    let release: () => void = () => {};
    const held = new Promise<void>((resolve) => {
      release = resolve;
    });
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) =>
      String(input) === "/api/profiles/qa/settings" ? held.then(() => others(input, init)) : others(input, init),
    );
    const api = await mountAndSelectWork();
    expect(api.getByText("echo seeded")).toBeTruthy();
    const qa = within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: "qa" });
    fireEvent.click(qa);
    await waitFor(() => expect(qa.getAttribute("aria-current")).toBe("true"));
    await waitFor(() =>
      expect(fetchSpy.mock.calls.some(([u]) => String(u) === "/api/profiles/qa/settings")).toBe(true),
    );
    expect(api.queryByText("echo seeded"), "work's hooks while qa loads").toBeNull();
    release();
    await waitFor(() => api.getByText("echo seeded"));
  });

  it.each<[string, (api: Api) => void, (api: Api) => void]>([
    [
      "a row click",
      (api) =>
        fireEvent.click(within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: "qa" })),
      (api) => {
        const rows = within(api.getByRole("group", { name: "Profiles" }));
        expect(rows.getByRole("button", { name: "work" }).getAttribute("aria-current")).toBe("true");
        expect(fetchSpy.mock.calls.filter(([u]) => String(u) === "/api/profiles/qa/settings")).toEqual([]);
      },
    ],
    [
      "New Profile",
      (api) => {
        fireEvent.click(api.getByRole("button", { name: "New Profile" }));
        const input = api.getByLabelText("New Profile name");
        fireEvent.change(input, { target: { value: "clients" } });
        fireEvent.keyDown(input, { key: "Enter" });
      },
      () => expect(calls("/api/profiles", "POST")).toEqual([]),
    ],
    [
      "an Edit configuration page",
      (api) => fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` })),
      (api) => expect(api.getByTestId("loc").textContent).toBe("/settings/profiles"),
    ],
  ])(
    "takes no description edits while %s waits on its save, and stays on the Profile when it is refused",
    async (_, leave, stayed) => {
      profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
      let refuse: () => void = () => {};
      patchWith(
        () =>
          new Promise((resolve) => {
            refuse = () => resolve(jsonResponse({ error: "invalid" }, 400));
          }),
      );
      const api = await mountAndSelectWork();
      fireEvent.change(description(api), { target: { value: "client repos" } });
      leave(api);
      await waitFor(() => expect(description(api).disabled, "locked while the save waits").toBe(true));
      await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
      refuse();
      await waitFor(() => api.getByText("The description didn't save, so work is still open."));
      stayed(api);
      expect(description(api).disabled).toBe(false);
      expect(description(api).value).toBe("client repos");
      expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
    },
  );

  it("takes no description edits while a delete waits on its save, and deletes though it is refused", async () => {
    let refuse: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          refuse = () => resolve(jsonResponse({ error: "invalid" }, 400));
        }),
    );
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await waitFor(() => expect(description(api).disabled, "locked while the save waits").toBe(true));
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    expect(calls("/api/profiles/work", "DELETE")).toEqual([]);
    refuse();
    await expectBody("/api/profiles/work", "DELETE");
  });

  it("takes no description edits while a rename waits, and takes them again when the rename fails", async () => {
    let release: () => void = () => {};
    const sent = new Promise<void>((resolve) => {
      release = resolve;
    });
    patchWith(() => sent.then(() => jsonResponse({ ok: true })));
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) =>
      String(input) === "/api/profiles/work/rename"
        ? Promise.resolve(jsonResponse({ error: "exists" }, 409))
        : others(input, init),
    );
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    renameTo(api, "clients");
    await waitFor(() => expect(description(api).disabled, "locked while the rename waits").toBe(true));
    release();
    await waitFor(() => api.getByText("Couldn't rename work."));
    expect(description(api).disabled).toBe(false);
    expect(description(api).value).toBe("client repos");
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

  it("keeps a description refused after a history move showed another Profile, with Try again on return", async () => {
    let commitFirst: () => void = () => {};
    let refuse: () => void = () => {};
    patchWith(
      (body) =>
        new Promise((resolve) => {
          if (body.description === "client") commitFirst = () => resolve(jsonResponse({ ok: true }));
          else refuse = () => resolve(jsonResponse({ error: "invalid" }, 400));
        }),
    );
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client" } });
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client" });
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(() => void navigateTo("/settings/profiles", profileEntry("main")));
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    // The earlier save committing while newer text waits keeps work's field.
    commitFirst();
    await waitFor(() => expect(sentDescriptions()).toEqual(["client", "client repos"]), { timeout: 3000 });
    refuse();
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."));
    act(() => void navigateTo(-1));
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    expect(description(api).value).toBe("client repos");
    expect(api.getByText("Couldn't save")).toBeTruthy();
    expect(api.queryByText("The description for work didn't save. Open work to try again.")).toBeNull();
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(sentDescriptions()).toEqual(["client", "client repos", "client repos"]));
  });

  it("waits on the shown Profile's description when leaving it for another, not on one kept hidden", async () => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(() => void navigateTo("/settings/profiles", profileEntry("main")));
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."), {
      timeout: 3000,
    });
    fireEvent.change(description(api), { target: { value: "personal" } });
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    const input = api.getByLabelText("New Profile name");
    fireEvent.change(input, { target: { value: "qa" } });
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false }];
    fireEvent.keyDown(input, { key: "Enter" });
    await expectBody("/api/profiles", "POST", { name: "qa" });
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    expect(calls("/api/profiles/main/settings", "PATCH")).toHaveLength(1);
    expect(sentDescriptions(), "work's refused text isn't sent for main's check").toEqual(["client repos"]);
  });

  it("stays on the page for Edit configuration while a Profile not shown holds a refused description", async () => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(() => void navigateTo("/settings/profiles", profileEntry("main")));
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."), {
      timeout: 3000,
    });
    fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` }));
    await waitFor(() => expect(description(api).disabled, "the check has started").toBe(true));
    await waitFor(() => expect(description(api).disabled, "the check has settled").toBe(false));
    expect(sentDescriptions(), "work's text is sent again before leaving").toEqual(["client repos", "client repos"]);
    expect(api.getByTestId("loc").textContent).toBe("/settings/profiles");
    expect(api.getByText("The description for work didn't save. Open work to try again.")).toBeTruthy();
  });

  it.each<[string, (api: Api) => void, string, string, unknown[]]>([
    [
      "a rename",
      (api) => renameTo(api, "clients"),
      "/api/profiles/work/rename",
      "PATCH",
      [TWO_PROFILES[0], { name: "clients", is_default: false }],
    ],
    [
      "a new Profile",
      (api) => {
        fireEvent.click(api.getByRole("button", { name: "New Profile" }));
        const input = api.getByLabelText("New Profile name");
        fireEvent.change(input, { target: { value: "qa" } });
        fireEvent.keyDown(input, { key: "Enter" });
      },
      "/api/profiles",
      "POST",
      [...TWO_PROFILES, { name: "qa", is_default: false }],
    ],
    [
      "a delete",
      (api) => {
        fireEvent.click(api.getByRole("button", { name: "Delete" }));
        fireEvent.click(api.getByRole("button", { name: "Delete work" }));
      },
      "/api/profiles/work",
      "DELETE",
      TWO_PROFILES,
    ],
  ])(
    "keeps description edits locked while %s is out, though a row click made meanwhile has finished",
    async (what, start, url, method, after) => {
      let release: () => void = () => {};
      const held = new Promise<void>((resolve) => {
        release = resolve;
      });
      const others = fetchSpy.getMockImplementation()!;
      fetchSpy.mockImplementation((input, init) =>
        String(input) === url && init?.method === method
          ? held.then(() => jsonResponse({ ok: true }))
          : others(input, init),
      );
      const api = await mountAndSelectWork();
      start(api);
      await expectBody(url, method);
      const main = within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: /^main/ });
      fireEvent.click(main);
      await waitFor(() => expect(main.getAttribute("aria-current")).toBe("true"));
      expect(description(api).disabled, `locked while ${what} is out`).toBe(true);
      profileList = after;
      release();
      await waitFor(() =>
        expect(
          api.queryAllByRole("textbox", { name: "Description" }).map((f) => (f as HTMLInputElement).disabled),
        ).toEqual([false]),
      );
    },
  );

  it("keeps a refused description on the Profile left after the other is deleted, with Try again", async () => {
    const mainSaves: unknown[] = [];
    fetchSpy.mockImplementation((input, init) => {
      const url = String(input);
      if (url === "/api/profiles/main/settings" && init?.method === "PATCH") {
        mainSaves.push(JSON.parse(init.body as string).description);
        return Promise.resolve(jsonResponse({ error: "invalid" }, 400));
      }
      return Promise.resolve(route(url, init));
    });
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    fireEvent.change(description(api), { target: { value: "personal" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    act(() => void navigateTo("/settings/profiles", profileEntry("work")));
    await waitFor(() => api.getByText("The description for main didn't save. Open main to try again."));
    profileList = [TWO_PROFILES[0]];
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await waitFor(() => api.getByText(/You have one Profile/));
    expect(description(api).value).toBe("personal");
    const sent = mainSaves.length;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => expect(mainSaves.length).toBe(sent + 1));
  });

  it("keeps a description kept for another Profile once the one shown leaves the list", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false }];
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(() => void navigateTo("/settings/profiles", profileEntry("main")));
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."), {
      timeout: 3000,
    });
    const list = api.getByRole("group", { name: "Profiles" });
    fireEvent.click(within(list).getByRole("button", { name: "qa" }));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    // qa is deleted in another tab, and Make default's reload drops it from under the page.
    profileList = TWO_PROFILES;
    fireEvent.click(api.getByRole("button", { name: "Make default" }));
    await waitFor(() => expect(within(list).queryByRole("button", { name: "qa" })).toBeNull());
    fireEvent.click(within(list).getByRole("button", { name: "work" }));
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    expect(description(api).value).toBe("client repos");
    expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
    expect(sentDescriptions(), "the kept field stayed mounted, so nothing resent its text").toEqual(["client repos"]);
  });

  it("drops a deleted Profile's refused description, so a new one of the same name shows no stale banner", async () => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    profileList = [TWO_PROFILES[0]];
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await waitFor(() => api.getByText(/You have one Profile/));
    // The save, and the delete's wait on it, both refused; the field sends nothing as it goes.
    await waitFor(() => expect(sentDescriptions()).toHaveLength(2));
    profileList = TWO_PROFILES;
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    const input = api.getByLabelText("New Profile name");
    fireEvent.change(input, { target: { value: "work" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    fireEvent.click(within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: /^main/ }));
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    expect(api.queryByRole("alert")).toBeNull();
    // The new work keeps a refusal of its own.
    await selectWork(api);
    fireEvent.change(description(api), { target: { value: "fresh" } });
    await waitFor(() => expect(refusedDraft("work")?.text).toBe("fresh"), { timeout: 3000 });
  });

  it("brings back a description refused as the page unmounted: the banner, a resend before Edit configuration, and Try again", async () => {
    let refuse = true;
    patchWith(() => Promise.resolve(refuse ? jsonResponse({ error: "invalid" }, 400) : jsonResponse({ ok: true })));
    const first = await mountAndSelectWork();
    vi.useFakeTimers({ toFake: ["setTimeout", "clearTimeout"] });
    try {
      fireEvent.change(description(first), { target: { value: "client repos" } });
      await vi.advanceTimersByTimeAsync(DESCRIPTION_SAVE_DELAY_MS - 100);
      expect(sentDescriptions(), "nothing is sent while the text waits").toEqual([]);
      first.unmount();
    } finally {
      vi.useRealTimers();
    }
    await waitFor(() => expect(refusedDraft("work")).not.toBeNull());
    expect(sentDescriptions(), "the unmount sends the waiting text").toEqual(["client repos"]);
    const api = mount();
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."));
    fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` }));
    await waitFor(() => expect(sentDescriptions(), "work's text is sent again first").toHaveLength(2));
    await waitFor(() => expect(description(api).disabled, "the check has settled").toBe(false));
    expect(api.getByTestId("loc").textContent).toBe("/settings/profiles");
    await selectWork(api);
    expect(description(api).value).toBe("client repos");
    expect(api.getByText("Couldn't save")).toBeTruthy();
    refuse = false;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => api.getByText("Saved"));
    expect(sentDescriptions()).toEqual(["client repos", "client repos", "client repos"]);
  });

  it.each<[string, boolean, (api: Api) => void]>([
    ["a later save commits", false, (api) => fireEvent.click(api.getByRole("button", { name: "Try again" }))],
    [
      "its Profile is deleted, though the delete's resend is refused too",
      true,
      (api) => {
        profileList = [TWO_PROFILES[0]];
        fireEvent.click(api.getByRole("button", { name: "Delete" }));
        fireEvent.click(api.getByRole("button", { name: "Delete work" }));
      },
    ],
  ])("forgets a description refused as the page unmounted once %s", async (_, refuseLater, clear) => {
    let refuse = true;
    patchWith(() => Promise.resolve(refuse ? jsonResponse({ error: "invalid" }, 400) : jsonResponse({ ok: true })));
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "client repos" } });
    first.unmount();
    await waitFor(() => expect(refusedDraft("work")).not.toBeNull());
    refuse = refuseLater;
    const second = await mountAndSelectWork();
    clear(second);
    await waitFor(() => expect(refusedDraft("work")).toBeNull());
    second.unmount();
    profileList = TWO_PROFILES;
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    expect(api.queryByRole("alert")).toBeNull();
  });

  it("closes a rename form once another Profile is shown, and a new one names that Profile", async () => {
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Rename work" }));
    fireEvent.change(api.getByLabelText("Profile name"), { target: { value: "clients" } });
    act(() => void navigateTo("/settings/profiles", profileEntry("main")));
    await waitFor(() => expect(api.queryByLabelText("Profile name")).toBeNull());
    fireEvent.click(api.getByRole("button", { name: "Rename main" }));
    expect((api.getByLabelText("Profile name") as HTMLInputElement).value).toBe("main");
    expect(fetchSpy.mock.calls.filter(([u]) => String(u).endsWith("/rename"))).toEqual([]);
  });

  it("closes a delete confirmation once another Profile is shown, and opens none for that Profile", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false }];
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    expect(api.getByRole("group", { name: "Delete work" })).toBeTruthy();
    act(() => void navigateTo("/settings/profiles", profileEntry("qa")));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    expect(api.queryByRole("group", { name: "Delete qa" })).toBeNull();
    expect(api.getByRole("button", { name: "Delete" })).toBeTruthy();
  });

  it("clears the banner a refused description raised once Try again saves it", async () => {
    let refuse = true;
    patchWith(() => Promise.resolve(refuse ? jsonResponse({ error: "invalid" }, 400) : jsonResponse({ ok: true })));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.click(within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: /^main/ }));
    await waitFor(() => api.getByText("The description didn't save, so work is still open."));
    refuse = false;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => api.getByText("Saved"));
    expect(api.queryByText("The description didn't save, so work is still open.")).toBeNull();
  });

  it("shows a refusal that lands after the page came back on the Profile it opens with, with Try again", async () => {
    profileList = [
      { name: "main", is_default: false },
      { name: "work", is_default: true, description: "" },
    ];
    let refuse: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          refuse = () => resolve(jsonResponse({ error: "invalid" }, 400));
        }),
    );
    const first = mount();
    await waitFor(() => first.getByRole("button", { name: "Rename work" }));
    fireEvent.change(description(first), { target: { value: "client repos" } });
    first.unmount();
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    refuse();
    await waitFor(() => api.getByText("Couldn't save"));
    expect(description(api).value).toBe("client repos");
    patchWith(() => Promise.resolve(jsonResponse({ ok: true })));
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    await waitFor(() => api.getByText("Saved"));
    expect(sentDescriptions(), "the remounted field's Try again resends the refused text").toEqual([
      "client repos",
      "client repos",
    ]);
  });

  it("sends a deleted Profile's refused description no more once its field is gone", async () => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    profileList = [TWO_PROFILES[0]];
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    await waitFor(() => api.getByText(/You have one Profile/));
    expect(api.queryAllByRole("textbox", { name: "Description", hidden: true })).toEqual([]);
    // The save, then the delete's wait on it; the field's unmount sends nothing.
    expect(sentDescriptions()).toEqual(["client repos", "client repos"]);
  });

  it("leaves history alone when a delete finishes after Back moved off its Profile", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false }];
    let finish: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) === "/api/profiles/work" && init?.method === "DELETE") {
        return new Promise((resolve) => {
          finish = () => resolve(jsonResponse({ ok: true }));
        });
      }
      return others(input, init);
    });
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    act(() => void navigateTo("/settings/theme"));
    act(() => void navigateTo("/settings/profiles", profileEntry("work")));
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    act(() => void navigateTo(-1));
    await waitFor(() => expect(api.getByTestId("loc").textContent).toBe("/settings/theme"));
    profileList = [TWO_PROFILES[0], { name: "qa", is_default: false }];
    finish();
    await waitFor(() =>
      expect(within(api.getByRole("group", { name: "Profiles" })).queryByRole("button", { name: /^work/ })).toBeNull(),
    );
    expect(api.getByTestId("loc").textContent, "the delete didn't step back a second entry").toBe("/settings/theme");
  });

  it("picks a Profile while a navigation that isn't Back or Forward lands during its wait, as the page's own do", async () => {
    let release: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          release = () => resolve(jsonResponse({ ok: true }));
        }),
    );
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    const main = within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: /^main/ });
    fireEvent.click(main);
    // The pick waits on work's save; meanwhile a navigation lands, as a create's or pick's own does a commit after
    // the state it goes with.
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    act(() => void navigateTo("/settings/profiles", profileEntry("work")));
    await act(async () => release());
    await waitFor(() => expect(main.getAttribute("aria-current")).toBe("true"));
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
  });

  it("leaves history alone when a save Edit configuration waits on finishes after a tab change unmounted the page", async () => {
    let release: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          release = () => resolve(jsonResponse({ ok: true }));
        }),
    );
    const api = render(
      <MemoryRouter initialEntries={["/settings/profiles"]}>
        <Routes>
          <Route
            path="/settings/profiles"
            element={<ProfilesSection readOnly={false} onRenamed={() => {}} editTabs={EDIT_TABS} />}
          />
          <Route path="*" element={null} />
        </Routes>
        <LocationProbe />
        <Navigator />
      </MemoryRouter>,
    );
    await selectWork(api);
    fireEvent.change(description(api), { target: { value: "client repos" } });
    fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` }));
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    // Another Settings page, as its nav link opens it; not Back or Forward, so only the unmount can stop the navigate.
    act(() => void navigateTo("/settings/theme"));
    await waitFor(() => expect(api.getByTestId("loc").textContent).toBe("/settings/theme"));
    expect(api.queryByTestId("profiles-section"), "the tab change unmounted the page").toBeNull();
    const held = newestSave("work")!;
    await act(async () => {
      release();
      await held;
    });
    // Edit configuration's wait resumes after the save it awaited; let it run before checking it didn't navigate.
    await act(async () => {});
    expect(api.getByTestId("loc").textContent, "the late save didn't open Edit configuration").toBe("/settings/theme");
  });

  it("shows a refusal that lands between a description field's render and its watch, with Try again", async () => {
    // Its layout effect runs after the field read the store in render and before the field's effect subscribes.
    function RefuseBeforeTheWatch() {
      useLayoutEffect(() => setRefusedDraft("work", { text: "client repos", outcome: "rejected" }), []);
      return null;
    }
    const api = render(
      <>
        <ProfileDescriptionField profile="work" stored="" onDraft={() => {}} flushers={{ current: new Map() }} />
        <RefuseBeforeTheWatch />
      </>,
    );
    await waitFor(() => expect(description(api).value).toBe("client repos"));
    expect(api.getByText("Couldn't save")).toBeTruthy();
    expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
  });

  it("sends a description's kept text for an action in the commit that shows the field", async () => {
    setRefusedDraft("work", { text: "client repos", outcome: "rejected" });
    const flushers = { current: new Map<string, () => Promise<SaveOutcome>>() };
    // A click can land after the field shows and before its effects run; a layout effect stands in for it.
    function ActAtOnce() {
      useLayoutEffect(() => void flushers.current.get("work")?.(), []);
      return null;
    }
    render(
      <>
        <ProfileDescriptionField profile="work" stored="" onDraft={() => {}} flushers={flushers} />
        <ActAtOnce />
      </>,
    );
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
  });

  it("makes a rename wait for a description save sent before the page came back, and stay if it's refused", async () => {
    let refuse: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          refuse = () => resolve(jsonResponse({ error: "invalid" }, 400));
        }),
    );
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "client repos" } });
    first.unmount();
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    const api = await mountAndSelectWork();
    renameTo(api, "office");
    await waitFor(() => expect(description(api).disabled, "the rename waits").toBe(true));
    expect(calls("/api/profiles/work/rename", "PATCH"), "nothing renamed while the save is out").toEqual([]);
    await act(async () => refuse());
    // Refused, the store's text is the newest, so the rename sends it again and waits on that.
    await waitFor(() => expect(sentDescriptions()).toEqual(["client repos", "client repos"]));
    expect(calls("/api/profiles/work/rename", "PATCH")).toEqual([]);
    await act(async () => refuse());
    await waitFor(() => api.getByText("The description didn't save, so work wasn't renamed."));
    expect(calls("/api/profiles/work/rename", "PATCH")).toEqual([]);
  });

  it("keeps a newer save's result over an older one that lands after it, across a remount", async () => {
    const refusals: Array<() => void> = [];
    patchWith(({ description }) =>
      description === "first"
        ? new Promise((resolve) => refusals.push(() => resolve(jsonResponse({ error: "invalid" }, 400))))
        : Promise.resolve(jsonResponse({ ok: true })),
    );
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "first" } });
    first.unmount();
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "first" });
    const older = newestSave("work")!;
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "second" } });
    await waitFor(() => api.getByText("Saved"), { timeout: 3000 });
    await act(async () => {
      refusals[0]();
      await older;
    });
    expect(refusedDraft("work"), "the older refusal isn't kept over the newer save").toBeNull();
    expect(api.queryByText("Couldn't save")).toBeNull();
  });

  it("shows a newer refusal in a field opened with an older one, until the user types there", async () => {
    let refuseSecond: () => void = () => {};
    patchWith(({ description }) =>
      description === "first"
        ? Promise.resolve(jsonResponse({ error: "invalid" }, 400))
        : new Promise((resolve) => {
            refuseSecond = () => resolve(jsonResponse({ error: "invalid" }, 400));
          }),
    );
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "first" } });
    await waitFor(() => first.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.change(description(first), { target: { value: "second" } });
    first.unmount();
    await waitFor(() =>
      expect(calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string))).toEqual(
        [{ description: "first" }, { description: "second" }],
      ),
    );
    const api = await mountAndSelectWork();
    expect(description(api).value, "it opens with the older refusal").toBe("first");
    await act(async () => refuseSecond());
    await waitFor(() => expect(description(api).value).toBe("second"));
    expect(api.getByRole("button", { name: "Try again" })).toBeTruthy();
  });

  it("keeps Try again off while a delete is under way", async () => {
    patchWith(() => Promise.resolve(jsonResponse({ error: "invalid" }, 400)));
    let finish: () => void = () => {};
    const patches = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) === "/api/profiles/work" && init?.method === "DELETE") {
        return new Promise((resolve) => {
          finish = () => resolve(jsonResponse({ ok: true }));
        });
      }
      return patches(input, init);
    });
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    await waitFor(() => api.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    expect((api.getByRole("button", { name: "Try again" }) as HTMLButtonElement).disabled).toBe(true);
    profileList = [TWO_PROFILES[0]];
    finish();
    await waitFor(() => api.getByText(/You have one Profile/));
  });

  it("shows Retry in place of Edit configuration when the pages a Profile can change didn't load, and keeps the rest", async () => {
    const retry = vi.fn();
    const api = render(
      <MemoryRouter initialEntries={["/settings/profiles"]}>
        <ProfilesSection
          readOnly={false}
          onRenamed={() => {}}
          editTabs={[]}
          editTabsError={{ message: "Failed to load settings schema.", retry }}
        />
      </MemoryRouter>,
    );
    await selectWork(api);
    expect(api.getByRole("heading", { name: "Edit configuration" })).toBeTruthy();
    expect(api.getByText("Failed to load settings schema.")).toBeTruthy();
    fireEvent.click(api.getByRole("button", { name: "Retry" }));
    expect(retry).toHaveBeenCalledTimes(1);
    expect(api.getByRole("button", { name: "Rename work" })).toBeTruthy();
    expect(description(api).disabled).toBe(false);
  });

  it("leaves a Profile opened on a phone in place when a create sent before it finishes", async () => {
    profileList = [...TWO_PROFILES];
    let finish: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) === "/api/profiles" && init?.method === "POST") {
        return new Promise((resolve) => {
          finish = () => resolve(jsonResponse({ ok: true }));
        });
      }
      return others(input, init);
    });
    const api = mount();
    const list = await api.findByRole("group", { name: "Profiles" });
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "qa" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "qa" });
    fireEvent.click(within(list).getByRole("button", { name: "work" }));
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    await act(async () => finish());
    // The create's reload is its last request; the continuation decides whether to open qa right after it.
    await waitFor(() =>
      expect(
        fetchSpy.mock.calls.filter(([u, init]) => String(u) === "/api/profiles" && !init?.method).length,
      ).toBeGreaterThan(1),
    );
    await act(async () => {});
    expect(api.getByRole("button", { name: "Rename work" }), "the create didn't open qa over work").toBeTruthy();
    act(() => void navigateTo(-1));
    await waitFor(() =>
      expect(api.getByText(/A Profile is a separate set/), "one Back returns to the list").toBeTruthy(),
    );
  });

  it("keeps a Profile picked wide while a delete from a phone's entry is out, without stepping back", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({ matches: true, addEventListener: () => {}, removeEventListener: () => {} })),
    );
    let finish: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) === "/api/profiles/work" && init?.method === "DELETE") {
        return new Promise((resolve) => {
          finish = () => resolve(jsonResponse({ ok: true }));
        });
      }
      return others(input, init);
    });
    const api = render(
      <MemoryRouter
        initialEntries={["/settings/profiles", { pathname: "/settings/profiles", ...profileEntry("work") }]}
      >
        <ProfilesSection readOnly={false} onRenamed={() => {}} editTabs={EDIT_TABS} />
        <LocationProbe />
        <Navigator />
      </MemoryRouter>,
    );
    await waitFor(() => api.getByRole("button", { name: "Rename work" }));
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    fireEvent.click(within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: "qa" }));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    profileList = [TWO_PROFILES[0], { name: "qa", is_default: false, description: "" }];
    await act(async () => finish());
    await waitFor(() =>
      expect(within(api.getByRole("group", { name: "Profiles" })).queryByRole("button", { name: /^work/ })).toBeNull(),
    );
    await act(async () => {});
    expect(api.getByRole("button", { name: "Rename qa" }), "the delete didn't step back to main").toBeTruthy();
  });

  /** Holds `method url` until the returned release is called; other requests answer as usual. */
  function hold(url: string, method: string) {
    const held = { release: () => {} };
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) =>
      String(input) === url && init?.method === method
        ? new Promise((resolve) => (held.release = () => resolve(jsonResponse({ ok: true }))))
        : others(input, init),
    );
    return held;
  }
  const wide = () =>
    vi.stubGlobal(
      "matchMedia",
      vi.fn(() => ({ matches: true, addEventListener: () => {}, removeEventListener: () => {} })),
    );
  const profilesGroup = (api: Api) => api.getByRole("group", { name: "Profiles" });

  it("deletes once on a phone when Delete is tapped twice, and shows the list after", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    const del = hold("/api/profiles/work", "DELETE");
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    profileList = [TWO_PROFILES[0], { name: "qa", is_default: false, description: "" }];
    await act(async () => del.release());
    await waitFor(() => expect(api.getByText(/A Profile is a separate set/)).toBeTruthy());
    expect(calls("/api/profiles/work", "DELETE")).toHaveLength(1);
    expect(api.queryByText("Couldn't delete work.")).toBeNull();
    expect(within(profilesGroup(api)).queryByRole("button", { name: /^work/ })).toBeNull();
  });

  it("renames once on a phone when Rename is submitted twice, and names the new Profile after", async () => {
    const rename = hold("/api/profiles/work/rename", "PATCH");
    const api = await mountAndSelectWork();
    renameTo(api, "office");
    await expectBody("/api/profiles/work/rename", "PATCH");
    fireEvent.keyDown(api.getByLabelText("Profile name"), { key: "Enter" });
    profileList = [TWO_PROFILES[0], { name: "office", is_default: false, description: "" }];
    await act(async () => rename.release());
    await waitFor(() => api.getByRole("button", { name: "Rename office" }));
    expect(calls("/api/profiles/work/rename", "PATCH")).toHaveLength(1);
    expect(api.queryByText("Couldn't rename work.")).toBeNull();
  });

  it("keeps the selected Profile opened on a phone while a create is out", async () => {
    const create = hold("/api/profiles", "POST");
    const api = mount();
    const list = await api.findByRole("group", { name: "Profiles" });
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "qa" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "qa" });
    // main is selected on load, so this opens it without a wait.
    fireEvent.click(within(list).getByRole("button", { name: /^main/ }));
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    await act(async () => create.release());
    await waitFor(() =>
      expect(
        fetchSpy.mock.calls.filter(([u, init]) => String(u) === "/api/profiles" && !init?.method).length,
      ).toBeGreaterThan(1),
    );
    await act(async () => {});
    expect(api.getByRole("button", { name: "Rename main" }), "the create didn't open qa over main").toBeTruthy();
  });

  it.each([
    ["a create", "/api/profiles", "POST"],
    ["a rename", "/api/profiles/work/rename", "PATCH"],
    ["a delete", "/api/profiles/work", "DELETE"],
  ] as const)("keeps a Profile picked on a wide screen while %s is out", async (_label, url, method) => {
    wide();
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    const request = hold(url, method);
    const api = await mountAndSelectWork();
    if (method === "POST") {
      fireEvent.click(api.getByRole("button", { name: "New Profile" }));
      fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "clients" } });
      fireEvent.click(api.getByRole("button", { name: "Create" }));
    } else if (method === "PATCH") {
      renameTo(api, "office");
    } else {
      fireEvent.click(api.getByRole("button", { name: "Delete" }));
      fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    }
    await expectBody(url, method);
    fireEvent.click(within(profilesGroup(api)).getByRole("button", { name: "qa" }));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    profileList = [
      TWO_PROFILES[0],
      ...(method === "DELETE"
        ? []
        : [{ name: method === "PATCH" ? "office" : "work", is_default: false, description: "" }]),
      { name: "qa", is_default: false, description: "" },
      ...(method === "POST" ? [{ name: "clients", is_default: false, description: "" }] : []),
    ];
    await act(async () => request.release());
    await waitFor(() =>
      expect(
        fetchSpy.mock.calls.filter(([u, init]) => String(u) === "/api/profiles" && !init?.method).length,
      ).toBeGreaterThan(1),
    );
    await act(async () => {});
    expect(api.getByRole("button", { name: "Rename qa" }), "qa stays selected").toBeTruthy();
  });

  it("deletes another Profile on a wide screen while the first delete is out", async () => {
    wide();
    // ops keeps the list on screen once work and qa are gone.
    const ops = { name: "ops", is_default: false, description: "" };
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }, ops];
    const del = hold("/api/profiles/work", "DELETE");
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await expectBody("/api/profiles/work", "DELETE");
    fireEvent.click(within(profilesGroup(api)).getByRole("button", { name: "qa" }));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    profileList = [TWO_PROFILES[0], ops];
    fireEvent.click(api.getByRole("button", { name: "Delete qa" }));
    await expectBody("/api/profiles/qa", "DELETE");
    await act(async () => del.release());
    await waitFor(() => {
      expect(within(profilesGroup(api)).queryByRole("button", { name: "qa" })).toBeNull();
      expect(within(profilesGroup(api)).queryByRole("button", { name: /^work/ })).toBeNull();
    });
    expect(calls("/api/profiles/work", "DELETE")).toHaveLength(1);
    expect(api.queryByText(/Couldn't delete/)).toBeNull();
  });

  /** Holds each list read with the list as it stood when asked for; `answer` resolves one. */
  function holdListReads() {
    const reads: Array<{ answer: () => void }> = [];
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) !== "/api/profiles" || (init?.method ?? "GET") !== "GET") return others(input, init);
      const list = profileList;
      return new Promise((resolve) => reads.push({ answer: () => resolve(jsonResponse(list)) }));
    });
    return reads;
  }

  it("keeps a second delete's list when the first delete's older list read answers after it", async () => {
    wide();
    const qa = { name: "qa", is_default: false, description: "" };
    const ops = { name: "ops", is_default: false, description: "" };
    profileList = [...TWO_PROFILES, qa, ops];
    const api = await mountAndSelectWork();
    const reads = holdListReads();
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    profileList = [TWO_PROFILES[0], qa, ops];
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await waitFor(() => expect(reads).toHaveLength(1));
    fireEvent.click(within(profilesGroup(api)).getByRole("button", { name: "qa" }));
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    profileList = [TWO_PROFILES[0], ops];
    fireEvent.click(api.getByRole("button", { name: "Delete qa" }));
    await waitFor(() => expect(reads).toHaveLength(2));
    await act(async () => reads[1]!.answer());
    await waitFor(() => expect(within(profilesGroup(api)).queryByRole("button", { name: "qa" })).toBeNull());
    await act(async () => reads[0]!.answer());
    await act(async () => {});
    expect(
      within(profilesGroup(api)).queryByRole("button", { name: "qa" }),
      "the older read brought qa back",
    ).toBeNull();
  });

  it("selects from the list shown when a delete's own list read is overtaken by a rename's", async () => {
    wide();
    const qa = { name: "qa", is_default: false, description: "" };
    profileList = [...TWO_PROFILES, qa];
    const api = mount();
    const group = await api.findByRole("group", { name: "Profiles" });
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    const rename = hold("/api/profiles/main/rename", "PATCH");
    fireEvent.click(api.getByRole("button", { name: "Rename main" }));
    const input = api.getByLabelText("Profile name");
    fireEvent.change(input, { target: { value: "home" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await expectBody("/api/profiles/main/rename", "PATCH", { new_name: "home" });
    const reads = holdListReads();
    await selectWork(api);
    fireEvent.click(api.getByRole("button", { name: "Delete" }));
    profileList = [TWO_PROFILES[0], qa];
    fireEvent.click(api.getByRole("button", { name: "Delete work" }));
    await waitFor(() => expect(reads).toHaveLength(1));
    // The rename lands and its newer read shows home; the delete's older read, naming main, answers last.
    profileList = [{ name: "home", is_default: true }, qa];
    await act(async () => rename.release());
    await waitFor(() => expect(reads).toHaveLength(2));
    await act(async () => reads[1]!.answer());
    await waitFor(() => within(group).getByRole("button", { name: /^home/ }));
    await act(async () => reads[0]!.answer());
    await waitFor(() =>
      expect(within(group).getByRole("button", { name: /^home/ }).getAttribute("aria-current")).toBe("true"),
    );
    expect(api.getByRole("button", { name: "Rename home" })).toBeTruthy();
  });

  it("keeps a newer Create's form and error when an older Create succeeds after it", async () => {
    let created: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) !== "/api/profiles" || init?.method !== "POST") return others(input, init);
      const { name } = JSON.parse(init.body as string) as { name: string };
      if (name === "main") return Promise.resolve(jsonResponse({ error: "exists" }, 409));
      return new Promise((resolve) => (created = () => resolve(jsonResponse({ ok: true }))));
    });
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    const field = api.getByLabelText("New Profile name");
    fireEvent.change(field, { target: { value: "clients" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "clients" });
    fireEvent.change(field, { target: { value: "main" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await waitFor(() => api.getByText("Couldn't create main."));
    profileList = [...TWO_PROFILES, { name: "clients", is_default: false, description: "" }];
    await act(async () => created());
    await waitFor(() => within(profilesGroup(api)).getByRole("button", { name: "clients" }));
    expect(api.getByText("Couldn't create main.")).toBeTruthy();
    expect((api.getByLabelText("New Profile name") as HTMLInputElement).value).toBe("main");
  });

  it("keeps a newer Create's error when an older Create fails after it", async () => {
    let failed: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) !== "/api/profiles" || init?.method !== "POST") return others(input, init);
      const { name } = JSON.parse(init.body as string) as { name: string };
      if (name === "main") return Promise.resolve(jsonResponse({ error: "exists" }, 409));
      return new Promise((resolve) => (failed = () => resolve(jsonResponse({ error: "boom" }, 500))));
    });
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    const field = api.getByLabelText("New Profile name");
    fireEvent.change(field, { target: { value: "clients" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "clients" });
    // Typing clears the error, so the row records every error the page shows from here on rather than reading it
    // after the gate below. Main's own error is recorded too, which shows the recording works.
    const shown = new Set<string>();
    const record = () => {
      for (const text of ["Couldn't create main.", "Couldn't create clients."]) {
        if (api.queryByText(text)) shown.add(text);
      }
    };
    const watch = new MutationObserver(record);
    watch.observe(document.body, { subtree: true, childList: true, characterData: true });
    fireEvent.change(field, { target: { value: "main" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await waitFor(() => api.getByText("Couldn't create main."));
    await act(async () => failed());
    // Create clients is accepted again only once its first request has finished, failure handling included; until
    // then, and while the new one is out, a click is ignored.
    fireEvent.change(field, { target: { value: "clients" } });
    await waitFor(() => {
      fireEvent.click(api.getByRole("button", { name: "Create" }));
      expect(calls("/api/profiles", "POST")).toHaveLength(3);
    });
    await act(async () => {});
    if (watch.takeRecords().length) record();
    watch.disconnect();
    expect(calls("/api/profiles", "POST")).toHaveLength(3);
    expect(shown.has("Couldn't create main.")).toBe(true);
    expect(shown.has("Couldn't create clients.")).toBe(false);
  });

  // Holds each named Create, and the rename of work, until the row answers it.
  function holdNameRequests() {
    const answer = new Map<string, (ok: boolean) => void>();
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      const url = String(input);
      const key =
        url === "/api/profiles" && init?.method === "POST"
          ? (JSON.parse(init.body as string) as { name: string }).name
          : url === "/api/profiles/work/rename" && init?.method === "PATCH"
            ? "rename"
            : null;
      if (key === null) return others(input, init);
      return new Promise((resolve) =>
        answer.set(key, (ok) => resolve(ok ? jsonResponse({ ok: true }) : jsonResponse({ error: "boom" }, 500))),
      );
    });
    return (key: string, ok: boolean) => act(async () => answer.get(key)!(ok));
  }
  const createNamed = async (api: Awaited<ReturnType<typeof mountAndSelectWork>>, name: string) => {
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: name } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await waitFor(() =>
      expect(calls("/api/profiles", "POST").map(([, init]) => JSON.parse(init!.body as string).name)).toContain(name),
    );
  };

  it("shows an older Create's failure once a newer Create has succeeded", async () => {
    const answer = holdNameRequests();
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    await createNamed(api, "clients");
    await createNamed(api, "beta");
    profileList = [...TWO_PROFILES, { name: "beta", is_default: false, description: "" }];
    await answer("beta", true);
    await waitFor(() => expect(api.queryByLabelText("New Profile name")).toBeNull());
    await answer("clients", false);
    await waitFor(() => api.getByText("Couldn't create clients."));
  });

  it("shows a rename's failure once a newer Create has succeeded", async () => {
    const answer = holdNameRequests();
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "Rename work" }));
    const input = api.getByLabelText("Profile name");
    fireEvent.change(input, { target: { value: "clients" } });
    fireEvent.keyDown(input, { key: "Enter" });
    await expectBody("/api/profiles/work/rename", "PATCH", { new_name: "clients" });
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    await createNamed(api, "beta");
    profileList = [...TWO_PROFILES, { name: "beta", is_default: false, description: "" }];
    await answer("beta", true);
    await waitFor(() => expect(api.queryByLabelText("New Profile name")).toBeNull());
    await answer("rename", false);
    await waitFor(() => api.getByText("Couldn't rename work."));
  });

  // Which way an older failure goes while the newer one is out is pinned in lateFailure.test.ts; this row shows a
  // parked one reaching the banner once the newer Create closes its form.
  it("shows an older Create's failure once the newer Create still out succeeds", async () => {
    const answer = holdNameRequests();
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    await createNamed(api, "clients");
    await createNamed(api, "beta");
    await answer("clients", false);
    expect(api.getByLabelText("New Profile name")).toBeTruthy();
    profileList = [...TWO_PROFILES, { name: "beta", is_default: false, description: "" }];
    await answer("beta", true);
    await waitFor(() => api.getByText("Couldn't create clients."));
    expect(api.queryByLabelText("New Profile name")).toBeNull();
  });

  it("closes the form when a Create sent twice while it is out succeeds", async () => {
    let created: () => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) => {
      if (String(input) !== "/api/profiles" || init?.method !== "POST") return others(input, init);
      return new Promise((resolve) => (created = () => resolve(jsonResponse({ ok: true }))));
    });
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "clients" } });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await expectBody("/api/profiles", "POST", { name: "clients" });
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    expect(calls("/api/profiles", "POST")).toHaveLength(1);
    profileList = [...TWO_PROFILES, { name: "clients", is_default: false, description: "" }];
    await act(async () => created());
    await waitFor(() => within(profilesGroup(api)).getByRole("button", { name: "clients" }));
    await waitFor(() => expect(api.queryByLabelText("New Profile name")).toBeNull());
  });

  it("opens a Profile once on a phone when it is tapped twice while a save holds the pick", async () => {
    profileList = [...TWO_PROFILES, { name: "qa", is_default: false, description: "" }];
    let release: () => void = () => {};
    patchWith(
      () =>
        new Promise((resolve) => {
          release = () => resolve(jsonResponse({ ok: true }));
        }),
    );
    const api = await mountAndSelectWork();
    fireEvent.change(description(api), { target: { value: "client repos" } });
    act(() => void navigateTo(-1));
    const qa = await waitFor(() =>
      within(api.getByRole("group", { name: "Profiles" })).getByRole("button", { name: "qa" }),
    );
    fireEvent.click(qa);
    fireEvent.click(qa);
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
    const held = newestSave("work")!;
    await act(async () => {
      release();
      await held;
    });
    await waitFor(() => api.getByRole("button", { name: "Rename qa" }));
    act(() => void navigateTo(-1));
    // The list's explainer shows only when no Profile page is open; the phone hides the rest with CSS jsdom ignores.
    await waitFor(() =>
      expect(api.getByText(/A Profile is a separate set/), "one Back returns to the list").toBeTruthy(),
    );
  });

  it("sends nothing from a hidden field kept with older refused text once a newer save commits", async () => {
    let commitSecond: () => void = () => {};
    patchWith(({ description }) =>
      description === "first"
        ? Promise.resolve(jsonResponse({ error: "invalid" }, 400))
        : new Promise((resolve) => {
            commitSecond = () => resolve(jsonResponse({ ok: true }));
          }),
    );
    const sent = () =>
      calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string).description);
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "first" } });
    await waitFor(() => first.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.change(description(first), { target: { value: "second" } });
    first.unmount();
    await waitFor(() => expect(sent()).toEqual(["first", "second"]));
    // The page opens on main, keeping a hidden field for work with its refused text.
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    const held = newestSave("work")!;
    await act(async () => {
      commitSecond();
      await held;
    });
    api.unmount();
    expect(sent(), "the hidden field doesn't resend the older text").toEqual(["first", "second"]);
  });

  it("drops the refused text a field opened with once a newer save commits, and resends nothing", async () => {
    let commitSecond: () => void = () => {};
    patchWith(({ description }) =>
      description === "first"
        ? Promise.resolve(jsonResponse({ error: "invalid" }, 400))
        : new Promise((resolve) => {
            commitSecond = () => resolve(jsonResponse({ ok: true }));
          }),
    );
    const sent = () =>
      calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string).description);
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "first" } });
    await waitFor(() => first.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.change(description(first), { target: { value: "second" } });
    first.unmount();
    await waitFor(() => expect(sent()).toEqual(["first", "second"]));
    const api = await mountAndSelectWork();
    expect(description(api).value, "it opens with the older refusal").toBe("first");
    const held = newestSave("work")!;
    await act(async () => {
      commitSecond();
      await held;
    });
    await waitFor(() => expect(description(api).value).toBe("second"));
    expect(api.queryByRole("button", { name: "Try again" })).toBeNull();
    api.unmount();
    expect(sent(), "nothing resends the older text").toEqual(["first", "second"]);
  });

  it.each([
    ["commits", true, ["first", "second"]],
    // Refused, the store holds second, so that is what goes again.
    ["is refused", false, ["first", "second", "second"]],
  ] as const)(
    "sends no older text when the page leaves again before a newer save answers, which then %s",
    async (_label, secondCommits, want) => {
      // First refused, second typed, the page left and came back on main, then left again while second is still out.
      let answerSecond: () => void = () => {};
      patchWith(({ description }) =>
        description === "first"
          ? Promise.resolve(jsonResponse({ error: "invalid" }, 400))
          : new Promise((resolve) => {
              answerSecond = () =>
                resolve(secondCommits ? jsonResponse({ ok: true }) : jsonResponse({ error: "invalid" }, 400));
            }),
      );
      const sent = () =>
        calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string).description);
      const first = await mountAndSelectWork();
      fireEvent.change(description(first), { target: { value: "first" } });
      await waitFor(() => first.getByText("Couldn't save"), { timeout: 3000 });
      fireEvent.change(description(first), { target: { value: "second" } });
      first.unmount();
      await waitFor(() => expect(sent()).toEqual(["first", "second"]));
      const again = mount();
      await waitFor(() => again.getByRole("button", { name: "Rename main" }));
      const held = newestSave("work")!;
      again.unmount();
      expect(sent(), "nothing goes while second is out").toEqual(["first", "second"]);
      await act(async () => {
        answerSecond();
        await held;
      });
      await waitFor(() => expect(sent()).toEqual(want));
    },
  );

  it("makes a rename opened with older refused text wait for a newer save, and send no older text", async () => {
    let commitSecond: () => void = () => {};
    patchWith(({ description }) =>
      description === "first"
        ? Promise.resolve(jsonResponse({ error: "invalid" }, 400))
        : new Promise((resolve) => {
            commitSecond = () => resolve(jsonResponse({ ok: true }));
          }),
    );
    const sent = () =>
      calls("/api/profiles/work/settings", "PATCH").map(([, init]) => JSON.parse(init!.body as string).description);
    const first = await mountAndSelectWork();
    fireEvent.change(description(first), { target: { value: "first" } });
    await waitFor(() => first.getByText("Couldn't save"), { timeout: 3000 });
    fireEvent.change(description(first), { target: { value: "second" } });
    first.unmount();
    await waitFor(() => expect(sent()).toEqual(["first", "second"]));
    const api = await mountAndSelectWork();
    renameTo(api, "office");
    await waitFor(() => expect(description(api).disabled, "the rename waits").toBe(true));
    expect(sent(), "the field's older text doesn't go").toEqual(["first", "second"]);
    expect(calls("/api/profiles/work/rename", "PATCH")).toEqual([]);
    await act(async () => commitSecond());
    await waitFor(() => expect(calls("/api/profiles/work/rename", "PATCH")).toHaveLength(1));
    expect(sent()).toEqual(["first", "second"]);
  });

  it("treats a Profile named constructor like any other", async () => {
    profileList = [TWO_PROFILES[0], { name: "constructor", is_default: false, description: "" }];
    const api = mount();
    await waitFor(() => api.getByRole("button", { name: "Rename main" }));
    expect(api.queryByRole("alert")).toBeNull();
    expect(api.queryAllByRole("textbox", { name: "Description", hidden: true })).toHaveLength(1);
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
    const work = within(list).getByRole("button", { name: "work" });
    fireEvent.click(work);
    await waitFor(() => expect(work.getAttribute("aria-current")).toBe("true"));
    await waitFor(() =>
      expect(
        fetchSpy.mock.calls.some(([u, init]) => String(u) === "/api/profiles/work/settings" && !init?.method),
      ).toBe(true),
    );
    fireEvent.change(description(api), { target: { value: "client repos" } });

    releaseLoad();
    // "echo global" renders only after the load's `.then` has applied.
    await waitFor(() => api.getByText("echo global"));
    expect(description(api).value).toBe("client repos");
    await expectBody("/api/profiles/work/settings", "PATCH", { description: "client repos" });
  });

  it("with one Profile shows its name, New Profile and its configuration, and nothing to pick, rename or delete", async () => {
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
    await waitFor(() => api.getByText("echo global"));
    expect(api.getByRole("heading", { name: "Edit configuration" })).toBeTruthy();
    await api.findByTestId("mcp-toggle-docs");
    expect(fetchSpy.mock.calls.some(([u]) => String(u) === "/api/mcp/toggles?profile=main")).toBe(true);
    fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` }));
    await waitFor(() => expect(api.getByTestId("loc").textContent).toBe("/settings/theme?profile=main"));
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
