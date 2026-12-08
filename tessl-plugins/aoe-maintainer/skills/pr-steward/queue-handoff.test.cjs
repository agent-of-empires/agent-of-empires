const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } = require('node:fs');
const { tmpdir } = require('node:os');
const { dirname, join, delimiter } = require('node:path');
const { test } = require('node:test');

const repo = 'repos/agent-of-empires/agent-of-empires';
const issue = `${repo}/issues/6107`;
const head = '7983b55eac171cd234bde2179e8acbf2ac5e36a4';
const exit = { __typename: 'RemovedFromMergeQueueEvent', id: 'exit-6243', reason: 'failed_checks', createdAt: '2026-12-03T16:00:51Z' };
const entry = { __typename: 'AddedToMergeQueueEvent' };
const actor = { login: 'agent-of-empires-bot', id: 100 };
const primary = { login: 'jerome-benoit', id: 6537332, databaseId: 6537332, type: 'User' };
const backup = { login: 'Seluj78', id: 4641317, databaseId: 4641317, type: 'User' };
const lead = { login: 'merge-lead', id: 42, databaseId: 42, type: 'User' };
const outsider = { login: 'visitor', id: 43, databaseId: 43, type: 'User' };
const maintainers = new Set([primary.id, backup.id, lead.id]);

function pr(overrides = {}) {
  return {
    number: 6243, state: 'OPEN', isDraft: false, headRefOid: head, baseRefName: 'main',
    reviewDecision: 'APPROVED', mergeable: 'MERGEABLE', mergeStateStatus: 'CLEAN',
    assignees: { nodes: [], pageInfo: { hasNextPage: false } },
    autoMergeRequest: null, mergeQueueEntry: null, queueEvents: { nodes: [] },
    headQueueEvents: { nodes: [] }, latestHeadChange: { nodes: [] },
    currentApprovals: { nodes: [], pageInfo: { hasPreviousPage: false } }, ...overrides,
  };
}

function ejected(overrides = {}) {
  return pr({ queueEvents: { nodes: [exit] }, headQueueEvents: { nodes: [entry, exit] }, ...overrides });
}

function approval(oid, submittedAt, state = 'APPROVED') {
  return { submittedAt, state, authorCanPushToRepository: true, commit: { oid } };
}

function fixture(pull = pr()) {
  const { handoff } = require('./queue-handoff.cjs');
  const comments = [];
  const posts = [];
  let time = new Date('2026-12-04T07:30:00Z');
  let refreshes = 0;
  const add = (user, body) => comments.push({ user, body, id: comments.length + 1, created_at: time.toISOString() });
  const roles = new Map([primary, backup, lead, outsider].map(user => [user.login, { user, role_name: 'write' }]));
  const f = { posts, comments, add, roles, pull, fresh: undefined, partial: false, freshReadFails: false };
  function api(path, ...args) {
    if (path === 'user') return actor;
    if (path === issue) return { number: 6107, state: f.closed ? 'closed' : 'open', title: 'Maintainer digest', user: actor, comments: comments.length };
    const commentPage = path.match(/\/comments\?per_page=20&page=(\d+)$/);
    if (commentPage) {
      f.duringReceiptRead?.(refreshes);
      const start = (Number(commentPage[1]) - 1) * 20;
      return f.partial ? [] : comments.slice(start, start + 20);
    }
    if (path === `${issue}/comments`) {
      if (args[0] === '--paginate') return [f.partial ? [] : [...comments]];
      assert.deepEqual(args.slice(0, 3), ['--method', 'POST', '-f']);
      const body = args[3].slice('body='.length);
      posts.push(body);
      add(actor, body);
      return comments.at(-1);
    }
    const login = path.match(/\/collaborators\/([^/]+)\/permission$/)?.[1];
    assert.ok(login && roles.has(login), `Unexpected forge operation ${path}`);
    return roles.get(login);
  }
  f.nextDay = () => { time = new Date(time.getTime() + 86_400_000); };
  f.sweep = () => {
    const result = handoff({ base: 'main', pulls: new Map([f.pull, ...(f.more ?? [])].map(p => [p.number, p])) }, () => {
      if (f.freshReadFails) throw new Error('partial PR read');
      refreshes++;
      f.duringRefresh?.();
      return new Map([f.fresh ?? f.pull, ...(f.more ?? [])].map(p => [p.number, p]));
    }, maintainers, api, () => time);
    f.accepted = result.accepted;
    return result.sent ?? result;
  };
  return f;
}

