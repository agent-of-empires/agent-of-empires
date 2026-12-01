// Gates the self-merge lane: the `main: review` ruleset lets SELF_MERGER skip
// approval, so this required check decides when that is allowed.
const SELF_MERGER = 'Seluj78';
const BOT_REVIEWERS = ['coderabbitai[bot]', 'tessl-reviewer[bot]'];
const LANE_TITLE = /^(fix|test|docs)(\([^()\s]+\))?: \S/;
const WRITE_PERMISSIONS = new Set(['admin', 'maintain', 'write']);

function latestDecisions(reviews) {
  const latest = new Map();
  for (const review of reviews) {
    if (['APPROVED', 'CHANGES_REQUESTED', 'DISMISSED'].includes(review.state)) {
      latest.set(review.user?.login, review);
    }
  }
  return [...latest.values()];
}

// Pure decision over gathered facts; returns the failed conditions.
function evaluate({ title, headSha, reviews, writers, unresolvedThreads }) {
  const approved = latestDecisions(reviews).some(r =>
    r.state === 'APPROVED' && r.commit_id === headSha && r.user?.type === 'User' &&
    writers.has(r.user.login));
  if (approved) return [];

  const failures = [];
  if (!LANE_TITLE.test(title)) {
    failures.push(`title "${title}" is not a fix, test or docs conventional title`);
  }
  for (const bot of BOT_REVIEWERS) {
    if (!reviews.some(r => r.user?.login === bot && r.commit_id === headSha)) {
      failures.push(`${bot} has not reviewed head ${headSha}`);
    }
  }
  if (unresolvedThreads > 0) {
    failures.push(`${unresolvedThreads} review thread(s) unresolved`);
  }
  return failures;
}

async function countUnresolvedThreads(github, context, number) {
  let unresolved = 0;
  let cursor = null;
  do {
    const { repository } = await github.graphql(`
      query($owner: String!, $repo: String!, $number: Int!, $cursor: String) {
        repository(owner: $owner, name: $repo) {
          pullRequest(number: $number) {
            reviewThreads(first: 100, after: $cursor) {
              nodes { isResolved }
              pageInfo { hasNextPage endCursor }
            }
          }
        }
      }`, { ...context.repo, number, cursor });
    const threads = repository.pullRequest.reviewThreads;
    unresolved += threads.nodes.filter(t => !t.isResolved).length;
    cursor = threads.pageInfo.hasNextPage ? threads.pageInfo.endCursor : null;
  } while (cursor);
  return unresolved;
}

// The ref names one PR; each queue entry gets its own merge group and run.
function queuedPr(headRef) {
  const match = /^(?:refs\/heads\/)?gh-readonly-queue\/.+\/pr-([1-9]\d*)-[0-9a-f]{40}$/.exec(headRef ?? '');
  return match ? Number(match[1]) : null;
}

async function run({ github, context, core }) {
  const number = context.eventName === 'merge_group'
    ? queuedPr(context.payload.merge_group.head_ref)
    : context.payload.pull_request.number;
  if (number === null) {
    core.setFailed(`Unrecognized merge group ref ${context.payload.merge_group.head_ref}`);
    return;
  }
  // Read live state: a re-run reuses the original event payload.
  const { data: pr } = await github.rest.pulls.get({ ...context.repo, pull_number: number });
  if (pr.user.login !== SELF_MERGER) {
    core.info(`Author ${pr.user.login} is not ${SELF_MERGER}; review ruleset applies.`);
    return;
  }
  const reviews = await github.paginate(github.rest.pulls.listReviews, {
    ...context.repo, pull_number: number, per_page: 100,
  });
  const writers = new Set();
  const candidates = new Set(reviews
    .filter(r => r.state === 'APPROVED' && r.commit_id === pr.head.sha &&
      r.user?.type === 'User' && r.user.login !== SELF_MERGER)
    .map(r => r.user.login));
  for (const username of candidates) {
    const { data } = await github.rest.repos.getCollaboratorPermissionLevel({
      ...context.repo, username,
    });
    if (WRITE_PERMISSIONS.has(data.role_name) || WRITE_PERMISSIONS.has(data.permission)) {
      writers.add(username);
    }
  }
  const failures = evaluate({
    title: pr.title,
    headSha: pr.head.sha,
    reviews,
    writers,
    unresolvedThreads: await countUnresolvedThreads(github, context, number),
  });
  if (failures.length) {
    core.setFailed(`Self-merge lane not satisfied:\n- ${failures.join('\n- ')}`);
  } else {
    core.info('Self-merge lane satisfied.');
  }
}

module.exports = Object.assign(run, { evaluate, queuedPr });
