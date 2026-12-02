// Required check for every PR. The `main: review` ruleset lets SELF_MERGER
// skip approval as the merging user, whoever wrote the PR, so this check
// demands a code-owner approval unless the PR qualifies for the lane.
const fs = require('node:fs');

const SELF_MERGER = 'Seluj78';
const CHECK_NAME = 'Self-merge guard';
const WORKFLOW_PATH = '.github/workflows/self-merge-guard.yml';
const BOT_REVIEWERS = ['coderabbitai[bot]', 'tessl-reviewer[bot]'];
const LANE_TITLE = /^(fix|test|docs)(\([^()\s]+\))?: \S/;
const WRITE_PERMISSIONS = new Set(['admin', 'maintain', 'write']);
const LANE_EXCLUDED_TEAMS = ['@agent-of-empires/protected', '@agent-of-empires/release'];
// Kept out of the lane even if CODEOWNERS stops covering them. The bot
// configs decide what the required bot reviews look at.
const GUARDED_PATHS = ['.github/workflows/self-merge-guard', '.github/scripts/self-merge-guard',
  '.github/rulesets/', '.github/CODEOWNERS', '.coderabbit.yaml', '.tessl-code-review.yml'];
// Owned by maintainers so they can approve Dependabot bumps, but kept out of the lane.
const SUPPLY_CHAIN_FILES = ['Cargo.toml', 'Cargo.lock', 'flake.lock'];
const RERUN_DEADLINE_MS = 4 * 60 * 1000;
const RERUN_POLL_MS = 10 * 1000;
const DECISIONS = ['APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'];

function latestBy(reviews, keep) {
  const latest = new Map();
  for (const review of reviews) if (keep(review)) latest.set(review.user?.login, review);
  return [...latest.values()];
}

function globToRegex(glob) {
  let out = '';
  for (let i = 0; i < glob.length; i++) {
    if (glob.startsWith('**', i)) { out += '.*'; i++; }
    else if (glob[i] === '*') out += '[^/]*';
    else if (glob[i] === '?') out += '[^/]';
    else out += glob[i].replace(/[.+^${}()|[\]\\]/g, '\\$&');
  }
  return out;
}

