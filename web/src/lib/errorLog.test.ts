// @vitest-environment jsdom

import { renderHook } from "@testing-library/react";
import { expect, it } from "vitest";
import { addError, useErrorLog } from "./errorLog";

it("keeps the newest 50 errors, and older ones only with an action", () => {
  addError("Session was not created", { label: "Reopen", run: () => {} });
  for (let i = 1; i <= 60; i++) addError(`Server error 500 from /api/${i}`);
  const { errors } = renderHook(() => useErrorLog()).result.current;
  expect(errors).toHaveLength(51);
  expect([errors[0]!.message, errors.at(-2)!.message, errors.at(-1)!.message]).toEqual([
    "Server error 500 from /api/60",
    "Server error 500 from /api/11",
    "Session was not created",
  ]);
});
