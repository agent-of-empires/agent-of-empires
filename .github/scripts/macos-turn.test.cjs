const { test } = require('node:test');
const assert = require('node:assert/strict');
const turn = require('./macos-turn.cjs');

const job = (name, status, conclusion = null) => ({ name, status, conclusion });
const onLinux = [job('Cargo Test (linux, core-rest)', 'in_progress')];
const waiting = [job('macOS turn', 'in_progress')];
const granted = [job('macOS turn', 'completed', 'success')];
const onMac = [...granted, job('Cargo Test (macos)', 'queued')];
const done = [...granted, job('Cargo Test (macos)', 'completed', 'success')];
const gaveWay = [...granted, job('Cargo Test (macos)', 'completed', 'skipped')];
const canceled = [job('macOS turn', 'completed', 'cancelled')];
const neverLooked = [job('macOS turn', 'completed', 'skipped')];
const macEnded = conclusion => [...granted, job('Cargo Test (macos)', 'completed', conclusion)];

// Run 5 decides. `polls` holds, per look, the jobs of the other runs on main.
async function decide(polls, { attempt, pinned = [], fail } = {}) {
  let run, message, look = -1;
  const actions = {
    listWorkflowRuns: async ({ workflow_id, head_sha, event, branch }) => {
      if (workflow_id !== 'tests.yml') {
        assert.equal(head_sha, 'own');
        return { data: { total_count: pinned.includes(workflow_id) ? 1 : 0 } };
      }
      if (fail) throw new Error('502');
      assert.deepEqual([event, branch], ['push', 'main']);
      look = Math.min(look + 1, polls.length - 1);
      const others = Object.entries(polls[look]).map(([n, jobs]) => ({
        id: Number(n), run_number: Number(n), head_sha: `sha-${n}`,
        status: jobs === done || jobs === gaveWay ? 'completed' : 'in_progress',
      }));
      return { data: { workflow_runs: [...others, { id: 5, run_number: 5, head_sha: 'own', status: 'in_progress' }] } };
    },
    listJobsForWorkflowRun: async ({ run_id }) => ({ data: { jobs: polls[look][run_id] } }),
  };
  const log = m => { message = m; };
  let slept = 0;
  await turn({
    github: { rest: { actions } }, context: { repo: { owner: 'o', repo: 'r' }, runNumber: 5, sha: 'own' },
    core: { notice: log, warning: log, info: () => {}, setOutput: (_k, v) => { run = v; } },
    attempt, sleep: async ms => { slept += ms / 60_000; },
  });
  return { run, message, slept };
}

test('one commit at a time runs macOS and only the newest waits', async () => {
  const cases = [
    ['nothing else on main', [{}], {}, 'true', 0],
    ['older one is done', [{ 4: done }], {}, 'true', 0],
    ['older one is still on Linux', [{ 4: onLinux }], {}, 'true', 0],
    ['waits for the older one', [{ 4: onMac }, { 4: onMac }, { 4: done }], {}, 'true', 4],
    ['older macOS job not listed yet', [{ 4: granted }, { 4: done }], {}, 'true', 2],
    ['older one gave way', [{ 3: done, 4: gaveWay }], {}, 'true', 0],
    ['newer one is ready', [{ 4: onMac, 6: waiting }], {}, 'false', 0],
    ['newer one gets ready while waiting', [{ 4: onMac, 6: onLinux }, { 4: onMac, 6: waiting }], {}, 'false', 2],
    ['newer one already passed', [{ 6: done }], {}, 'false', 0],
    ['newer one is still on Linux', [{ 6: onLinux }], {}, 'true', 0],
    ['newer one is on macOS', [{ 6: onMac }], {}, 'false', 0],
    ['newer one failed', [{ 6: macEnded('failure') }], {}, 'false', 0],
    ['newer one was canceled', [{ 6: canceled }], {}, 'true', 0],
    ['newer one was canceled before its turn', [{ 6: neverLooked }], {}, 'true', 0],
    ['newer one was canceled on macOS', [{ 6: macEnded('cancelled') }], {}, 'true', 0],
    ['newer one timed out on macOS', [{ 6: macEnded('timed_out') }], {}, 'true', 0],
    ['newer one gave way and the newest was canceled', [{ 6: gaveWay, 7: canceled }], {}, 'true', 0],
    ['newer one gave way to the newest', [{ 6: gaveWay, 7: waiting }], {}, 'false', 0],
    ['newer one may have given way, macOS job not listed yet', [{ 6: granted }], {}, 'true', 0],
    ['a release needs this commit', [{ 6: waiting }], { pinned: ['release.yml'] }, 'true', 0],
    ['a nightly needs it, after the older one', [{ 4: onMac, 6: waiting }, { 4: done, 6: waiting }], { pinned: ['nightly.yml'] }, 'true', 2],
    ['re-run by hand', [{ 4: onMac, 6: waiting }], { attempt: 2 }, 'true', 0],
    ['older one hangs', [{ 4: onMac }], {}, 'true', 60],
    ['lookup fails', [{}], { fail: true }, 'true', 0],
  ];
  for (const [name, polls, opts, run, slept] of cases) {
    const got = await decide(polls, opts);
    assert.deepEqual([got.run, got.slept], [run, slept], `${name}: ${got.message}`);
  }
});