function expectPost(body, stage, login, action) {
  assert.match(body, new RegExp(`^@${login}$`, 'm'));
  assert.match(body, new RegExp(`<!-- pr-steward-handoff .* ${stage} ${login} -->`));
  assert.match(body, action);
}

test('scheduled command posts to the digest, or remains read-only without --notify', () => {
  const temp = mkdtempSync(join(tmpdir(), 'aoe-steward-fixture-'));
  try {
    const previous = join(temp, 'previous.md');
    const log = join(temp, 'writes.jsonl');
    writeFileSync(previous, '');
    writeFileSync(log, '');
    writeFileSync(join(temp, 'gh'), `#!/usr/bin/env node
const fs = require('node:fs');
const args = process.argv.slice(2);
const fixture = JSON.parse(process.env.FAKE_PULL);
const opts = JSON.parse(process.env.FAKE_OPTIONS || '{}');
const repo = ${JSON.stringify(repo)};
const issue = ${JSON.stringify(issue)};
const actor = ${JSON.stringify(actor)};
let data;
if (args[1] === repo + '/rules/branches/main') {
  data = opts.rules ?? [{type: 'required_status_checks', parameters: {required_status_checks: [{context: 'Build', integration_id: 7}]}}];
} else if (args[1] === 'graphql' && args.some(a => a.includes('statusCheckRollup'))) {
  const check = {id: 'build', __typename: 'CheckRun', name: 'Build', isRequired: true, status: 'COMPLETED', conclusion: 'SUCCESS',
    checkSuite: {app: {databaseId: 7}}, ...JSON.parse(process.env.FAKE_CHECK)};
  const headSha = process.env.FAKE_CHECK_HEAD || fixture.headRefOid;
  const onMerge = !args.some(a => a.includes('commits(last: 1)'));
  const pages = (onMerge ? opts.mergePages : opts.pages) ??
    [[check, {id: 'advisory', __typename: 'CheckRun', name: 'Advisory', isRequired: false, conclusion: 'FAILURE'}]];
  const totalCount = opts.totalCount ?? pages.flat().length;
  data = pages.map((nodes, i) => {
    const contexts = {totalCount, nodes, pageInfo: {hasNextPage: i < pages.length - 1}};
    const commit = {oid: onMerge ? opts.merge.oid : headSha, statusCheckRollup: {contexts}};
    const pullRequest = {state: fixture.state, isDraft: fixture.isDraft, reviewDecision: fixture.reviewDecision,
      headRefOid: headSha, baseRefName: 'main', potentialMergeCommit: onMerge ? commit : opts.merge ?? null,
      commits: {nodes: [{commit}]}};
    return {data: {repository: {pullRequest}}};
  });
} else if (args[1].startsWith(repo + '/actions/jobs/')) {
  data = opts.jobs[args[1].split('/').at(-1)];
} else if (args[1] === 'graphql' && args.some(a => a.startsWith('reviewCursor='))) {
  const cursor = args.find(a => a.startsWith('reviewCursor=')).slice('reviewCursor='.length);
  const currentApprovals = opts.reviewPages[cursor];
  if (!currentApprovals) throw new Error('Unexpected review cursor ' + cursor);
  const pullRequest = { ...fixture, currentApprovals };
  data = {data: {repository: {defaultBranchRef: {name: 'main'}, pullRequest}}};
} else if (args[1] === 'graphql') {
  const repository = {defaultBranchRef: {name: 'main'}};
  if (args.includes('--paginate')) {
    repository.pullRequests = {totalCount: 1, pageInfo: {hasNextPage: false}, nodes: [fixture]};
    data = [{data: {repository}}];
  } else {
    repository.p6243 = opts.fresh ?? fixture;
    data = {data: {repository}};
  }
} else if (args[1] === 'user') data = actor;
else if (args[1] === issue) data = {number: 6107, title: 'Maintainer digest', state: opts.closed ? 'closed' : 'open', user: actor, comments: (opts.comments ?? []).length};
else if (args[1].startsWith(issue + '/comments?')) data = opts.comments ?? [];
else if (args[1] === repo + '/issues?state=all&creator=' + actor.login + '&per_page=100') data = opts.reportIssues ?? [[]];
else if (args[1].startsWith(repo + '/issues/') && args[1].endsWith('/comments') && args.includes('--paginate')) {
  const number = args[1].split('/').at(-2);
  data = [opts.reports?.[number] ?? opts.comments ?? []];
} else if (args[1].startsWith(repo + '/issues/comments/')) {
  const comment = Object.values(opts.reports).flat().find(c => String(c.id) === args[1].split('/').at(-1));
  process.stdout.write(comment.body);
  process.exit(0);
}
else if (args[1] === repo + '/collaborators/visitor/permission') { console.error('gh: Not Found (HTTP 404)'); process.exit(1); }
else if (args[1] === repo + '/collaborators/jerome-benoit/permission') data = {user: ${JSON.stringify(primary)}, permission: 'write'};
else if (args[1] === issue + '/comments' && args.includes('POST')) {
  if (opts.denied) { console.error('gh: Forbidden (HTTP 403)'); process.exit(1); }
  fs.appendFileSync(process.env.WRITE_LOG, JSON.stringify(args) + '\\n');
  data = {id: 1};
} else throw new Error('Unexpected forge operation: ' + args.join(' '));
process.stdout.write(JSON.stringify(data));
`, { mode: 0o700 });
    const env = (pull, check = {}, checkHead = '', opts = {}) => ({ ...process.env,
      PATH: `${temp}${delimiter}${process.env.PATH}`, WRITE_LOG: log, FAKE_PULL: JSON.stringify(pull),
      FAKE_CHECK: JSON.stringify(check), FAKE_CHECK_HEAD: checkHead, FAKE_OPTIONS: JSON.stringify(opts) });
    const command = (pull, check, checkHead, opts, ...args) => execFileSync(process.execPath,
      [join(__dirname, 'queue-follow-up.cjs'), previous, ...args], { encoding: 'utf8', env: env(pull, check, checkHead, opts) });
    assert.match(command(ejected()), /#6243.*failed_checks/);
    assert.equal(readFileSync(log, 'utf8'), '');
    const report = command(ejected(), {}, '', {}, '--notify', [...maintainers].join(' '));
    const writes = readFileSync(log, 'utf8').trim().split('\n').filter(Boolean).map(JSON.parse);
    assert.equal(writes.length, 1, 'scheduled sweep must issue one targeted notification');
    assert.deepEqual(writes[0].slice(0, 5), ['api', `${issue}/comments`, '--method', 'POST', '-f']);
    expectPost(writes[0][5].slice(5), 'initial', primary.login, /If you confirm it applies to the current head, decide whether to fix the failure or retry manually/);
    assert.match(report, /#6243.*failed_checks/);

    const unstable = pr({ mergeStateStatus: 'UNSTABLE' });
    const notify = ['--notify', [...maintainers].join(' ')];
    for (const [check, sha] of [[{ conclusion: 'FAILURE' }, ''], [{ name: 'Other' }, ''],
      [{ checkSuite: { app: { databaseId: 9 } } }, '']]) {
      writeFileSync(log, '');
      assert.match(command(unstable, check, sha, {}, ...notify), /Eligibility not confirmed/);
      assert.equal(readFileSync(log, 'utf8'), '');
    }
    assert.throws(() => command(unstable, {}, 'b'.repeat(40), {}, ...notify), /incomplete Github queue snapshot/i);
    assert.match(command(unstable, {}, '', {}, ...notify), /queue manually/);
    const [readyWrite] = readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse);
    expectPost(readyWrite[5].slice(5), 'initial', primary.login, /use the native merge queue/);

    const build = { id: 'new', databaseId: 2, __typename: 'CheckRun', name: 'Build', isRequired: true, status: 'COMPLETED',
      conclusion: 'SUCCESS', checkSuite: { app: { databaseId: 7 }, workflowRun: {
        databaseId: 81, event: 'pull_request', runNumber: 8, runAttempt: 2, workflow: { databaseId: 12 },
      } } };
    const older = { ...build, id: 'old', databaseId: 1, conclusion: 'CANCELLED' };
    const jobs = { 1: { id: 1, run_id: 81, run_attempt: 1, head_sha: head },
      2: { id: 2, run_id: 81, run_attempt: 2, head_sha: head } };
    const legacy = { id: 'legacy', __typename: 'StatusContext', context: 'Build', isRequired: true, state: 'SUCCESS' };
    writeFileSync(log, '');
    assert.match(command(unstable, {}, '', { pages: [[older, build]], jobs }, ...notify), /queue manually/);
    assert.equal(readFileSync(log, 'utf8').trim().split('\n').length, 1);
    const setup = { ...build, id: 'setup', name: 'Setup', isRequired: false, status: 'IN_PROGRESS', conclusion: null,
      checkSuite: { ...build.checkSuite, workflowRun: { ...build.checkSuite.workflowRun, databaseId: 82, runNumber: 9 } } };
    writeFileSync(log, '');
    assert.match(command(unstable, {}, '', { pages: [[build], [setup]] }, ...notify), /Eligibility not confirmed/);
    assert.equal(readFileSync(log, 'utf8'), '');
    const separateSetup = { ...setup, checkSuite: { ...setup.checkSuite,
      workflowRun: { ...setup.checkSuite.workflowRun, workflow: { databaseId: 13 } } } };
    assert.match(command(unstable, {}, '', { pages: [[build, separateSetup]] }, ...notify), /queue manually/);
    assert.equal(readFileSync(log, 'utf8').trim().split('\n').length, 1);
    const merge = { oid: 'c'.repeat(40), statusCheckRollup: { contexts: { totalCount: 1 } } };
    for (const opts of [{ pages: [[older, { ...build, conclusion: 'FAILURE' }]], jobs },
      { pages: [[legacy]] }, { pages: [[build, legacy]] },
      { merge, mergePages: [[{ ...build, conclusion: 'FAILURE' }]] }]) {
      writeFileSync(log, '');
      assert.match(command(unstable, {}, '', opts, ...notify), /Eligibility not confirmed/);
      assert.equal(readFileSync(log, 'utf8'), '');
    }
    assert.match(command(unstable, { conclusion: 'FAILURE' }, '', { merge, mergePages: [[build]] }, ...notify), /queue manually/);
    writeFileSync(log, '');
    assert.throws(() => command(unstable, {}, '', { pages: [[build], [build]] }, ...notify), /incomplete Github queue snapshot/i);
    assert.throws(() => command(unstable, {}, '', { rules: [{ type: 'required_status_checks' }] }, ...notify), /incomplete Github queue snapshot/i);
    const guard = { ...build, name: 'Self-merge guard', checkSuite: { ...build.checkSuite,
      workflowRun: { ...build.checkSuite.workflowRun, event: 'pull_request_target',
        file: { path: '.github/workflows/other.yml' } } } };
    const guardRules = [{ type: 'required_status_checks',
      parameters: { required_status_checks: [{ context: guard.name, integration_id: 7 }] } }];
    assert.match(command(unstable, {}, '', { pages: [[guard]], rules: guardRules }, ...notify), /Eligibility not confirmed/);
    assert.equal(readFileSync(log, 'utf8'), '');
    guard.checkSuite.workflowRun.file.path = '.github/workflows/self-merge-guard.yml';
    assert.match(command(unstable, {}, '', { pages: [[guard]], rules: guardRules }, ...notify), /queue manually/);
    writeFileSync(log, '');
    const malformed = { ...older, checkSuite: { ...older.checkSuite,
      workflowRun: { ...older.checkSuite.workflowRun, runNumber: undefined } } };
    assert.throws(() => command(unstable, {}, '', { pages: [[malformed, build]] }, ...notify), /incomplete Github queue snapshot/i);
    assert.equal(readFileSync(log, 'utf8'), '');

    const later = pr({ headRefOid: 'b'.repeat(40), reviewDecision: 'REVIEW_REQUIRED' });
    const freshReport = command(pr(), {}, '', { fresh: later }, ...notify);
    assert.match(freshReport, /`bbbbbbbbbbbb`.*Review not approved/);
    assert.doesNotMatch(freshReport, /queue manually/);
    assert.match(command(pr(), {}, '', { closed: true }, ...notify), /queue manually/);
    assert.match(command(pr(), {}, '', { denied: true }, ...notify), /Handoff write denied/);

    const comments = [
      { id: 1, user: actor, body: `<!-- pr-steward-handoff 6243:${head}:ready initial jerome-benoit -->`, created_at: exit.createdAt },
      { id: 2, user: primary, body: `claim queue handoff #6243 ${head} ready`, created_at: exit.createdAt },
    ];
    const assigned = pr({ assignees: { nodes: [outsider], pageInfo: { hasNextPage: false } } });
    assert.match(command(assigned, {}, '', { comments }, ...notify), /Assignees \| Accepted handoff/);
    assert.match(command(assigned, {}, '', { comments }, ...notify), /\| visitor \| jerome-benoit \|/);
    assert.equal(readFileSync(log, 'utf8'), '');

    const revisedHead = 'b'.repeat(40);
    const reviewed = after => Array.from({ length: 10 }, (_, i) =>
      approval(revisedHead, `2026-12-04T${after}:00:${String(i).padStart(2, '0')}Z`));
    const latest = { nodes: reviewed('18'), pageInfo: { hasPreviousPage: true, startCursor: 'latest' } };
    const priorReceipt = { id: 1, user: actor,
      body: `<!-- pr-steward-handoff 6243:${head}:failed-${exit.id} initial jerome-benoit -->`, created_at: exit.createdAt };
    const reviewPages = {
      latest: { nodes: reviewed('17'), pageInfo: { hasPreviousPage: true, startCursor: 'earlier' } },
      earlier: { nodes: [approval(head, '2026-12-03T15:00:00Z', 'DISMISSED')],
        pageInfo: { hasPreviousPage: true, startCursor: 'not-needed' } },
    };
    const revised = ejected({ headRefOid: revisedHead, currentApprovals: latest });
    assert.throws(() => command(revised, {}, '', { comments: [priorReceipt], reviewPages: {
      ...reviewPages, earlier: { nodes: [] },
    } }, ...notify), /incomplete Github queue snapshot/i);
    assert.equal(readFileSync(log, 'utf8'), '');
    command(revised, {}, '', { comments: [priorReceipt], reviewPages }, ...notify);
    const [renewedWrite] = readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse);
    expectPost(renewedWrite[5].slice(5), 'initial', primary.login, /prior queue removal.*use the native merge queue if still eligible/);

    const steward = join(temp, 'tessl-plugins/aoe-maintainer/skills/pr-steward');
    mkdirSync(dirname(steward), { recursive: true });
    symlinkSync(__dirname, steward);
    const skill = readFileSync(join(__dirname, 'SKILL.md'), 'utf8');
    const script = skill.match(/```sh\n(: > previous-digest\.md\n[\s\S]+?)\n```/)[1];
    for (const closed of [false, true]) {
      writeFileSync(log, '');
      execFileSync('bash', ['-s'], { cwd: temp, input: `set -eo pipefail\n${script}\n`, env: {
        ...env(pr(), {}, '', { closed }), REPO: repo.slice('repos/'.length), ME: actor.login,
        DIGEST_ISSUE: '6000', COMMENT_ID: '', MAINTAINER_IDS: [...maintainers].join(' '),
      } });
      assert.match(readFileSync(join(temp, 'queue-follow-up.md'), 'utf8'), /queue manually/);
      if (closed) assert.equal(readFileSync(log, 'utf8'), '');
      else {
        const [notification] = readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse);
        assert.deepEqual(notification.slice(0, 5), ['api', `${issue}/comments`, '--method', 'POST', '-f']);
        expectPost(notification[5].slice(5), 'initial', primary.login, /use the native merge queue/);
      }
    }

    const reportComment = (id, updated_at, body, user = actor) =>
      ({ id, updated_at, user, body: `<!-- pr-steward -->\n\n### Queue follow-up\n\n${body}` });
    const digestIssue = number => ({ number, title: 'Maintainer digest', state: 'closed', user: actor });
    const reportIssues = [[digestIssue(6107)], [digestIssue(7100)]];
    const reports = {
      6107: [reportComment(100, '2026-12-01T10:00:00Z', 'None.')],
      7100: [
        reportComment(200, '2026-12-02T10:00:00Z', '| #6243 | tracked |'),
        reportComment(201, '2026-12-03T10:00:00Z', 'None.', outsider),
      ],
    };
    writeFileSync(log, '');
    execFileSync('bash', ['-s'], { cwd: temp, input: `set -eo pipefail\n${script}\n`, env: {
      ...env(pr({ isDraft: true }), {}, '', { closed: true, reportIssues, reports }),
      REPO: repo.slice('repos/'.length), ME: actor.login,
      DIGEST_ISSUE: '8100', COMMENT_ID: '', MAINTAINER_IDS: [...maintainers].join(' '),
    } });
    assert.match(readFileSync(join(temp, 'queue-follow-up.md'), 'utf8'), /^\| #6243 \|.*Draft; no queue action/m);
    assert.equal(readFileSync(log, 'utf8'), '');
  } finally {
    rmSync(temp, { recursive: true, force: true });
  }
});

