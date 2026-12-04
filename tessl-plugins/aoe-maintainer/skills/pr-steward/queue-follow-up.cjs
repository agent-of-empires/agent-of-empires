const { execFileSync } = require('node:child_process');
const { readFileSync } = require('node:fs');
const { handoff, queueEligible, supersededFailure } = require('./queue-handoff.cjs');

const heading = '### Queue follow-up';
const fields = `
  number state isDraft headRefOid baseRefName reviewDecision mergeable mergeStateStatus
  assignees(first: 20) { nodes { login } pageInfo { hasNextPage } }
  mergeQueueEntry { state }
  autoMergeRequest { enabledAt }
  queueEvents: timelineItems(last: 1, itemTypes: [ADDED_TO_MERGE_QUEUE_EVENT, REMOVED_FROM_MERGE_QUEUE_EVENT]) {
    nodes {
      __typename
      ... on RemovedFromMergeQueueEvent { id reason createdAt }
    }
  }
  headQueueEvents: timelineItems(last: 2, itemTypes: [ADDED_TO_MERGE_QUEUE_EVENT, REMOVED_FROM_MERGE_QUEUE_EVENT, PULL_REQUEST_COMMIT, HEAD_REF_FORCE_PUSHED_EVENT, BASE_REF_CHANGED_EVENT, BASE_REF_FORCE_PUSHED_EVENT]) {
    nodes {
      __typename
      ... on RemovedFromMergeQueueEvent { id }
    }
  }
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

function graph(query, paginated = false) {
  const args = ['api', 'graphql', '-f', `query=${query}`];
  if (paginated) args.push('--paginate', '--slurp');
  return JSON.parse(execFileSync('gh', args, { encoding: 'utf8', timeout: 60_000 }));
}

function branchRules(base) {
  return JSON.parse(execFileSync('gh', ['api',
    `repos/agent-of-empires/agent-of-empires/rules/branches/${encodeURIComponent(base)}`],
  { encoding: 'utf8', timeout: 60_000 }));
}

const passing = new Set(['SUCCESS', 'NEUTRAL', 'SKIPPED']);

function requiredChecksPass(pr, required, read) {
  if (!required.length) return false;
  const n = pr.number;
  const pages = read(`query($endCursor: String) {
    ${repository} { pullRequest(number: ${n}) {
      headRefOid baseRefName
      commits(last: 1) { nodes { commit { oid statusCheckRollup {
        contexts(first: 100, after: $endCursor) {
          pageInfo { hasNextPage endCursor }
          nodes {
            ... on CheckRun {
              name isRequired(pullRequestNumber: ${n}) status conclusion checkSuite { app { databaseId } }
            }
            ... on StatusContext { context isRequired(pullRequestNumber: ${n}) state }
          }
        }
      } } } }
    } }
  }`, true);
  requireSnapshot(Array.isArray(pages) && pages.length > 0);
  const contexts = [];
  for (const [i, response] of pages.entries()) {
    const live = readRepository(response).pullRequest;
    requireSnapshot(live);
    if (live.headRefOid !== pr.headRefOid || live.baseRefName !== pr.baseRefName) return false;
    const [node] = live.commits?.nodes ?? [];
    if (node?.commit?.oid !== pr.headRefOid) return false;
    const connection = node.commit.statusCheckRollup?.contexts;
    if (!connection) return false;
    requireSnapshot(Array.isArray(connection.nodes) && connection.pageInfo?.hasNextPage === (i < pages.length - 1));
    for (const check of connection.nodes) if (check?.isRequired === true) contexts.push(check);
  }
  return required.every(({ context, integration_id }) => {
    const matches = contexts.filter(check => (check.name ?? check.context) === context &&
      (integration_id == null || check.checkSuite?.app?.databaseId === integration_id));
    return matches.length > 0 && matches.every(check => check.context !== undefined
      ? check.state === 'SUCCESS'
      : check.status === 'COMPLETED' && passing.has(check.conclusion));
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
      required = rules.filter(rule => rule.type === 'required_status_checks')
        .flatMap(rule => rule.parameters?.required_status_checks ?? []);
      requireSnapshot(required.every(check => typeof check?.context === 'string'));
    }
    pr.requiredChecksPass = requiredChecksPass(pr, required, read);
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

function previousRows(body) {
  const section = body.split(/^### /m).find(s => /^(Queue follow-up|Ready to merge)\n/.test(s));
  return new Map(Array.from((section ?? '').matchAll(/^\| #(\d+) \|(.+)$/gm),
    ([, n, row]) => [Number(n), row.includes('; last exit:')]));
}

function verifyPull(pr) {
  requireSnapshot(Number.isSafeInteger(pr?.number) && pr.number > 0 &&
    ['OPEN', 'CLOSED', 'MERGED'].includes(pr.state) && typeof pr.isDraft === 'boolean' &&
    /^[0-9a-f]{40}$/.test(pr.headRefOid) && typeof pr.baseRefName === 'string' &&
    [null, 'APPROVED', 'CHANGES_REQUESTED', 'REVIEW_REQUIRED'].includes(pr.reviewDecision) &&
    typeof pr.mergeable === 'string' && typeof pr.mergeStateStatus === 'string' &&
    Array.isArray(pr.assignees?.nodes) && pr.assignees.pageInfo?.hasNextPage === false &&
    pr.assignees.nodes.every(user => typeof user?.login === 'string' && /^[a-z\d-]+$/i.test(user.login)) &&
    (pr.mergeQueueEntry === null || /^[A-Z_]+$/.test(pr.mergeQueueEntry?.state ?? '')) &&
    (pr.autoMergeRequest === null || typeof pr.autoMergeRequest?.enabledAt === 'string') &&
    Array.isArray(pr.queueEvents?.nodes) && pr.queueEvents.nodes.length <= 1 &&
    Array.isArray(pr.headQueueEvents?.nodes) && pr.headQueueEvents.nodes.length <= 2 &&
    pr.headQueueEvents.nodes.every(event => typeof event?.__typename === 'string'));
  const [event] = pr.queueEvents.nodes;
  if (pr.queueEvents.nodes.length) {
    requireSnapshot(event?.__typename === 'AddedToMergeQueueEvent' ||
      (event?.__typename === 'RemovedFromMergeQueueEvent' &&
        typeof event.reason === 'string' && /^[a-z_]+$/.test(event.reason) &&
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
    requireSnapshot(base === undefined || found.defaultBranchRef?.name === base);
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
  for (const [n, pr] of lookup(missing, read)) pulls.set(n, pr);
  return { base, pulls };
}

function verdict(pr, base, tracked) {
  if (pr.state !== 'OPEN') return;
  const [event] = pr.queueEvents.nodes;
  const entry = pr.mergeQueueEntry;
  if (!tracked && (!entry && !event && (pr.isDraft || pr.reviewDecision !== 'APPROVED'))) return;

  // GitHub removal events do not establish the PR head of that queue attempt.
  const exit = !entry && event?.__typename === 'RemovedFromMergeQueueEvent' && event.reason !== 'merged'
    ? `; last exit: ${event.reason} at ${event.createdAt} (attempt PR head unknown)` : '';
  if (pr.isDraft) return `Draft; no queue action${exit}`;
  if (entry) return `In queue (${entry.state}); wait for merge-group checks`;
  if (pr.reviewDecision !== 'APPROVED') return `Review not approved on current head; obtain valid approval${exit}`;
  if (exit && !supersededFailure(pr)) return `Removed from queue; inspect the prior attempt before requeueing${exit}`;
  if (event?.__typename === 'AddedToMergeQueueEvent') {
    return 'Queue entry not confirmed; inspect the queue timeline';
  }
  if (pr.baseRefName !== base) return 'Non-default base; check that branch’s merge policy';
  if (!queueEligible(pr)) return `Eligibility not confirmed; inspect required checks, conflicts and policy${exit}`;
  if (pr.autoMergeRequest) return `Merge when ready enabled; check progress if still outside the queue${exit}`;
  return `Ready; verify the merge box and queue manually${exit}`;
}

function buildReport(previous, read, readRules) {
  const tracked = previousRows(previous);
  const snapshot = collect(tracked, read);
  const { base, pulls } = snapshot;
  checkUnstablePulls(pulls, base, read, readRules);
  const rows = [];
  for (const pr of [...pulls.values()].sort((a, b) => a.number - b.number)) {
    if (tracked.get(pr.number) && pr.state === 'OPEN' && !pr.mergeQueueEntry) {
      requireSnapshot(pr.queueEvents.nodes.length > 0);
    }
    const action = verdict(pr, base, tracked.has(pr.number));
    if (!action) continue;
    const owner = pr.assignees.nodes.map(u => u.login).sort().join(', ') || 'unassigned — maintainer handoff needed';
    rows.push(`| #${pr.number} | \`${pr.headRefOid.slice(0, 12)}\` | ${owner} | ${action} |`);
  }
  const table = rows.length
    ? ['| PR | Current head | Responsible | Status and next action |', '| --- | --- | --- | --- |', ...rows].join('\n')
    : 'None.';
  return { body: `${heading}\n\n${table}\n\n`, snapshot };
}

function followUp(previous, read = graph, readRules = branchRules) {
  return buildReport(previous, read, readRules).body;
}

if (require.main === module) {
  try {
    const [previous, flag, ids, ...extra] = process.argv.slice(2);
    if (flag !== undefined && (flag !== '--notify' || !/^\d+( \d+)*$/.test(ids ?? '') || extra.length)) {
      throw new Error('expected --notify followed by the steward maintainer IDs');
    }
    const { body, snapshot } = buildReport(readFileSync(previous, 'utf8'), graph, branchRules);
    if (flag) {
      const refresh = (numbers, base) => checkUnstablePulls(lookup(numbers, graph, base), base, graph, branchRules);
      handoff(snapshot, refresh, new Set(ids.split(' ').map(Number)));
    }
    process.stdout.write(body);
  } catch (error) {
    console.error(`Queue follow-up not published: ${error.message}`);
    process.exitCode = 1;
  }
}

module.exports = { followUp };
