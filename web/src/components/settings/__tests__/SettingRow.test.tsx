// @vitest-environment jsdom

import { describe, expect, it } from "vitest";
import { render, screen, within } from "@testing-library/react";

import type { SettingsFieldDescriptor } from "../../../lib/types";
import { SchemaSection } from "../SchemaSection";
import { SettingsFolds } from "../SettingsFolds";
import { descriptor } from "./fixtures";

function mount(schema: SettingsFieldDescriptor[]) {
  const section = schema[0]!.section;
  render(
    <SchemaSection
      title="Block"
      description=""
      section={section}
      schema={schema}
      values={{}}
      onSaveField={() => Promise.resolve(true)}
    />,
    { wrapper: SettingsFolds },
  );
}

const rowOf = (label: string) =>
  screen.getByText(label, { selector: "[id$='-label']" }).closest("[data-settings-field]") as HTMLElement;

describe("SettingRow", () => {
  it("puts the tags after the label and a lock only on passphrase rows", () => {
    mount([
      descriptor({
        section: "x",
        field: "locked",
        label: "Locked",
        restart: true,
        web_write: { policy: "requires_elevation", reason: "r" },
      }),
      descriptor({ section: "x", field: "open", label: "Open", web_only: true }),
    ]);
    const locked = within(rowOf("Locked"));
    expect(locked.getByText("Needs restart")).toBeTruthy();
    expect(locked.getByRole("img", { name: "Asks for the passphrase" })).toBeTruthy();
    const open = within(rowOf("Open"));
    expect(open.getByText("Web dashboard only")).toBeTruthy();
    expect(open.queryByRole("img", { name: "Asks for the passphrase" })).toBeNull();
    // Tags never leak into the control's accessible name.
    expect(screen.getByRole("switch", { name: "Locked" })).toBeTruthy();
  });
});
