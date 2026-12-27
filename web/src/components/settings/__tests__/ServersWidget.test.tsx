// @vitest-environment jsdom

import { expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import type { SettingsFieldDescriptor } from "../../../lib/types";
import { ServersWidget } from "../ServersWidget";

function mount() {
  const save = vi.fn(() => Promise.resolve(false));
  render(
    <ServersWidget
      descriptor={{} as SettingsFieldDescriptor}
      row={{ labelId: "l", controlId: "c" }}
      value={["Work=https://work.example.com", "Broken=javascript:alert(1)"]}
      save={save}
    />,
  );
  fireEvent.click(screen.getByRole("button", { name: "Add server" }));
  const add = async (name: string, address: string) => {
    fireEvent.change(screen.getByLabelText("Name"), { target: { value: name } });
    fireEvent.change(screen.getByLabelText("Address"), { target: { value: address } });
    fireEvent.submit(screen.getByLabelText("Address").closest("form")!);
    return (await screen.findByRole("alert")).textContent;
  };
  return { save, add };
}

it("saves a pasted access link as its address alone and keeps what was typed when the save is refused", async () => {
  const { save, add } = mount();
  expect(screen.queryByText("Broken")).toBeNull();
  expect(await add("Mac mini", "https://mini.example.com/?token=secret")).toContain("Not saved");
  expect(save).toHaveBeenCalledWith(["Work=https://work.example.com", "Mac mini=https://mini.example.com"]);
  expect(screen.getByLabelText<HTMLInputElement>("Name").value).toBe("Mac mini");
});

it("refuses another port of a host name it knows, this page's included", async () => {
  const { save, add } = mount();
  expect(await add("Second", "work.example.com:8443")).toContain("Work already uses the host name");
  expect(await add("Second", `${window.location.hostname}:9999`)).toContain("This server already uses the host name");
  expect(save).not.toHaveBeenCalled();
});
