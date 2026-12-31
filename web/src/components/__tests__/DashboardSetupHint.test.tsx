// @vitest-environment jsdom
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { Dashboard } from "../Dashboard";

vi.mock("../DashboardSuggestions", () => ({
  DashboardSuggestions: ({ readOnly }: { readOnly?: boolean }) => <p data-testid="suggestions">{String(readOnly)}</p>,
}));

afterEach(cleanup);

describe("Dashboard Suggested sessions section", () => {
  it.each([
    ["is writable by default", {}, "false"],
    ["is read-only where suggestions cannot be managed (CityHall)", { canManageSuggestions: false }, "true"],
    ["is read-only on a read-only dashboard", { readOnly: true }, "true"],
  ])("%s", (_name, props, readOnly) => {
    render(
      <Dashboard
        sessions={[]}
        onSelectSession={vi.fn()}
        onNewSession={vi.fn()}
        onToggleSidebar={vi.fn()}
        onPrepareSuggestion={vi.fn()}
        onViewAllSuggestions={vi.fn()}
        {...props}
      />,
    );
    expect(screen.getByTestId("suggestions").textContent).toBe(readOnly);
  });
});
