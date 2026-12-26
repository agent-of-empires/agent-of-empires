const { execFileSync } = require('node:child_process');
const { readFileSync } = require('node:fs');
const { handoff, queueEligible, removalReason, removalRenewal } = require('./queue-handoff.cjs');

const heading = '### Queue follow-up';
const queueEventsField = `queueEvents: timelineItems(last: 1, itemTypes: [ADDED_TO_MERGE_QUEUE_EVENT, REMOVED_FROM_MERGE_QUEUE_EVENT]) {
  nodes {
    __typename
    ... on RemovedFromMergeQueueEvent { id reason createdAt }
  }
}`;

function approvalFields(before = '') {
  return `currentApprovals: reviews(last: 10${before}, states: [APPROVED, DISMISSED]) {
    nodes { submittedAt state authorCanPushToRepository commit { oid } }
    pageInfo { hasPreviousPage startCursor }
  }`;
}

const fields = `
  number state isDraft headRefOid baseRefName reviewDecision mergeable mergeStateStatus
  assignees(first: 20) { nodes { login databaseId } pageInfo { hasNextPage } }
  mergeQueueEntry { state }
  autoMergeRequest { enabledAt }
  ${queueEventsField}
  latestHeadChange: timelineItems(last: 1, itemTypes: [HEAD_REF_FORCE_PUSHED_EVENT, BASE_REF_CHANGED_EVENT, BASE_REF_FORCE_PUSHED_EVENT]) {
    nodes {
      ... on Node { id }
      ... on HeadRefForcePushedEvent { createdAt }
      ... on BaseRefChangedEvent { createdAt }
      ... on BaseRefForcePushedEvent { createdAt }
    }
  }
  ${approvalFields()}
`;
const repository = 'repository(owner: "agent-of-empires", name: "agent-of-empires")';
const openQuery = `query($endCursor: String) {
  ${repository} {
    defaultBranchRef { name }
    pullRequests(states: OPEN, first: 25, after: $endCursor, orderBy: {field: CREATED_AT, direction: ASC}) {
      totalCount pageInfo { hasNextPage endCursor }
      nodes { ${fields} }
    }
  }
}`;

function graph(query, paginated = false, variables = {}) {
  const args = ['api', 'graphql', '-f', `query=${query}`];
  for (const [name, value] of Object.entries(variables)) args.push('-f', `${name}=${value}`);
  if (paginated) args.push('--paginate', '--slurp');
  return JSON.parse(execFileSync('gh', args, { encoding: 'utf8', timeout: 60_000 }));
}

function branchRules(base) {
  return JSON.parse(execFileSync('gh', ['api',
    `repos/agent-of-empires/agent-of-empires/rules/branches/${encodeURIComponent(base)}`],
  { encoding: 'utf8', timeout: 60_000 }));
}

function actionsJob(id) {
  return JSON.parse(execFileSync('gh', ['api', `repos/agent-of-empires/agent-of-empires/actions/jobs/${id}`],
    { encoding: 'utf8', timeout: 60_000 }));
}

const passing = new Set(['SUCCESS', 'NEUTRAL', 'SKIPPED']);
const workflowEvents = new Set(['push', 'pull_request', 'pull_request_review', 'pull_request_target',
  'deployment', 'deployment_status']);

function workflowKey(check) {
  return `${check.checkSuite?.app?.databaseId}:${check.checkSuite.workflowRun.workflow?.databaseId}`;
}

function latestWorkflowRuns(contexts) {
  const newest = new Map();
  for (const check of contexts) {
    const run = check.checkSuite?.workflowRun;
    if (!workflowEvents.has(run?.event) || !Number.isSafeInteger(run.workflow?.databaseId)) continue;
    const key = workflowKey(check);
    const number = Number.isSafeInteger(run.runNumber) ? run.runNumber : NaN;
    newest.set(key, Math.max(newest.get(key) ?? 0, number));
  }
  return newest;
}

