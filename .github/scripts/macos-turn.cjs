// On a push to main, decides whether this commit runs `Cargo Test (macos)`.
// One commit at a time does, and only the newest waits: it gives way once a
// newer commit has reached this job too. The macOS job is then skipped, since
// canceling it would turn the commit red and stop a release or nightly.
// Fails open: anything it cannot establish runs macOS.

const TURN = 'macOS turn';
const MACOS = 'Cargo Test (macos)';
const POLL_MS = 2 * 60_000;
const MAX_WAIT_MS = 60 * 60_000;

// GitHub lists a job only once the jobs it needs are done.
async function jobsOf(github, context, run) {
  const { data } = await github.rest.actions.listJobsForWorkflowRun({
    ...context.repo, run_id: run.id, per_page: 100,
  });
  return { turn: data.jobs.find(j => j.name === TURN), macos: data.jobs.find(j => j.name === MACOS) };
}

// Whether a run tests macOS, or still may: skipped, canceled and timed out give no answer.
const takesTurn = ({ turn, macos }) => macos
  ? macos.status !== 'completed' || ['success', 'failure'].includes(macos.conclusion)
  : Boolean(turn) && turn.status !== 'completed';

// release.yml and nightly.yml build this commit only if it passed macOS.
async function needed(github, context) {
  for (const workflow_id of ['release.yml', 'nightly.yml']) {
    const { data } = await github.rest.actions.listWorkflowRuns({
      ...context.repo, workflow_id, head_sha: context.sha, per_page: 1,
    });
    if (data.total_count > 0) return true;
  }
  return false;
}

// The run that takes this commit's place, and the one it waits for.
async function look(github, context) {
  const { data } = await github.rest.actions.listWorkflowRuns({
    ...context.repo, workflow_id: 'tests.yml', event: 'push', branch: 'main', per_page: 50,
  });
  const runs = data.workflow_runs;
  let newer, older;
  for (const run of runs.filter(r => r.run_number > context.runNumber)) {
    if (takesTurn(await jobsOf(github, context, run))) newer ??= run;
  }
  for (const run of runs.filter(r => r.run_number < context.runNumber && r.status !== 'completed')) {
    const { turn, macos } = await jobsOf(github, context, run);
    // Right after its turn, the macOS job may not be listed yet.
    if (macos ? macos.status !== 'completed' : turn?.conclusion === 'success') older ??= run;
  }
  return { newer, older };
}

module.exports = async function macosTurn({
  github, context, core, attempt = 1, sleep = ms => new Promise(done => setTimeout(done, ms)),
}) {
  const decide = (run, reason, log = core.notice) => {
    log(`macOS ${run ? 'runs' : 'skipped'}: ${reason}`);
    core.setOutput('run', String(run));
  };
  const name = run => run.head_sha.slice(0, 7);
  try {
    if (attempt > 1) return decide(true, 're-run by hand');
    for (let waited = 0; ; waited += POLL_MS) {
      const { newer, older } = await look(github, context);
      if (newer && !(await needed(github, context))) return decide(false, `${name(newer)} is newer and takes its place`);
      if (!older) return decide(true, 'no older commit is on macOS');
      if (waited >= MAX_WAIT_MS) return decide(true, `${name(older)} still holds macOS after an hour`, core.warning);
      core.info(`Waiting for ${name(older)}`);
      await sleep(POLL_MS);
    }
  } catch (err) {
    decide(true, `lookup failed: ${err.message}`, core.warning);
  }
};
