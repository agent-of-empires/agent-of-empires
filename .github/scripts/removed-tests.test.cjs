const { test } = require('node:test');
const assert = require('node:assert/strict');
const { removedTests, render } = require('./removed-tests.cjs');

const file = (path, before, after) => ({ path, oldPath: path, before, after });
const list = (...files) => removedTests(files).map((t) => `${t.kind} ${t.name} ${t.anchor}`);

test('rust', () => {
  const body = 'let x = run("} // no comment", \'{\', r#"a " b"#);\nassert_eq!(x, 1);';
  const rust = (name = 'a', text = body, attributes = '') => `mod tests {\n    #[tokio::test]\n${attributes}    async fn ${name}() {\n${text}\n    }\n}\n`;
  const other = 'for wrong in ["p", "q"] { assert!(login(wrong).is_err()); }';
  for (const [name, files, expected] of [
    ['another assertion', [file('src/a.rs', rust(), rust('a', body.replace('1', '2')))], []],
    ['rewritten under its name', [file('src/a.rs', rust(), rust('a', other))], []],
    ['new name', [file('src/a.rs', rust(), rust('b', body.replace('1', '2')))], []],
    ['new name and other content', [file('src/a.rs', rust(), rust('b', other))], ['deleted a L2']],
    ['moved', [file('src/a.rs', rust(), ''), file('src/b.rs', null, rust())], []],
    ['file deleted', [file('src/a.rs', rust(), null)], ['deleted a L2']],
    ['new file', [file('src/a.rs', null, rust())], []],
    ['ignored', [file('src/a.rs', rust(), rust('a', body, '#[ignore = "flaky"]\n'))], ['turned off a R2']],
    ['ignored before', [file('src/a.rs', rust('a', body, '#[ignore]\n'), rust('a', body, '#[ignore = "x"]\n'))], []],
    ['commented out', [file('src/a.rs', rust(), `/* ${rust()} */`)], ['deleted a L2']],
    ['nested comments', [file('src/a.rs', rust(), `/* /* note */ ${rust()} */`)], ['deleted a L2']],
  ]) assert.deepEqual(list(...files), expected, name);
});

test('vitest and playwright', () => {
  const base = 'it("it\'s", async () => {\n  const s = `${f({ a: "}" })} "`;\n  expect(s.replace(/["(]/g, "")).not.toBe(1);\n});\n';
  const each = 'it.each<[string, () => void, { a: 1; b: 2 }]>([["x", 1]])("%s", (a, b) => {\n  expect(f(a)).toBe(b);\n});\n';
  const page = 'test("a", async ({ page }) => {\n  expect(1).toBe(1);\n});\n';
  for (const [name, before, after, expected] of [
    ['deleted', base + page, base, ['deleted a L5']],
    ['each deleted', base + each, base, ['deleted %s L5']],
    ['it.skip', base, base.replace('it(', 'it.skip('), ["turned off it's R1"]],
    ['it.todo', base, 'it.todo("it\'s");', ["turned off it's R1"]],
    ['describe.skip', `describe("d", () => {\n${base}});`, `describe.skip("d", () => {\n${base}});`, ["turned off it's R2"]],
    ['skip inside', page, page.replace('{\n', '{\n  test.skip(isCI, "slow");\n'), ['turned off a R1']],
    ['skip for the file', page, `test.skip(({ isMobile }) => isMobile, "no");\n${page}`, ['turned off a R2']],
    ['off before', page.replace('(', '.skip('), `describe.skip("d", () => {\n${page.replace('(', '.skip(')}});`, []],
    ['runIf', page, page.replace('(', '.runIf(f(1))('), []],
    ['skip option', page, page.replace('async', '{ skip: true }, async'), ['turned off a R1']],
    ['other options', page, page.replace('async', '{ skip: false, tag: "skip: x" }, async'), []],
    ['variable title', base + page.replace('"a"', 'title'), base + page.replace('("a"', '.skip(title'), ['turned off title R5']],
    ['skip removed', base.replace('it(', 'it.skip('), base, []],
  ]) assert.deepEqual(list(file('web/a.test.tsx', before, after)), expected, name);
  assert.deepEqual(list(file('web/a.ts', base, '')), [], 'not a test file');
});

test('render', () => {
  const t = (name, path = 'web/a.test.ts', kind = 'deleted') => ({ name, path, kind, anchor: 'L1' });
  const top = (...tests) => render(tests, 'u').split('\n')[1];
  assert.equal(render([], 'u'), '');
  assert.equal(top(t('a')), 'This PR deletes 1 existing test. If that behavior should stay, keep a test for it.');
  assert.match(top(t('a'), t('b'), t('c', 'x', 'turned off')), /^This PR deletes 2 existing tests and turns off 1\. /);
  assert.match(top(t('a', 'x', 'turned off'), t('b', 'x', 'turned off')), /^This PR turns off 2 existing tests\. /);
  const hostile = render([t('a`](http://x) @all <img> <!--\n# #1‮', 'web/`@x`.test.ts')], 'u');
  assert.equal(hostile.split('\n\n')[1].replace(/[0-9a-f]{64}/, 'HASH'),
    "`web/'@x'.test.ts`\n- deleted: [`a'](http://x) @all <img> <!-- # #1`](u/files#diff-HASHL1)\n");
  const many = render(Array.from({ length: 17 }, (_, i) => t(`t${i}`)), 'u');
  assert.ok(many.endsWith('\n\nAnd 2 more: `web` 2.\n\n<details><summary>Their names</summary>\n\n'
    + '`web/a.test.ts`\n- deleted: `t15`\n- deleted: `t16`\n\n</details>\n'), many);
  const long = render(Array.from({ length: 999 }, (_, i) => t(`${i}`.repeat(99), `${i}`.repeat(99))), 'u'.repeat(99));
  assert.ok(long.length < 65536, `${long.length}`);
});