// Owners of `path` under CODEOWNERS semantics: the last matching rule wins.
function ownersOf(codeowners, path) {
  let owners = [];
  for (const raw of codeowners.split('\n')) {
    const line = raw.trim();
    if (!line || line.startsWith('#')) continue;
    const [pattern, ...rest] = line.split(/\s+/);
    const body = pattern.replace(/^\//, '').replace(/\/$/, '');
    const anchored = pattern.startsWith('/') || body.includes('/');
    const tail = pattern.endsWith('/') ? '/' : '(/|$)';
    if (new RegExp(`${anchored ? '^' : '(^|/)'}${globToRegex(body)}${tail}`).test(path)) owners = rest;
  }
  return owners;
}

// Pure decision over gathered facts; returns the failed conditions.
function evaluate({ author, title, headSha, reviews, writers, reviewDecision, unresolvedThreads, files, listedFiles,
  changedFiles, codeowners }) {
  const decisions = latestBy(reviews, r => DECISIONS.includes(r.state) && r.user?.type === 'User');
  const failures = decisions
    .filter(r => r.state === 'CHANGES_REQUESTED')
    .map(r => `${r.user.login} requested changes`);
  const approved = reviewDecision === 'APPROVED' && decisions.some(r =>
    r.state === 'APPROVED' && r.commit_id === headSha && r.user.login !== author &&
    writers.has(r.user.login));
  if (approved) return failures;

  if (author !== SELF_MERGER) {
    return [...failures, `needs a code-owner approval from a writer on head ${headSha}`];
  }
  if (!LANE_TITLE.test(title)) {
    failures.push(`title "${title}" is not a fix, test or docs conventional title`);
  }
  for (const bot of BOT_REVIEWERS) {
    const [latest] = latestBy(reviews, r => r.user?.login === bot && r.commit_id === headSha);
    if (!['COMMENTED', 'APPROVED'].includes(latest?.state)) {
      failures.push(`${bot} has no standing review of head ${headSha}`);
    }
  }
  if (unresolvedThreads > 0) {
    failures.push(`${unresolvedThreads} review thread(s) unresolved`);
  }
  // The files API stops at 3000 entries; an unseen path could be protected.
  if (listedFiles < changedFiles) {
    failures.push(`only ${listedFiles} of ${changedFiles} changed files could be listed`);
  }
  for (const path of files) {
    const team = GUARDED_PATHS.some(p => path.startsWith(p))
      ? 'the guard itself'
      : SUPPLY_CHAIN_FILES.includes(path)
        ? 'the supply chain'
        : ownersOf(codeowners, path).find(o => LANE_EXCLUDED_TEAMS.includes(o));
    if (team) failures.push(`${path} belongs to ${team} and needs approval`);
  }
  return failures;
}

// The ref names one PR; each queue entry gets its own merge group and run.
function queuedPr(headRef) {
  const match = /^(?:refs\/heads\/)?gh-readonly-queue\/.+\/pr-([1-9]\d*)-[0-9a-f]{40}$/.exec(headRef ?? '');
  return match ? Number(match[1]) : null;
}

async function reviewState(github, context, number) {
  let unresolvedThreads = 0;
  let reviewDecision = null;
  let cursor = null;
  do {
    const { repository } = await github.graphql(`
      query($owner: String!, $repo: String!, $number: Int!, $cursor: String) {
        repository(owner: $owner, name: $repo) {
          pullRequest(number: $number) {
            reviewDecision
            reviewThreads(first: 100, after: $cursor) {
              nodes { isResolved }
              pageInfo { hasNextPage endCursor }
            }
          }
        }
      }`, { ...context.repo, number, cursor });
    const { reviewThreads } = repository.pullRequest;
    reviewDecision = repository.pullRequest.reviewDecision;
    unresolvedThreads += reviewThreads.nodes.filter(t => !t.isResolved).length;
    cursor = reviewThreads.pageInfo.hasNextPage ? reviewThreads.pageInfo.endCursor : null;
  } while (cursor);
  return { reviewDecision, unresolvedThreads };
}

// `codeowners` defaults to the trusted base checkout's copy.
async function run({ github, context, core, codeowners = fs.readFileSync('.github/CODEOWNERS', 'utf8') }) {
  const number = context.eventName === 'merge_group'
    ? queuedPr(context.payload.merge_group.head_ref)
    : context.payload.pull_request.number;
  if (number === null) {
    core.setFailed(`Unrecognized merge group ref ${context.payload.merge_group.head_ref}`);
    return;
  }
  // Read live state: a re-run reuses the original event payload.
  const params = { ...context.repo, pull_number: number, per_page: 100 };
  const { data: pr } = await github.rest.pulls.get({ ...context.repo, pull_number: number });
  const reviews = await github.paginate(github.rest.pulls.listReviews, params);
  const changed = await github.paginate(github.rest.pulls.listFiles, params);
  const files = [...new Set(changed.flatMap(f => [f.filename, f.previous_filename].filter(Boolean)))];
  const writers = new Set();
  const candidates = new Set(reviews
    .filter(r => r.state === 'APPROVED' && r.commit_id === pr.head.sha &&
      r.user?.type === 'User' && r.user.login !== pr.user.login)
    .map(r => r.user.login));
  for (const username of candidates) {
    const { data } = await github.rest.repos.getCollaboratorPermissionLevel({ ...context.repo, username });
    if (WRITE_PERMISSIONS.has(data.role_name) || WRITE_PERMISSIONS.has(data.permission)) {
      writers.add(username);
    }
  }
  const failures = evaluate({
    author: pr.user.login,
    title: pr.title,
    headSha: pr.head.sha,
    reviews,
    writers,
    files,
    listedFiles: changed.length,
    changedFiles: pr.changed_files,
    codeowners,
    ...await reviewState(github, context, number),
  });
  if (failures.length) {
    core.setFailed(`${CHECK_NAME} not satisfied:\n- ${failures.join('\n- ')}`);
  } else {
    core.info(`${CHECK_NAME} satisfied.`);
  }
}

// Re-runs the trusted guard job on the reviewed head. Same-named check runs
// from other workflows are skipped by path and event.
async function rerun({ github, context, core, sleep = ms => new Promise(r => setTimeout(r, ms)), now = Date.now }) {
  const ref = context.payload.workflow_run.head_sha;
  const checks = await github.paginate(github.rest.checks.listForRef, {
    ...context.repo, ref, check_name: CHECK_NAME, filter: 'latest', per_page: 100,
  });
  for (const check of checks) {
    if (check.app?.slug !== 'github-actions') continue;
    // An Actions job's id is its check run's id.
    const { data: job } = await github.rest.actions.getJobForWorkflowRun({ ...context.repo, job_id: check.id });
    const { data: guardRun } = await github.rest.actions.getWorkflowRun({ ...context.repo, run_id: job.run_id });
    if (guardRun.path !== WORKFLOW_PATH || guardRun.event !== 'pull_request_target') continue;
    // A running guard may have read reviews before this one landed. Wait for
    // its run, not just the job: GitHub refuses re-runs while the run is open.
    let current = guardRun;
    const deadline = now() + RERUN_DEADLINE_MS;
    while (current.status !== 'completed') {
      if (now() >= deadline) {
        core.setFailed(`Guard run ${guardRun.id} did not finish; re-run the guard job by hand.`);
        return;
      }
      await sleep(RERUN_POLL_MS);
      ({ data: current } = await github.rest.actions.getWorkflowRun({ ...context.repo, run_id: job.run_id }));
    }
    await github.rest.actions.reRunJobForWorkflowRun({ ...context.repo, job_id: job.id });
    core.info(`Re-ran guard job ${job.id} for ${ref}.`);
    return;
  }
  core.info(`No trusted guard job found for ${ref}.`);
}

module.exports = Object.assign(run, { evaluate, queuedPr, ownersOf, rerun });