test('ready and failed checks request different human actions; receipts are idempotent', () => {
  const f = fixture(pr({ assignees: { nodes: [lead] } }));
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[0], 'initial', lead.login, /use the native merge queue/);
  assert.equal(f.sweep(), 0);
  f.nextDay();
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[1], 'escalate', backup.login, /use the native merge queue/);
  f.nextDay();
  assert.equal(f.sweep(), 0);
  assert.equal(f.posts.length, 2);

  const failed = fixture(ejected());
  assert.equal(failed.sweep(), 1);
  expectPost(failed.posts[0], 'initial', primary.login, /Inspect the failed merge-group attempt/);
  assert.doesNotMatch(failed.posts[0], /use the native merge queue/);
  failed.nextDay();
  assert.equal(failed.sweep(), 1);
  expectPost(failed.posts[1], 'escalate', backup.login, /Inspect the failed merge-group attempt/);
});

test('only an eligible explicit acceptance or resolving GitHub state prevents escalation', () => {
  for (const change of [
    f => f.add(backup, `claim queue handoff #6243 ${head} ready`),
    f => { f.pull = pr({ mergeQueueEntry: { state: 'AWAITING_CHECKS' } }); },
    f => { f.pull = pr({ state: 'MERGED' }); },
    f => { f.pull = pr({ state: 'CLOSED' }); },
  ]) {
    const f = fixture();
    assert.equal(f.sweep(), 1);
    change(f);
    f.nextDay();
    assert.equal(f.sweep(), 0);
    assert.equal(f.posts.length, 1);
  }
  const noClaim = fixture(pr({ assignees: { nodes: [lead] } }));
  assert.equal(noClaim.sweep(), 1);
  noClaim.add(lead, 'Thanks for the mention');
  noClaim.add(outsider, `claim queue handoff #6243 ${head} ready`);
  noClaim.add(lead, `claim queue handoff #6243 ${'b'.repeat(40)} ready`);
  noClaim.nextDay();
  assert.equal(noClaim.sweep(), 1);
  expectPost(noClaim.posts[1], 'escalate', backup.login, /use the native merge queue/);

  const late = fixture();
  assert.equal(late.sweep(), 1);
  late.nextDay();
  late.duringRefresh = () => late.add(backup, `claim queue handoff #6243 ${head} ready`);
  assert.equal(late.sweep(), 0);
  assert.equal(late.posts.length, 1);
});

