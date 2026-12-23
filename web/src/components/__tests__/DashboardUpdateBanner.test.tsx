// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import { DashboardUpdateBanner } from "../DashboardUpdateBanner";
import { useAboutWatch } from "../../hooks/useAboutWatch";
import * as api from "../../lib/api";
import type { ServerAbout } from "../../lib/api";

function aboutWith(webBuildId: string, version: string): ServerAbout {
  return {
    version,
    auth_required: false,
    passphrase_enabled: false,
    auth_mode: "none",
    read_only: false,
    behind_tunnel: false,
    profile: "main",
    acp_show_tool_durations: true,
    acp_wrap_tool_output: false,
    acp_replay_events: 0,
    build_flavor: "release",
    web_build_id: webBuildId,
    sleep_inhibit: {
      prevent_sleep_enabled: false,
      currently_held: false,
      backend_available: true,
    },
  };
}

function addEntryScript(src: string) {
  const script = document.createElement("script");
  script.type = "module";
  script.src = src;
  document.head.appendChild(script);
}

beforeEach(() => {
  addEntryScript("/assets/index-PageBuild.js");
});

afterEach(() => {
  document.head.querySelectorAll("script").forEach((s) => s.remove());
  vi.restoreAllMocks();
});

function Banner() {
  const version = useAboutWatch().dashboardVersion;
  return version !== null ? <DashboardUpdateBanner version={version} /> : null;
}

describe("DashboardUpdateBanner", () => {
  it("shows the reload prompt when the server's bundle differs", async () => {
    vi.spyOn(api, "fetchAbout").mockResolvedValue(aboutWith("index-NewerBuild.js", "1.22.1"));
    render(<Banner />);
    const banner = await screen.findByRole("status", { name: "Dashboard update available" });
    // #5514: the banner names the version the Daemon now serves.
    expect(banner.textContent).toContain("Dashboard updated to v1.22.1.");
    expect(screen.getByRole("button", { name: "Reload now" })).toBeDefined();
  });
});
