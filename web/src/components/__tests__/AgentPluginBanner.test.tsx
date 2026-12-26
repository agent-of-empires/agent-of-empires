// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { AgentPluginNotice } from "../../lib/api";

const fetchAgentPluginNotices = vi.fn<() => Promise<AgentPluginNotice[] | null>>();
const dismissAgentPluginNotice = vi.fn<(id: string) => Promise<boolean>>();
vi.mock("../../lib/api", () => ({
  fetchAgentPluginNotices: () => fetchAgentPluginNotices(),
  dismissAgentPluginNotice: (id: string) => dismissAgentPluginNotice(id),
}));

import { AgentPluginBanner } from "../AgentPluginBanner";

afterEach(cleanup);

it("shows one plugin at a time until it is dismissed or installed", async () => {
  const notice = (id: string, agent: string) => ({
    plugin_id: id,
    agent,
    install_command: `aoe plugin install gh:${id}`,
  });
  fetchAgentPluginNotices.mockResolvedValue([notice("acme/one", "One"), notice("acme/two", "Two")]);
  dismissAgentPluginNotice.mockResolvedValue(true);
  render(<AgentPluginBanner />);

  expect((await screen.findByRole("region", { name: "One plugin" })).textContent).toContain(
    "aoe plugin install gh:acme/one",
  );
  fireEvent.click(screen.getByRole("button", { name: "Dismiss One plugin notice" }));
  expect(dismissAgentPluginNotice).toHaveBeenCalledWith("acme/one");

  expect(await screen.findByRole("region", { name: "Two plugin" })).toBeTruthy();
  fetchAgentPluginNotices.mockResolvedValue([]);
  fireEvent.focus(window);
  await waitFor(() => expect(screen.queryByRole("region"), "Two was installed").toBeNull());
});
