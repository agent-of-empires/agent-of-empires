const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const guard = require('./self-merge-guard.cjs');

const head = 'a'.repeat(40);
const old = 'b'.repeat(40);
const review = (login, state, sha = head, type = login.endsWith('[bot]') ? 'Bot' : 'User') =>
  ({ user: { login, type }, state, commit_id: sha });
const bots = [review('coderabbitai[bot]', 'COMMENTED'), review('tessl-reviewer[bot]', 'COMMENTED')];
const codeowners = [
  '*  @agent-of-empires/maintainers',
  '/web/  @agent-of-empires/web',
  '/src/server/acp_*  @agent-of-empires/acp',
  'Cargo.toml  @agent-of-empires/protected',
  '/.github/  @agent-of-empires/protected',
  '/.github/workflows/release.yml  @agent-of-empires/release',
].join('\n');

test('ownersOf', () => {
  for (const [file, owner] of [
    ['README.md', '@agent-of-empires/maintainers'],
    ['web/src/app.ts', '@agent-of-empires/web'],
    ['src/web/app.ts', '@agent-of-empires/maintainers'],
    ['src/server/acp_reconciler.rs', '@agent-of-empires/acp'],
    ['src/server/acp_store/x.rs', '@agent-of-empires/acp'],
    ['src/server/acp/x.rs', '@agent-of-empires/maintainers'],
    ['aoe-plugin-api/Cargo.toml', '@agent-of-empires/protected'],
    ['.github/workflows/ci.yml', '@agent-of-empires/protected'],
    ['.github/workflows/release.yml', '@agent-of-empires/release'],
  ]) assert.deepEqual(guard.ownersOf(codeowners, file), [owner], file);
  const real = fs.readFileSync(path.join(__dirname, '..', 'CODEOWNERS'), 'utf8');
  for (const [file, owner] of [
    ['.github/rulesets/main-review.json', '@agent-of-empires/protected'],
    ['web/package-lock.json', '@agent-of-empires/maintainers'],
    ['acp-worker/adapters/pi-acp/package.json', '@agent-of-empires/maintainers'],
    ['Cargo.lock', '@agent-of-empires/maintainers'],
    ['aoe-plugin-api/Cargo.toml', '@agent-of-empires/protected'],
  ]) assert.deepEqual(guard.ownersOf(real, file), [owner], file);
});

