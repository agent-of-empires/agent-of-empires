const assert = require('node:assert/strict');
const { test } = require('node:test');
const { followUp } = require('./queue-follow-up.cjs');

const oldHead = 'a'.repeat(40);
const newHead = 'b'.repeat(40);
const failed = { __typename: 'RemovedFromMergeQueueEvent', id: 'exit-6243', reason: 'failed_checks', createdAt: '2026-12-04T16:00:51Z' };
const added = { __typename: 'AddedToMergeQueueEvent' };
const events = (...nodes) => ({ queueEvents: { nodes }, headQueueEvents: { nodes } });
const renewal = { latestHeadChange: { nodes: [{ id: 'later-push', createdAt: '2026-12-04T16:01:00Z' }] } };

function pull(overrides = {}) {
  return {
    number: 6243, state: 'OPEN', isDraft: false, headRefOid: oldHead, baseRefName: 'main',
    reviewDecision: 'APPROVED', mergeable: 'MERGEABLE', mergeStateStatus: 'CLEAN',
    assignees: { nodes: [], pageInfo: { hasNextPage: false } },
    autoMergeRequest: null, mergeQueueEntry: null, latestHeadChange: { nodes: [] },
    currentApprovals: { nodes: [], pageInfo: { hasPreviousPage: false } }, ...events(), ...overrides,
  };
}

function page(nodes, totalCount = nodes.length, hasNextPage = false) {
  return { data: { repository: {
    defaultBranchRef: { name: 'main' }, pullRequests: { nodes, totalCount, pageInfo: { hasNextPage } },
  } } };
}

function render(pr, previous = '') {
  return followUp(previous, () => [page([pr])], () => []);
}

test('current GitHub facts distinguish first entry, pending native intent and blocked approval', () => {
  const known = pull({
    assignees: { nodes: [{ login: 'merge-lead', databaseId: 42 }], pageInfo: { hasNextPage: false } },
  });
  assert.match(render(known), /\| merge-lead \| not checked \| Ready; verify the merge box and queue manually/);
  assert.match(render(pull({ autoMergeRequest: { enabledAt: failed.createdAt } })),
    /unassigned \| not checked \| Merge when ready enabled/);
  assert.match(render(pull({ autoMergeRequest: { enabledAt: null } })), /Merge when ready enabled/);
  for (const mergeStateStatus of ['BLOCKED', 'UNSTABLE', 'UNKNOWN']) {
    const report = render(pull({ mergeStateStatus }));
    assert.match(report, /Eligibility not confirmed; inspect required checks, conflicts and policy/);
    assert.doesNotMatch(report, /queue manually/);
  }
  assert.match(render(pull({ baseRefName: 'stacked' })), /Non-default base; check that branch/);
});

test('a green PR head does not clear an ejection; observed re-entry does', () => {
  const ejected = pull(events(failed));
  const report = render(ejected);
  assert.match(report, /Removed from queue; inspect the prior attempt before taking action; last exit: failed_checks at 2026-12-04T16:00:51Z \(attempt PR head unknown\)/);
  assert.equal(render(ejected, report), report);

  const queueing = render(pull(events(added)), report);
  assert.match(queueing, /Queue entry not confirmed; inspect the queue timeline/);
  assert.doesNotMatch(queueing, /queue manually/);
  const reentered = render(pull({ ...events(added), mergeQueueEntry: { state: 'AWAITING_CHECKS' } }), report);
  assert.match(reentered, /In queue \(AWAITING_CHECKS\); wait for merge-group checks/);
  assert.doesNotMatch(reentered, /failed_checks|queue manually/);
  assert.equal([...reentered.matchAll(/\| #6243 \|/g)].length, 1);
});

test('a new head is independent of the exit and must earn a valid approval', () => {
  const previous = render(pull(events(failed)));
  const after = pull({
    headRefOid: newHead, reviewDecision: 'REVIEW_REQUIRED', ...events(failed),
    ...renewal,
  });
  const report = render(after, previous);
  assert.match(report, /`bbbbbbbbbbbb`.*Review not approved on current head.*failed_checks.*attempt PR head unknown/);
  assert.doesNotMatch(report, /aaaaaaaaaaaa|queue manually/);
  const approved = render({ ...after, reviewDecision: 'APPROVED' }, report);
  assert.match(approved, /`bbbbbbbbbbbb`.*verify the current merge box and prior removal; last exit: failed_checks/);

  const previouslyReady = render(pull());
  const withoutEvent = pull({ headRefOid: newHead, reviewDecision: null });
  assert.match(render(withoutEvent, previouslyReady), /Review not approved on current head/);
  assert.doesNotMatch(render(withoutEvent), /#6243/);
});

test('drafts pause follow-up, and only a confirmed terminal state retires an absent row', () => {
  const previous = render(pull(events(failed)));
  assert.match(render(pull({ isDraft: true, ...events(failed) }), previous), /Draft; no queue action; last exit: failed_checks/);
  const readMissing = replacement => (_query, paginated) => paginated ? [page([])] : {
    data: { repository: { defaultBranchRef: { name: 'main' }, p6243: replacement } },
  };
  assert.match(followUp(previous, readMissing(pull(events(failed)))), /last exit: failed_checks/);
  for (const state of ['MERGED', 'CLOSED']) {
    assert.match(followUp(previous, readMissing(pull({ state }))), /^### Queue follow-up\n\nNone\./);
  }
  assert.throws(() => followUp(previous, readMissing(null)), /incomplete GitHub queue snapshot/);
});

test('incomplete reads cannot emit a replacement section', () => {
  const ejected = pull(events(failed));
  const previous = render(ejected);
  for (const partial of [
    [page([ejected], 2, true)],
    [page([ejected], 2)],
    [page([ejected], 2, true), page([ejected], 2)],
    [{ ...page([ejected]), errors: [{ message: 'partial response' }] }],
    [page([{ ...ejected, queueEvents: null }])],
    [page([pull()])],
  ]) {
    assert.throws(() => followUp(previous, () => partial), /incomplete GitHub queue snapshot/);
  }
  const next = pull({ number: 6250 });
  const complete = followUp(previous, () => [page([ejected], 2, true), page([next], 2)]);
  assert.match(complete, /#6243.*last exit: failed_checks/);
  assert.match(complete, /#6250.*queue manually/);
});

test('descriptive removal reasons are not partial reads or executable Markdown', () => {
  for (const [reason, displayed] of [['CI failed', 'failed_checks'], ['[run](https://example.net)', 'unknown'], [null, 'unknown']]) {
    const report = render(pull(events({ ...failed, reason })));
    assert.ok(report.includes(`last exit: ${displayed}`));
    assert.doesNotMatch(report, /https:\/\/example\.net/);
  }
});

test('loss of history for a previously queued PR is incomplete', () => {
  const previous = render(pull({ ...events(added), mergeQueueEntry: { state: 'QUEUED' } }));
  assert.throws(() => render(pull(), previous), /incomplete GitHub queue snapshot/);
  const draft = render(pull({ ...events(added), isDraft: true }), previous);
  assert.match(draft, /Draft; no queue action/);
  assert.throws(() => render(pull({ isDraft: true }), draft), /incomplete GitHub queue snapshot/);
});

test('a tracked PR lookup cannot mix default branches', () => {
  const previous = render(pull());
  const read = (_, paginated) => paginated ? [page([])] : { data: { repository: {
    defaultBranchRef: { name: 'next' }, p6243: pull(),
  } } };
  assert.throws(() => followUp(previous, read), /incomplete GitHub queue snapshot/);
});
