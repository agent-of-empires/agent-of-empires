// @vitest-environment jsdom

import { afterEach, describe, expect, it } from "vitest";
import { cleanup, render, screen } from "@testing-library/react";

import { SettingsHeader } from "../SettingsHeader";

afterEach(() => {
  cleanup();
});

describe("SettingsHeader", () => {
  const baseProps = {
    onClose: () => {},
    saving: false,
    saveError: null as string | null,
    schema: [],
    sidebar: [],
    schemaLoading: false,
    onSearchJump: () => {},
    sectionLabel: "Theme",
  };

  it.each([
    [false, null],
    [true, null],
    [false, "Save failed: network error"],
    [true, "Save failed: network error"],
  ])("shows saving=%s and saveError=%j independently", (saving, saveError) => {
    render(<SettingsHeader {...baseProps} saving={saving} saveError={saveError} />);
    expect(!!screen.queryByText("Saving…")).toBe(saving);
    expect(screen.queryByTestId("settings-header-save-error")?.textContent ?? null).toBe(saveError);
  });
});