test('evaluate', () => {
  const approval = { reviewDecision: 'APPROVED', reviews: [review('alice', 'APPROVED')] };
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
    { name: 'non-lane type fails', facts: { title: 'feat: x' }, failures: 1 },
    { name: 'prefix lookalike fails', facts: { title: 'fixup: x' }, failures: 1 },
    { name: 'other lookalikes fail', facts: { title: 'tests: x' }, failures: 1 },
    { name: 'stale bot review fails', facts: { reviews: [bots[0], review('tessl-reviewer[bot]', 'COMMENTED', old)] }, failures: 1 },
    { name: 'dismissed bot review fails', facts: { reviews: [bots[0], review('tessl-reviewer[bot]', 'DISMISSED')] }, failures: 1 },
    { name: 'bot changes requested fails', facts: { reviews: [bots[0], bots[1], review('tessl-reviewer[bot]', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'missing bots fail', facts: { reviews: [] }, failures: 2 },
    { name: 'unresolved thread fails', facts: { unresolvedThreads: 2 }, failures: 1 },
    { name: 'human changes requested fails', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED', old)] }, failures: 1 },
    { name: 'dismissed changes request clears', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED'), review('carol', 'DISMISSED')] }, failures: 0 },
    { name: 'protected path fails', facts: { files: ['Cargo.toml', 'src/main.rs'] }, failures: 1 },
    { name: 'release path fails', facts: { files: ['.github/workflows/release.yml'] }, failures: 1 },
    { name: 'guard path fails without CODEOWNERS', facts: { files: ['.github/rulesets/x.json'], codeowners: '' }, failures: 1 },
    { name: 'root dependency files fail without protected owner',
      facts: { files: ['Cargo.toml', 'Cargo.lock', 'flake.lock', 'web/package.json'], codeowners: '' }, failures: 3 },
    { name: 'bot review config fails', facts: { files: ['.coderabbit.yaml'] }, failures: 1 },
    { name: 'truncated file list fails', facts: { listedFiles: 3000, changedFiles: 3001 }, failures: 1 },
    { name: 'approval passes a truncated file list',
      facts: { ...approval, listedFiles: 3000, changedFiles: 3001 }, failures: 0 },
    { name: 'approval passes non-lane title, threads and protected paths',
      facts: { ...approval, title: 'feat: x', unresolvedThreads: 3, files: ['Cargo.toml'] }, failures: 0 },
    { name: 'approval needs the ruleset decision', facts: { ...approval, title: 'feat: x', reviewDecision: 'REVIEW_REQUIRED' }, failures: 3 },
    { name: 'approval on old head does not count',
      facts: { title: 'feat: x', reviewDecision: 'APPROVED', reviews: [...bots, review('alice', 'APPROVED', old)] }, failures: 1 },
    { name: 'approval without write does not count',
      facts: { title: 'feat: x', reviewDecision: 'APPROVED', reviews: [...bots, review('bob', 'APPROVED')] }, failures: 1 },
    { name: 'later changes requested overrides approval',
      facts: { title: 'feat: x', reviews: [...bots, review('alice', 'APPROVED'), review('alice', 'CHANGES_REQUESTED')] }, failures: 2 },
    { name: 'later comment keeps approval',
      facts: { ...approval, title: 'feat: x', reviews: [review('alice', 'APPROVED'), review('alice', 'COMMENTED')] }, failures: 0 },
    { name: 'approval still fails on another changes request',
      facts: { ...approval, reviews: [review('alice', 'APPROVED'), review('carol', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'other author needs approval even on a lane PR', facts: { author: 'dave' }, failures: 1 },
    { name: 'other author passes with approval', facts: { ...approval, author: 'dave' }, failures: 0 },
  ];
  for (const { name, facts, failures } of cases) {
    const result = guard.evaluate({
      author: 'Seluj78', title: 'fix: x', headSha: head, reviews: bots, writers: new Set(['alice']),
      reviewDecision: 'REVIEW_REQUIRED', unresolvedThreads: 0, files: ['src/main.rs'], listedFiles: 1, changedFiles: 1,
      codeowners, ...facts,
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
  const approved = { reviews: [review('alice', 'APPROVED')], decision: 'APPROVED' };
  const cases = [
    { name: 'queued fix lane', eventName: 'merge_group', fails: null },
    { name: 'queued non-lane without approval', eventName: 'merge_group', title: 'feat: x', fails: /title/ },
    { name: 'queued approval on PR head, not group sha', eventName: 'merge_group', title: 'feat: x', ...approved, fails: null },
    { name: 'unparseable queue ref', eventName: 'merge_group', headRef: 'refs/heads/main', fails: /Unrecognized/ },
    { name: 'other author without approval', author: 'someone', fails: /code-owner approval/ },
    { name: 'other author with approval', author: 'someone', ...approved, fails: null },
    { name: 'writer approval', title: 'feat: x', ...approved, fails: null },
    { name: 'reader approval', title: 'feat: x', ...approved, permission: 'read', fails: /title[\s\S]*coderabbitai/ },
    { name: 'renamed out of a protected path', files: [{ filename: 'src/x.rs', previous_filename: 'Cargo.toml' }], fails: /Cargo.toml/ },
    { name: 'file list shorter than changed_files', changedFiles: 2, fails: /only 1 of 2/ },
    { name: 'resolved threads', threads: [[{ isResolved: true }], []], fails: null },
    { name: 'unresolved on page 2', threads: [[{ isResolved: true }], [{ isResolved: false }]], fails: /1 review thread/ },
  ];
  const queueRef = `refs/heads/gh-readonly-queue/main/pr-1-${'d'.repeat(40)}`;
  for (const { name, eventName = 'pull_request_target', headRef = queueRef, author = 'Seluj78', title = 'fix: x',
    reviews = bots, decision = 'REVIEW_REQUIRED', permission = 'write', threads = [[]],
    files = [{ filename: 'src/main.rs' }], changedFiles = files.length, fails } of cases) {
    let message = null;
    const pages = [...threads];
    const github = {
      rest: {
        pulls: {
          get: async ({ pull_number }) => assert.equal(pull_number, 1) ?? ({ data: { user: { login: author }, title, head: { sha: head }, changed_files: changedFiles } }),
          listReviews: () => {},
          listFiles: () => {},
        },
        repos: { getCollaboratorPermissionLevel: async () => ({ data: { permission, role_name: permission } }) },
      },
      paginate: async fn => (fn === github.rest.pulls.listFiles ? files : reviews),
      graphql: async () => {
        const nodes = pages.shift();
        return { repository: { pullRequest: { reviewDecision: decision, reviewThreads: {
          nodes, pageInfo: { hasNextPage: pages.length > 0, endCursor: 'next' },
        } } } };
      },
    };
    const context = { eventName, repo: { owner: 'o', repo: 'r' }, payload: eventName === 'merge_group'
      ? { merge_group: { head_ref: headRef, head_sha: 'd'.repeat(40) } }
      : { pull_request: { number: 1 } } };
    await guard({ github, context, codeowners, core: { info() {}, setFailed: m => { message = m; } } });
    if (fails) assert.match(message ?? '', fails, name);
    else assert.equal(message, null, name);
  }
});

test('rerun picks only the trusted guard job', async () => {
  const runs = {
    1: { path: '.github/workflows/spoof.yml', event: 'pull_request' },
    2: { path: '.github/workflows/self-merge-guard.yml', event: 'pull_request_target' },
    3: { path: '.github/workflows/self-merge-guard.yml', event: 'pull_request' },
  };
  const cases = [
    { name: 'skips spoof, reruns trusted', checks: [{ id: 10, run: 1 }, { id: 20, run: 2 }], rerun: [20] },
    { name: 'skips PR-run copy of the guard', checks: [{ id: 30, run: 3 }], rerun: [] },
    { name: 'waits for a running guard run', checks: [{ id: 20, run: 2, status: 'in_progress', finishes: 2 }], rerun: [20], polls: 2 },
    { name: 'gives up after the deadline', checks: [{ id: 20, run: 2, status: 'in_progress', finishes: 99 }], rerun: [], failed: true },
    { name: 'other app', checks: [{ id: 20, run: 2, app: 'evil' }], rerun: [] },
    { name: 'none', checks: [], rerun: [] },
  ];
  for (const { name, checks, rerun, polls = 0, failed = false } of cases) {
    const rerunJobs = [];
    let clock = 0;
    let slept = 0;
    let message = null;
    const reads = {};
    // Jobs always report completed; only their run may still be open.
    const workflowRun = runId => {
      const c = checks.find(x => x.run === runId);
      reads[runId] = (reads[runId] ?? 0) + 1;
      const done = !c?.status || reads[runId] > c.finishes;
      return { id: runId, ...runs[runId], status: done ? 'completed' : c.status };
    };
    const github = {
      rest: {
        checks: { listForRef: () => {} },
        actions: {
          getJobForWorkflowRun: async ({ job_id }) =>
            ({ data: { id: job_id, run_id: checks.find(c => c.id === job_id).run, status: 'completed' } }),
          getWorkflowRun: async ({ run_id }) => ({ data: workflowRun(run_id) }),
          reRunJobForWorkflowRun: async ({ job_id }) => { rerunJobs.push(job_id); },
        },
      },
      paginate: async (_fn, args) => {
        assert.equal(args.ref, head);
        assert.equal(args.check_name, 'Self-merge guard');
        return checks.map(c => ({ id: c.id, app: { slug: c.app ?? 'github-actions' } }));
      },
    };
    const context = { repo: { owner: 'o', repo: 'r' }, payload: { workflow_run: { head_sha: head } } };
    await guard.rerun({
      github, context, core: { info() {}, setFailed: m => { message = m; } },
      sleep: async ms => { slept++; clock += ms; }, now: () => clock,
    });
    assert.deepEqual(rerunJobs, rerun, name);
    assert.equal(message !== null, failed, name);
    if (!failed) assert.equal(slept, polls, name);
  }
});
