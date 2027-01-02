// @vitest-environment jsdom

import { createRef } from "react";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { expect, it, vi } from "vitest";
import { BadgeItems } from "../../components/plugin/SlotChrome";
import { lucideIcon } from "../pluginUi";

const rendererChunk = vi.hoisted(() => Promise.withResolvers<void>());
vi.mock("lucide-react/dynamic", async (importOriginal) => {
  await rendererChunk.promise;
  return importOriginal();
});

it("keeps valid icon-only badges while pending, then forwards SVG props and refs with the validated name", async () => {
  const Icon = lucideIcon("bell")!;
  const ref = createRef<SVGSVGElement>();
  const { container } = render(
    <>
      <BadgeItems
        items={[
          { icon: "not-a-real-icon", group: "alerts", tooltip: "Invalid" },
          { icon: "alarm-check", group: "alerts", tooltip: "Checked" },
          { icon: "bell", group: "alerts", tooltip: "Bell" },
        ]}
        slot="row-badge"
        pluginId="acme.kit"
        stateKey="pending-icons"
      />
      <Icon
        {...{ name: "star" }}
        ref={ref}
        size={19}
        strokeWidth={3}
        className="plugin-icon"
        style={{ color: "red" }}
        aria-label="Notification"
      />
    </>,
  );
  const checked = screen.getByRole("button", { name: "Checked" });
  expect(checked.querySelector("svg.lucide-puzzle")).not.toBeNull();
  const placeholder = container.querySelector("svg.lucide-puzzle.plugin-icon");
  expect(placeholder?.getAttribute("width")).toBe("19");
  expect(placeholder?.getAttribute("height")).toBe("19");
  expect(ref.current).toBeNull();
  expect(checked.title).toBe("Checked (1/2)");
  fireEvent.click(screen.getByRole("button", { name: "Checked" }));
  expect(screen.getByRole("button", { name: "Bell" }).title).toBe("Bell (2/2)");
  fireEvent.click(screen.getByRole("button", { name: "Bell" }));
  expect(screen.getByRole("button", { name: "Checked" }).title).toBe("Checked (1/2)");
  expect(screen.queryByTitle("Invalid")).toBeNull();

  await act(async () => rendererChunk.resolve());
  await waitFor(() => {
    const badge = screen.getByRole("button", { name: "Checked" }).querySelector("svg");
    expect(badge?.classList.value.split(/\s+/)).toContain("lucide-alarm-check");
    expect(ref.current?.classList.value.split(/\s+/)).toContain("lucide-bell");
  });
  expect(ref.current).toBe(container.querySelector("svg.plugin-icon"));
  expect(ref.current?.getAttribute("width")).toBe("19");
  expect(ref.current?.getAttribute("height")).toBe("19");
  expect(ref.current?.getAttribute("stroke-width")).toBe("3");
  expect(ref.current?.style.color).toBe("red");
  expect(ref.current?.getAttribute("aria-label")).toBe("Notification");
});
