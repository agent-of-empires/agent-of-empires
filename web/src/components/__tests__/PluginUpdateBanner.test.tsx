// @vitest-environment jsdom
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { MemoryRouter } from "react-router-dom";
import { afterEach, expect, it, vi } from "vitest";

import { usePluginUpdateNotice } from "../../hooks/usePluginUpdateNotice";
import { PluginUpdateBanner } from "../PluginUpdateBanner";

const api = vi.hoisted(() => ({ fetchCachedPluginUpdates: vi.fn(), dismissPluginUpdateNotice: vi.fn() }));
vi.mock("../../lib/api", () => api);

afterEach(cleanup);

function Banner() {
  const notice = usePluginUpdateNotice();
  return notice && <PluginUpdateBanner updates={notice.updates} onDismiss={notice.dismiss} />;
}

it("names the pending updates and dismisses exactly those", async () => {
  const pending = [
    { id: "a", source: "gh:o/a", version: "2" },
    { id: "b", source: "gh:o/b", version: "3" },
  ];
  api.fetchCachedPluginUpdates.mockResolvedValue({ updates: [], pending, checked_at: null });
  api.dismissPluginUpdateNotice.mockResolvedValue(true);
  render(
    <MemoryRouter>
      <Banner />
    </MemoryRouter>,
  );
  await screen.findByRole("status", { name: "Plugin updates available: a, b" });
  fireEvent.click(screen.getByRole("button", { name: "Dismiss plugin update notice" }));
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
  expect(api.dismissPluginUpdateNotice).toHaveBeenCalledWith(pending);

  // The same id and version from another source is a new notice.
  api.fetchCachedPluginUpdates.mockResolvedValue({
    updates: [],
    pending: [{ id: "a", source: "gh:fork/a", version: "2" }],
    checked_at: null,
  });
  window.dispatchEvent(new Event("aoe-plugin-updates-changed"));
  await screen.findByRole("status", { name: "Plugin updates available: a" });
});

it("withdraws the banner when the Daemon no longer serves its notice", async () => {
  api.fetchCachedPluginUpdates.mockResolvedValue({
    updates: [],
    pending: [{ id: "a", source: "gh:o/a", version: "2" }],
    checked_at: null,
  });
  render(
    <MemoryRouter>
      <Banner />
    </MemoryRouter>,
  );
  await screen.findByRole("status", { name: "Plugin updates available: a" });

  api.fetchCachedPluginUpdates.mockResolvedValue(null);
  window.dispatchEvent(new Event("aoe-plugin-updates-changed"));
  await waitFor(() => expect(screen.queryByRole("status")).toBeNull());
});