test('a stale or incomplete revalidation never posts', () => {
  for (const fresh of [
    pr({ headRefOid: 'b'.repeat(40) }), pr({ isDraft: true }), pr({ reviewDecision: 'REVIEW_REQUIRED' }),
    pr({ mergeQueueEntry: { state: 'AWAITING_CHECKS' } }), pr({ state: 'MERGED' }),
    pr({ mergeStateStatus: 'BLOCKED' }), pr({ autoMergeRequest: { enabledAt: exit.createdAt } }), ejected(),
  ]) {
    const f = fixture();
    assert.equal(f.sweep(), 1);
    f.nextDay();
    f.fresh = fresh;
    assert.equal(f.sweep(), 0);
    assert.equal(f.posts.length, 1);
  }
  for (const flag of ['partial', 'freshReadFails']) {
    const f = fixture();
    assert.equal(f.sweep(), 1);
    f.nextDay();
    f[flag] = true;
    assert.throws(f.sweep, /partial|incomplete/);
    assert.equal(f.posts.length, 1);
    f[flag] = false;
    assert.equal(f.sweep(), 1);
    expectPost(f.posts[1], 'escalate', backup.login, /use the native merge queue/);
  }
});

test('eligibility gates both configured and assigned recipients; escalation is always distinct', () => {
  const untrusted = fixture(pr({ assignees: { nodes: [outsider] } }));
  assert.equal(untrusted.sweep(), 1);
  expectPost(untrusted.posts[0], 'initial', primary.login, /use the native merge queue/);
  untrusted.roles.get(backup.login).role_name = 'read';
  untrusted.nextDay();
  assert.equal(untrusted.sweep(), 0);
  assert.equal(untrusted.posts.length, 1);

  const alreadyBackup = fixture(pr({ assignees: { nodes: [backup] } }));
  assert.equal(alreadyBackup.sweep(), 1);
  expectPost(alreadyBackup.posts[0], 'initial', backup.login, /use the native merge queue/);
  alreadyBackup.nextDay();
  assert.equal(alreadyBackup.sweep(), 1);
  expectPost(alreadyBackup.posts[1], 'escalate', primary.login, /use the native merge queue/);

  const ineligible = fixture();
  ineligible.roles.get(primary.login).role_name = 'triage';
  assert.equal(ineligible.sweep(), 0);
  assert.deepEqual(ineligible.posts, []);
});

