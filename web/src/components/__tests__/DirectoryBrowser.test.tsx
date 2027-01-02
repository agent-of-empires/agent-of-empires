// @vitest-environment jsdom

import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

import type * as Api from "../../lib/api";
import type { BrowseResponse } from "../../lib/types";

const browseFilesystem = vi.fn();
const getHomePath = vi.fn();

vi.mock("../../lib/api", () => ({
  browseFilesystem: (...args: unknown[]) => browseFilesystem(...args),
  getHomePath: () => getHomePath(),
}));

import { DirectoryBrowser } from "../DirectoryBrowser";

type BrowseResult = BrowseResponse & { ok: boolean };

function response(entries: BrowseResponse["entries"]): BrowseResult {
  return { entries, has_more: false, ok: true };
}

function dir(name: string, path = `/home/user/${name}`) {
  return { name, path, is_dir: true, is_git_repo: false };
}

afterEach(() => {
  window.localStorage.clear();
  browseFilesystem.mockReset();
  getHomePath.mockReset();
});

describe("DirectoryBrowser", () => {
  it("falls back to home when the initial path cannot be loaded, and selects it via 'Use this folder'", async () => {
    getHomePath.mockResolvedValue("/home/user");
    browseFilesystem.mockImplementation(async (path: string) => {
      if (path === "/missing") return { entries: [], has_more: false, ok: false };
      return response([dir("project")]);
    });
    const onSelect = vi.fn();

    render(<DirectoryBrowser initialPath="/missing" onSelect={onSelect} />);

    await expect(screen.findByRole("option", { name: /project/i })).resolves.toBeTruthy();
    expect(browseFilesystem).toHaveBeenNthCalledWith(1, "/missing", 100, undefined, false);
    expect(browseFilesystem).toHaveBeenNthCalledWith(2, "/home/user", 100, undefined, false);
    // The current folder is selectable even when it is not a git repo.
    fireEvent.click(screen.getByRole("button", { name: /use this folder/i }));
    expect(onSelect).toHaveBeenCalledWith("/home/user");
  });

  it("allows a root fallback on initial load when Home cannot be found", async () => {
    getHomePath.mockResolvedValue(null);
    browseFilesystem.mockResolvedValue(response([dir("folder", "/folder")]));
    render(<DirectoryBrowser onSelect={vi.fn()} />);

    await screen.findByRole("option", { name: "folder" });
    expect(browseFilesystem).toHaveBeenCalledExactlyOnceWith("/", 100, undefined, false);
  });

  it("retries the startup root listing when Home is unavailable", async () => {
    getHomePath.mockResolvedValue(null);
    browseFilesystem
      .mockResolvedValueOnce({ entries: [], has_more: false, ok: false })
      .mockResolvedValueOnce(response([dir("folder", "/folder")]));
    render(<DirectoryBrowser onSelect={vi.fn()} />);

    const retry = await screen.findByRole("button", { name: "Retry" });
    expect(browseFilesystem).toHaveBeenCalledExactlyOnceWith("/", 100, undefined, false);
    await act(async () => fireEvent.click(retry));

    expect(browseFilesystem.mock.calls.map(([path]) => path)).toEqual(["/", "/"]);
    expect(getHomePath).toHaveBeenCalledOnce();
    expect(screen.getByRole("option", { name: "folder" })).toBeTruthy();
  });

  it.each(["initial", "saved"])("keeps Home Retry after a stale %s browse settles", async (source) => {
    const startupPath = "/home/user/previous";
    const startup = Promise.withResolvers<BrowseResult>();
    if (source === "saved") window.localStorage.setItem("aoe-last-browse-dir", startupPath);
    getHomePath.mockResolvedValueOnce(null).mockResolvedValue("/home/user");
    browseFilesystem.mockReturnValueOnce(startup.promise).mockResolvedValue(response([dir("project")]));
    render(<DirectoryBrowser initialPath={source === "initial" ? startupPath : undefined} onSelect={vi.fn()} />);
    await waitFor(() => expect(browseFilesystem).toHaveBeenCalledExactlyOnceWith(startupPath, 100, undefined, false));

    fireEvent.click(screen.getByRole("button", { name: "~" }));
    await screen.findByRole("button", { name: "Retry" });
    await act(async () => startup.resolve(response([dir("stale")])));

    expect(getHomePath).toHaveBeenCalledOnce();
    expect(browseFilesystem).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole("button", { name: "Retry" }));
    await screen.findByRole("option", { name: "project" });
    expect(getHomePath).toHaveBeenCalledTimes(2);
    expect(browseFilesystem).toHaveBeenLastCalledWith("/home/user", 100, "", false);
  });

  it("applies a filter entered before the saved directory finishes restoring", async () => {
    vi.useFakeTimers();
    try {
      const savedPath = "/home/user/workspaces";
      const restore = Promise.withResolvers<BrowseResult>();
      const matching = dir("project", `${savedPath}/project`);
      window.localStorage.setItem("aoe-last-browse-dir", savedPath);
      browseFilesystem.mockReturnValueOnce(restore.promise).mockResolvedValueOnce(response([matching]));
      render(<DirectoryBrowser onSelect={vi.fn()} />);
      await act(async () => {});
      expect(browseFilesystem).toHaveBeenCalledExactlyOnceWith(savedPath, 100, undefined, false);

      fireEvent.change(screen.getByPlaceholderText("Type to filter..."), { target: { value: "project" } });
      await act(() => vi.advanceTimersByTimeAsync(150));
      expect(browseFilesystem).toHaveBeenCalledTimes(1);

      await act(async () => restore.resolve(response([matching, dir("notes", `${savedPath}/notes`)])));
      expect(screen.getByRole("option", { name: "notes" })).toBeTruthy();
      await act(() => vi.advanceTimersByTimeAsync(150));

      expect(browseFilesystem).toHaveBeenNthCalledWith(2, savedPath, 100, "project", false);
      expect(screen.getByRole("option", { name: "project" })).toBeTruthy();
      expect(screen.queryByRole("option", { name: "notes" })).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("goes home even with a filter still waiting to be applied", async () => {
    vi.useFakeTimers();
    try {
      const home = Promise.withResolvers<string>();
      getHomePath.mockReturnValue(home.promise);
      browseFilesystem.mockResolvedValue(response([dir("project")]));
      render(<DirectoryBrowser initialPath="/home/user/a" onSelect={vi.fn()} />);
      await act(async () => {});

      fireEvent.change(screen.getByPlaceholderText("Type to filter..."), { target: { value: "proj" } });
      fireEvent.click(screen.getByRole("button", { name: "~" }));
      act(() => vi.advanceTimersByTime(1000));
      await act(async () => home.resolve("/home/user"));

      expect(browseFilesystem.mock.calls.map(([path]) => path)).toEqual(["/home/user/a", "/home/user"]);
    } finally {
      vi.useRealTimers();
    }
  });

  it.each(["filter", "hidden folders"])("keeps pending Home when %s changes", async (option) => {
    vi.useFakeTimers();
    try {
      const home = Promise.withResolvers<string>();
      getHomePath.mockReturnValue(home.promise);
      browseFilesystem
        .mockResolvedValueOnce(response([dir("old-child")]))
        .mockResolvedValue(response([dir("new-child")]));
      render(<DirectoryBrowser initialPath="/home/user/a" onSelect={vi.fn()} />);
      await act(async () => {});
      expect(screen.getByRole("option", { name: "old-child" })).toBeTruthy();

      fireEvent.click(screen.getByRole("button", { name: "~" }));
      expect(getHomePath).toHaveBeenCalledOnce();
      if (option === "filter") {
        fireEvent.change(screen.getByPlaceholderText("Type to filter..."), { target: { value: "new" } });
        await act(() => vi.advanceTimersByTimeAsync(150));
      } else {
        fireEvent.click(screen.getByRole("checkbox", { name: "Show hidden folders" }));
      }
      // Neither option can browse the old folder while the Home lookup is still pending.
      expect(browseFilesystem).toHaveBeenCalledTimes(1);
      await act(async () => home.resolve("/home/user"));

      expect(browseFilesystem).toHaveBeenLastCalledWith(
        "/home/user",
        100,
        option === "filter" ? "new" : "",
        option === "hidden folders",
      );
      expect(screen.getByRole("option", { name: "new-child" })).toBeTruthy();
      expect(getHomePath).toHaveBeenCalledOnce();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps Home and its filter when hidden folders change during a listing retry", async () => {
    vi.useFakeTimers();
    try {
      const homeBrowse = Promise.withResolvers<BrowseResult>();
      const retryBrowse = Promise.withResolvers<BrowseResult>();
      const home = "/home/user";
      getHomePath.mockResolvedValue(home);
      browseFilesystem
        .mockResolvedValueOnce(response([dir("previous-child")]))
        .mockReturnValueOnce(homeBrowse.promise)
        .mockReturnValueOnce(retryBrowse.promise)
        .mockResolvedValueOnce(response([dir(".project")]));
      render(<DirectoryBrowser initialPath={`${home}/previous`} onSelect={vi.fn()} />);
      await act(async () => {});
      expect(screen.getByRole("option", { name: "previous-child" })).toBeTruthy();
      await act(async () => fireEvent.click(screen.getByRole("button", { name: "~" })));
      expect(browseFilesystem).toHaveBeenLastCalledWith(home, 100, undefined, false);

      const filter = screen.getByPlaceholderText("Type to filter...");
      fireEvent.change(filter, { target: { value: "project" } });
      await act(async () => homeBrowse.resolve({ entries: [], has_more: false, ok: false }));
      await act(async () => fireEvent.click(screen.getByRole("button", { name: "Retry" })));
      expect(browseFilesystem).toHaveBeenCalledTimes(3);

      await act(async () => fireEvent.click(screen.getByRole("checkbox", { name: "Show hidden folders" })));
      expect(browseFilesystem).toHaveBeenNthCalledWith(4, home, 100, "project", true);
      expect(browseFilesystem).toHaveBeenNthCalledWith(3, home, 100, "project", false);
      await act(async () => retryBrowse.resolve(response([dir("stale-project")])));
      expect(browseFilesystem).toHaveBeenCalledTimes(4);
      expect(getHomePath).toHaveBeenCalledOnce();
      expect(screen.getByRole("option", { name: ".project" })).toBeTruthy();
      expect(screen.queryByRole("option", { name: "stale-project" })).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("applies a due filter to Home before the new breadcrumb commits", async () => {
    vi.useFakeTimers();
    try {
      const homeBrowse = Promise.withResolvers<BrowseResult>();
      getHomePath.mockResolvedValue("/home/user");
      browseFilesystem
        .mockResolvedValueOnce(response([dir("old-child")]))
        .mockReturnValueOnce(homeBrowse.promise)
        .mockResolvedValue(response([dir("filtered-child")]));
      render(<DirectoryBrowser initialPath="/home/user/previous" onSelect={vi.fn()} />);
      await act(async () => {});
      expect(screen.getByRole("option", { name: "old-child" })).toBeTruthy();
      await act(async () => {
        fireEvent.click(screen.getByRole("button", { name: "~" }));
      });
      expect(browseFilesystem).toHaveBeenLastCalledWith("/home/user", 100, undefined, false);
      fireEvent.change(screen.getByPlaceholderText("Type to filter..."), { target: { value: "filtered" } });

      await act(async () => {
        homeBrowse.resolve(response([dir("unfiltered-child")]));
        await homeBrowse.promise;
        // The response continuation ran, but React has not committed the new path.
        expect(screen.getByTitle("/home/user/previous")).toBeTruthy();
        vi.advanceTimersByTime(150);
        expect(browseFilesystem).toHaveBeenLastCalledWith("/home/user", 100, "filtered", false);
      });
      expect(screen.getByRole("option", { name: "filtered-child" })).toBeTruthy();
      expect(screen.getByTitle("/home/user")).toBeTruthy();
    } finally {
      vi.useRealTimers();
    }
  });

  it("ignores stale browse responses after a newer navigation finishes", async () => {
    getHomePath.mockResolvedValue("/home/user");
    let resolveSlow!: (value: BrowseResponse & { ok: boolean }) => void;
    const slowResponse = new Promise<BrowseResponse & { ok: boolean }>((resolve) => {
      resolveSlow = resolve;
    });
    browseFilesystem
      .mockResolvedValueOnce(response([dir("slow")]))
      .mockReturnValueOnce(slowResponse)
      .mockResolvedValueOnce(response([dir("newer-child")]));

    render(<DirectoryBrowser onSelect={vi.fn()} />);

    await screen.findByRole("option", { name: /slow/i });
    fireEvent.click(screen.getByRole("option", { name: /slow/i }));
    fireEvent.click(screen.getByRole("button", { name: "user" }));

    await screen.findByRole("option", { name: /newer-child/i });
    expect(browseFilesystem).toHaveBeenNthCalledWith(2, "/home/user/slow", 100, undefined, false);
    expect(browseFilesystem).toHaveBeenNthCalledWith(3, "/home/user", 100, undefined, false);

    await act(async () => {
      resolveSlow(response([dir("stale-child", "/home/user/slow/stale-child")]));
      await slowResponse;
    });
    expect(screen.queryByRole("option", { name: /stale-child/i })).toBeNull();
    expect(screen.getByRole("option", { name: /newer-child/i })).toBeTruthy();
  });

  it("requests hidden folders when the toggle is on, keeping the filter and resetting pagination", async () => {
    getHomePath.mockResolvedValue("/home/user");
    const firstPage = Array.from({ length: 100 }, (_, i) => dir(`project-${i + 1}`));
    browseFilesystem.mockImplementation(
      async (_path: string, _limit: number, _filter?: string, showHidden?: boolean) => {
        if (showHidden) return response([dir(".hidden-proj", "/home/user/.hidden-proj")]);
        return { entries: firstPage, has_more: true, ok: true };
      },
    );

    render(<DirectoryBrowser onSelect={vi.fn()} />);

    await screen.findByRole("option", { name: "project-1" });
    // Page past the first 100 so the toggle has an expanded limit to reset.
    fireEvent.click(screen.getByRole("button", { name: /load 100 more/i }));
    await waitFor(() => {
      expect(browseFilesystem).toHaveBeenCalledWith("/home/user", 200, "", false);
    });

    fireEvent.change(screen.getByPlaceholderText("Type to filter..."), {
      target: { value: "proj" },
    });
    await waitFor(() => {
      expect(browseFilesystem).toHaveBeenCalledWith("/home/user", 100, "proj", false);
    });

    fireEvent.click(screen.getByRole("checkbox", { name: /show hidden folders/i }));

    await waitFor(() => {
      expect(browseFilesystem).toHaveBeenLastCalledWith("/home/user", 100, "proj", true);
    });
    await expect(screen.findByRole("option", { name: /\.hidden-proj/ })).resolves.toBeTruthy();
  });
});

describe("DirectoryBrowser HTTP navigation", () => {
  const server = setupServer();
  beforeAll(() => server.listen({ onUnhandledRequest: "error" }));
  afterAll(() => server.close());
  afterEach(() => server.resetHandlers());
  beforeEach(async () => {
    const actual = await vi.importActual<typeof Api>("../../lib/api");
    browseFilesystem.mockImplementation(actual.browseFilesystem);
    getHomePath.mockImplementation(actual.getHomePath);
    server.use(http.get("*/api/filesystem/home", () => HttpResponse.json({ path: "/home/user" })));
  });

  it("loads the immediate parent when Up is clicked", async () => {
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path")!;
        paths.push(path);
        const name = path === "/home/user/workspaces" ? "sibling-project" : "nested-child";
        return HttpResponse.json({ entries: [dir(name, `${path}/${name}`)], has_more: false });
      }),
    );
    const onSelect = vi.fn();
    render(<DirectoryBrowser initialPath="/home/user/workspaces/project" onSelect={onSelect} />);
    await screen.findByRole("option", { name: "nested-child" });

    fireEvent.click(screen.getByRole("option", { name: /parent directory/i }));

    await screen.findByRole("option", { name: "sibling-project" });
    expect(paths).toEqual(["/home/user/workspaces/project", "/home/user/workspaces"]);
    fireEvent.click(screen.getByRole("button", { name: /use this folder/i }));
    expect(onSelect).toHaveBeenCalledWith("/home/user/workspaces");
  });

  it.each([
    ["team", "/home/user/workspaces/team"],
    ["project", "/home/user/workspaces/team/project"],
  ])("resolves the %s breadcrumb after collapsing a five-segment path", async (segment, target) => {
    const initialPath = "/home/user/workspaces/team/project";
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path")!;
        paths.push(path);
        const name = paths.length === 1 ? "initial-child" : "destination-child";
        return HttpResponse.json({ entries: [dir(name, `${path}/${name}`)], has_more: false });
      }),
    );
    const onSelect = vi.fn();
    render(<DirectoryBrowser initialPath={initialPath} onSelect={onSelect} />);
    await screen.findByRole("option", { name: "initial-child" });
    const breadcrumbs = within(screen.getByRole("navigation", { name: "Directory path" }));
    expect(breadcrumbs.queryByRole("button", { name: "user" })).toBeNull();
    expect(breadcrumbs.queryByRole("button", { name: "workspaces" })).toBeNull();

    fireEvent.click(breadcrumbs.getByRole("button", { name: segment }));

    await screen.findByRole("option", { name: "destination-child" });
    expect(paths).toEqual([initialPath, target]);
    fireEvent.click(screen.getByRole("button", { name: /use this folder/i }));
    expect(onSelect).toHaveBeenCalledWith(target);
  });

  it("goes to the Daemon's home, not a folder guessed from the current path", async () => {
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        paths.push(new URL(request.url).searchParams.get("path")!);
        return HttpResponse.json({ entries: [dir(`child-${paths.length}`)], has_more: false });
      }),
    );
    const onSelect = vi.fn();
    render(<DirectoryBrowser initialPath="/home/user/workspaces/project" onSelect={onSelect} />);
    await screen.findByRole("option", { name: "child-1" });

    fireEvent.click(screen.getByRole("button", { name: "~" }));

    await screen.findByRole("option", { name: "child-2" });
    expect(paths).toEqual(["/home/user/workspaces/project", "/home/user"]);
    fireEvent.click(screen.getByRole("button", { name: /use this folder/i }));
    expect(onSelect).toHaveBeenCalledWith("/home/user");
  });

  it("keeps a folder picked while the home lookup is still out", async () => {
    getHomePath.mockReset();
    const home = Promise.withResolvers<string>();
    getHomePath.mockReturnValue(home.promise);
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        paths.push(new URL(request.url).searchParams.get("path")!);
        return HttpResponse.json({ entries: [dir(`child-${paths.length}`, "/home/user/a/child")], has_more: false });
      }),
    );
    render(<DirectoryBrowser initialPath="/home/user/a" onSelect={vi.fn()} />);
    await screen.findByRole("option", { name: "child-1" });

    fireEvent.click(screen.getByRole("button", { name: "~" }));
    fireEvent.click(screen.getByRole("button", { name: "home" }));
    await screen.findByRole("option", { name: "child-2" });
    await act(async () => home.resolve("/home/user"));

    expect(paths).toEqual(["/home/user/a", "/home"]);
  });

  it("looks Home up again on Retry even when browsing root would succeed", async () => {
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path")!;
        paths.push(path);
        return HttpResponse.json({ entries: [dir(`child-${paths.length}`)], has_more: false });
      }),
    );
    render(<DirectoryBrowser initialPath="/home/user/a" onSelect={vi.fn()} />);
    await screen.findByRole("option", { name: "child-1" });

    getHomePath.mockResolvedValueOnce(null);
    fireEvent.click(screen.getByRole("button", { name: "~" }));
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));

    await screen.findByRole("option", { name: "child-2" });
    expect(paths).toEqual(["/home/user/a", "/home/user"]);
    expect(getHomePath).toHaveBeenCalledTimes(2);
  });

  it("retries the folder that failed to open, not the one still shown", async () => {
    const parent = "/home/user/workspaces";
    const child = `${parent}/project`;
    const paths: string[] = [];
    server.use(
      http.get("*/api/filesystem/browse", ({ request }) => {
        const path = new URL(request.url).searchParams.get("path")!;
        paths.push(path);
        if (paths.length === 2) return HttpResponse.json({ error: "Unavailable" }, { status: 503 });
        const name = path === child ? "recovered-child" : "project";
        return HttpResponse.json({ entries: [dir(name, `${path}/${name}`)], has_more: false });
      }),
    );
    const onSelect = vi.fn();
    render(<DirectoryBrowser initialPath={parent} onSelect={onSelect} />);

    fireEvent.click(await screen.findByRole("option", { name: "project" }));
    fireEvent.click(await screen.findByRole("button", { name: "Retry" }));

    await screen.findByRole("option", { name: "recovered-child" });
    expect(paths).toEqual([parent, child, child]);
    fireEvent.click(screen.getByRole("button", { name: /use this folder/i }));
    expect(onSelect).toHaveBeenCalledWith(child);
  });
});
