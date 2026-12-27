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

function removalReason(reason) {
  const key = reason?.trim().toLowerCase().replace(/[\s-]+/g, '_');
  if (key === 'ci_failed') return 'failed_checks';
  return /^[a-z_]+$/.test(key ?? '') ? key : 'unknown';
}

function removalRenewal(pr) {
  const [event] = pr.queueEvents.nodes;
  if (event?.__typename !== 'RemovedFromMergeQueueEvent' || removalReason(event.reason) === 'merged') return;
  const changed = pr.latestHeadChange?.nodes[0];
  if (/^[\w-]+$/.test(changed?.id ?? '') && changed.createdAt > event.createdAt) return changed.id;
  let earlier;
  let approvedCurrent = false;
  for (const review of pr.currentApprovals.nodes) {
    if (!review.authorCanPushToRepository || !review.commit) continue;
    if (review.submittedAt <= event.createdAt && (!earlier || review.submittedAt > earlier.submittedAt)) earlier = review;
    if (review.state === 'APPROVED' && review.submittedAt > event.createdAt &&
        review.commit.oid === pr.headRefOid) approvedCurrent = true;
  }
  if (approvedCurrent && earlier && earlier.commit.oid !== pr.headRefOid) return 'review';
}

function queueEligible(pr) {
  return pr.mergeable === 'MERGEABLE' &&
    (pr.mergeStateStatus === 'CLEAN' || pr.mergeStateStatus === 'UNSTABLE' && pr.requiredChecksPass === true);
}

function candidate(pr, base, includeBlocked = false) {
  if (pr.state !== 'OPEN' || pr.isDraft || pr.baseRefName !== base || pr.mergeQueueEntry || pr.reviewDecision !== 'APPROVED') return;
  const [event] = pr.queueEvents.nodes;
  if (event?.__typename === 'RemovedFromMergeQueueEvent' && removalReason(event.reason) !== 'merged') {
    requireComplete(typeof event.id === 'string' && /^[\w-]+$/.test(event.id));
    const renewed = removalRenewal(pr);
    if ((renewed || removalReason(event.reason) !== 'failed_checks') && !pr.autoMergeRequest) {
      const blocked = !queueEligible(pr);
      if (includeBlocked || !blocked) return {
        key: `${pr.number}:${pr.headRefOid}:ready-after-${event.id}-${renewed ?? 'verify'}`, pr, prior: event, blocked,
      };
    }
    if (!renewed && removalReason(event.reason) === 'failed_checks') {
      return { key: `${pr.number}:${pr.headRefOid}:failed-${event.id}`, pr, event };
    }
  }
  if (!event && !pr.autoMergeRequest) {
    const blocked = !queueEligible(pr);
    if (includeBlocked || !blocked) return { key: `${pr.number}:${pr.headRefOid}:ready`, pr, blocked };
  }
}

