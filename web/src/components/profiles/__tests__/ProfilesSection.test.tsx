// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, waitFor, within } from "@testing-library/react";
import { useEffect } from "react";
import { MemoryRouter, useLocation, useNavigate, type NavigateFunction } from "react-router-dom";
import { ProfilesSection } from "../ProfilesSection";
import { DESCRIPTION_SAVE_DELAY_MS } from "../ProfileDescriptionField";
import { newestSave, profileNamed, refusedDraft } from "../refusedDrafts";
import { settingsPage, type TabId } from "../../settings/settingsRoutes";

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

function mount(readOnly?: boolean, onRenamed: () => void = () => {}) {
  return render(
    <MemoryRouter initialEntries={["/settings/profiles"]}>
      <ProfilesSection readOnly={readOnly} onRenamed={onRenamed} editTabs={EDIT_TABS} />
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

/** Resolves once `field`, locked now, takes edits again. */
function unlocked(field: HTMLInputElement) {
  expect(field.disabled).toBe(true);
  return new Promise<void>((resolve) => {
    new MutationObserver((_, observer) => {
      if (field.disabled) return;
      observer.disconnect();
      resolve();
    }).observe(field, { attributeFilter: ["disabled"] });
  });
}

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
    await waitFor(() => api.getByText("Couldn't rename work (409)."));
    expect(description(api).disabled).toBe(false);
    expect(description(api).value).toBe("client repos");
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
    const resent = Promise.withResolvers<void>();
    patchWith(() => {
      if (sentDescriptions().length === 2) resent.resolve();
      return Promise.resolve(refuse ? jsonResponse({ error: "invalid" }, 400) : jsonResponse({ ok: true }));
    });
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
    expect(await newestSave("work")).toBe("rejected");
    expect(sentDescriptions(), "the unmount sends the waiting text").toEqual(["client repos"]);
    const api = mount();
    await waitFor(() => api.getByText("The description for work didn't save. Open work to try again."));
    fireEvent.click(api.getByRole("button", { name: `${settingsPage("theme").label} \u2192` }));
    // The field is locked until the check ends, so without a resend this fails by name instead of timing out.
    await Promise.race([resent.promise, unlocked(description(api))]);
    expect(sentDescriptions(), "work's text is sent again first").toHaveLength(2);
    await waitFor(() => expect(description(api).disabled, "the check has settled").toBe(false));
    expect(api.getByTestId("loc").textContent).toBe("/settings/profiles");
    await selectWork(api);
    expect(description(api).value).toBe("client repos");
    expect(api.getByText("Couldn't save")).toBeTruthy();
    refuse = false;
    fireEvent.click(api.getByRole("button", { name: "Try again" }));
    expect(await newestSave("work")).toBe("committed");
    await waitFor(() => api.getByText("Saved"));
    expect(sentDescriptions()).toEqual(["client repos", "client repos", "client repos"]);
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

  // One Create or rename at a time: while one is out, its submit, New Profile and Rename wait; Cancel still closes.
  it.each([
    { kind: "Create", url: "/api/profiles", method: "POST", busy: "Creating…" },
    { kind: "rename", url: "/api/profiles/work/rename", method: "PATCH", busy: "Renaming…" },
  ])("takes one $kind at a time, opening no other name form while it is out", async ({ kind, url, method, busy }) => {
    const request = hold(url, method);
    const api = await mountAndSelectWork();
    if (kind === "Create") {
      fireEvent.click(api.getByRole("button", { name: "New Profile" }));
      fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "clients" } });
      fireEvent.keyDown(api.getByLabelText("New Profile name"), { key: "Enter" });
    } else renameTo(api, "clients");
    await expectBody(url, method);
    const submit = api.getByRole("button", { name: busy });
    expect(submit).toHaveProperty("disabled", true);
    expect(submit.getAttribute("aria-busy")).toBe("true");
    fireEvent.keyDown(api.getByLabelText(kind === "Create" ? "New Profile name" : "Profile name"), { key: "Enter" });
    fireEvent.click(api.getByRole("button", { name: "Cancel" }));
    expect(api.queryByRole("button", { name: busy })).toBeNull();
    for (const name of ["New Profile", "Rename work"]) {
      expect(api.getByRole("button", { name })).toHaveProperty("disabled", true);
      fireEvent.click(api.getByRole("button", { name }));
    }
    expect(api.queryByLabelText("New Profile name")).toBeNull();
    expect(api.queryByLabelText("Profile name")).toBeNull();
    expect(calls(url, method)).toHaveLength(1);
    profileList =
      kind === "Create"
        ? [...TWO_PROFILES, { name: "clients", is_default: false, description: "" }]
        : [TWO_PROFILES[0], { name: "clients", is_default: false, description: "" }];
    await act(async () => request.release());
    await waitFor(() => expect(api.getByRole("button", { name: "New Profile" })).toHaveProperty("disabled", false));
  });

  // The name is checked before anything is sent: the Daemon's own rules, and a name the list already has in any case.
  it.each([
    ["Create", "   ", "Name is required"],
    ["Create", "two words", "Only letters, digits, hyphens, and underscores"],
    ["Create", "a".repeat(65), "At most 64 characters"],
    ["Create", "all", "'all' is reserved"],
    ["Create", "ALL", "'all' is reserved"],
    ["Create", "work", "A Profile named work already exists"],
    ["Create", "Work", "A Profile named work already exists"],
    ["rename", "Main", "A Profile named main already exists"],
  ])("refuses a %s to %j before sending it", async (kind, name, message) => {
    const api = await mountAndSelectWork();
    if (kind === "Create") {
      fireEvent.click(api.getByRole("button", { name: "New Profile" }));
      fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: name } });
      fireEvent.keyDown(api.getByLabelText("New Profile name"), { key: "Enter" });
    } else renameTo(api, name);
    await waitFor(() => api.getByText(message));
    expect(calls("/api/profiles", "POST")).toHaveLength(0);
    expect(calls("/api/profiles/work/rename", "PATCH")).toHaveLength(0);
  });

  it.each([
    ["only changes its case", "Work", true],
    ["keeps its name", "work", false],
  ])("handles a rename that %s", async (_label, name, sent) => {
    const api = await mountAndSelectWork();
    renameTo(api, name);
    if (sent) await expectBody("/api/profiles/work/rename", "PATCH", { new_name: name });
    else await waitFor(() => expect(api.queryByLabelText("Profile name")).toBeNull());
    expect(calls("/api/profiles/work/rename", "PATCH")).toHaveLength(sent ? 1 : 0);
    expect(api.queryByText(/already exists/)).toBeNull();
  });

  it("clears a failed Create's reason as soon as it's sent again", async () => {
    let answer: (response: Response) => void = () => {};
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) =>
      String(input) === "/api/profiles" && init?.method === "POST"
        ? new Promise<Response>((resolve) => (answer = resolve))
        : others(input, init),
    );
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "beta" } });
    fireEvent.keyDown(api.getByLabelText("New Profile name"), { key: "Enter" });
    await expectBody("/api/profiles", "POST");
    await act(async () => answer(jsonResponse({ message: "disk full" }, 400)));
    await waitFor(() => api.getByText("Couldn't create beta: disk full."));
    fireEvent.click(api.getByRole("button", { name: "Create" }));
    await waitFor(() => expect(calls("/api/profiles", "POST")).toHaveLength(2));
    await waitFor(() => api.getByRole("button", { name: "Creating…" }));
    expect(api.queryByText(/Couldn't create beta/), "the old reason, while the retry is out").toBeNull();
    profileList = [...TWO_PROFILES, { name: "beta", is_default: false, description: "" }];
    await act(async () => answer(jsonResponse({ ok: true })));
    await waitFor(() => expect(api.queryByLabelText("New Profile name")).toBeNull());
  });

  // Anything the Daemon still refuses says why, as it said it.
  it.each<[string, () => Response | Promise<Response>, string]>([
    [
      "a refusal with a message",
      () => jsonResponse({ error: "create_failed", message: "Cannot create profile 'beta'" }, 400),
      ": Cannot create profile 'beta'.",
    ],
    [
      "a busy lifecycle",
      () => jsonResponse({ error: "lifecycle_busy", message: "Daemon lifecycle is busy" }, 409),
      ": Daemon lifecycle is busy.",
    ],
    ["a 503 with no body", () => new Response("", { status: 503 }), " (503)."],
    ["a long message, trimmed", () => jsonResponse({ message: "x".repeat(250) }, 400), `: ${"x".repeat(200)}.`],
    ["no answer", () => Promise.reject(new TypeError("Failed to fetch")), ": the Daemon didn't answer."],
  ])("shows %s on a failed Create and rename", async (_label, respond, why) => {
    const others = fetchSpy.getMockImplementation()!;
    fetchSpy.mockImplementation((input, init) =>
      (String(input) === "/api/profiles" && init?.method === "POST") ||
      (String(input) === "/api/profiles/work/rename" && init?.method === "PATCH")
        ? Promise.resolve().then(respond)
        : others(input, init),
    );
    const api = await mountAndSelectWork();
    fireEvent.click(api.getByRole("button", { name: "New Profile" }));
    fireEvent.change(api.getByLabelText("New Profile name"), { target: { value: "beta" } });
    fireEvent.keyDown(api.getByLabelText("New Profile name"), { key: "Enter" });
    await waitFor(() => api.getByText(`Couldn't create beta${why}`));
    fireEvent.click(api.getByRole("button", { name: "Cancel" }));
    renameTo(api, "beta");
    await waitFor(() => api.getByText(`Couldn't rename work${why}`));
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

  it("hides every change in read-only mode", async () => {
    const api = await mountAndSelectWork(true);
    for (const name of ["New Profile", "Rename work", "Make default", "Delete"]) {
      expect(api.queryByRole("button", { name })).toBeNull();
    }
    expect(description(api).disabled).toBe(true);
  });
});
