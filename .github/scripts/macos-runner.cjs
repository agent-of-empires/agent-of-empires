// Picks the runner for a merge_group run of `Cargo Test (macos)`: `aoe-mini`
// only when every PR in the group is a same-repo, non-Dependabot PR. A group
// commit holds every entry ahead of it, so all of them are checked. Anything
// it cannot establish falls back to `macos-latest`. The output `untrusted` is set
// only when a fork or Dependabot PR is known to be the reason.

const QUERY = `query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) {
    mergeQueue(branch: $branch) {
      entries(first: 100) {
        totalCount
        nodes {
          headCommit { oid }
          baseCommit { oid }
          pullRequest { number isCrossRepository headRefName author { login } }
        }
      }
    }
  }
}`;

const isDependabot = pr =>
  ['dependabot', 'dependabot[bot]'].includes(pr.author?.login) || pr.headRefName.startsWith('dependabot/');

module.exports = async function macosRunner({ github, context, core }) {
  const hosted = (reason, log = core.notice) => {
    log(`macOS on macos-latest: ${reason}`);
    core.setOutput('runner', 'macos-latest');
  };
  const untrusted = reason => { core.setOutput('untrusted', 'true'); hosted(reason); };
  try {
    const group = context.payload.merge_group;
    if (!group) return hosted('no merge_group payload', core.warning);
    if (context.actor === 'dependabot[bot]') return untrusted('queued by Dependabot');
    const branch = group.base_ref.replace(/^refs\/heads\//, '');
    const { repository } = await github.graphql(QUERY, {
      owner: context.repo.owner, name: context.repo.repo, branch,
    });
    const entries = repository?.mergeQueue?.entries;
    if (!entries || entries.totalCount > entries.nodes.length) {
      return hosted('merge queue entries unavailable or truncated', core.warning);
    }
    const byHead = new Map(entries.nodes.filter(e => e.headCommit).map(e => [e.headCommit.oid, e]));

    // Walk from this group's head through the entries ahead of it.
    const chain = [];
    let sha = group.head_sha;
    while (byHead.has(sha) && chain.length < entries.nodes.length) {
      const entry = byHead.get(sha);
      chain.push(entry);
      sha = entry.baseCommit?.oid;
    }
    if (chain.length === 0 || !sha) return hosted('group not found in the merge queue', core.warning);

    // The walk must end on the target branch and cover every commit in the group.
    const { data: base } = await github.rest.repos.compareCommitsWithBasehead({
      ...context.repo, basehead: `${sha}...${branch}`,
    });
    const { data: head } = await github.rest.repos.compareCommitsWithBasehead({
      ...context.repo, basehead: `${branch}...${group.head_sha}`,
    });
    if (!['identical', 'ahead'].includes(base.status) || head.ahead_by !== chain.length) {
      return hosted('queue entries do not match the group commit', core.warning);
    }

    for (const { pullRequest: pr } of chain) {
      if (!pr) return hosted('an entry has no pull request', core.warning);
      if (pr.isCrossRepository) return untrusted(`#${pr.number} is from a fork`);
      if (isDependabot(pr)) return untrusted(`#${pr.number} is a Dependabot PR`);
    }
    core.notice(`macOS on aoe-mini: ${chain.map(e => `#${e.pullRequest.number}`).join(', ')} are same-repo PRs`);
    core.setOutput('runner', 'aoe-mini');
  } catch (err) {
    hosted(`lookup failed: ${err.message}`, core.warning);
  }
};