test('a later head cannot reopen a previously notified failed attempt', () => {
  const laterPush = fixture(ejected({
    headRefOid: 'b'.repeat(40), reviewDecision: 'REVIEW_REQUIRED',
    headQueueEvents: { nodes: [exit, { __typename: 'PullRequestCommit' }] },
    currentApprovals: { nodes: [
      approval(head, '2026-12-03T15:00:00Z', 'DISMISSED'), approval('b'.repeat(40), '2026-12-04T20:00:00Z'),
    ] },
  }));
  assert.equal(laterPush.sweep(), 0);
  laterPush.pull.reviewDecision = 'APPROVED';
  assert.equal(laterPush.sweep(), 1);
  expectPost(laterPush.posts[0], 'initial', primary.login, /verify the current merge box/);
  assert.doesNotMatch(laterPush.posts[0], /Inspect the failed merge-group attempt/);
  assert.equal(laterPush.sweep(), 0);

  const alreadySent = fixture(ejected());
  assert.equal(alreadySent.sweep(), 1);
  alreadySent.nextDay();
  alreadySent.pull = ejected({ headRefOid: 'b'.repeat(40) });
  assert.equal(alreadySent.sweep(), 0);
  assert.equal(alreadySent.posts.length, 1);
});

test('a base-only change after an ejection starts a distinct ready handoff', () => {
  const f = fixture();
  assert.equal(f.sweep(), 1);
  f.add(primary, `claim queue handoff #6243 ${head} ready`);
  f.nextDay();
  assert.equal(f.sweep(), 0);

  f.pull = ejected({ latestHeadChange: { nodes: [{ id: 'new-base', createdAt: '2026-12-04T20:00:00Z' }] } });
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[1], 'initial', primary.login, /verify the current merge box/);
  assert.match(f.posts[1], new RegExp(`claim queue handoff #6243 ${head} ready-after-${exit.id}-new-base`));
  assert.equal(f.sweep(), 0);
  f.nextDay();
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[2], 'escalate', backup.login, /verify the current merge box/);
  f.nextDay();
  assert.equal(f.sweep(), 0);
});

