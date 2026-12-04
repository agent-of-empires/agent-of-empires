const { execFileSync } = require('node:child_process');
const policy = require('./queue-handoff.json');

const repo = 'repos/agent-of-empires/agent-of-empires';
const issueRoute = `${repo}/issues/${policy.digestIssue}`;
const commentsRoute = `${issueRoute}/comments`;
const loginPattern = /^[a-z\d][a-z\d-]{0,38}$/i;
const writeRoles = new Set(['write', 'maintain', 'admin']);
const commentLimit = 60_000;
const receiptPattern = /^<!-- pr-steward-handoff (\d+:[a-f0-9]{40}:(?:ready(?:-after-[\w-]+)?|failed-[\w-]+)) (initial|escalate) ([a-z\d-]+) -->$/gim;
const equalLogin = (a, b) => a.toLowerCase() === b.toLowerCase();
const day = date => date.slice(0, 10);

function rest(...args) {
  return JSON.parse(execFileSync('gh', ['api', ...args], { encoding: 'utf8', timeout: 60_000, maxBuffer: 8 * 1024 * 1024 }));
}

function requireComplete(ok) {
  if (!ok) throw new Error('incomplete or unauthorized maintainer handoff snapshot');
}

function supersededFailure(pr) {
  const [event] = pr.queueEvents.nodes;
  return event?.__typename === 'RemovedFromMergeQueueEvent' && event.reason === 'failed_checks' &&
    ['PullRequestCommit', 'HeadRefForcePushedEvent', 'BaseRefChangedEvent', 'BaseRefForcePushedEvent']
      .includes(pr.headQueueEvents.nodes.at(-1)?.__typename);
}

function queueEligible(pr) {
  return pr.mergeable === 'MERGEABLE' &&
    (pr.mergeStateStatus === 'CLEAN' || pr.mergeStateStatus === 'UNSTABLE' && pr.requiredChecksPass === true);
}

function candidate(pr, base) {
  if (pr.state !== 'OPEN' || pr.isDraft || pr.baseRefName !== base || pr.mergeQueueEntry || pr.reviewDecision !== 'APPROVED') return;
  const [event] = pr.queueEvents.nodes;
  const superseded = supersededFailure(pr);
  if (event?.__typename === 'RemovedFromMergeQueueEvent' && event.reason === 'failed_checks') {
    requireComplete(typeof event.id === 'string' && /^[\w-]+$/.test(event.id));
    if (!superseded) {
      const history = pr.headQueueEvents.nodes;
      if (history.at(-1)?.id !== event.id || history.at(-2)?.__typename !== 'AddedToMergeQueueEvent') return;
      return { key: `${pr.number}:${pr.headRefOid}:failed-${event.id}`, pr, event };
    }
  }
  if ((!event || superseded) && !pr.autoMergeRequest && queueEligible(pr)) {
    const attempt = superseded ? `ready-after-${event.id}` : 'ready';
    return { key: `${pr.number}:${pr.headRefOid}:${attempt}`, pr };
  }
}

function readChannel(api, actor) {
  const issue = api(issueRoute);
  requireComplete(issue.number === policy.digestIssue && issue.state === 'open' &&
    issue.title === 'Maintainer digest' && issue.user?.id === actor.id && Number.isSafeInteger(issue.comments));
  const pages = api(commentsRoute, '--paginate', '--slurp');
  requireComplete(Array.isArray(pages) && pages.every(Array.isArray));
  const comments = pages.flat();
  requireComplete(comments.length === issue.comments && comments.every(c => Number.isSafeInteger(c?.id) &&
    typeof c.body === 'string' && Number.isFinite(Date.parse(c.created_at))) &&
    new Set(comments.map(c => c.id)).size === comments.length);
  return comments.sort((a, b) => a.id - b.id);
}

function readReceipts(comments, actor) {
  const receipts = new Map();
  const claims = new Map();
  const failedAttempts = new Map();
  for (const comment of comments) {
    if (comment.user?.id === actor.id) {
      for (const [, key, stage, login] of comment.body.matchAll(receiptPattern)) {
        if (!receipts.has(key)) receipts.set(key, {});
        const history = receipts.get(key);
        history[stage] ??= { login, comment };
        const [number, , attempt] = key.split(':');
        if (attempt.startsWith('failed-') && !failedAttempts.has(`${number}:${attempt}`)) {
          failedAttempts.set(`${number}:${attempt}`, key);
        }
      }
    } else if (comment.body.trim().startsWith('claim queue handoff ')) {
      const command = comment.body.trim();
      if (!claims.has(command)) claims.set(command, []);
      claims.get(command).push(comment);
    }
  }
  return { receipts, claims, failedAttempts };
}

