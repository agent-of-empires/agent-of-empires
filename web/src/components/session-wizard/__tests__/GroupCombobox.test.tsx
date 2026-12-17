// @vitest-environment jsdom

import { useState } from "react";
import { afterEach, describe, expect, it } from "vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";

import type { GroupInfo } from "../../../lib/types";
import { GroupCombobox } from "../steps/GroupCombobox";

const GROUPS: GroupInfo[] = [
  { path: "client", session_count: 0 },
  { path: "client/api", session_count: 2 },
  { path: "client/web", session_count: 1 },
  { path: "old", session_count: 3, archived: true },
  { path: "studio", session_count: 2 },
];

afterEach(cleanup);

function Harness({ groups = GROUPS, initial = "" }: { groups?: GroupInfo[]; initial?: string }) {
  const [value, setValue] = useState(initial);
  return (
    <>
      <GroupCombobox id="g" value={value} onChange={setValue} groups={groups} />
      <output data-testid="value">{value}</output>
    </>
  );
}

const input = () => screen.getByRole("combobox") as HTMLInputElement;
const value = () => screen.getByTestId("value").textContent;
const type = (text: string) => fireEvent.change(input(), { target: { value: text } });
const key = (k: string) => fireEvent.keyDown(input(), { key: k });
const activeOption = () => {
  const id = input().getAttribute("aria-activedescendant");
  return id ? document.getElementById(id)?.getAttribute("aria-label") : null;
};

describe("GroupCombobox", () => {
  it.each(["Stu", "  Stu  "])("Enter creates the normalized new name: %s", (text) => {
    render(<Harness />);
    fireEvent.focus(input());
    type(text);
    expect(activeOption()).toBe('Create group "Stu"');
    key("Enter");
    expect(value()).toBe("Stu");
    expect(input().getAttribute("aria-expanded")).toBe("false");
  });

  it("a click picks a group", () => {
    render(<Harness />);
    fireEvent.focus(input());
    fireEvent.mouseDown(screen.getByRole("option", { name: "studio · 2 sessions" }));
    expect(value()).toBe("studio");
    expect(input().getAttribute("aria-expanded")).toBe("false");
  });
});
