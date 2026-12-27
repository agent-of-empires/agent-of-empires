// @vitest-environment jsdom

import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { TokenEntryPage } from "../TokenEntryPage";

const verifyToken = vi.fn();
const saveToken = vi.fn();
const resetTokenExpired = vi.fn();

vi.mock("../../lib/api", () => ({ verifyToken: () => verifyToken() }));
vi.mock("../../lib/token", () => ({ saveToken: (t: string) => saveToken(t) }));
vi.mock("../../lib/fetchInterceptor", () => ({ resetTokenExpired: () => resetTokenExpired() }));

beforeEach(() => {
  verifyToken.mockReset();
  saveToken.mockReset();
  resetTokenExpired.mockReset();
});
afterEach(cleanup);

const TOKEN = "deadbeef".repeat(8);

function input() {
  return screen.getByLabelText("Code, token or URL") as HTMLInputElement;
}

describe("TokenEntryPage", () => {
  it("saves a raw token and calls onSuccess when verified", async () => {
    verifyToken.mockResolvedValue(true);
    const onSuccess = vi.fn();
    render(<TokenEntryPage onSuccess={onSuccess} onCode={() => {}} />);
    fireEvent.change(input(), { target: { value: TOKEN } });
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    await waitFor(() => expect(onSuccess).toHaveBeenCalledOnce());
    expect(saveToken).toHaveBeenCalledWith(TOKEN);
  });

  it("extracts the token query param from a full URL", async () => {
    verifyToken.mockResolvedValue(true);
    render(<TokenEntryPage onSuccess={() => {}} onCode={() => {}} />);
    fireEvent.change(input(), { target: { value: "https://host:8080/?token=fromurl" } });
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    await waitFor(() => expect(saveToken).toHaveBeenCalledWith("fromurl"));
  });

  it("shows an error and stays interactive when the token is rejected", async () => {
    verifyToken.mockResolvedValue(false);
    render(<TokenEntryPage onSuccess={() => {}} onCode={() => {}} />);
    fireEvent.change(input(), { target: { value: TOKEN } });
    fireEvent.click(screen.getByRole("button", { name: "Connect" }));
    expect(await screen.findByText(/Invalid token/)).toBeTruthy();
    expect((screen.getByRole("button", { name: "Connect" }) as HTMLButtonElement).disabled).toBe(false);
  });

  it("asks for a mistyped code again, without saving or sending it", () => {
    render(<TokenEntryPage onSuccess={() => {}} onCode={() => {}} />);
    for (const value of ["BCDF-GHJA", "BCDF-GHJ", "https://aoe.example.com/login#code=BCDF-GHJ"]) {
      fireEvent.change(input(), { target: { value } });
      fireEvent.click(screen.getByRole("button", { name: "Connect" }));
      screen.getByText(/A code has 8 letters/);
    }
    expect(saveToken).not.toHaveBeenCalled();
    expect(verifyToken).not.toHaveBeenCalled();
  });
});