function effectiveRuns(checks, newest, sha, readJob) {
  const workflows = new Map();
  const current = [];
  for (const check of checks) {
    const run = check.checkSuite?.workflowRun;
    if (!run) {
      current.push(check);
      continue;
    }
    requireSnapshot(typeof run.event === 'string');
    if (!workflowEvents.has(run.event)) continue;
    requireSnapshot(Number.isSafeInteger(run.workflow?.databaseId) && Number.isSafeInteger(run.runNumber));
    const key = workflowKey(check);
    requireSnapshot(Number.isSafeInteger(newest.get(key)));
    if (run.runNumber !== newest.get(key)) continue;
    const group = workflows.get(key);
    if (group) group.push(check);
    else workflows.set(key, [check]);
  }
  for (const group of workflows.values()) {
    if (group.length === 1) {
      current.push(group[0]);
      continue;
    }
    // A check suite can point both the old and new job at the latest run attempt.
    let attempt = 0;
    let latest = [];
    for (const check of group) {
      requireSnapshot(Number.isSafeInteger(check.databaseId));
      const job = readJob(check.databaseId);
      requireSnapshot(job?.id === check.databaseId && job.run_id === check.checkSuite.workflowRun.databaseId &&
        job.head_sha === sha && Number.isSafeInteger(job.run_attempt) && job.run_attempt > 0);
      if (job.run_attempt > attempt) {
        attempt = job.run_attempt;
        latest = [check];
      } else if (job.run_attempt === attempt) latest.push(check);
    }
    current.push(...latest);
  }
  return current;
}

function readContexts(pr, read, mergeOid) {
  const n = pr.number;
  const commitFields = `oid statusCheckRollup {
    contexts(first: 100, after: $endCursor) {
      totalCount pageInfo { hasNextPage endCursor }
      nodes {
        __typename
        ... on Node { id }
        ... on CheckRun {
          name databaseId isRequired(pullRequestNumber: ${n}) status conclusion
          checkSuite { app { databaseId } workflowRun { databaseId event runNumber file { path } workflow { databaseId } } }
        }
        ... on StatusContext { context isRequired(pullRequestNumber: ${n}) state }
      }
    }
  }`;
  const pages = read(`query($endCursor: String) {
    ${repository} { pullRequest(number: ${n}) {
      state isDraft reviewDecision headRefOid baseRefName
      ${mergeOid ? `potentialMergeCommit { ${commitFields} }` : `
        potentialMergeCommit { oid statusCheckRollup { contexts(first: 1) { totalCount } } }
        commits(last: 1) { nodes { commit { ${commitFields} } } }
      `}
    } }
  }`, true);
  requireSnapshot(Array.isArray(pages) && pages.length > 0);
  const contexts = new Map();
  const sha = mergeOid ?? pr.headRefOid;
  let total;
  for (const [i, response] of pages.entries()) {
    const live = readRepository(response).pullRequest;
    requireSnapshot(live && live.headRefOid === pr.headRefOid && live.baseRefName === pr.baseRefName &&
      live.state === pr.state && live.isDraft === pr.isDraft && live.reviewDecision === pr.reviewDecision);
    const merge = live.potentialMergeCommit;
    requireSnapshot(merge === null || typeof merge?.oid === 'string');
    if (!mergeOid && merge && merge.oid !== sha && merge.statusCheckRollup !== null) {
      const count = merge.statusCheckRollup?.contexts?.totalCount;
      requireSnapshot(Number.isSafeInteger(count));
      if (count > 0) return readContexts(pr, read, merge.oid);
    }
    const commit = mergeOid ? merge : live.commits?.nodes[0]?.commit;
    requireSnapshot(commit?.oid === sha);
    if (commit.statusCheckRollup === null) return { sha, contexts: [] };
    const connection = commit.statusCheckRollup?.contexts;
    requireSnapshot(connection);
    total ??= connection.totalCount;
    requireSnapshot(Number.isSafeInteger(total) && total === connection.totalCount &&
      Array.isArray(connection.nodes) && connection.pageInfo?.hasNextPage === (i < pages.length - 1));
    for (const check of connection.nodes) {
      requireSnapshot(typeof check?.id === 'string' && !contexts.has(check.id) &&
        ['CheckRun', 'StatusContext'].includes(check.__typename) && typeof check.isRequired === 'boolean');
      contexts.set(check.id, check);
    }
  }
  requireSnapshot(contexts.size === total);
  return { sha, contexts: [...contexts.values()] };
}

