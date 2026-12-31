// Required check for every PR. The `main: review` ruleset lets SELF_MERGER
// skip approval as the merging user, so the self-merge lane (a SELF_MERGER PR
// labeled `self-merge`) needs this check to stand in for review. Outside the
// lane the check passes and the ordinary code-owner review rule applies,
// except when SELF_MERGER enqueues the PR, the PR changes CI or the guard, or
// its file list is truncated: the merge_group run executes the PR's own
// workflow files and the bypass would let it merge unapproved, so the
// approval is required. Inside the lane, the check lists what is missing,
// including a title other than fix, test or docs. CodeRabbit must have
// reviewed the head; it posts no review when an incremental review finds
// nothing, so its own summary comment naming the head also counts. Tessl is
// advisory: only its unresolved threads count, like anyone's.
const fs = require('node:fs');

// self-merge-guard-rerun.yml repeats these two in its job condition.
const SELF_MERGER = 'Seluj78';
const CHECK_NAME = 'Self-merge guard';
const WORKFLOW_PATH = '.github/workflows/self-merge-guard.yml';
const CODERABBIT = 'coderabbitai[bot]';
// The commit CodeRabbit's summary comment says it reviewed.
const COVERAGE = /<!-- final_review_risk_coverage:(\{.*\}) -->/;
const LANE_LABEL = 'self-merge'; // See SELF_MERGER.
const LANE_TITLE = /^(fix|test|docs)(\([^()\s]+\))?: \S/;
const WRITE_PERMISSIONS = new Set(['admin', 'maintain', 'write']);
const LANE_EXCLUDED_TEAMS = ['@agent-of-empires/protected', '@agent-of-empires/release'];
// Kept out of the lane even if CODEOWNERS stops covering them. The bot
// configs decide what the bot reviews and their threads cover.
const GUARDED_PATHS = ['.github/workflows/self-merge-guard', '.github/scripts/self-merge-guard',
  '.github/rulesets/', '.github/CODEOWNERS', '.coderabbit.yaml', '.tessl-code-review.yml'];
// Owned by maintainers so they can approve Dependabot bumps, but kept out of the lane.
const SUPPLY_CHAIN_FILES = ['Cargo.toml', 'aoe-core/Cargo.toml', 'Cargo.lock', 'flake.lock'];
const RELAY_NAME = 'Self-merge guard relay';
const ACTIONS_APP_ID = 15368;
const RERUN_DEADLINE_MS = 4 * 60 * 1000;
const RERUN_POLL_MS = 10 * 1000;
// A re-run GitHub has not started by then never starts; they take seconds.
const UNSTARTED_MS = 10 * 60 * 1000;
// How long a sweep waits for a cancelled run to settle before it moves on.
const CANCEL_SETTLE_MS = 30 * 1000;
// A sweep stops starting refreshes past this, under the job's 10-minute limit.
const SWEEP_BUDGET_MS = 8 * 60 * 1000;
// What a guard result depends on besides the PR; a result older than their
// last change on the default branch is outdated.
const GUARD_INPUTS = ['.github/scripts/self-merge-guard.cjs', '.github/CODEOWNERS'];
const DECISIONS = ['APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'];
// Every failure only an approval can clear contains this, and no other does.
const NEEDS_APPROVAL = 'needs a code-owner approval';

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

const inLane = (author, labels) => author === SELF_MERGER && labels.includes(LANE_LABEL);

// GraphQL drops the `[bot]` suffix that REST logins carry.
const actor = a => a && (a.__typename === 'Bot' ? `${a.login}[bot]` : a.login);

// Any writer can edit a comment, so one edited by anyone else does not count.
function summaryReviewed(comments, headSha) {
  return comments.some(c => {
    if (c.author !== CODERABBIT || (c.lastEditedAt && c.editor !== CODERABBIT)) return false;
    try {
      const { kind, coveredCommitId } = JSON.parse(COVERAGE.exec(c.body)?.[1] ?? 'null') ?? {};
      return kind === 'reviewed' && coveredCommitId === headSha;
    } catch {
      return false;
    }
  });
}

