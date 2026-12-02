const { test } = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const guard = require('./self-merge-guard.cjs');

const head = 'a'.repeat(40);
const old = 'b'.repeat(40);
const review = (login, state, sha = head, type = login.endsWith('[bot]') ? 'Bot' : 'User') =>
  ({ user: { login, type }, state, commit_id: sha });
const bots = [review('coderabbitai[bot]', 'COMMENTED')];
const summary = (sha = head, editor = 'coderabbitai[bot]') => ({
  author: 'coderabbitai[bot]', editor, lastEditedAt: '2026-12-02T09:36:02Z',
  body: `<!-- final_review_risk_coverage:{"sourceCommitId":"${sha}","coveredCommitId":"${sha}","kind":"reviewed"} -->`,
});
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
    { name: 'breaking fix fails the title rule', facts: { title: 'fix!: x' }, failures: 1, message: /fix, test or docs title/ },
    { name: 'breaking scoped test fails the title rule', facts: { title: 'test(e2e)!: x' }, failures: 1 },
    { name: 'breaking docs fails the title rule', facts: { title: 'docs!: x' }, failures: 1 },
    { name: 'other type fails the title rule', facts: { title: 'feat: x' }, failures: 1 },
    { name: 'prefix lookalike fails the title rule', facts: { title: 'fixup: x' }, failures: 1 },
    { name: 'other lookalike fails the title rule', facts: { title: 'tests: x' }, failures: 1 },
    { name: 'approval passes any title', facts: { ...approval, title: 'feat: x' }, failures: 0 },
    { name: 'unlabeled PR is outside the lane', facts: { labels: [], reviews: [] }, failures: 0 },
    { name: 'unlabeled PR with changes requested and no approval passes',
      facts: { labels: [], reviews: [review('carol', 'CHANGES_REQUESTED')], unresolvedThreads: 2, files: ['Cargo.toml'] },
      failures: 0 },
    { name: 'unlabeled PR enqueued by the self-merger needs approval',
      facts: { labels: [], reviews: [], enqueuer: 'Seluj78' }, failures: 1, message: /code-owner approval/ },
    { name: 'missing coderabbit review fails with how to ask', facts: { reviews: [] }, failures: 1,
      message: /coderabbitai\[bot\] has no standing review of head a+; comment `@coderabbitai review`/ },
    { name: 'stale coderabbit review fails', facts: { reviews: [review('coderabbitai[bot]', 'COMMENTED', old)] }, failures: 1 },
    { name: 'dismissed coderabbit review fails', facts: { reviews: [review('coderabbitai[bot]', 'DISMISSED')] }, failures: 1 },
    { name: 'coderabbit changes requested fails',
      facts: { reviews: [bots[0], review('coderabbitai[bot]', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'tessl is advisory', facts: { reviews: [...bots, review('tessl-reviewer[bot]', 'CHANGES_REQUESTED')] }, failures: 0 },
    { name: 'coderabbit summary naming head stands in for its review',
      facts: { reviews: [], comments: [summary()] }, failures: 0 },
    { name: 'coderabbit summary naming an older sha fails', facts: { reviews: [], comments: [summary(old)] }, failures: 1 },
    { name: 'coderabbit summary edited by a human fails',
      facts: { reviews: [], comments: [summary(head, 'mallory')] }, failures: 1 },
    { name: 'coderabbit summary does not override its changes request on head',
      facts: { reviews: [review('coderabbitai[bot]', 'CHANGES_REQUESTED')], comments: [summary()] }, failures: 1 },
    { name: 'unresolved thread fails', facts: { unresolvedThreads: 2 }, failures: 1 },
    { name: 'human changes requested fails', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED', old)] }, failures: 1 },
    { name: 'dismissed changes request clears', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED'), review('carol', 'DISMISSED')] }, failures: 0 },
    { name: 'protected path fails', facts: { files: ['Cargo.toml', 'src/main.rs'] }, failures: 1 },
    { name: 'release path fails', facts: { files: ['.github/release.yml'], codeowners: '/.github/  @agent-of-empires/release' },
      failures: 1, message: /belongs to @agent-of-empires\/release/ },
    { name: 'lane workflow change fails once', facts: { files: ['.github/workflows/ci.yml'] }, failures: 1,
      message: /ci\.yml changes CI or the guard, which always needs a code-owner approval, with or without the `self-merge` label/ },
    { name: 'guard path fails without CODEOWNERS', facts: { files: ['.github/rulesets/x.json'], codeowners: '' }, failures: 1 },
    { name: 'root dependency files fail without protected owner',
      facts: { files: ['Cargo.toml', 'Cargo.lock', 'flake.lock', 'web/package.json'], codeowners: '' }, failures: 3 },
    { name: 'bot review config fails', facts: { files: ['.coderabbit.yaml'] }, failures: 1 },
    { name: 'truncated file list fails', facts: { listedFiles: 3000, changedFiles: 3001 }, failures: 1 },
    { name: 'approval passes a truncated file list',
      facts: { ...approval, listedFiles: 3000, changedFiles: 3001 }, failures: 0 },
    { name: 'approval passes threads and protected paths',
      facts: { ...approval, unresolvedThreads: 3, files: ['Cargo.toml'] }, failures: 0 },
    { name: 'approval needs the ruleset decision', facts: { ...approval, reviewDecision: 'REVIEW_REQUIRED' }, failures: 1 },
    { name: 'approval on old head does not count',
      facts: { reviewDecision: 'APPROVED', reviews: [review('alice', 'APPROVED', old)] }, failures: 1 },
    { name: 'approval without write does not count',
      facts: { reviewDecision: 'APPROVED', reviews: [review('bob', 'APPROVED')] }, failures: 1 },
    { name: 'later changes requested overrides approval',
      facts: { reviews: [...bots, review('alice', 'APPROVED'), review('alice', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'later comment keeps approval',
      facts: { ...approval, reviews: [review('alice', 'APPROVED'), review('alice', 'COMMENTED')] }, failures: 0 },
    { name: 'approval still fails on another changes request',
      facts: { ...approval, reviews: [review('alice', 'APPROVED'), review('carol', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'other author passes without approval', facts: { author: 'dave', reviews: [] }, failures: 0 },
    { name: 'other author passes with approval', facts: { ...approval, author: 'dave' }, failures: 0 },
    { name: 'self-merger enqueuing a non-lane PR needs approval',
      facts: { author: 'dave', reviews: [], enqueuer: 'Seluj78' }, failures: 1, message: /code-owner approval/ },
    { name: 'another enqueuer passes a non-lane PR', facts: { author: 'dave', reviews: [], enqueuer: 'njbrake' }, failures: 0 },
    { name: 'no enqueuer passes a non-lane PR', facts: { author: 'dave', reviews: [] }, failures: 0 },
    { name: 'self-merger enqueuing an approved non-lane PR passes',
      facts: { ...approval, author: 'dave', enqueuer: 'Seluj78' }, failures: 0 },
    { name: 'non-lane PR changing a workflow needs approval',
      facts: { author: 'dave', reviews: [], files: ['.github/workflows/ci.yml'] }, failures: 2,
      message: /\.github\/workflows\/ci\.yml changes CI or the guard/ },
    { name: 'approved non-lane workflow change passes',
      facts: { ...approval, author: 'dave', files: ['.github/workflows/ci.yml'] }, failures: 0 },
    { name: 'non-lane PR changing src passes', facts: { author: 'dave', reviews: [], files: ['src/main.rs'] }, failures: 0 },
    { name: 'non-lane rename from a workflow needs approval',
      facts: { author: 'dave', reviews: [], files: ['docs/ci.yml', '.github/workflows/ci.yml'] }, failures: 2 },
    { name: 'non-lane guard script change needs approval',
      facts: { author: 'dave', reviews: [], files: ['.github/scripts/self-merge-guard.cjs'] }, failures: 2,
      message: /self-merge-guard\.cjs changes CI or the guard/ },
    { name: 'non-lane PR with a truncated file list needs approval',
      facts: { author: 'dave', reviews: [], listedFiles: 3000, changedFiles: 3001 }, failures: 2,
      message: /only 3000 of 3001 changed files/ },
    { name: 'approved non-lane PR with a truncated file list passes',
      facts: { ...approval, author: 'dave', listedFiles: 3000, changedFiles: 3001 }, failures: 0 },
    { name: 'enqueued non-lane workflow change reports one approval line',
      facts: { author: 'dave', reviews: [], enqueuer: 'Seluj78', files: ['.github/workflows/ci.yml'] }, failures: 2 },
  ];
  for (const { name, facts, failures, message } of cases) {
    const result = guard.evaluate({
      author: 'Seluj78', title: 'fix: x', labels: ['self-merge'], headSha: head, reviews: bots, comments: [], writers: new Set(['alice']),
      reviewDecision: 'REVIEW_REQUIRED', unresolvedThreads: 0, files: ['src/main.rs'], listedFiles: 1, changedFiles: 1,
      codeowners, ...facts,
    });
    assert.equal(result.length, failures, `${name}: ${result.join('; ')}`);
    if (message) assert.match(result.join('; '), message, name);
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
    { name: 'queued unlabeled without approval', eventName: 'merge_group', labels: [], fails: null },
    { name: 'queued approval on PR head, not group sha', eventName: 'merge_group', labels: [], ...approved, fails: null },
    { name: 'unlabeled self-merger PR', labels: [], reviews: [], fails: null, info: /not in the self-merge lane/ },
    { name: 'queued non-lane by the self-merger without approval', eventName: 'merge_group', actor: 'Seluj78',
      author: 'someone', fails: /code-owner approval/ },
    { name: 'unparseable queue ref', eventName: 'merge_group', headRef: 'refs/heads/main', fails: /Unrecognized/ },
    { name: 'other author without approval', author: 'someone', fails: null, info: /not in the self-merge lane/ },
    { name: 'other author with approval', author: 'someone', ...approved, fails: null },
    { name: 'writer approval', ...approved, fails: null },
    { name: 'reader approval', ...approved, permission: 'read', fails: /coderabbitai/ },
    { name: 'renamed out of a protected path', files: [{ filename: 'src/x.rs', previous_filename: 'Cargo.toml' }], fails: /Cargo.toml/ },
    { name: 'file list shorter than changed_files', changedFiles: 2, fails: /only 1 of 2/ },
    { name: 'resolved threads', threads: [[{ isResolved: true }], []], fails: null },
    { name: 'unresolved on page 2', threads: [[{ isResolved: true }], [{ isResolved: false }]], fails: /1 review thread/ },
    { name: 'bot-edited coderabbit summary', reviews: [], summaries: [coderabbitNode('coderabbitai')], fails: null },
    { name: 'coderabbit summary edited by a user of the same name', reviews: [],
      summaries: [coderabbitNode('coderabbitai', 'User')], fails: /coderabbitai\[bot\] has no standing/ },
    { name: 'coderabbit summary edited by a deleted account', reviews: [],
      summaries: [coderabbitNode(null)], fails: /coderabbitai\[bot\] has no standing/ },
  ];
  const queueRef = `refs/heads/gh-readonly-queue/main/pr-1-${'d'.repeat(40)}`;
  function coderabbitNode(editor, type = 'Bot') {
    return { ...summary(), author: { __typename: 'Bot', login: 'coderabbitai' },
      editor: editor && { __typename: type, login: editor } };
  }
  for (const { name, eventName = 'pull_request_target', actor, headRef = queueRef, author = 'Seluj78', title = 'fix: x',
    labels = ['self-merge'],
    reviews = bots, summaries = [], decision = 'REVIEW_REQUIRED', permission = 'write', threads = [[]],
    files = [{ filename: 'src/main.rs' }], changedFiles = files.length, fails, info } of cases) {
    let message = null;
    let note = '';
    const pages = [...threads];
    const github = {
      rest: {
        pulls: {
          get: async ({ pull_number }) => assert.equal(pull_number, 1) ?? ({ data: { user: { login: author }, title,
            labels: labels.map(l => ({ name: l })), head: { sha: head }, changed_files: changedFiles } }),
          listReviews: () => {},
          listFiles: () => {},
        },
        repos: { getCollaboratorPermissionLevel: async () => ({ data: { permission, role_name: permission } }) },
      },
      paginate: async fn => (fn === github.rest.pulls.listFiles ? files : reviews),
      graphql: async query => {
        if (query.includes('body')) {
          return { repository: { pullRequest: { comments: { nodes: summaries, pageInfo: { hasNextPage: false } } } } };
        }
        const nodes = pages.shift();
        return { repository: { pullRequest: { reviewDecision: decision, reviewThreads: {
          nodes, pageInfo: { hasNextPage: pages.length > 0, endCursor: 'next' },
        } } } };
      },
    };
    const context = { eventName, actor, repo: { owner: 'o', repo: 'r' }, payload: eventName === 'merge_group'
      ? { merge_group: { head_ref: headRef, head_sha: 'd'.repeat(40) } }
      : { pull_request: { number: 1 } } };
    await guard({ github, context, codeowners, core: { info: m => { note += m; }, setFailed: m => { message = m; } } });
    if (fails) assert.match(message ?? '', fails, name);
    else assert.equal(message, null, name);
    if (info) assert.match(note, info, name);
  }
});

test('needsGuard', () => {
  const at = t => `2026-12-02T0${t}:00:00Z`;
  const run = (status, startedAt, headSha = head, trust = { path: '.github/workflows/self-merge-guard.yml',
    event: 'pull_request_target' }) => ({ status, startedAt, headSha, ...trust });
  for (const [name, facts, reason] of [
    ['no guard on head', { guardRuns: [] }, 'missing'],
    ['only untrusted guards on head', { latestReviewAt: at(1), guardRuns: [
      run('COMPLETED', at(2), head, { path: '.github/workflows/self-merge-guard.yml', event: 'pull_request' }),
      run('IN_PROGRESS', at(2), head, { path: '.github/workflows/spoof.yml', event: 'pull_request_target' }),
    ] }, 'missing'],
    ['posted result counts', { latestReviewAt: at(1),
      guardRuns: [run('COMPLETED', at(2), head, { externalId: 'self-merge-guard-posted' })] }, null],
    ['guard only on an old head', { guardRuns: [run('COMPLETED', at(1), old)] }, 'missing'],
    ['review after the guard started', { latestReviewAt: at(2), guardRuns: [run('COMPLETED', at(1))] }, 'stale'],
    ['guard started after the review', { latestReviewAt: at(1), guardRuns: [run('COMPLETED', at(2))] }, null],
    ['newest of several guards counts', { latestReviewAt: at(2),
      guardRuns: [run('COMPLETED', at(1)), run('COMPLETED', at(3))] }, null],
    ['no reviews', { latestReviewAt: null, guardRuns: [run('COMPLETED', at(1))] }, null],
    ['result older than the guard code', { codeChangedAt: at(2), guardRuns: [run('COMPLETED', at(1))] }, 'outdated'],
    ['result newer than the guard code', { codeChangedAt: at(1), guardRuns: [run('COMPLETED', at(2))] }, null],
    ['guard running since before the review', { latestReviewAt: at(2), guardRuns: [run('IN_PROGRESS', at(1))] }, 'stale'],
    ['guard running since after the review', { latestReviewAt: at(1), guardRuns: [run('IN_PROGRESS', at(2))] }, null],
    ['queued guard has read nothing yet', { latestReviewAt: at(2),
      guardRuns: [run('COMPLETED', at(1)), run('QUEUED', null)] }, null],
    ['draft', { isDraft: true, guardRuns: [] }, null],
  ]) assert.equal(guard.needsGuard({ isDraft: false, headRefOid: head, latestReviewAt: null, ...facts }), reason, name);
});

test('a dismissal after the guard started makes the result stale', () => {
  const node = { number: 1, isDraft: false, headRefOid: head, commits: { nodes: [] },
    latestReviews: { nodes: [{ submittedAt: '2026-12-02T01:00:00Z' }] }, comments: { nodes: [] },
    timelineItems: { nodes: [{ createdAt: '2026-12-02T03:00:00Z' }] } };
  const facts = guard.guardFacts(node);
  assert.equal(facts.latestReviewAt, '2026-12-02T03:00:00Z');
  const guardRuns = [{ status: 'COMPLETED', startedAt: '2026-12-02T02:00:00Z', headSha: head,
    path: '.github/workflows/self-merge-guard.yml', event: 'pull_request_target' }];
  assert.equal(guard.needsGuard({ ...facts, guardRuns }), 'stale');
});

test('the newest review time counts even when it is not the last node', () => {
  const node = { number: 1, isDraft: false, headRefOid: head, commits: { nodes: [] },
    latestReviews: { nodes: [{ submittedAt: '2026-12-02T03:00:00Z' }, { submittedAt: '2026-12-02T01:00:00Z' }] },
    comments: { nodes: [] }, timelineItems: { nodes: [] } };
  const facts = guard.guardFacts(node);
  assert.equal(facts.latestReviewAt, '2026-12-02T03:00:00Z');
  const guardRuns = [{ status: 'COMPLETED', startedAt: '2026-12-02T02:00:00Z', headSha: head,
    path: '.github/workflows/self-merge-guard.yml', event: 'pull_request_target' }];
  assert.equal(guard.needsGuard({ ...facts, guardRuns }), 'stale');
});

test('a coderabbit summary edit after the guard started makes the result stale', () => {
  const bot = { __typename: 'Bot', login: 'coderabbitai' };
  const node = { number: 1, isDraft: false, headRefOid: head, commits: { nodes: [] }, timelineItems: { nodes: [] },
    latestReviews: { nodes: [{ submittedAt: '2026-12-02T01:00:00Z' }] },
    comments: { nodes: [
      { author: bot, createdAt: '2026-12-01T00:00:00Z', lastEditedAt: '2026-12-02T03:00:00Z' },
      { author: { __typename: 'User', login: 'coderabbitai' }, createdAt: '2026-12-02T04:00:00Z', lastEditedAt: null },
    ] } };
  assert.equal(guard.guardFacts(node).latestReviewAt, '2026-12-02T03:00:00Z');
});

test('rerun keeps a trusted guard result on the head', async () => {
  const guardPath = '.github/workflows/self-merge-guard.yml';
  const runs = {
    1: { path: '.github/workflows/spoof.yml', event: 'pull_request_target' },
    2: { path: guardPath, event: 'pull_request_target' },
    3: { path: guardPath, event: 'pull_request' },
  };
  const stale = { latestReviewAt: '2026-12-02T02:00:00Z', startedAt: '2026-12-02T01:00:00Z' };
  const fresh = { latestReviewAt: '2026-12-02T01:00:00Z', startedAt: '2026-12-02T02:00:00Z' };
  const relay = { event: 'workflow_run', workflow: 'Self-merge guard relay' };
  const ci = { event: 'workflow_run', workflow: 'CI' };
  const sweep = { event: 'schedule' };
  const comment = { event: 'issue_comment' };
  const main = 'e'.repeat(40);
  const outdated = { codeChangedAt: '2026-12-02T03:00:00Z' };
  const summaryAt = at => ({ author: { __typename: 'Bot', login: 'coderabbitai' }, createdAt: at, lastEditedAt: at });
  const cases = [
    { name: 'skips spoof, reruns trusted', ...relay, checks: [{ id: 60, run: 1 }, { id: 20, run: 2 }], rerun: [20] },
    { name: 'posts when only a PR-run copy exists', ...relay, checks: [{ id: 30, run: 3 }], posted: ['failure'] },
    { name: 'posts when no guard ran', ...relay, checks: [], posted: ['failure'] },
    { name: 'posts a pass', ...relay, checks: [], approved: true, posted: ['success'] },
    { name: 'skips posting when the head moves during the reads', ...relay, checks: [], movesAfter: 1 },
    { name: 'reposts over its own result', ...relay, checks: [{ id: 40, posted: true }, { id: 20, run: 2 }], posted: ['failure'] },
    { name: 'skips a foreign API check', ...relay, checks: [{ id: 50, foreign: true }, { id: 20, run: 2 }], rerun: [20] },
    { name: 'other app ignored', ...relay, checks: [{ id: 20, run: 2, app: 'evil' }], posted: ['failure'] },
    { name: 'waits for a running guard run', ...relay, checks: [{ id: 20, run: 2, busy: 2 }], rerun: [20], polls: 2 },
    { name: 'waits for a newer attempt', ...relay, checks: [{ id: 20, run: 2, attemptBehind: 1 }], rerun: [20], polls: 1 },
    { name: 'retries a superseded attempt', ...relay, checks: [{ id: 20, run: 2, refuse: 1 }], rerun: [20], polls: 1 },
    { name: 'posts when a re-run is refused for good', ...relay, checks: [{ id: 20, run: 2, final: true }], posted: ['failure'] },
    { name: 'yields to a posted result newer than its reads', ...relay, checks: [{ id: 40, posted: true, newer: true }] },
    { name: 'yields to a guard job newer than its reads', ...relay, checks: [{ id: 20, run: 2, final: true, newer: true }] },
    { name: 'an older evaluation posting last takes a newer posted verdict', ...relay, checks: [],
      late: [{ id: 50, posted: true, newer: true, conclusion: 'success' }], posted: ['failure'], updated: ['success'] },
    { name: 'an older evaluation posting last takes a newer job verdict', ...relay, checks: [{ id: 20, run: 2, final: true }],
      late: [{ id: 60, run: 2, newer: true, conclusion: 'success' }], posted: ['failure'], updated: ['success'] },
    { name: 'an older evaluation waits for a newer running job', ...relay, checks: [],
      late: [{ id: 60, run: 2, newer: true, running: 1, conclusion: 'success' }], posted: ['failure'], updated: ['success'],
      polls: 1 },
    { name: 'a post that stays newest keeps its verdict', ...relay, checks: [], late: [{ id: 50, posted: true }],
      posted: ['failure'] },
    { name: 'the freshest result wins over the highest id', ...relay,
      checks: [{ id: 60, posted: true }, { id: 20, run: 2, started: '2001-01-01T00:00:00Z' }], rerun: [20] },
    { name: 'ignores a newer untrusted result', ...relay, checks: [{ id: 30, run: 3, newer: true }], posted: ['failure'] },
    { name: 'fails after the deadline', ...relay, checks: [{ id: 20, run: 2, busy: 99 }], failed: /did not settle/ },
    { name: 'no PR at the head', ...relay, prHead: old, checks: [{ id: 20, run: 2 }] },
    { name: 'CI refreshes a stale head', ...ci, ...stale, checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'CI leaves a current head', ...ci, ...fresh, checks: [{ id: 20, run: 2 }] },
    { name: 'CI posts for a head without a guard', ...ci, ...fresh, checks: [], posted: ['failure'] },
    { name: 'CI posts over a current untrusted guard', ...ci, ...fresh, checks: [{ id: 30, run: 3 }], posted: ['failure'] },
    { name: 'CI re-runs a result older than the guard code', ...ci, ...fresh, ...outdated,
      checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'CI sees a summary edit on the second comment page', ...ci, ...fresh,
      commentPages: [[], [summaryAt('2026-12-02T03:00:00Z')]], checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'sweep refreshes a stale head', ...sweep, ...stale, checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'sweep re-runs a result older than the guard code', ...sweep, ...fresh, ...outdated,
      checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'sweep sees a summary edit on the second comment page', ...sweep, ...fresh,
      commentPages: [[], [summaryAt('2026-12-02T03:00:00Z')]], checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'sweep leaves a current head with paged comments', ...sweep, ...fresh,
      commentPages: [[], [summaryAt('2026-12-01T00:00:00Z')]], checks: [{ id: 20, run: 2 }] },
    { name: 'sweep skips drafts', ...sweep, draft: true, checks: [] },
    { name: 'sweep does not wait on a busy run', ...sweep, ...stale, checks: [{ id: 20, run: 2, refuse: 1 }] },
    { name: 'manual dispatch sweeps', event: 'workflow_dispatch', ...stale, author: 'dave', checks: [{ id: 20, run: 2 }],
      rerun: [20] },
    { name: 'manual dispatch skips a current non-lane PR', event: 'workflow_dispatch', ...fresh, labels: [],
      checks: [{ id: 20, run: 2 }] },
    { name: 'manual dispatch refreshes a current lane PR', event: 'workflow_dispatch', ...fresh,
      checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'manual dispatch waits for a busy lane PR', event: 'workflow_dispatch', ...fresh,
      checks: [{ id: 20, run: 2, refuse: 1 }], rerun: [20], polls: 1 },
    { name: 'manual dispatch reports a lane PR that never settles', event: 'workflow_dispatch', ...fresh,
      checks: [{ id: 20, run: 2, busy: 99 }], failed: /#1: guard run 2 for #1 did not settle/ },
    { name: 'manual dispatch skips a forced wait near the deadline', event: 'workflow_dispatch', ...fresh,
      slowReads: 2.5 * 60 * 1000, checks: [{ id: 20, run: 2 }], failed: /#1: guard result requested, skipped at the sweep deadline/ },
    { name: 'sweep skips past the deadline', ...sweep, ...stale, slowReads: 4.5 * 60 * 1000, checks: [{ id: 20, run: 2 }],
      failed: /#1: guard result stale, skipped/ },
    { name: 'sweep still refreshes before the deadline', ...sweep, ...stale, slowReads: 3 * 60 * 1000,
      checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'manual dispatch skips a lane draft', event: 'workflow_dispatch', ...stale, draft: true, checks: [] },
    { name: 'sweep leaves a current lane PR', ...sweep, ...fresh, checks: [{ id: 20, run: 2 }] },
    { name: 'CodeRabbit comment re-checks a stale lane PR', ...comment, ...stale, checks: [{ id: 20, run: 2 }], rerun: [20] },
    { name: 'CodeRabbit comment waits for a guard running since before it', ...comment, ...stale,
      checks: [{ id: 20, run: 2, busy: 1 }], rerun: [20], polls: 1 },
    { name: 'CodeRabbit comment leaves a guard running since after it', ...comment, ...fresh,
      checks: [{ id: 20, run: 2, busy: 1 }] },
    { name: 'CodeRabbit comment leaves a current lane PR', ...comment, ...fresh, checks: [{ id: 20, run: 2 }] },
    { name: 'CodeRabbit comment skips an unlabeled PR', ...comment, ...stale, labels: [], checks: [{ id: 20, run: 2 }] },
    { name: 'CodeRabbit comment skips a closed PR', ...comment, ...stale, state: 'closed', checks: [{ id: 20, run: 2 }] },
  ];
  for (const { name, event, workflow, checks, prHead = head, draft = false, approved = false,
    latestReviewAt = null, startedAt = '2026-12-02T01:00:00Z', rerun = [], posted = [], polls = 0,
    failed = null, movesAfter = Infinity, codeChangedAt = '2026-12-01T00:00:00Z', commentPages = [[]],
    author = 'Seluj78', labels = ['self-merge'], state = 'open', late = [], updated = [], slowReads = 0 } of cases) {
    const rerunJobs = [];
    const posts = [];
    const updates = [];
    let summary = null;
    let created = false;
    const listed = () => [...checks, ...(created ? late : [])];
    let clock = 0;
    let slept = 0;
    let failure = null;
    const reads = { pr: 0 };
    const refusals = {};
    const byJob = id => listed().find(c => c.id === id);
    const statusReads = {};
    const workflowRun = runId => {
      const c = listed().find(x => x.run === runId);
      reads[runId] = (reads[runId] ?? 0) + 1;
      const done = !c.busy || reads[runId] > c.busy;
      const attempt = 1 + (c.attemptBehind && reads[runId] <= c.attemptBehind ? 1 : 0);
      return { id: runId, ...runs[runId], status: done ? 'completed' : 'in_progress', run_attempt: attempt };
    };
    const prNode = {
      number: 1, isDraft: draft, headRefOid: prHead, author: { login: author }, labels: { nodes: labels.map(l => ({ name: l })) },
      latestReviews: { nodes: latestReviewAt ? [{ submittedAt: latestReviewAt }] : [] },
      comments: { nodes: commentPages[0], pageInfo: { hasNextPage: commentPages.length > 1, endCursor: 'p1' } },
      timelineItems: { nodes: [] },
      commits: { nodes: [{ commit: { oid: prHead, checkSuites: { nodes: checks.filter(c => !c.app).map(c => ({
        workflowRun: c.run ? { event: runs[c.run].event, file: { path: runs[c.run].path } } : null,
        checkRuns: { nodes: [{ status: c.busy ? 'IN_PROGRESS' : 'COMPLETED', startedAt, externalId: c.posted ? 'self-merge-guard-posted' : null }] },
      })) } } }] },
    };
    const github = {
      rest: {
        pulls: {
          list: () => {}, listReviews: () => {}, listFiles: () => {},
          get: async () => ({ data: { user: { login: 'Seluj78' }, title: 'fix: x', labels: [{ name: 'self-merge' }],
            head: { sha: ++reads.pr > movesAfter ? old : prHead }, changed_files: 1 } }),
        },
        repos: {
          getCollaboratorPermissionLevel: async () => ({ data: { permission: 'write' } }),
          listCommits: async ({ sha, path: file }) => {
            clock += slowReads;
            assert.equal(sha, main);
            const date = file.endsWith('CODEOWNERS') ? '2026-11-01T00:00:00Z' : codeChangedAt;
            return { data: [{ commit: { committer: { date } } }] };
          },
        },
        checks: {
          listForRef: () => {},
          create: async args => {
            assert.equal(args.head_sha, head);
            assert.equal(args.external_id, 'self-merge-guard-posted');
            assert.ok(Date.parse(args.started_at) <= Date.now(), 'started_at');
            posts.push(args.conclusion);
            created = true;
            return { data: { id: 999 } };
          },
          update: async args => {
            assert.equal(args.check_run_id, 999);
            assert.match(args.output.summary, /Copied from a newer evaluation: https:\/\/x\/\d+/);
            updates.push(args.conclusion);
          },
        },
        actions: {
          getJobForWorkflowRun: async ({ job_id }) => {
            const c = byJob(job_id);
            if (c.posted || c.foreign) throw Object.assign(new Error('Not Found'), { status: 404 });
            return { data: { id: job_id, run_id: c.run, run_attempt: 1 } };
          },
          getWorkflowRun: async ({ run_id }) => ({ data: workflowRun(run_id) }),
          reRunJobForWorkflowRun: async ({ job_id }) => {
            const c = byJob(job_id);
            refusals[job_id] = (refusals[job_id] ?? 0) + 1;
            if (c.refuse && refusals[job_id] <= c.refuse) {
              throw new Error('Only jobs from the current attempt can be re-run');
            }
            if (c.final) throw Object.assign(new Error('Unable to re-run a run created over a month ago'), { status: 403 });
            rerunJobs.push(job_id);
          },
        },
      },
      paginate: async (fn, args) => {
        if (fn === github.rest.pulls.list) return [{ number: 1, head: { sha: prHead } }];
        if (fn === github.rest.pulls.listFiles) return [{ filename: 'src/main.rs' }];
        if (fn === github.rest.pulls.listReviews) return approved ? [review('alice', 'APPROVED')] : [];
        assert.equal(args.ref, head);
        assert.equal(args.check_name, 'Self-merge guard');
        assert.equal(args.filter, 'all');
        return listed().map(c => {
          statusReads[c.id] = (statusReads[c.id] ?? 0) + 1;
          return { id: c.id, app: { slug: c.app ?? 'github-actions' },
            external_id: c.posted ? 'self-merge-guard-posted' : 'job',
            started_at: c.started ?? (c.newer ? '2999-01-01T00:00:00Z' : '2000-01-01T00:00:00Z'),
            status: statusReads[c.id] > (c.running ?? 0) ? 'completed' : 'in_progress',
            conclusion: c.conclusion ?? 'failure', html_url: `https://x/${c.id}`,
            output: { title: c.posted ? 'Self-merge guard satisfied' : null, summary: c.posted ? 'fresh' : null } };
        });
      },
      graphql: async (query, { cursor }) => {
        if (query.includes('comments(first: 100, after')) {
          const body = query.includes('body');
          assert.equal(cursor, body ? null : 'p1');
          const nodes = body ? [] : commentPages.slice(1).flat();
          return { repository: { pullRequest: { comments: { nodes, pageInfo: { hasNextPage: false } } } } };
        }
        if (query.includes('reviewThreads')) {
          return { repository: { pullRequest: { reviewDecision: approved ? 'APPROVED' : 'REVIEW_REQUIRED',
            reviewThreads: { nodes: [], pageInfo: { hasNextPage: false } } } } };
        }
        if (query.includes('pullRequests(')) {
          return { repository: { pullRequests: { nodes: [prNode], pageInfo: { hasNextPage: false } } } };
        }
        return { repository: { pullRequest: prNode } };
      },
    };
    const context = { eventName: event, sha: main, repo: { owner: 'o', repo: 'r' },
      payload: {
        workflow_run: workflow && { head_sha: head, name: workflow },
        issue: event === 'issue_comment' ? { number: 1, state, user: { login: 'Seluj78' }, pull_request: {},
          labels: labels.map(l => ({ name: l })) } : undefined,
      } };
    await guard.rerun({
      github, context, codeowners,
      core: { info() {}, setFailed: m => { failure = m; },
        summary: { addHeading() { return this; }, addList(items) { summary = items; return this; }, async write() {} } },
      sleep: async ms => { slept++; clock += ms; }, now: () => clock,
    }).catch(error => { failure = error.message; });
    assert.deepEqual(rerunJobs, rerun, name);
    assert.deepEqual(posts, posted, name);
    assert.deepEqual(updates, updated, name);
    if (summary) assert.match(failure, /Sweep failed/, name);
    if (failed) assert.match(failure ?? '', failed, name);
    else assert.equal(failure, null, name);
    if (!failed) assert.equal(slept, polls, name);
  }
});