test('a later approval recovers other removals despite a backdated fast-forward commit', () => {
  const updated = 'b'.repeat(40);
  for (const reason of ['merge_conflict', 'checks_timed_out', 'CI failed']) {
    const removal = { ...exit, reason };
    const commit = { __typename: 'PullRequestCommit', commit: { oid: updated, committedDate: '2026-12-03T15:00:00Z' } };
    const f = fixture(ejected({
      headRefOid: updated, reviewDecision: 'REVIEW_REQUIRED', queueEvents: { nodes: [removal] },
      headQueueEvents: { nodes: [commit, removal] },
      currentApprovals: { nodes: [
        approval(head, '2026-12-03T15:30:00Z', 'DISMISSED'), approval(updated, '2026-12-04T07:00:00Z'),
      ] },
    }));
    assert.equal(f.sweep(), 0);
    f.pull.reviewDecision = 'APPROVED';
    assert.equal(f.sweep(), 1);
    expectPost(f.posts[0], 'initial', primary.login, /verify the current merge box/);
    assert.doesNotMatch(f.posts[0], /retry|inspect the failed merge-group/i);
    assert.equal(f.sweep(), 0);
  }
});

test('a new failed attempt on the same head is not suppressed by an old claim', () => {
  const f = fixture(ejected());
  assert.equal(f.sweep(), 1);
  f.add(primary, `claim queue handoff #6243 ${head} failed-${exit.id}`);
  const next = { ...exit, id: 'later-attempt' };
  f.pull = ejected({ queueEvents: { nodes: [next] }, headQueueEvents: { nodes: [entry, next] } });
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[1], 'initial', primary.login, /failed-later-attempt/);
});

