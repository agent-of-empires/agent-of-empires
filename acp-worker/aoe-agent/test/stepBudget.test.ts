import { test } from "node:test";
import assert from "node:assert/strict";
import {
  DEFAULT_MAX_STEPS,
  MAX_STEPS_ENV,
  budgetExhausted,
  maxSteps,
} from "../src/stepBudget.ts";

test("the step budget defaults to 64 and honours AOE_AGENT_MAX_STEPS", () => {
  assert.equal(DEFAULT_MAX_STEPS, 64);
  assert.equal(MAX_STEPS_ENV, "AOE_AGENT_MAX_STEPS");
  assert.equal(maxSteps({}), DEFAULT_MAX_STEPS);
  assert.equal(maxSteps({ [MAX_STEPS_ENV]: "  " }), DEFAULT_MAX_STEPS);
  const cases: [string, number][] = [
    ["20", 20],
    [" 7 ", 7],
    ["1", 1],
    ["200", 200],
  ];
  for (const [value, want] of cases) {
    assert.equal(maxSteps({ [MAX_STEPS_ENV]: value }), want, value);
  }
});

test("an invalid step budget falls back to the default and is reported", () => {
  const invalid: string[] = [];
  const onInvalid = (value: string) => invalid.push(value);
  for (const value of ["abc", "0", "-3", "1.5", "1e3", "99999999999999999999"]) {
    assert.equal(
      maxSteps({ [MAX_STEPS_ENV]: value }, onInvalid),
      DEFAULT_MAX_STEPS,
      value,
    );
  }
  assert.deepEqual(invalid, ["abc", "0", "-3", "1.5", "1e3", "99999999999999999999"]);
});

test("only a budget stop after a tool call counts as cut off", () => {
  assert.equal(budgetExhausted("tool-calls", "stop-condition"), true);
  // A turn that finishes on the model, or stops for another reason, is not
  // a budget cut-off even at the same step count.
  assert.equal(budgetExhausted("tool-calls", "model"), false);
  assert.equal(budgetExhausted("tool-calls", "tool-without-execute"), false);
  assert.equal(budgetExhausted("stop", "stop-condition"), false);
  assert.equal(budgetExhausted(undefined, undefined), false);
});
