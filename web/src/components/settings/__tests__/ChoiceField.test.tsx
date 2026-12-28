// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import { ChoiceField } from "../FormFields";
import { SchemaSection } from "../SchemaSection";
import { SettingsFolds } from "../SettingsFolds";

const described = (n: number) =>
  Array.from({ length: n }, (_, i) => ({ value: `v${i}`, label: `Choice ${i}`, description: `Does ${i}` }));

describe("ChoiceField", () => {
  it("draws three described options as radio rows and saves the one picked", () => {
    const onChange = vi.fn();
    render(<ChoiceField label="Mode" value="v0" onChange={onChange} options={described(3)} />);
    expect(screen.getByRole("radiogroup", { name: "Mode" })).toBeTruthy();
    expect(screen.getByText("Does 1")).toBeTruthy();
    fireEvent.click(screen.getByRole("radio", { name: /Choice 2/ }));
    expect(onChange).toHaveBeenCalledWith("v2");
  });

  it.each([
    ["four described options", described(4)],
    ["an option without words", [...described(2), { value: "x", label: "X" }]],
  ])("draws %s as a dropdown", (_, options) => {
    render(<ChoiceField label="Mode" value="v0" onChange={() => {}} options={options} />);
    expect(screen.queryByRole("radio")).toBeNull();
    expect(screen.getByRole("combobox")).toBeTruthy();
  });

  it("names the radio group after the row's label inside a SchemaSection", () => {
    const options = described(3);
    const schema = [
      {
        section: "sandbox",
        field: "mode",
        label: "Run mode",
        category: "Sandbox",
        description: "How it runs",
        widget: { kind: "select" as const, options },
        web_write: { policy: "allow" as const },
        profile_overridable: true,
        validation: { rule: "none" as const },
        advanced: false,
      },
    ];
    render(
      <SchemaSection
        title="Sandbox"
        description=""
        section="sandbox"
        schema={schema}
        values={{ mode: "v0" }}
        onSaveField={() => true}
      />,
      { wrapper: SettingsFolds },
    );
    expect(screen.getByRole("radiogroup", { name: "Run mode" })).toBeTruthy();
  });
});
