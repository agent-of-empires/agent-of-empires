// @vitest-environment jsdom

import { beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { ElevationPrompt } from "../ElevationPrompt";
import { ELEVATION_REQUIRED_EVENT } from "../../lib/fetchInterceptor";

const elevateLogin = vi.fn();

vi.mock("../../lib/api", () => ({
  elevateLogin: (...args: unknown[]) => elevateLogin(...args),
}));

// The component listens for a window-level CustomEvent and updates state in the handler; dispatch inside act so
// React flushes the open state before we assert against the rendered dialog.
function fireElevationRequired() {
  act(() => {
    window.dispatchEvent(new CustomEvent(ELEVATION_REQUIRED_EVENT));
  });
}

function getPassphraseInput() {
  return screen.getByPlaceholderText("Enter passphrase") as HTMLInputElement;
}

function openPrompt() {
  const utils = render(<ElevationPrompt />);
  fireElevationRequired();
  return utils;
}

function confirmWith(passphrase: string) {
  fireEvent.change(getPassphraseInput(), { target: { value: passphrase } });
  fireEvent.click(screen.getByText("Confirm"));
}

beforeEach(() => {
  elevateLogin.mockReset();
});

describe("ElevationPrompt", () => {
  it("submitting calls elevateLogin with the passphrase and closes on success", async () => {
    elevateLogin.mockResolvedValue({ ok: true, elevated_until_secs: 900 });
    const { container } = openPrompt();

    confirmWith("hunter2");

    expect(elevateLogin).toHaveBeenCalledTimes(1);
    expect(elevateLogin).toHaveBeenCalledWith("hunter2");
    await waitFor(() => expect(container.querySelector('[role="dialog"]')).toBeNull());
  });

  it.each([
    [{ ok: false, error: "Incorrect passphrase" }, "Incorrect passphrase"],
    [{ ok: false }, "Could not confirm passphrase"],
  ])("a denial keeps the dialog open and shows its message", async (result, message) => {
    elevateLogin.mockResolvedValue(result);
    openPrompt();

    confirmWith("wrong");

    expect(await screen.findByText(message)).toBeTruthy();
    expect(screen.getByRole("dialog")).toBeTruthy();
  });
});