function directory(maintainers, api) {
  const cache = new Map();
  return login => {
    if (typeof login !== 'string' || !loginPattern.test(login)) return;
    const key = login.toLowerCase();
    if (!cache.has(key)) {
      const { user, role_name, permission } = api(`${repo}/collaborators/${login}/permission`);
      const valid = user?.type === 'User' && typeof user.login === 'string' && equalLogin(user.login, login) &&
        maintainers.has(user.id) && (writeRoles.has(role_name) || writeRoles.has(permission));
      cache.set(key, valid ? user : null);
    }
    return cache.get(key);
  };
}

function claimCommand(key) {
  return `claim queue handoff #${key.replaceAll(':', ' ')}`;
}

function choose(candidates, comments, actor, authorized, today) {
  const { receipts, claims, failedAttempts } = readReceipts(comments, actor);
  const actions = [];
  for (const item of candidates) {
    if (item.event) {
      const observed = failedAttempts.get(`${item.pr.number}:failed-${item.event.id}`);
      if (observed && observed !== item.key) continue;
    }
    const { initial, escalate } = receipts.get(item.key) ?? {};
    if (escalate) continue;
    if (initial) {
      if (day(initial.comment.created_at) >= today) continue;
      if ((claims.get(claimCommand(item.key)) ?? []).some(c => c.id > initial.comment.id &&
        Number.isSafeInteger(c.user?.id) && authorized(c.user.login)?.id === c.user.id)) continue;
      const next = equalLogin(initial.login, policy.backup) ? policy.primary : policy.backup;
      const recipient = authorized(next);
      if (recipient && !equalLogin(recipient.login, initial.login)) actions.push({ ...item, stage: 'escalate', recipient });
    } else {
      const lead = item.pr.assignees.nodes.map(u => u.login).sort().find(login => authorized(login));
      const recipient = authorized(lead ?? policy.primary);
      if (recipient) actions.push({ ...item, stage: 'initial', recipient });
    }
  }
  return actions;
}

function commentBody(actions) {
  const title = 'Queue handoff requests';
  let bytes = Buffer.byteLength(title);
  let sent = 0;
  const groups = new Map();
  for (const action of actions) {
    const login = action.recipient.login;
    const group = groups.get(login);
    const task = action.event
      ? `Inspect the failed merge-group attempt (removed at ${action.event.createdAt}) and decide whether to fix it or retry manually.`
      : 'Verify the merge box and use the native merge queue if still eligible.';
    const lines = [
      `- #${action.pr.number} (${action.stage === 'initial' ? 'handoff' : 'escalation'}): ${task}`,
      `  Reply with \`${claimCommand(action.key)}\` to take responsibility.`,
      `<!-- pr-steward-handoff ${action.key} ${action.stage} ${login} -->`,
    ].join('\n');
    const size = Buffer.byteLength(lines) + (group ? 1 : Buffer.byteLength(`\n\n@${login}\n\n`));
    if (bytes + size > commentLimit) continue;
    if (group) group.push(lines);
    else groups.set(login, [lines]);
    bytes += size;
    sent++;
  }
  const body = [title, ...[...groups].map(([login, lines]) => `@${login}\n\n${lines.join('\n')}`)].join('\n\n');
  return { body, sent };
}

function handoff({ base, pulls }, refresh, maintainers, api = rest, now = () => new Date()) {
  const candidates = [...pulls.values()].map(pr => candidate(pr, base)).filter(Boolean);
  if (!candidates.length) return 0;
  requireComplete(!equalLogin(policy.primary, policy.backup) && maintainers.size > 0);
  const actor = api('user');
  requireComplete(actor.login === policy.sender && Number.isSafeInteger(actor.id));
  const comments = readChannel(api, actor);
  const authorized = directory(maintainers, api);
  const today = day(now().toISOString());
  const actions = choose(candidates, comments, actor, authorized, today);
  if (!actions.length) return 0;

  const current = refresh(actions.map(a => a.pr.number), base);
  const latestComments = readChannel(api, actor);
  const freshActions = choose(actions.flatMap(a => {
    const live = candidate(current.get(a.pr.number), base);
    return live?.key === a.key ? [live] : [];
  }), latestComments, actor, directory(maintainers, api), today);
  freshActions.sort((a, b) => Number(a.stage === 'initial') - Number(b.stage === 'initial') ||
    a.pr.number - b.pr.number);
  const { body, sent } = commentBody(freshActions);
  if (!sent || JSON.stringify(latestComments) !== JSON.stringify(readChannel(api, actor))) return 0;
  api(commentsRoute, '--method', 'POST', '-f', `body=${body}`);
  return sent;
}

module.exports = { handoff, queueEligible, supersededFailure };
