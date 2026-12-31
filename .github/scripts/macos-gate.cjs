// Decides whether `Cargo Test (macos)` runs for a pull_request or merge_group
// event. Fails closed: anything it cannot inspect runs macOS.

const PREFIXES = [
  'src/process/', 'src/git/', 'src/migrations/', 'src/containers/',
  'src/tmux/', 'src/acp/', 'src/daemon/', 'src/plugin/', 'src/update/',
  'src/session/config/container_config/',
  '.github/actions/rust-toolchain/',
];
// Compiled only for Linux, so macOS never builds it.
const LINUX_ONLY = ['src/process/linux.rs'];
// Existing macOS-only bodies can change without touching their cfg.
const EXACT = [
  // The CLI's group test reaches a Daemon over a Unix socket.
  'src/cli/group.rs',
  'src/hooks/dir_guard.rs',
  'src/cli/serve.rs', 'src/cli/update.rs', 'src/server/peer.rs', 'src/server/startup.rs',
  'src/status_hooks.rs',
  'src/session/storage.rs', 'src/session/deletion.rs', 'src/session/trash.rs',
  'src/session/purge_owners.rs', 'src/session/projects.rs',
  'src/server/api/sessions/file_edit.rs', 'src/session/anchored_fs.rs',
  'src/session/mod.rs', 'src/sound/playback.rs',
  'src/tui/clipboard.rs', 'src/util/open_url.rs',
  'src/session/config/container_config.rs',
  'src/session/instance/container.rs',
  'src/session/sandbox_store_reclaim.rs',
  'tests/integration/cli_read_daemon.rs', 'tests/integration/common/mod.rs',
  'tests/integration/migration_pipeline.rs', 'tests/integration/plugin_install.rs',
  'tests/integration/storage_concurrency.rs', 'tests/integration/update_command.rs',
  'build.rs', 'aoe-core/build.rs', 'build_linker.rs', 'rust-toolchain.toml',
];
// A PR lockfile bump runs post-merge; the queue still checks it.
const QUEUE_ONLY = ['Cargo.lock'];
// The compare API lists at most 300 files.
const FILE_LIMIT = 300;
// Verified free of Unix-only code. Every other file of the client crate,
// including new ones, runs macOS.
const CLIENT_PORTABLE = ['wire', 'error', 'values', 'time', 'suggestions', 'scope', 'runtime']
  .map(m => `aoe-daemon-client/src/${m}.rs`);
// A changed line like these means a portable module is no longer portable.
const NOT_PORTABLE = /\bcfg(?:_attr)?\s*!?\s*\((?!\s*test\s*\))|\bstd\s*::\s*os\b|\bstd\s*::\s*\{[^;]*\bos\b|\bstd\s*::\s*(?:\*|\{[^;]*(?<![\w:])\*)|\blibc\b/;
const CFG = /target_os\s*=\s*"macos"/;
const MACOS_CHECK = 'Cargo Test (macos)';

function sensitivePath(path, queue) {
  if (!path || LINUX_ONLY.includes(path)) return false;
  if (path.startsWith('aoe-daemon-client/')) return !CLIENT_PORTABLE.includes(path);
  return EXACT.includes(path) || (queue && QUEUE_ONLY.includes(path)) ||
    PREFIXES.some(p => path.startsWith(p));
}

// The first file that needs macOS, or undefined.
function sensitiveFile(files, queue) {
  return files.find(f =>
    sensitivePath(f.filename, queue) || sensitivePath(f.previous_filename, queue) ||
    // Only Rust and TOML hold the cfg; binaries have no patch.
    (!f.patch && [f.filename, f.previous_filename].some(n => /\.(rs|toml)$/.test(n))) ||
    f.patch?.split('\n').some(line =>
      /^[+-](?![+-]{2} )/.test(line) &&
      (CFG.test(line) || (CLIENT_PORTABLE.includes(f.filename) && NOT_PORTABLE.test(line)))));
}

// The first touched exempt module whose content at `ref` is no longer
// portable. Fails closed when the file cannot be read.
async function stalePortable(github, context, files, ref) {
  for (const f of files.filter(f => CLIENT_PORTABLE.includes(f.filename))) {
    try {
      const { data } = await github.rest.repos.getContent({ ...context.repo, path: f.filename, ref });
      if (NOT_PORTABLE.test(Buffer.from(data.content, 'base64').toString('utf8'))) return f;
    } catch {
      return f;
    }
  }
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

// Workflow edits can change what a green check means, and a truncated diff may hide them.
const mayTouchCi = files => files.length >= FILE_LIMIT ||
  files.some(f => [f.filename, f.previous_filename].some(n => n?.startsWith('.github/')));

// `untrusted` is 'true' if macos-runner.cjs found a fork or Dependabot PR in the
// group. Empty means none or not known.
module.exports = async function macosGate({ github, context, core, queueRef, untrusted }) {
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
    const passed = () => passedOnHead(github, context, current.head.sha);
    const skip = () => {
      core.notice(`macOS skipped: #${number} passed it on ${current.head.sha.slice(0, 7)}; runs post-merge on main.`);
      core.setOutput('run', 'false');
    };
    // An entry stacked behind others also holds their changes, so only the
    // first skips. Main still runs macOS after the merge.
    if (await aloneInQueue(github, context, queue) && await passed()) return skip();
    if (current.labels.some(l => l.name === 'ci-macos')) return run('ci-macos label');
    // A group with a fork or Dependabot PR must use GitHub's Macs. They are
    // scarce, and a job that gets none fails the merge, so a stacked entry skips too.
    if (untrusted === 'true' && !mayTouchCi(diff.files) && await passed().catch(() => false)) return skip();
  }
  if (diff.files.length >= FILE_LIMIT) return run('diff too large to inspect');
  const hit = sensitiveFile(diff.files, !pr);
  if (hit) return run(`${hit.filename} is macOS-sensitive`);
  const stale = await stalePortable(github, context, diff.files, pr ? pr.head.sha : queue.head_sha);
  if (stale) return run(`${stale.filename} is no longer portable`);
  core.notice('macOS skipped: runs post-merge on main. Add ci-macos and re-run this job to run it here.');
  core.setOutput('run', 'false');
};
