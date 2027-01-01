// @vitest-environment jsdom
import { useLayoutEffect } from "react";
import { cleanup, render, screen } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";
import { LaunchFooter } from "../LaunchFooter";

afterEach(cleanup);

it("accepts the launch shortcut as soon as the enabled button is committed", () => {
  const submit = vi.fn();
  function Wizard({ ready }: { ready: boolean }) {
    useLayoutEffect(() => {
      if (!ready) return;
      expect((screen.getByRole("button", { name: /Launch session/ }) as HTMLButtonElement).disabled).toBe(false);
      // Exercise the enabled DOM before passive effects update the shortcut listener.
      window.dispatchEvent(new KeyboardEvent("keydown", { key: "Enter", ctrlKey: true, cancelable: true }));
    }, [ready]);
    return (
      <LaunchFooter
        data={{ path: "", tool: "mock-agent", scratch: true }}
        isSubmitting={false}
        error={null}
        onSubmit={submit}
        defaultsReady={ready}
      />
    );
  }
  const view = render(<Wizard ready={false} />);
  expect((screen.getByRole("button", { name: /Launch session/ }) as HTMLButtonElement).disabled).toBe(true);
  view.rerender(<Wizard ready />);
  expect(submit).toHaveBeenCalledOnce();
});