test('the final queue refresh catches changes while reading receipts', () => {
  const f = fixture();
  let reads = 0;
  f.duringReceiptRead = () => {
    if (++reads === 3) f.fresh = pr({ mergeQueueEntry: { state: 'QUEUED' } });
  };
  assert.equal(f.sweep(), 0);
  assert.deepEqual(f.posts, []);
});

test('a same-head reapproval does not turn an unresolved failure into a fresh queue instruction', () => {
  const f = fixture(ejected());
  assert.equal(f.sweep(), 1);
  f.pull.currentApprovals.nodes = [
    approval(head, '2026-12-03T15:30:00Z'), approval(head, '2026-12-04T07:00:00Z'),
  ];
  assert.equal(f.sweep(), 0);
  f.nextDay();
  assert.equal(f.sweep(), 1);
  expectPost(f.posts[1], 'escalate', backup.login, /Inspect the failed merge-group attempt/);
});

test('an explicit claim during final PR validation stops escalation', () => {
  const f = fixture();
  assert.equal(f.sweep(), 1);
  f.nextDay();
  let calls = 0;
  f.duringRefresh = () => {
    if (++calls === 2) f.add(primary, `claim queue handoff #6243 ${head} ready`);
  };
  assert.equal(f.sweep(), 0);
  assert.equal(f.posts.length, 1);
});