function requiredChecksPass(pr, required, read) {
  if (!required.length) return false;
  const { sha, contexts } = readContexts(pr, read);
  const newest = latestWorkflowRuns(contexts);
  const requiredContexts = contexts.filter(check => check.isRequired);
  return required.every(({ context, integration_id }) => {
    const matching = requiredContexts.filter(check => {
      if ((check.name ?? check.context) !== context) return false;
      if (context !== 'Self-merge guard' || check.__typename === 'StatusContext') return true;
      const run = check.checkSuite?.workflowRun;
      return run?.event === 'pull_request_target' && run.file?.path === '.github/workflows/self-merge-guard.yml';
    });
    const statuses = matching.filter(check => check.__typename === 'StatusContext');
    if (integration_id != null && statuses.length) return false;
    const runs = effectiveRuns(matching.filter(check => check.__typename === 'CheckRun' &&
      (integration_id == null || check.checkSuite?.app?.databaseId === integration_id)), newest, sha, actionsJob);
    return runs.length + statuses.length > 0 && statuses.every(check => check.state === 'SUCCESS') &&
      runs.every(check => check.status === 'COMPLETED' && passing.has(check.conclusion));
  });
}

function checkUnstablePulls(pulls, base, read, readRules) {
  let required;
  for (const pr of pulls.values()) {
    if (pr.state !== 'OPEN' || pr.isDraft || pr.baseRefName !== base || pr.mergeQueueEntry ||
        pr.reviewDecision !== 'APPROVED' || pr.mergeable !== 'MERGEABLE' || pr.mergeStateStatus !== 'UNSTABLE') continue;
    if (!required) {
      const rules = readRules(base);
      requireSnapshot(Array.isArray(rules));
      required = rules.filter(rule => rule.type === 'required_status_checks').flatMap(rule => {
        const checks = rule.parameters?.required_status_checks;
        requireSnapshot(Array.isArray(checks) && checks.length > 0 && checks.every(check =>
          typeof check?.context === 'string' && check.context.length > 0 &&
          (check.integration_id == null || Number.isSafeInteger(check.integration_id) && check.integration_id > 0)));
        return checks;
      });
    }
    pr.requiredChecksPass = requiredChecksPass(pr, required, read);
  }
  return pulls;
}

function readApprovalHistory(pulls, base, read) {
  for (const pr of pulls.values()) {
    const [exit] = pr.queueEvents.nodes;
    if (pr.state !== 'OPEN' || pr.isDraft || pr.baseRefName !== base || pr.mergeQueueEntry ||
        pr.reviewDecision !== 'APPROVED' || exit?.__typename !== 'RemovedFromMergeQueueEvent' ||
        removalReason(exit.reason) === 'merged' || !pr.currentApprovals.pageInfo.hasPreviousPage ||
        removalRenewal(pr)) continue;
    const { nodes } = pr.currentApprovals;
    let { pageInfo } = pr.currentApprovals;
    const cursors = new Set();
    while (pageInfo.hasPreviousPage && !nodes.some(review => review.authorCanPushToRepository &&
        review.commit && review.submittedAt <= exit.createdAt)) {
      const { startCursor } = pageInfo;
      requireSnapshot(typeof startCursor === 'string' && startCursor && !cursors.has(startCursor));
      cursors.add(startCursor);
      const live = readRepository(read(`query($reviewCursor: String!) {
        ${repository} {
          defaultBranchRef { name }
          pullRequest(number: ${pr.number}) {
            state isDraft headRefOid baseRefName reviewDecision mergeQueueEntry { state }
            ${queueEventsField}
            ${approvalFields(', before: $reviewCursor')}
          }
        }
      }`, false, { reviewCursor: startCursor }));
      const current = live.pullRequest;
      requireSnapshot(live.defaultBranchRef?.name === base && current?.state === pr.state &&
        current.isDraft === pr.isDraft && current.headRefOid === pr.headRefOid &&
        current.baseRefName === pr.baseRefName && current.reviewDecision === pr.reviewDecision &&
        current.mergeQueueEntry === null && current.queueEvents?.nodes?.length === 1 &&
        current.queueEvents.nodes[0]?.id === exit.id && current.queueEvents.nodes[0]?.createdAt === exit.createdAt &&
        current.queueEvents.nodes[0]?.reason === exit.reason);
      const older = verifyApprovals(current.currentApprovals);
      requireSnapshot(older.nodes.length > 0);
      nodes.push(...older.nodes);
      pageInfo = older.pageInfo;
    }
  }
  return pulls;
}

