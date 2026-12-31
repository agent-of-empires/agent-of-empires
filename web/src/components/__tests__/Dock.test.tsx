// @vitest-environment jsdom

import { describe, expect, it, vi } from "vitest";
import { fireEvent, render } from "@testing-library/react";

import { Dock } from "../Dock";
import { BUILTIN_PANES } from "../../lib/panes";

const body = (id: string) => <div data-testid={`body-${id}`}>{id}</div>;
const descriptorFor = (id: string) => {
  // Tests only feed built-in tab ids; resolve "terminal:s1:0" to the terminal pane.
  const kind = id.startsWith("terminal") ? "terminal" : id;
  const d = BUILTIN_PANES.find((p) => p.id === kind)!;
  return { title: d.title, icon: d.icon };
};

function renderDock(props: Partial<React.ComponentProps<typeof Dock>> = {}) {
  return render(
    <Dock
      location="right"
      groupIndex={0}
      tabs={["diff", "terminal:s1:0"]}
      active="terminal:s1:0"
      descriptorFor={descriptorFor}
      renderBody={body}
      onActivate={vi.fn()}
      onClose={vi.fn()}
      onMove={vi.fn()}
      onNewTerminal={vi.fn()}
      {...props}
    />,
  );
}

describe("Dock", () => {
  it("routes tab clicks, close, move, and new-terminal controls to their callbacks", () => {
    const onActivate = vi.fn();
    const onClose = vi.fn();
    const onMove = vi.fn();
    const onNewTerminal = vi.fn();
    const { getByTestId, getByLabelText } = renderDock({ onActivate, onClose, onMove, onNewTerminal });
    fireEvent.click(getByTestId("pane-tab-diff"));
    expect(onActivate).toHaveBeenCalledWith("diff");
    fireEvent.click(getByLabelText("Close diff"));
    expect(onClose).toHaveBeenCalledWith("diff");
    fireEvent.click(getByLabelText("Move terminal to bottom dock"));
    expect(onMove).toHaveBeenCalledWith("terminal:s1:0", "bottom");
    fireEvent.click(getByLabelText("New terminal"));
    expect(onNewTerminal).toHaveBeenCalled();
  });
});
