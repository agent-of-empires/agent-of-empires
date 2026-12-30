// @vitest-environment jsdom
import { act, renderHook } from "@testing-library/react";
import { expect, it, vi } from "vitest";

import { fetchSettings } from "../lib/api";
import { useSandboxRequired } from "./useSandboxRequired";

vi.mock("../lib/api", () => ({ fetchSettings: vi.fn() }));

it("keeps the newest answer when an earlier read ends last", async () => {
  const answers: ((required: boolean) => void)[] = [];
  vi.mocked(fetchSettings).mockImplementation(
    () => new Promise((resolve) => answers.push((required) => resolve({ sandbox: { required } }))),
  );
  const { result } = renderHook(() => useSandboxRequired(true));
  act(() => void window.dispatchEvent(new Event("focus")));
  await act(async () => answers[1]!(true));
  expect(result.current).toBe(true);
  await act(async () => answers[0]!(false));
  expect(result.current).toBe(true);
});
