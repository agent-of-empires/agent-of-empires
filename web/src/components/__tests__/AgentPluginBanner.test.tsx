// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { AgentPluginNotice } from "../../lib/api";

const fetchAgentPluginNotices = vi.fn<() => Promise<AgentPluginNotice[] | null>>();
const dismissAgentPluginNotice = vi.fn<(id: string, tool: string) => Promise<boolean>>();
vi.mock("../../lib/api", () => ({
  fetchAgentPluginNotices: () => fetchAgentPluginNotices(),
  dismissAgentPluginNotice: (id: string, tool: string) => dismissAgentPluginNotice(id, tool),
}));

import { AgentPluginBanner } from "../AgentPluginBanner";

afterEach(cleanup);

const one = { plugin_id: "acme/one", tool: "claude", agent: "One", install_command: "aoe plugin install gh:acme/one" };

it("shows one plugin at a time until it is dismissed or installed", async () => {
  const notice = (id: string, agent: string) => ({
    plugin_id: id,
    tool: "claude",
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
  expect(dismissAgentPluginNotice).toHaveBeenCalledWith("acme/one", "claude");

  expect(await screen.findByRole("region", { name: "Two plugin" })).toBeTruthy();
  fetchAgentPluginNotices.mockResolvedValue([]);
  fireEvent.focus(window);
  await waitFor(() => expect(screen.queryByRole("region"), "Two was installed").toBeNull());
});

it("shows the notice again when its dismissal was not saved, and returns focus when it goes", async () => {
  fetchAgentPluginNotices.mockResolvedValue([one]);
  render(
    <>
      <button type="button">Before</button>
      <AgentPluginBanner />
    </>,
  );
  const dismiss = () => screen.findByRole("button", { name: "Dismiss One plugin notice" });
  const before = screen.getByRole("button", { name: "Before" });

  let answer = (_saved: boolean) => {};
  dismissAgentPluginNotice.mockReturnValueOnce(new Promise((resolve) => (answer = resolve)));
  before.focus();
  (await dismiss()).focus();
  fireEvent.click(await dismiss());
  expect(screen.queryByRole("region")).toBeNull();
  expect(document.activeElement).toBe(before);

  answer(false);
  expect(await dismiss()).toBeTruthy();
});

it("ignores a read that a later one or a saved dismissal overtook", async () => {
  let late = (_notices: AgentPluginNotice[]) => {};
  fetchAgentPluginNotices.mockReturnValueOnce(new Promise((resolve) => (late = resolve)));
  render(<AgentPluginBanner />);
  fetchAgentPluginNotices.mockResolvedValue([]);
  fireEvent.focus(window);
  await act(async () => late([one]));
  expect(screen.queryByRole("region")).toBeNull();

  fetchAgentPluginNotices.mockResolvedValue([one]);
  fireEvent.focus(window);
  const dismiss = await screen.findByRole("button", { name: "Dismiss One plugin notice" });
  fetchAgentPluginNotices.mockReturnValueOnce(new Promise((resolve) => (late = resolve)));
  fireEvent.focus(window);
  dismissAgentPluginNotice.mockResolvedValue(true);
  await act(async () => fireEvent.click(dismiss));
  await act(async () => late([one]));
  expect(screen.queryByRole("region")).toBeNull();

  fireEvent.focus(window);
  expect(await screen.findByRole("region"), "the Daemon offers it again").toBeTruthy();
});
