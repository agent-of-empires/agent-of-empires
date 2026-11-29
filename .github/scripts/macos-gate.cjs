// Decides whether `Cargo Test (macos)` runs for a pull_request or merge_group
// event. Fails closed: anything it cannot inspect runs macOS.

const PREFIXES = [
  'src/process/', 'src/git/', 'src/migrations/', 'src/containers/',
  'src/session/config/container_config/',
  '.github/actions/rust-toolchain/',
];
// Compiled only for Linux, so macOS never builds it.
const LINUX_ONLY = ['src/process/linux.rs'];
// Existing macOS-only bodies can change without touching their cfg.
const EXACT = [
  'src/hooks/dir_guard.rs',
  'src/server/api/sessions/file_edit.rs', 'src/session/anchored_fs.rs',
  'src/session/mod.rs', 'src/sound/playback.rs',
  'src/tui/clipboard.rs', 'src/tui/open_url.rs',
  'src/session/config/container_config.rs',
  'src/session/instance/container.rs',
  'src/session/sandbox_store_reclaim.rs',
  'build.rs', 'rust-toolchain.toml',
  // Unix socket transport, its clients and peer fixtures; the other client
  // modules are portable data types.
  'aoe-daemon-client/Cargo.toml', 'aoe-daemon-client/build.rs',
  'aoe-daemon-client/src/endpoint.rs',
  'aoe-daemon-client/src/lib.rs', 'aoe-daemon-client/src/tests.rs',
  'aoe-daemon-client/src/transport.rs', 'aoe-daemon-client/src/transport_tests.rs',
];
// A PR lockfile bump runs post-merge; the queue still checks it.
const QUEUE_ONLY = ['Cargo.lock'];
// The compare API lists at most 300 files.
const FILE_LIMIT = 300;
const CFG = /target_os\s*=\s*"macos"/;
// Unix-gated code in the otherwise portable client crate also builds on macOS.
const CLIENT_UNIX_CFG = /\bcfg(?:_attr)?!?\(.*\bunix\b/;
const MACOS_CHECK = 'Cargo Test (macos)';

function sensitivePath(path, queue) {
  if (!path || LINUX_ONLY.includes(path)) return false;
  return EXACT.includes(path) || (queue && QUEUE_ONLY.includes(path)) ||
    PREFIXES.some(p => path.startsWith(p));
}

// The first file that needs macOS, or undefined.
function sensitiveFile(files, queue) {
  return files.find(f =>
    sensitivePath(f.filename, queue) || sensitivePath(f.previous_filename, queue) ||
    // Only Rust and TOML hold the cfg; binaries have no patch.
    (!f.patch && /\.(rs|toml)$/.test(f.filename)) ||
    f.patch?.split('\n').some(line =>
      /^[+-](?![+-]{2} )/.test(line) &&
      (CFG.test(line) ||
        (f.filename.startsWith('aoe-daemon-client/') && CLIENT_UNIX_CFG.test(line)))));
}

// Whether the entry sits directly on its target branch. Each entry's base_sha
// is the entry ahead of it, so diff against the branch instead.
async function aloneInQueue(github, context, queue) {
  const { data } = await github.rest.repos.compareCommitsWithBasehead({
    ...context.repo, basehead: `${queue.base_ref}...${queue.head_sha}`,
  });
  return data.ahead_by === 1;
}

// Whether the PR's own run already passed macOS on this head.
async function passedOnHead(github, context, sha) {
  const { data } = await github.rest.checks.listForRef({
    ...context.repo, ref: sha, check_name: MACOS_CHECK, filter: 'latest',
  });
  const runs = data.check_runs.filter(r => r.app?.slug === 'github-actions');
  return runs.length > 0 && runs.every(r => r.conclusion === 'success');
}

module.exports = async function macosGate({ github, context, core, queueRef }) {
  const run = reason => { core.notice(`macOS runs: ${reason}`); core.setOutput('run', 'true'); };
  const pr = context.payload.pull_request;
  const queue = context.payload.merge_group;
  // refs/heads/gh-readonly-queue/<base>/pr-<number>-<base sha>
  const number = pr?.number ?? Number(/\/pr-(\d+)-[0-9a-f]+$/.exec(queueRef)?.[1]);
  if (!number) return run(`no PR number in ${queueRef}`);
  const { data: current } = await github.rest.pulls.get({ ...context.repo, pull_number: number });

  // The event's own revisions, so a re-run classifies the commit it tests. In
  // the queue, base_sha is the entry ahead of this one, so this lists only this PR.
  const { data: diff } = await github.rest.repos.compareCommitsWithBasehead({
    ...context.repo,
    basehead: pr ? `${pr.base.sha}...${pr.head.sha}` : `${queue.base_sha}...${queue.head_sha}`,
  });
  if (pr) {
    if (current.labels.some(l => l.name === 'ci-macos')) return run('ci-macos label');
  } else {
    // An entry stacked behind others also holds their changes, so only the
    // first skips. Main still runs macOS after the merge.
    if (await aloneInQueue(github, context, queue) &&
        await passedOnHead(github, context, current.head.sha)) {
      core.notice(`macOS skipped: #${number} passed it on ${current.head.sha.slice(0, 7)}; runs post-merge on main.`);
      return core.setOutput('run', 'false');
    }
    if (current.labels.some(l => l.name === 'ci-macos')) return run('ci-macos label');
  }
  if (diff.files.length >= FILE_LIMIT) return run('diff too large to inspect');
  const hit = sensitiveFile(diff.files, !pr);
  if (hit) return run(`${hit.filename} is macOS-sensitive`);
  core.notice('macOS skipped: runs post-merge on main. Add ci-macos and re-run this job to run it here.');
  core.setOutput('run', 'false');
};
