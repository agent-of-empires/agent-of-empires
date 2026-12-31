// @vitest-environment jsdom
import { afterEach, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { AgentProfileProvider } from "../../lib/agentProfileContext";
import { makeAgentProfile } from "../../lib/__tests__/agentProfileFixtures";
import { ModePicker } from "./ComposerControls";

afterEach(() => {
  cleanup();
  vi.unstubAllGlobals();
});

it.each([false, true])("posts the selected mode through session/set_mode (profile fallback: %s)", async (fallback) => {
  const fetchMode = vi.fn().mockResolvedValue({ ok: true });
  vi.stubGlobal("fetch", fetchMode);
  const setConfigOption = vi.fn();
  render(
    <AgentProfileProvider profile={makeAgentProfile({ legacy_mode_fallback: fallback })}>
      <ModePicker
        sessionId="session-1"
        availableModes={
          fallback
            ? []
            : [
                { id: "work", name: "Work" },
                { id: "plan", name: "Plan" },
              ]
        }
        currentModeId={fallback ? null : "work"}
        legacyMode="Default"
        configOptions={[]}
        pendingConfigOption={null}
        setConfigOption={setConfigOption}
      />
    </AgentProfileProvider>,
  );
  fireEvent.click(screen.getByRole("button", { name: fallback ? "Default" : "Work" }));
  fireEvent.click(screen.getByRole("menuitem", { name: /^Plan/ }));
  await waitFor(() =>
    expect(fetchMode).toHaveBeenCalledWith("/api/sessions/session-1/acp/mode", {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ mode_id: "plan" }),
    }),
  );
  expect(setConfigOption).not.toHaveBeenCalled();
});
