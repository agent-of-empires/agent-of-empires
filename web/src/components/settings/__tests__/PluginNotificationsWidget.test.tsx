// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { PluginListResponse, PluginView } from "../../../lib/api";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { PluginNotificationsWidget } from "../PluginNotificationsWidget";

const fetchPlugins = vi.fn<() => Promise<PluginListResponse | null>>();
vi.mock("../../../lib/api", () => ({ fetchPlugins: () => fetchPlugins() }));

const plugin = (id: string, name: string, capabilities: string[], enabled = true) =>
  ({ id, name, capabilities, enabled }) as PluginView;

function mount(plugins: PluginView[] | null, value: unknown) {
  fetchPlugins.mockResolvedValue(plugins && { plugins, load_errors: [] });
  const save = vi.fn();
  render(
    <PluginNotificationsWidget
      descriptor={{} as SettingsFieldDescriptor}
      row={{ labelId: "l", controlId: "c" }}
      value={value}
      save={save}
    />,
  );
  return save;
}

describe("PluginNotificationsWidget", () => {
  it("offers a switch for each enabled plugin that may notify and saves the ids turned off", async () => {
    const save = mount(
      [
        plugin("acme.desks", "Desks", ["runtime.worker", "notifications"]),
        plugin("acme.build", "Build", ["notifications"]),
        plugin("acme.quiet", "Quiet", ["runtime.worker"]),
        plugin("acme.off", "Off", ["notifications"], false),
      ],
      ["acme.build", "acme.gone"],
    );
    const desks = await screen.findByRole("switch", { name: "Desks" });
    const build = screen.getByRole("switch", { name: "Build" });
    expect(screen.getAllByRole("switch")).toHaveLength(2);
    expect(desks.getAttribute("aria-checked")).toBe("true");
    expect(build.getAttribute("aria-checked")).toBe("false");

    fireEvent.click(desks);
    expect(save).toHaveBeenLastCalledWith(["acme.build", "acme.gone", "acme.desks"]);
    fireEvent.click(build);
    expect(save).toHaveBeenLastCalledWith(["acme.gone"]);
  });

  it.each([
    ["no plugin notifies", [plugin("acme.quiet", "Quiet", [])], "None of your plugins sends notifications."],
    ["the list can't be loaded", null, "Failed to load plugins."],
  ])("says so when %s", async (_case, plugins, message) => {
    mount(plugins, []);
    expect(await screen.findByText(message)).toBeTruthy();
    expect(screen.queryByRole("switch")).toBeNull();
  });
});