test('permission loss or digest closure during final PR validation cancels the send', () => {
  for (const change of [f => { f.closed = true; }, f => { f.roles.get(primary.login).role_name = 'read'; }]) {
    const f = fixture();
    let calls = 0;
    f.duringRefresh = () => { if (++calls === 2) change(f); };
    assert.equal(f.sweep(), 0);
    assert.deepEqual(f.posts, []);
  }
});

test('a CI block keeps an accepted handoff visible without escalating', () => {
  const f = fixture();
  assert.equal(f.sweep(), 1);
  f.add(primary, `claim queue handoff #6243 ${head} ready`);
  f.nextDay();
  f.pull.mergeStateStatus = 'BLOCKED';
  assert.equal(f.sweep(), 0);
  assert.equal(f.accepted.get(6243), primary.login);
  assert.equal(f.posts.length, 1);
});

test('receipts remain effective past the first comment page', () => {
  const f = fixture();
  for (let i = 0; i < 20; i++) f.add(outsider, 'unrelated comment');
  assert.equal(f.sweep(), 1);
  assert.equal(f.sweep(), 0);
  assert.equal(f.posts.length, 1);
});

test('native intent and permissions lost during refresh suppress a send', () => {
  const native = fixture(pr({ autoMergeRequest: { enabledAt: exit.createdAt } }));
  assert.equal(native.sweep(), 0);
  const revoked = fixture();
  revoked.duringRefresh = () => { revoked.roles.get(primary.login).role_name = 'read'; };
  assert.equal(revoked.sweep(), 0);
  assert.deepEqual(revoked.posts, []);
});

test('one bounded comment leaves unsent handoffs for another sweep without duplicating receipts', () => {
  const f = fixture();
  f.more = Array.from({ length: 449 }, (_, i) => pr({ number: 6244 + i }));
  const sent = f.sweep();
  assert.ok(sent > 0 && sent < 450);
  assert.equal(f.posts.length, 1);
  assert.ok(Buffer.byteLength(f.posts[0]) <= 60_000);
  assert.ok(f.sweep() > 0);
  assert.equal(f.posts.length, 2);
  const receipts = [...f.posts.join('\n').matchAll(/<!-- pr-steward-handoff (\S+) initial /g)].map(m => m[1]);
  assert.equal(new Set(receipts).size, receipts.length);
});
