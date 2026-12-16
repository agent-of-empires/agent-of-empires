import assert from "node:assert/strict";
import test from "node:test";
import { applyEdit, EditError } from "../src/editTool.ts";

test("replaces a unique occurrence", () => {
  const result = applyEdit("const a = 1;\nconst b = 2;\n", "const b = 2;", "const b = 3;");
  assert.equal(result.content, "const a = 1;\nconst b = 3;\n");
  assert.equal(result.replacements, 1);
});

test("refuses an ambiguous replacement unless replace_all is set", () => {
  const content = "foo();\nbar();\nfoo();\n";
  assert.throws(() => applyEdit(content, "foo();", "baz();"), EditError);
  const all = applyEdit(content, "foo();", "baz();", true);
  assert.equal(all.content, "baz();\nbar();\nbaz();\n");
  assert.equal(all.replacements, 2);
});

test("counts overlapping matches as ambiguous", () => {
  assert.throws(() => applyEdit("aaa", "aa", "X"), EditError);
  // replace_all keeps the non-overlapping count, which is what it writes.
  const all = applyEdit("aaa", "aa", "X", true);
  assert.equal(all.content, "Xa");
  assert.equal(all.replacements, 1);
});

test("refuses text that is absent", () => {
  assert.throws(() => applyEdit("alpha", "beta", "gamma"), EditError);
});

test("refuses an empty or unchanged pattern", () => {
  assert.throws(() => applyEdit("alpha", "", "gamma"), EditError);
  assert.throws(() => applyEdit("alpha", "alpha", "alpha"), EditError);
});

test("keeps dollar signs in the replacement literal", () => {
  const result = applyEdit("cost = 1", "1", "$& $1 2");
  assert.equal(result.content, "cost = $& $1 2");
});
