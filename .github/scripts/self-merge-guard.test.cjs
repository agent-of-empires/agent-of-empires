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
  assert.deepEqual(guard.ownersOf(real, '.github/rulesets/main-review.json'), ['@agent-of-empires/protected']);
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
    { name: 'lane PR missing a bot review fails with the bot named',
      facts: { reviews: [bots[0]] }, failures: 1, message: /tessl-reviewer\[bot\] has no standing review/ },
    { name: 'stale bot review fails', facts: { reviews: [bots[0], review('tessl-reviewer[bot]', 'COMMENTED', old)] }, failures: 1 },
    { name: 'dismissed bot review fails', facts: { reviews: [bots[0], review('tessl-reviewer[bot]', 'DISMISSED')] }, failures: 1 },
    { name: 'bot changes requested fails', facts: { reviews: [bots[0], bots[1], review('tessl-reviewer[bot]', 'CHANGES_REQUESTED')] }, failures: 1 },
    { name: 'missing bots fail', facts: { reviews: [] }, failures: 2 },
    { name: 'coderabbit summary naming head stands in for its review',
      facts: { reviews: [bots[1]], comments: [summary()] }, failures: 0 },
    { name: 'coderabbit summary naming an older sha fails',
      facts: { reviews: [bots[1]], comments: [summary(old)] }, failures: 1, message: /coderabbitai\[bot\] has no standing/ },
    { name: 'coderabbit summary edited by a human fails',
      facts: { reviews: [bots[1]], comments: [summary(head, 'mallory')] }, failures: 1 },
    { name: 'no coderabbit summary fails', facts: { reviews: [bots[1]], comments: [] }, failures: 1 },
    { name: 'coderabbit summary does not override its changes request on head',
      facts: { reviews: [bots[1], review('coderabbitai[bot]', 'CHANGES_REQUESTED')], comments: [summary()] }, failures: 1 },
    { name: 'summary does not stand in for tessl',
      facts: { reviews: [bots[0]], comments: [summary()] }, failures: 1, message: /tessl-reviewer/ },
    { name: 'unresolved thread fails', facts: { unresolvedThreads: 2 }, failures: 1 },
    { name: 'human changes requested fails', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED', old)] }, failures: 1 },
    { name: 'dismissed changes request clears', facts: { reviews: [...bots, review('carol', 'CHANGES_REQUESTED'), review('carol', 'DISMISSED')] }, failures: 0 },
    { name: 'protected path fails', facts: { files: ['Cargo.toml', 'src/main.rs'] }, failures: 1 },
    { name: 'release path fails', facts: { files: ['.github/release.yml'], codeowners: '/.github/  @agent-of-empires/release' },
      failures: 1, message: /belongs to @agent-of-empires\/release/ },
    { name: 'lane workflow change fails once', facts: { files: ['.github/workflows/ci.yml'] }, failures: 1,
      message: /ci\.yml changes CI or the guard/ },
    { name: 'guard path fails without CODEOWNERS', facts: { files: ['.github/rulesets/x.json'], codeowners: '' }, failures: 1 },
    { name: 'bot review config fails', facts: { files: ['.coderabbit.yaml'] }, failures: 1 },
    { name: 'truncated file list fails', facts: { listedFiles: 3000, changedFiles: 3001 }, failures: 1 },
    { name: 'approval passes a truncated file list',
      facts: { ...approval, listedFiles: 3000, changedFiles: 3001 }, failures: 0 },
    { name: 'approval passes threads and protected paths',
      facts: { ...approval, unresolvedThreads: 3, files: ['Cargo.toml'] }, failures: 0 },
    { name: 'approval needs the ruleset decision', facts: { ...approval, reviewDecision: 'REVIEW_REQUIRED' }, failures: 2 },
    { name: 'approval on old head does not count',
      facts: { reviewDecision: 'APPROVED', reviews: [review('alice', 'APPROVED', old)] }, failures: 2 },
    { name: 'approval without write does not count',
      facts: { reviewDecision: 'APPROVED', reviews: [review('bob', 'APPROVED')] }, failures: 2 },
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
    { name: 'bot-edited coderabbit summary', reviews: [bots[1]], summaries: [coderabbitNode('coderabbitai')], fails: null },
    { name: 'coderabbit summary edited by a user of the same name', reviews: [bots[1]],
      summaries: [coderabbitNode('coderabbitai', 'User')], fails: /coderabbitai\[bot\] has no standing/ },
    { name: 'coderabbit summary edited by a deleted account', reviews: [bots[1]],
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
    ['running guard is left alone', { latestReviewAt: at(2), guardRuns: [run('IN_PROGRESS', at(1))] }, null],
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

test('rerun posts a result from the current code', async () => {
  const main = 'e'.repeat(40);
  const relay = { event: 'workflow_run', workflow: 'Self-merge guard relay' };
  const ci = { event: 'workflow_run', workflow: 'CI' };
  const sweep = { event: 'schedule' };
  const stale = { latestReviewAt: '2026-12-02T02:00:00Z' };
  const outdated = { codeChangedAt: '2026-12-02T02:00:00Z' };
  const cases = [
    { name: 'relay posts a failure', ...relay, posted: ['failure'] },
    { name: 'relay posts a pass', ...relay, approved: true, posted: ['success'] },
    { name: 'relay skips posting when the head moves during the reads', ...relay, movesAfter: 1 },
    { name: 'relay ignores a sha no open PR has', ...relay, prHead: old },
    { name: 'CI refreshes a stale head', ...ci, ...stale, posted: ['failure'] },
    { name: 'CI refreshes a result older than the guard code', ...ci, ...outdated, posted: ['failure'] },
    { name: 'CI leaves a current head', ...ci },
    { name: 'CI posts for a head without a guard', ...ci, guard: null, posted: ['failure'] },
    { name: 'CI posts over an untrusted guard', ...ci, guard: 'pull_request', posted: ['failure'] },
    { name: 'sweep refreshes a stale head', ...sweep, ...stale, posted: ['failure'] },
    { name: 'sweep refreshes a result older than the guard code', ...sweep, ...outdated, posted: ['failure'] },
    { name: 'sweep leaves a current head', ...sweep },
    { name: 'sweep skips drafts', ...sweep, draft: true, guard: null },
  ];
  for (const { name, event, workflow, prHead = head, draft = false, approved = false, guard: guardEvent = 'pull_request_target',
    latestReviewAt = null, codeChangedAt = '2026-12-01T00:00:00Z', posted = [], movesAfter = Infinity } of cases) {
    const posts = [];
    let reads = 0;
    const prNode = {
      number: 1, isDraft: draft, headRefOid: prHead,
      latestReviews: { nodes: latestReviewAt ? [{ submittedAt: latestReviewAt }] : [] },
      comments: { nodes: [] }, timelineItems: { nodes: [] },
      commits: { nodes: [{ commit: { oid: prHead, checkSuites: { nodes: guardEvent ? [{
        workflowRun: { event: guardEvent, file: { path: '.github/workflows/self-merge-guard.yml' } },
        checkRuns: { nodes: [{ status: 'COMPLETED', startedAt: '2026-12-02T01:00:00Z', externalId: null }] },
      }] : [] } } }] },
    };
    const github = {
      rest: {
        pulls: {
          list: () => {}, listReviews: () => {}, listFiles: () => {},
          get: async () => ({ data: { user: { login: 'Seluj78' }, title: 'fix: x', labels: [{ name: 'self-merge' }],
            head: { sha: ++reads > movesAfter ? old : prHead }, changed_files: 1 } }),
        },
        repos: {
          getCollaboratorPermissionLevel: async () => ({ data: { permission: 'write' } }),
          listCommits: async ({ sha, path: file }) => {
            assert.equal(sha, main);
            const date = file.endsWith('CODEOWNERS') ? '2026-11-01T00:00:00Z' : codeChangedAt;
            return { data: [{ commit: { committer: { date } } }] };
          },
        },
        checks: {
          create: async args => {
            assert.equal(args.head_sha, head);
            assert.equal(args.external_id, 'self-merge-guard-posted');
            assert.ok(Date.parse(args.started_at) <= Date.now(), 'started_at');
            posts.push(args.conclusion);
          },
        },
      },
      paginate: async fn => {
        if (fn === github.rest.pulls.list) return [{ number: 1, head: { sha: prHead } }];
        if (fn === github.rest.pulls.listFiles) return [{ filename: 'src/main.rs' }];
        return approved ? [review('alice', 'APPROVED')] : [];
      },
      graphql: async query => {
        if (query.includes('body')) {
          return { repository: { pullRequest: { comments: { nodes: [], pageInfo: { hasNextPage: false } } } } };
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
      payload: event === 'schedule' ? {} : { workflow_run: { head_sha: head, name: workflow } } };
    await guard.rerun({ github, context, codeowners, core: { info() {}, setFailed: m => assert.fail(m) } });
    assert.deepEqual(posts, posted, name);
  }
});