function readChannel(api, actor) {
  const issue = api(issueRoute);
  requireComplete(issue.number === policy.digestIssue && issue.title === 'Maintainer digest' &&
    issue.user?.id === actor.id && Number.isSafeInteger(issue.comments));
  if (issue.state === 'closed') return null;
  requireComplete(issue.state === 'open');
  const comments = [];
  const size = 20;
  for (let page = 1; ; page++) {
    const entries = api(`${commentsRoute}?per_page=${size}&page=${page}`);
    requireComplete(Array.isArray(entries) && entries.length <= size);
    comments.push(...entries);
    requireComplete(comments.length <= issue.comments);
    if (entries.length < size || comments.length === issue.comments) break;
  }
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

function httpStatus(error) {
  return /\bHTTP (\d{3})\b/.exec(String(error.stderr ?? error.message))?.[1];
}

function directory(maintainers, api) {
  const cache = new Map();
  return (login, id) => {
    if (typeof login !== 'string' || !loginPattern.test(login) ||
        (id !== undefined && !maintainers.has(id))) return;
    const key = login.toLowerCase();
    if (!cache.has(key)) {
      try {
        const { user, role_name, permission } = api(`${repo}/collaborators/${login}/permission`);
        const valid = user?.type === 'User' && typeof user.login === 'string' && equalLogin(user.login, login) &&
          maintainers.has(user.id) && (writeRoles.has(role_name) || writeRoles.has(permission));
        cache.set(key, valid ? user : null);
      } catch (error) {
        if (httpStatus(error) !== '404') throw error;
        cache.set(key, null);
      }
    }
    const user = cache.get(key);
    return id === undefined || user?.id === id ? user : null;
  };
}

function claimCommand(key) {
  return `claim queue handoff #${key.replaceAll(':', ' ')}`;
}

function choose(candidates, comments, actor, authorized, today) {
  const { receipts, claims, failedAttempts } = readReceipts(comments, actor);
  const actions = [];
  const accepted = new Map();
  for (const item of candidates) {
    if (item.event) {
      const observed = failedAttempts.get(`${item.pr.number}:failed-${item.event.id}`);
      if (observed && observed !== item.key) continue;
    }
    const { initial, escalate } = receipts.get(item.key) ?? {};
    if (initial) {
      const claim = (claims.get(claimCommand(item.key)) ?? []).find(c => c.id > initial.comment.id &&
        Number.isSafeInteger(c.user?.id) && authorized(c.user.login, c.user.id));
      if (claim) {
        accepted.set(item.pr.number, claim.user.login);
        continue;
      }
      if (item.blocked || escalate || day(initial.comment.created_at) >= today) continue;
      const next = equalLogin(initial.login, policy.backup) ? policy.primary : policy.backup;
      const recipient = authorized(next);
      if (recipient && !equalLogin(recipient.login, initial.login)) actions.push({ ...item, stage: 'escalate', recipient });
    } else {
      if (item.blocked) continue;
      const lead = item.pr.assignees.nodes.find(u => authorized(u.login, u.databaseId));
      const recipient = lead ? authorized(lead.login, lead.databaseId) : authorized(policy.primary);
      if (!escalate && recipient) actions.push({ ...item, stage: 'initial', recipient });
    }
  }
  return { actions, accepted };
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
      ? `Inspect the failed merge-group attempt (removed at ${action.event.createdAt}). If you confirm it applies to the current head, decide whether to fix the failure or retry manually. Otherwise, keep the attempt open for diagnosis.`
      : action.prior
        ? 'Check whether the prior queue removal still applies, then verify the current merge box and use the native merge queue if still eligible.'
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
  const result = { sent: 0, accepted: new Map() };
  const candidates = [...pulls.values()].map(pr => candidate(pr, base, true)).filter(Boolean);
  if (!candidates.length) return result;
  requireComplete(!equalLogin(policy.primary, policy.backup) && maintainers.size > 0);
  const actor = api('user');
  requireComplete(actor.login === policy.sender && Number.isSafeInteger(actor.id));
  const comments = readChannel(api, actor);
  if (!comments) return result;
  const today = day(now().toISOString());
  const { actions, accepted } = choose(candidates, comments, actor, directory(maintainers, api), today);
  result.accepted = accepted;
  if (!actions.length) return result;

  const numbers = actions.map(a => a.pr.number);
  const current = refresh(numbers, base);
  const latestComments = readChannel(api, actor);
  if (!latestComments) return result;
  const fresh = choose(actions.flatMap(a => {
    const live = candidate(current.get(a.pr.number), base, true);
    return live?.key === a.key ? [live] : [];
  }), latestComments, actor, directory(maintainers, api), today);
  for (const [number, login] of fresh.accepted) accepted.set(number, login);
  if (!fresh.actions.length || JSON.stringify(latestComments) !== JSON.stringify(readChannel(api, actor))) return result;

  const final = refresh(fresh.actions.map(a => a.pr.number), base);
  const finalComments = readChannel(api, actor);
  if (!finalComments) return result;
  const verified = choose(fresh.actions.flatMap(a => {
    const live = candidate(final.get(a.pr.number), base, true);
    return live?.key === a.key ? [live] : [];
  }), finalComments, actor, directory(maintainers, api), today);
  for (const [number, login] of verified.accepted) accepted.set(number, login);
  const send = verified.actions.filter(action => fresh.actions.some(old => old.key === action.key &&
    old.stage === action.stage && old.recipient.id === action.recipient.id));
  send.sort((a, b) => Number(a.stage === 'initial') - Number(b.stage === 'initial') || a.pr.number - b.pr.number);
  const { body, sent } = commentBody(send);
  if (sent) {
    try {
      api(commentsRoute, '--method', 'POST', '-f', `body=${body}`);
      result.sent = sent;
    } catch (error) {
      // Any other failure, such as a timeout, can come after GitHub took the comment.
      result[httpStatus(error) === '403' ? 'denied' : 'unconfirmed'] = true;
    }
  }
  return result;
}

module.exports = { handoff, queueEligible, removalReason, removalRenewal };
