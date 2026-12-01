const { test } = require('node:test');
const assert = require('node:assert/strict');
const guard = require('./self-merge-guard.cjs');

const head = 'a'.repeat(40);
const old = 'b'.repeat(40);
const review = (login, state, sha = head, type = login.endsWith('[bot]') ? 'Bot' : 'User') =>
  ({ user: { login, type }, state, commit_id: sha });
const bots = [review('coderabbitai[bot]', 'COMMENTED'), review('tessl-reviewer[bot]', 'COMMENTED')];

test('evaluate', () => {
  const cases = [
    { name: 'fix lane passes', facts: {}, failures: 0 },
    { name: 'scoped fix passes', facts: { title: 'fix(web): x' }, failures: 0 },
    { name: 'test passes', facts: { title: 'test: x' }, failures: 0 },
    { name: 'scoped test passes', facts: { title: 'test(e2e): x' }, failures: 0 },
    { name: 'docs passes', facts: { title: 'docs: x' }, failures: 0 },
    { name: 'scoped docs passes', facts: { title: 'docs(cli): x' }, failures: 0 },
    { name: 'breaking fix fails', facts: { title: 'fix!: x' }, failures: 1 },
    { name: 'breaking scoped test fails', facts: { title: 'test(e2e)!: x' }, failures: 1 },
    { name: 'breaking docs fails', facts: { title: 'docs!: x' }, failures: 1 },
    { name: 'non-fix type fails', facts: { title: 'feat: x' }, failures: 1 },
    { name: 'prefix lookalike fails', facts: { title: 'fixup: x' }, failures: 1 },
    { name: 'other lookalikes fail', facts: { title: 'tests: x' }, failures: 1 },
    { name: 'stale bot review fails', facts: { reviews: [bots[0], review('tessl-reviewer[bot]', 'COMMENTED', old)] }, failures: 1 },
    { name: 'missing bots fail', facts: { reviews: [] }, failures: 2 },
    { name: 'unresolved thread fails', facts: { unresolvedThreads: 2 }, failures: 1 },
    { name: 'writer approval at head passes anything',
      facts: { title: 'feat: x', reviews: [review('alice', 'APPROVED')], unresolvedThreads: 3 }, failures: 0 },
    { name: 'approval on old head does not count',
      facts: { title: 'feat: x', reviews: [...bots, review('alice', 'APPROVED', old)] }, failures: 1 },
    { name: 'approval without write does not count',
      facts: { title: 'feat: x', reviews: [...bots, review('bob', 'APPROVED')] }, failures: 1 },
    { name: 'later changes requested overrides approval',
      facts: { title: 'feat: x', reviews: [...bots, review('alice', 'APPROVED'), review('alice', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'later comment keeps approval',
      facts: { title: 'feat: x', reviews: [review('alice', 'APPROVED'), review('alice', 'COMMENTED')] }, failures: 0 },
  ];
  for (const { name, facts, failures } of cases) {
    const result = guard.evaluate({
      title: 'fix: x', headSha: head, reviews: bots, writers: new Set(['alice']),
      unresolvedThreads: 0, ...facts,
    });
    assert.equal(result.length, failures, `${name}: ${result.join('; ')}`);
  }
});

test('queuedPr', () => {
  const sha = 'c'.repeat(40);
  for (const [ref, number] of [
    [`refs/heads/gh-readonly-queue/main/pr-6405-${sha}`, 6405],
    [`gh-readonly-queue/release/v1/pr-7-${sha}`, 7],
    [`refs/heads/gh-readonly-queue/main/pr-0-${sha}`, null],
    [`refs/heads/gh-readonly-queue/main/pr-12-${sha.slice(1)}`, null],
    ['refs/heads/main', null],
    [undefined, null],
  ]) assert.equal(guard.queuedPr(ref), number, String(ref));
});

test('run gathers live facts', async () => {
  const cases = [
    { name: 'queued fix lane', eventName: 'merge_group', fails: null },
    { name: 'queued non-fix without approval', eventName: 'merge_group', title: 'feat: x', fails: /title/ },
    { name: 'queued approval on PR head, not group sha', eventName: 'merge_group', title: 'feat: x',
      reviews: [review('alice', 'APPROVED')], fails: null },
    { name: 'unparseable queue ref', eventName: 'merge_group', headRef: 'refs/heads/main', fails: /Unrecognized/ },
    { name: 'other author', author: 'someone', fails: null },
    { name: 'writer approval', title: 'feat: x', reviews: [review('alice', 'APPROVED')], fails: null },
    { name: 'reader approval', title: 'feat: x', reviews: [review('alice', 'APPROVED')], permission: 'read', fails: /title[\s\S]*coderabbitai/ },
    { name: 'resolved threads', threads: [[{ isResolved: true }], []], fails: null },
    { name: 'unresolved on page 2', threads: [[{ isResolved: true }], [{ isResolved: false }]], fails: /1 review thread/ },
  ];
  const queueRef = `refs/heads/gh-readonly-queue/main/pr-1-${'d'.repeat(40)}`;
  for (const { name, eventName = 'pull_request', headRef = queueRef, author = 'Seluj78', title = 'fix: x', reviews = bots,
    permission = 'write', threads = [[]], fails } of cases) {
    let message = null;
    const pages = [...threads];
    const github = {
      rest: {
        pulls: {
          get: async ({ pull_number }) => assert.equal(pull_number, 1) ?? ({ data: { user: { login: author }, title, head: { sha: head } } }),
          listReviews: () => {},
        },
        repos: { getCollaboratorPermissionLevel: async () => ({ data: { permission, role_name: permission } }) },
      },
      paginate: async () => reviews,
      graphql: async () => {
        const nodes = pages.shift();
        return { repository: { pullRequest: { reviewThreads: {
          nodes, pageInfo: { hasNextPage: pages.length > 0, endCursor: 'next' },
        } } } };
      },
    };
    const context = { eventName, repo: { owner: 'o', repo: 'r' }, payload: eventName === 'merge_group'
      ? { merge_group: { head_ref: headRef, head_sha: 'd'.repeat(40) } }
      : { pull_request: { number: 1 } } };
    await guard({ github, context, core: { info() {}, setFailed: m => { message = m; } } });
    if (fails) assert.match(message ?? '', fails, name);
    else assert.equal(message, null, name);
  }
});
