const { test } = require('node:test');
const assert = require('node:assert/strict');
const pick = require('./macos-runner.cjs');

const pr = (number, extra = {}) =>
  ({ number, isCrossRepository: false, headRefName: `feat/${number}`, author: { login: 'dev' }, ...extra });
// main <- a (#1) <- b (#2) <- h (#3, this group)
const queue = () => [
  { headCommit: { oid: 'a' }, baseCommit: { oid: 'm' }, pullRequest: pr(1) },
  { headCommit: { oid: 'b' }, baseCommit: { oid: 'a' }, pullRequest: pr(2) },
  { headCommit: { oid: 'h' }, baseCommit: { oid: 'b' }, pullRequest: pr(3) },
  { headCommit: null, baseCommit: null, pullRequest: pr(4, { isCrossRepository: true }) },
];

async function decide({ nodes = queue(), totalCount, actor = 'maintainer', baseStatus = 'identical', aheadBy = 3, graphql } = {}) {
  const outputs = {};
  let message;
  const github = {
    graphql: graphql ?? (async (_query, vars) => {
      assert.deepEqual(vars, { owner: 'o', name: 'r', branch: 'main' });
      return { repository: { mergeQueue: { entries: { totalCount: totalCount ?? nodes.length, nodes } } } };
    }),
    rest: {
      repos: {
        compareCommitsWithBasehead: async ({ basehead }) => {
          if (basehead === 'main...h') return { data: { ahead_by: aheadBy } };
          // Only main's own commit sits on main.
          return { data: { status: basehead === 'm...main' ? baseStatus : 'diverged' } };
        },
      },
    },
  };
  const log = m => { message = m; };
  const core = { notice: log, warning: log, setOutput: (k, v) => { outputs[k] = v; } };
  const payload = { merge_group: { base_ref: 'refs/heads/main', head_sha: 'h' } };
  await pick({ github, context: { repo: { owner: 'o', repo: 'r' }, actor, payload }, core });
  return { ...outputs, message };
}

test('picks aoe-mini only for an all-trusted group', async () => {
  const withPr = (i, extra) => { const n = queue(); n[i].pullRequest = pr(i + 1, extra); return n; };
  const cases = [
    ['all same-repo', {}, 'aoe-mini', '#3, #2, #1'],
    ['fork entry ahead', { nodes: withPr(0, { isCrossRepository: true }) }, 'macos-latest', '#1 is from a fork'],
    ['Dependabot author ahead', { nodes: withPr(1, { author: { login: 'dependabot' } }) }, 'macos-latest', '#2 is a Dependabot'],
    ['Dependabot branch', { nodes: withPr(2, { headRefName: 'dependabot/cargo/x' }) }, 'macos-latest', '#3 is a Dependabot'],
    ['queued by Dependabot', { actor: 'dependabot[bot]' }, 'macos-latest', 'queued by Dependabot'],
    ['entry ahead left the queue', { nodes: queue().slice(1), aheadBy: 3 }, 'macos-latest', 'do not match'],
    ['walk ends off main', { baseStatus: 'diverged' }, 'macos-latest', 'do not match'],
    ['group has extra commits', { aheadBy: 4 }, 'macos-latest', 'do not match'],
    ['truncated listing', { totalCount: 101 }, 'macos-latest', 'truncated'],
    ['group not queued', { nodes: [] }, 'macos-latest', 'not found'],
    ['lookup throws', { graphql: async () => { throw new Error('403'); } }, 'macos-latest', 'lookup failed: 403'],
  ];
  for (const [name, opts, runner, reason] of cases) {
    const got = await decide(opts);
    assert.equal(got.runner, runner, name);
    assert.equal(got.untrusted, /fork|Dependabot/.test(reason) ? 'true' : undefined, name);
    assert.ok(got.message.includes(reason), `${name}: ${got.message}`);
  }
});