function requireSnapshot(ok) {
  if (!ok) throw new Error('incomplete GitHub queue snapshot');
}

function readRepository(response) {
  requireSnapshot(!response?.errors?.length && response?.data?.repository);
  return response.data.repository;
}

function previousSection(body) {
  return body.split(/^### /m).find(s => /^(Queue follow-up|Ready to merge)\n/.test(s)) ?? '';
}

function previousRows(body) {
  return new Map(Array.from(previousSection(body).matchAll(/^\| #(\d+) \|(.+)$/gm),
    ([, n, row]) => [Number(n), /<!-- queue-history -->|last exit:|In queue \(|Queue entry not confirmed/.test(row)]));
}

function verifyApprovals(approvals) {
  requireSnapshot(Array.isArray(approvals?.nodes) && approvals.nodes.length <= 10 &&
    typeof approvals.pageInfo?.hasPreviousPage === 'boolean' &&
    approvals.nodes.every(review => typeof review?.submittedAt === 'string' &&
      ['APPROVED', 'DISMISSED'].includes(review.state) && typeof review.authorCanPushToRepository === 'boolean' &&
      (review.commit === null || typeof review.commit?.oid === 'string')));
  return approvals;
}

function verifyPull(pr) {
  requireSnapshot(Number.isSafeInteger(pr?.number) && pr.number > 0 &&
    ['OPEN', 'CLOSED', 'MERGED'].includes(pr.state) && typeof pr.isDraft === 'boolean' &&
    /^[0-9a-f]{40}$/.test(pr.headRefOid) && typeof pr.baseRefName === 'string' &&
    [null, 'APPROVED', 'CHANGES_REQUESTED', 'REVIEW_REQUIRED'].includes(pr.reviewDecision) &&
    typeof pr.mergeable === 'string' && typeof pr.mergeStateStatus === 'string' &&
    Array.isArray(pr.assignees?.nodes) && pr.assignees.pageInfo?.hasNextPage === false &&
    pr.assignees.nodes.every(user => typeof user?.login === 'string' && /^[a-z\d-]+(?:\[bot\])?$/i.test(user.login) &&
      (user.databaseId === null || Number.isSafeInteger(user.databaseId))) &&
    (pr.mergeQueueEntry === null || /^[A-Z_]+$/.test(pr.mergeQueueEntry?.state ?? '')) &&
    (pr.autoMergeRequest === null || typeof pr.autoMergeRequest === 'object' && !Array.isArray(pr.autoMergeRequest)) &&
    Array.isArray(pr.queueEvents?.nodes) && pr.queueEvents.nodes.length <= 1 &&
    Array.isArray(pr.latestHeadChange?.nodes) && pr.latestHeadChange.nodes.length <= 1 &&
    pr.latestHeadChange.nodes.every(event => typeof event?.id === 'string' && typeof event.createdAt === 'string'));
  verifyApprovals(pr.currentApprovals);
  const [event] = pr.queueEvents.nodes;
  if (pr.queueEvents.nodes.length) {
    requireSnapshot(event?.__typename === 'AddedToMergeQueueEvent' ||
      (event?.__typename === 'RemovedFromMergeQueueEvent' &&
        typeof event.id === 'string' && (event.reason === null || typeof event.reason === 'string') &&
        typeof event.createdAt === 'string' && /^\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ$/.test(event.createdAt)));
  }
  return pr;
}

function lookup(numbers, read, base) {
  const pulls = new Map();
  for (let i = 0; i < numbers.length; i += 25) {
    const batch = numbers.slice(i, i + 25);
    const aliases = batch.map(n => `p${n}: pullRequest(number: ${n}) { ${fields} }`).join('\n');
    const found = readRepository(read(`query { ${repository} { defaultBranchRef { name } ${aliases} } }`));
    requireSnapshot(found.defaultBranchRef?.name === base);
    for (const n of batch) {
      const pr = verifyPull(found[`p${n}`]);
      requireSnapshot(pr.number === n);
      pulls.set(n, pr);
    }
  }
  return pulls;
}

function collect(tracked, read) {
  const pages = read(openQuery, true);
  requireSnapshot(Array.isArray(pages) && pages.length > 0);
  const first = readRepository(pages[0]);
  const base = first.defaultBranchRef?.name;
  const count = first.pullRequests?.totalCount;
  requireSnapshot(typeof base === 'string' && Number.isSafeInteger(count) && count >= 0);
  const pulls = new Map();
  for (const [i, response] of pages.entries()) {
    const { defaultBranchRef, pullRequests } = readRepository(response);
    requireSnapshot(defaultBranchRef?.name === base && pullRequests?.totalCount === count &&
      Array.isArray(pullRequests.nodes) && pullRequests.pageInfo?.hasNextPage === (i < pages.length - 1));
    for (const pr of pullRequests.nodes) {
      verifyPull(pr);
      requireSnapshot(!pulls.has(pr.number));
      pulls.set(pr.number, pr);
    }
  }
  requireSnapshot(pulls.size === count);

  // An open-list scan can race with PR state changes. Confirm absent tracked PRs individually.
  const missing = [...tracked.keys()].filter(n => !pulls.has(n));
  for (const [n, pr] of lookup(missing, read, base)) pulls.set(n, pr);
  return { base, pulls };
}

function verdict(pr, base, tracked) {
  if (pr.state !== 'OPEN') return;
  const [event] = pr.queueEvents.nodes;
  const entry = pr.mergeQueueEntry;
  if (!tracked && (!entry && !event && (pr.isDraft || pr.reviewDecision !== 'APPROVED'))) return;

  // GitHub removal events do not establish the PR head of that queue attempt.
  const reason = removalReason(event?.reason);
  const exit = !entry && event?.__typename === 'RemovedFromMergeQueueEvent' && reason !== 'merged'
    ? `; last exit: ${reason} at ${event.createdAt} (attempt PR head unknown)` : '';
  if (pr.isDraft) return `Draft; no queue action${exit}`;
  if (entry) return `In queue (${entry.state}); wait for merge-group checks`;
  if (pr.reviewDecision !== 'APPROVED') return `Review not approved on current head; obtain valid approval${exit}`;
  if (exit && reason === 'failed_checks' && !removalRenewal(pr)) return `Removed from queue; inspect the prior attempt before taking action${exit}`;
  if (event?.__typename === 'AddedToMergeQueueEvent') {
    return 'Queue entry not confirmed; inspect the queue timeline';
  }
  if (pr.baseRefName !== base) return 'Non-default base; check that branch’s merge policy';
  if (!queueEligible(pr)) return `Eligibility not confirmed; inspect required checks, conflicts and policy${exit}`;
  if (pr.autoMergeRequest) return `Merge when ready enabled; check progress if still outside the queue${exit}`;
  return exit ? `Ready; verify the current merge box and prior removal${exit}`
    : 'Ready; verify the merge box and queue manually';
}

function readSnapshot(previous, read, readRules) {
  const tracked = previousRows(previous);
  const snapshot = collect(tracked, read);
  for (const pr of snapshot.pulls.values()) {
    if (tracked.get(pr.number) && pr.state === 'OPEN' && !pr.mergeQueueEntry) {
      requireSnapshot(pr.queueEvents.nodes.length > 0);
    }
  }
  readApprovalHistory(snapshot.pulls, snapshot.base, read);
  checkUnstablePulls(snapshot.pulls, snapshot.base, read, readRules);
  return { ...snapshot, tracked };
}

function buildReport({ base, pulls, tracked }, result) {
  const rows = [];
  for (const pr of [...pulls.values()].sort((a, b) => a.number - b.number)) {
    const action = verdict(pr, base, tracked.has(pr.number));
    if (!action) continue;
    const assignees = pr.assignees.nodes.map(u => u.login).sort().join(', ') || 'unassigned';
    const claim = result ? result.accepted.get(pr.number) ?? 'none' : 'not checked';
    const queueHistory = pr.mergeQueueEntry || pr.queueEvents.nodes.length ? ' <!-- queue-history -->' : '';
    rows.push(`| #${pr.number} | \`${pr.headRefOid.slice(0, 12)}\` | ${assignees} | ${claim} | ${action}${queueHistory} |`);
  }
  const table = rows.length
    ? ['| PR | Current head | Assignees | Accepted handoff | Status and next action |', '| --- | --- | --- | --- | --- |', ...rows].join('\n')
    : 'None.';
  const note = result?.denied ? 'Handoff write denied. Unsent requests remain pending.\n\n'
    : result?.unconfirmed ? 'Handoff not confirmed. The next sweep checks if it was sent.\n\n' : '';
  return `${heading}\n\n${note}${table}\n\n`;
}

/** The next sweep reads its tracked rows from the report, so an unavailable queue keeps the last ones. */
function unavailable(previous) {
  const section = previousSection(previous);
  const rows = section.match(/^\|.*$/gm);
  // While reads keep failing, the report's own date is not the one of its rows.
  const [, date = 'an unknown date'] = (/^Unavailable/m.test(section) ? section : previous)
    .match(/(?:^## PR steward report, |, read on )(\d{4}-\d\d-\d\d)/m) ?? [];
  const saved = rows ? ` Last known state, read on ${date}:\n\n${rows.join('\n')}` : '';
  return `${heading}\n\nUnavailable in this sweep: the queue data could not be read in full.${saved}\n\n`;
}

function followUp(previous, read = graph, readRules = branchRules) {
  return buildReport(readSnapshot(previous, read, readRules));
}

if (require.main === module) {
  const [file, flag, ids, ...extra] = process.argv.slice(2);
  if (flag !== undefined && (flag !== '--notify' || !/^\d+( \d+)*$/.test(ids ?? '') || extra.length)) {
    throw new Error('expected --notify followed by the steward maintainer IDs');
  }
  const previous = readFileSync(file, 'utf8');
  try {
    const snapshot = readSnapshot(previous, graph, branchRules);
    let result;
    if (flag) {
      const refresh = (numbers, base) => {
        const pulls = readApprovalHistory(lookup(numbers, graph, base), base, graph);
        checkUnstablePulls(pulls, base, graph, branchRules);
        for (const [number, pr] of pulls) {
          const previous = snapshot.pulls.get(number);
          const hadQueue = Boolean(snapshot.tracked.get(number) || previous.mergeQueueEntry || previous.queueEvents.nodes.length);
          if (hadQueue && pr.state === 'OPEN' && !pr.mergeQueueEntry) requireSnapshot(pr.queueEvents.nodes.length > 0);
          snapshot.tracked.set(number, hadQueue);
          snapshot.pulls.set(number, pr);
        }
        return pulls;
      };
      result = handoff(snapshot, refresh, new Set(ids.split(' ').map(Number)));
    }
    process.stdout.write(buildReport(snapshot, result));
  } catch (error) {
    console.error(`Queue follow-up unavailable: ${error.message}`);
    process.stdout.write(unavailable(previous));
  }
}

module.exports = { followUp };