// Pure decision over gathered facts; returns the failed conditions.
function evaluate({ author, title, labels, headSha, reviews, comments, writers, reviewDecision, unresolvedThreads,
  files, listedFiles, changedFiles, codeowners, enqueuer }) {
  const lane = inLane(author, labels);
  // The files API stops at 3000 entries; an unseen path could be protected.
  const truncated = listedFiles < changedFiles;
  const gated = files.filter(p => p.startsWith('.github/workflows/') || GUARDED_PATHS.some(g => p.startsWith(g)));
  if (!lane && enqueuer !== SELF_MERGER && !gated.length && !truncated) return [];
  const decisions = latestBy(reviews, r => DECISIONS.includes(r.state) && r.user?.type === 'User');
  const failures = decisions
    .filter(r => r.state === 'CHANGES_REQUESTED')
    .map(r => `${r.user.login} requested changes`);
  const approved = reviewDecision === 'APPROVED' && decisions.some(r =>
    r.state === 'APPROVED' && r.commit_id === headSha && r.user.login !== author &&
    writers.has(r.user.login));
  if (approved) return failures;
  failures.push(...gated.map(p =>
    `${p} changes CI or the guard, which always ${NEEDS_APPROVAL}, with or without the \`${LANE_LABEL}\` label`));
  if (truncated) failures.push(`only ${listedFiles} of ${changedFiles} changed files could be listed, so the PR ${NEEDS_APPROVAL}`);
  if (!lane) return [...failures, `${NEEDS_APPROVAL} from a writer on head ${headSha}`];

  if (!LANE_TITLE.test(title)) failures.push('only a fix, test or docs title without `!` may self-merge');
  const [latest] = latestBy(reviews, r => r.user?.login === CODERABBIT && r.commit_id === headSha);
  const standing = latest ? ['COMMENTED', 'APPROVED'].includes(latest.state) : summaryReviewed(comments, headSha);
  if (!standing) {
    failures.push(`${CODERABBIT} has no standing review of head ${headSha}; comment \`@coderabbitai review\` to request one`);
  }
  if (unresolvedThreads > 0) failures.push(`${unresolvedThreads} review thread(s) unresolved`);
  for (const path of files.filter(p => !gated.includes(p))) {
    const team = SUPPLY_CHAIN_FILES.includes(path)
      ? 'the supply chain'
      : ownersOf(codeowners, path).find(o => LANE_EXCLUDED_TEAMS.includes(o));
    if (team) failures.push(`${path} belongs to ${team} and ${NEEDS_APPROVAL}`);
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

// The PR's issue comments with `fields`, from the page after `cursor`.
async function pageComments(github, context, number, fields, cursor = null) {
  const comments = [];
  do {
    const { repository } = await github.graphql(`
      query($owner: String!, $repo: String!, $number: Int!, $cursor: String) {
        repository(owner: $owner, name: $repo) {
          pullRequest(number: $number) {
            comments(first: 100, after: $cursor) { nodes { ${fields} } pageInfo { hasNextPage endCursor } }
          }
        }
      }`, { ...context.repo, number, cursor });
    const { nodes, pageInfo } = repository.pullRequest.comments;
    comments.push(...nodes);
    cursor = pageInfo.hasNextPage ? pageInfo.endCursor : null;
  } while (cursor);
  return comments;
}

async function issueComments(github, context, number) {
  const comments = await pageComments(github, context, number,
    'body lastEditedAt author { __typename login } editor { __typename login }');
  return comments.map(c => ({ ...c, author: actor(c.author), editor: actor(c.editor) }));
}

// Evaluates PR `number` from live state; a re-run reuses the original payload.
async function check(github, context, number, codeowners, enqueuer) {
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
  const labels = pr.labels.map(l => l.name);
  const failures = evaluate({
    author: pr.user.login,
    title: pr.title,
    labels,
    headSha: pr.head.sha,
    reviews,
    comments: await issueComments(github, context, number),
    writers,
    files,
    listedFiles: changed.length,
    changedFiles: pr.changed_files,
    codeowners,
    enqueuer,
    ...await reviewState(github, context, number),
  });
  return { pr, failures, lane: inLane(pr.user.login, labels) };
}

const readCodeowners = () => fs.readFileSync('.github/CODEOWNERS', 'utf8');

// `codeowners` defaults to the trusted base checkout's copy.
async function run({ github, context, core, codeowners = readCodeowners() }) {
  const number = context.eventName === 'merge_group'
    ? queuedPr(context.payload.merge_group.head_ref)
    : context.payload.pull_request.number;
  if (number === null) {
    core.setFailed(`Unrecognized merge group ref ${context.payload.merge_group.head_ref}`);
    return;
  }
  const enqueuer = context.eventName === 'merge_group' ? context.actor : undefined;
  const { lane, failures } = await check(github, context, number, codeowners, enqueuer);
  if (!lane && !failures.length) {
    core.info(`PR #${number} is not in the self-merge lane; ordinary review rules apply.`);
  } else if (failures.length) {
    const waiting = failures.every(f => f.includes(NEEDS_APPROVAL));
    if (waiting) core.setOutput('approval_only', 'true');
    const headline = waiting ? 'Waiting for code-owner approval' : `${CHECK_NAME} not satisfied`;
    core.setFailed(`${headline}:\n- ${failures.join('\n- ')}`);
  } else {
    core.info(`${CHECK_NAME} satisfied.`);
  }
}

// A guard result this workflow trusts: a pull_request_target job of the guard
// workflow, which runs the default branch's code.
const trusted = ({ path, event }) => path === WORKFLOW_PATH && event === 'pull_request_target';

// A guard that waits for a runner has read nothing yet, so it will read the
// current state. GitHub gives it the time it was queued as its start.
const waiting = status => !['in_progress', 'completed'].includes(status.toLowerCase());

// Whether an open PR needs a fresh guard result: the trusted one that started
// last on its head is missing or cancelled, or it started before the guard
// inputs last changed, or before its latest review or CodeRabbit summary edit.
// A running guard that started before them may have read the old state, so it
// is stale too.
function needsGuard({ isDraft, headRefOid, latestReviewAt, guardRuns, codeChangedAt }) {
  if (isDraft) return null;
  const start = r => (waiting(r.status) ? Infinity : Date.parse(r.startedAt) || 0);
  const runs = guardRuns.filter(r => r.headSha === headRefOid && trusted(r));
  const last = runs.reduce((a, b) => (a && start(a) > start(b) ? a : b), null);
  // GitHub shows the newest result, so an older good one does not help.
  if (!last || last.conclusion === 'CANCELLED') return 'missing';
  if (codeChangedAt && Date.parse(codeChangedAt) > start(last)) return 'outdated';
  return latestReviewAt && Date.parse(latestReviewAt) > start(last) ? 'stale' : null;
}

const COMMENT_TIMES = 'createdAt lastEditedAt author { __typename login }';
const PR_FIELDS = `
  number isDraft headRefOid author { login } labels(first: 100) { nodes { name } }
  latestReviews(first: 100) { nodes { submittedAt } }
  comments(first: 100) { nodes { ${COMMENT_TIMES} } pageInfo { hasNextPage endCursor } }
  timelineItems(last: 1, itemTypes: [REVIEW_DISMISSED_EVENT]) { nodes { ... on ReviewDismissedEvent { createdAt } } }`;

// Facts of PR `node`, whose head carries the Actions check suites `suites`.
function guardFacts(node, suites = []) {
  return {
    number: node.number,
    isDraft: node.isDraft,
    headRefOid: node.headRefOid,
    lane: inLane(node.author?.login, (node.labels?.nodes ?? []).map(l => l.name)),
    latestReviewAt: [...node.latestReviews.nodes.map(n => n.submittedAt), node.timelineItems.nodes[0]?.createdAt,
      ...node.comments.nodes.filter(c => actor(c.author) === CODERABBIT).map(c => c.lastEditedAt ?? c.createdAt)]
      .filter(Boolean).sort((a, b) => Date.parse(b) - Date.parse(a))[0] ?? null,
    guardRuns: suites.flatMap(s => s.checkRuns.nodes.map(r => ({
      ...r, headSha: node.headRefOid, event: s.workflowRun?.event, path: s.workflowRun?.file?.path,
    }))),
  };
}

// Read per head: nested in a page of PRs, these suites exceed GraphQL's resource limits.
async function headSuites(github, context, sha) {
  const { repository } = await github.graphql(`
    query($owner: String!, $repo: String!, $sha: GitObjectID!) {
      repository(owner: $owner, name: $repo) { object(oid: $sha) { ... on Commit {
        checkSuites(first: 50, filterBy: { appId: ${ACTIONS_APP_ID} }) { nodes {
          workflowRun { event file { path } }
          checkRuns(last: 1, filterBy: { checkName: "${CHECK_NAME}" }) { nodes { status conclusion startedAt } }
        } }
      } } }
    }`, { ...context.repo, sha });
  return repository.object?.checkSuites.nodes ?? [];
}

// guardFacts of `node` once its comments past the first page are read, so a
// CodeRabbit summary on any page counts, as it does in issueComments. A draft
// needs no guard result, so its suites are not read.
async function pagedGuardFacts(github, context, node) {
  const { nodes, pageInfo } = node.comments;
  const rest = pageInfo.hasNextPage
    ? await pageComments(github, context, node.number, COMMENT_TIMES, pageInfo.endCursor)
    : [];
  const suites = node.isDraft ? [] : await headSuites(github, context, node.headRefOid);
  return guardFacts({ ...node, comments: { nodes: [...nodes, ...rest] } }, suites);
}

async function openPrFacts(github, context) {
  const facts = [];
  let cursor = null;
  do {
    const { repository } = await github.graphql(`
      query($owner: String!, $repo: String!, $cursor: String) {
        repository(owner: $owner, name: $repo) {
          pullRequests(states: OPEN, first: 50, after: $cursor) {
            nodes { ${PR_FIELDS} }
            pageInfo { hasNextPage endCursor }
          }
        }
      }`, { ...context.repo, cursor });
    const { nodes, pageInfo } = repository.pullRequests;
    for (const node of nodes) facts.push(await pagedGuardFacts(github, context, node));
    cursor = pageInfo.hasNextPage ? pageInfo.endCursor : null;
  } while (cursor);
  return facts;
}

// The `trusted` guard job on `sha` that started last, so read the newest state.
async function trustedGuard(github, context, sha) {
  const checks = await github.paginate(github.rest.checks.listForRef, {
    ...context.repo, ref: sha, check_name: CHECK_NAME, filter: 'all', per_page: 100,
  });
  const start = c => Date.parse(c.started_at) || 0;
  for (const check of checks.sort((a, b) => start(b) - start(a) || b.id - a.id)) {
    if (check.app?.slug !== 'github-actions') continue;
    // An Actions job's id is its check run's id.
    let job;
    try {
      ({ data: job } = await github.rest.actions.getJobForWorkflowRun({ ...context.repo, job_id: check.id }));
    } catch (error) {
      if (error.status === 404) continue;
      throw error;
    }
    const { data: run } = await github.rest.actions.getWorkflowRun({ ...context.repo, run_id: job.run_id });
    if (trusted(run)) return { job, run };
  }
  return {};
}

// A head no refresh can help until a PR event starts a new guard run.
const stuck = reason => Object.assign(
  new Error(`${reason}; edit the PR or push to start a new guard run`), { stuck: true });

// Reports a `stuck` head as a warning: only a PR event can help it.
async function warnIfStuck(core, refreshing) {
  try {
    await refreshing;
  } catch (error) {
    if (!error.stuck) throw error;
    core.warning(error.message);
  }
}

// Gives `sha` a guard result that read the current reviews with the current
// guard code: a re-run checks out the base branch tip. A guard that still
// waits for a runner is left alone. GitHub refuses
// re-runs while the run is open or of a superseded attempt, so with `wait`
// this polls until the newest trusted job can be re-run, and fails if it
// cannot by the deadline; without it, a busy run is left to the next sweep.
// It never creates a check run itself: GitHub can attach a GITHUB_TOKEN check
// run to an older Actions suite, which required checks do not read. So a head
// with no trusted job, or one GitHub will not re-run (past its age or attempt
// limit), is `stuck` until a PR event starts a new guard run.
// GitHub sometimes accepts a re-run and never starts it: the run stays queued
// with no job of a new attempt. Cancelling it makes it re-runnable.
async function refresh({ github, context, core, number, sha, wait, now, sleep, end = Infinity }) {
  const deadline = Math.min(now() + RERUN_DEADLINE_MS, end);
  let settleBy = null;
  let refusal = null;
  for (;;) {
    const { job, run } = await trustedGuard(github, context, sha);
    if (!job) throw stuck(`#${number} has no guard job at ${sha} to re-run`);
    if (waiting(job.status)) {
      core.notice(`#${number}: not re-run, since its guard still waits for a runner and will read the current state.`);
      return;
    }
    if (run.status === 'completed' && job.run_attempt === run.run_attempt) {
      try {
        await github.rest.actions.reRunJobForWorkflowRun({ ...context.repo, job_id: job.id });
        core.info(`Re-ran guard job ${job.id} for #${number} at ${sha}.`);
        return;
      } catch (error) {
        if (!/current attempt|already running|in progress/i.test(error.message)) {
          if (![403, 422].includes(error.status)) throw error;
          throw stuck(`GitHub will not re-run guard job ${job.id} for #${number}: ${error.message}`);
        }
      }
    }
    if (settleBy === null && run.status === 'queued' && job.status === 'completed' &&
        now() - Date.parse(run.run_started_at) > UNSTARTED_MS) {
      if (refusal) throw stuck(`GitHub neither starts nor cancels guard run ${run.id} for #${number}: ${refusal}`);
      try {
        await github.rest.actions.cancelWorkflowRun({ ...context.repo, run_id: run.id });
      } catch (error) {
        if (![403, 409, 422].includes(error.status)) throw error;
        // The run may have finished since it was read, so read it again.
        refusal = error.message;
        continue;
      }
      core.info(`Cancelled guard run ${run.id} for #${number}, which GitHub never started.`);
      settleBy = Math.min(now() + CANCEL_SETTLE_MS, deadline);
    }
    if (!wait && now() >= (settleBy ?? -Infinity)) {
      core.info(`Guard run ${run.id} for #${number} is busy; the next sweep revisits it.`);
      return;
    }
    if (now() >= deadline) {
      throw new Error(`guard run ${run.id} for #${number} did not settle; run this workflow again`);
    }
    await sleep(RERUN_POLL_MS);
  }
}

async function prFacts(github, context, number) {
  const { repository } = await github.graphql(`
    query($owner: String!, $repo: String!, $number: Int!) {
      repository(owner: $owner, name: $repo) { pullRequest(number: $number) { ${PR_FIELDS} } }
    }`, { ...context.repo, number });
  return pagedGuardFacts(github, context, repository.pullRequest);
}

// When the default branch last changed a guard input.
async function guardChangedAt(github, context) {
  const dates = await Promise.all(GUARD_INPUTS.map(async path => {
    const { data } = await github.rest.repos.listCommits({ ...context.repo, sha: context.sha, path, per_page: 1 });
    return data[0]?.commit.committer.date;
  }));
  return dates.filter(Boolean).sort((a, b) => Date.parse(b) - Date.parse(a))[0] ?? null;
}

// Entry point of self-merge-guard-rerun.yml. A relay run means a review
// changed, so its head is always refreshed; a CI run, a CodeRabbit comment or
// the sweep refreshes only heads `needsGuard` selects. A manual run also
// refreshes every open lane PR, since resolving a thread changes no time it
// reads.
async function rerun({ github, context, core, sleep = ms => new Promise(r => setTimeout(r, ms)), now = Date.now }) {
  const opts = { github, context, core, sleep, now };
  const end = now() + SWEEP_BUDGET_MS;
  const { issue } = context.payload;
  // Only the lane reads CodeRabbit's summary.
  if (issue && (issue.state !== 'open' || !inLane(issue.user.login, issue.labels.map(l => l.name)))) {
    core.info(`#${issue.number} is not an open self-merge lane PR.`);
    return;
  }
  const codeChangedAt = await guardChangedAt(github, context);
  if (issue) {
    const facts = await prFacts(github, context, issue.number);
    if (!needsGuard({ ...facts, codeChangedAt })) {
      core.info(`#${issue.number} needs no new guard result at ${facts.headRefOid}.`);
      return;
    }
    await warnIfStuck(core, refresh({ ...opts, number: issue.number, sha: facts.headRefOid, wait: true }));
    return;
  }
  if (context.eventName === 'schedule' || context.eventName === 'workflow_dispatch') {
    const manual = context.eventName === 'workflow_dispatch';
    const errors = [];
    for (const facts of await openPrFacts(github, context)) {
      const forced = manual && facts.lane && !facts.isDraft;
      const reason = forced ? 'requested' : needsGuard({ ...facts, codeChangedAt });
      if (!reason) continue;
      // A wait started now could outlast the job.
      if (now() + (forced ? RERUN_DEADLINE_MS : 0) >= end) {
        errors.push(`#${facts.number}: guard result ${reason}, skipped at the sweep deadline; run this workflow again`);
        continue;
      }
      core.info(`#${facts.number}: guard result ${reason} at ${facts.headRefOid}.`);
      try {
        await refresh({ ...opts, number: facts.number, sha: facts.headRefOid, wait: forced, end });
      } catch (error) {
        // The scheduled sweep would report a stuck head every run; the PR
        // itself already shows its stale or missing result.
        if (error.stuck && !forced) core.info(error.message);
        else errors.push(`#${facts.number}: ${error.message}`);
      }
    }
    if (errors.length) {
      await core.summary.addHeading('PRs not re-checked', 3).addList(errors).write();
      core.setFailed(`Sweep failed for:\n- ${errors.join('\n- ')}`);
    }
    return;
  }
  const { head_sha: sha, name } = context.payload.workflow_run;
  const reviewed = name === RELAY_NAME;
  const prs = await github.paginate(github.rest.pulls.list, { ...context.repo, state: 'open', per_page: 100 });
  const matching = prs.filter(pr => pr.head.sha === sha);
  if (!matching.length) core.info(`No open PR has head ${sha}.`);
  for (const { number } of matching) {
    if (!reviewed && !needsGuard({ ...await prFacts(github, context, number), codeChangedAt })) {
      core.info(`#${number} needs no new guard result at ${sha}.`);
      continue;
    }
    await warnIfStuck(core, refresh({ ...opts, number, sha, wait: true }));
  }
}

module.exports = Object.assign(run, { evaluate, queuedPr, ownersOf, needsGuard, guardFacts, rerun });
