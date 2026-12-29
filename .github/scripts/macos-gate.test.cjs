const { test } = require('node:test');
const assert = require('node:assert/strict');
const gate = require('./macos-gate.cjs');
const pick = require('./macos-runner.cjs');

const queueRef = `refs/heads/gh-readonly-queue/main/pr-42-${'a'.repeat(40)}`;

async function decide({ event = 'pr', files = [], labels = [], aheadBy = 1, prChecks = [], checksHead = 'p'.repeat(40), checksFail = false, contents = {}, picked = {} } = {}) {
  const notices = [];
  let output;
  const payload = event === 'pr'
    ? { pull_request: { number: 42, base: { sha: 'pb' }, head: { sha: 'ph' } } }
    : { merge_group: { base_sha: 'b', base_ref: 'refs/heads/main', head_sha: 'h' } };
  const github = {
    rest: {
      pulls: {
        // The current head differs from the event's, as after a later push.
        get: async () => ({ data: { labels: labels.map(name => ({ name })), head: { sha: 'p'.repeat(40) } } }),
      },
      repos: {
        getContent: async ({ path, ref }) => {
          assert.equal(ref, event === 'pr' ? 'ph' : 'h');
          if (!(path in contents)) throw new Error('not found');
          return { data: { content: Buffer.from(contents[path]).toString('base64') } };
        },
        compareCommitsWithBasehead: async ({ basehead }) => {
          if (basehead === 'refs/heads/main...h') return { data: { ahead_by: aheadBy } };
          assert.equal(basehead, event === 'pr' ? 'pb...ph' : 'b...h');
          return { data: { files, ahead_by: 1 } };
        },
      },
      checks: {
        listForRef: async ({ ref, check_name }) => {
          assert.equal(ref, 'p'.repeat(40));
          assert.equal(check_name, 'Cargo Test (macos)');
          if (checksFail) throw new Error('502');
          return { data: { check_runs: (ref === checksHead ? prChecks : []).map(conclusion => ({ conclusion, app: { slug: 'github-actions' } })) } };
        },
      },
    },
  };
  const core = { notice: m => notices.push(m), setOutput: (k, v) => { output = v; } };
  await gate({ github, context: { repo: {}, payload }, core, queueRef: event === 'pr' ? '' : queueRef, ...picked });
  return { run: output, notice: notices.at(-1) };
}

test('path and cfg rules', async () => {
  const cases = [
    ['theme label edit in system.rs', [{ filename: 'src/server/api/system.rs', patch: '+label' }], 'false'],
    ['Linux-only process module', [{ filename: 'src/process/linux.rs', patch: '+x' }], 'false'],
    ['macOS process module', [{ filename: 'src/process/macos.rs', patch: '+x' }], 'true'],
    ['exact file', [{ filename: 'src/session/mod.rs', patch: '+x' }], 'true'],
    ['tmux module', [{ filename: 'src/tmux/vt.rs', patch: '+x' }], 'true'],
    ['ACP module', [{ filename: 'src/acp/client.rs', patch: '+x' }], 'true'],
    ['daemon module', [{ filename: 'src/daemon/mod.rs', patch: '+x' }], 'true'],
    ['plugin module', [{ filename: 'src/plugin/fetch.rs', patch: '+x' }], 'true'],
    ['update module', [{ filename: 'src/update/install.rs', patch: '+x' }], 'true'],
    ['update command', [{ filename: 'src/cli/update.rs', patch: '+x' }], 'true'],
    ['serve command', [{ filename: 'src/cli/serve.rs', patch: '+x' }], 'true'],
    ['peer server', [{ filename: 'src/server/peer.rs', patch: '+x' }], 'true'],
    ['server startup', [{ filename: 'src/server/startup.rs', patch: '+x' }], 'true'],
    ['status hooks', [{ filename: 'src/status_hooks.rs', patch: '+x' }], 'true'],
    ['CLI group Unix-socket test', [{ filename: 'src/cli/group.rs', patch: '+x' }], 'true'],
    ['session storage', [{ filename: 'src/session/storage.rs', patch: '+x' }], 'true'],
    ['session deletion', [{ filename: 'src/session/deletion.rs', patch: '+x' }], 'true'],
    ['session trash', [{ filename: 'src/session/trash.rs', patch: '+x' }], 'true'],
    ['purge owners', [{ filename: 'src/session/purge_owners.rs', patch: '+x' }], 'true'],
    ['session projects', [{ filename: 'src/session/projects.rs', patch: '+x' }], 'true'],
    ['daemon read tests', [{ filename: 'tests/integration/cli_read_daemon.rs', patch: '+x' }], 'true'],
    ['integration test helpers', [{ filename: 'tests/integration/common/mod.rs', patch: '+x' }], 'true'],
    ['migration pipeline tests', [{ filename: 'tests/integration/migration_pipeline.rs', patch: '+x' }], 'true'],
    ['plugin install tests', [{ filename: 'tests/integration/plugin_install.rs', patch: '+x' }], 'true'],
    ['storage concurrency tests', [{ filename: 'tests/integration/storage_concurrency.rs', patch: '+x' }], 'true'],
    ['update command tests', [{ filename: 'tests/integration/update_command.rs', patch: '+x' }], 'true'],
    ['shared link launcher body', [{ filename: 'src/util/open_url.rs', patch: '+x' }], 'true'],
    ['rename out of a sensitive path', [{ filename: 'src/a.rs', previous_filename: 'src/git/a.rs', patch: '+x' }], 'true'],
    ['added macOS cfg', [{ filename: 'src/a.rs', patch: '@@\n+#[cfg(target_os = "macos")]' }], 'true'],
    ['cfg only in context', [{ filename: 'src/a.rs', patch: '@@\n #[cfg(target_os = "macos")]\n+x' }], 'false'],
    ['Rust file without a patch', [{ filename: 'src/big.rs' }], 'true'],
    ['Rust file renamed to a non-Rust name without a patch', [{ filename: 'docs/a.md', previous_filename: 'src/a.rs' }], 'true'],
    ['daemon client Unix transport', [{ filename: 'aoe-daemon-client/src/transport.rs', patch: '+x' }], 'true'],
    ['daemon client peer fixture', [{ filename: 'aoe-daemon-client/src/tests.rs', patch: '+x' }], 'true'],
    ['daemon client Unix clients', [{ filename: 'aoe-daemon-client/src/lib.rs', patch: '+x' }], 'true'],
    ['daemon client build script', [{ filename: 'aoe-daemon-client/build.rs', patch: '+x' }], 'true'],
    ['portable daemon client wire types', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '+x' }], 'false'],
    ['portable daemon client errors', [{ filename: 'aoe-daemon-client/src/error.rs', patch: '+x' }], 'false'],
    ['daemon client body-only edit', [{ filename: 'aoe-daemon-client/src/transport.rs', patch: '@@\n+x' }], 'true'],
    ['daemon client multiline unix attribute', [{ filename: 'aoe-daemon-client/src/lib.rs', patch: '@@\n+#[cfg(\n+    unix\n+)]' }], 'true'],
    ['new daemon client module', [{ filename: 'aoe-daemon-client/src/new.rs', patch: '+x' }], 'true'],
    ['daemon client manifest and build script', [{ filename: 'aoe-daemon-client/Cargo.toml', patch: '+x' }, { filename: 'aoe-daemon-client/build.rs', patch: '+x' }], 'true'],
    ['cfg(unix) outside the client crate', [{ filename: 'src/a.rs', patch: '@@\n+#[cfg(unix)]' }], 'false'],
    ['cfg(unix) added to a portable module', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+#[cfg(unix)]' }], 'true'],
    ['std::os import added to a portable module', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::os::linux::fs::MetadataExt;' }], 'true'],
    ['multiline cfg added to a portable module', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+#[cfg(\n+    unix\n+)]' }], 'true'],
    ['spaced cfg added to a portable module', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+#[cfg (unix)]' }], 'true'],
    ['grouped std::os import in a patch', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::{io, os::unix::fs::PermissionsExt};' }], 'true'],
    ['bare os item in a grouped import', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::{fs, os};' }], 'true'],
    ['aliased os item in a grouped import', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::{fs, os as o};' }], 'true'],
    ['std root glob in a patch', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::*;' }], 'true'],
    ['glob in a std group in a patch', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::{fmt, *};' }], 'true'],
    ['submodule glob in a patch', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+use std::io::*;' }], 'false'],
    ['cfg(test) added to a portable module', [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+#[cfg(test)]' }], 'false'],
    ['PR lockfile bump', [{ filename: 'Cargo.lock', patch: '+x' }], 'false'],
  ];
  const clean = { 'aoe-daemon-client/src/wire.rs': '#[cfg(test)]\nmod tests {}\n', 'aoe-daemon-client/src/error.rs': '' };
  for (const [name, files, run] of cases) {
    assert.equal((await decide({ files, contents: clean })).run, run, name);
  }
});

test('the label forces macOS', async () => {
  assert.equal((await decide({ labels: ['ci-macos'] })).notice, 'macOS runs: ci-macos label');
});

test('a PR diff the compare API truncates runs macOS', async () => {
  const files = Array.from({ length: 299 }, (_, i) => ({ filename: `web/${i}.ts`, patch: '+x' }));
  assert.equal((await decide({ files })).run, 'false');
  const big = [...files, { filename: 'web/last.ts', patch: '+x' }];
  assert.equal((await decide({ files: big })).notice, 'macOS runs: diff too large to inspect');
});

test('the queue checks the lockfile and fails closed on a large group', async () => {
  const lock = [{ filename: 'Cargo.lock', patch: '+x' }];
  assert.equal((await decide({ event: 'queue', files: lock })).run, 'true');
  const big = Array.from({ length: 300 }, (_, i) => ({ filename: `web/${i}.ts`, patch: '+x' }));
  assert.equal((await decide({ event: 'queue', files: big })).notice, 'macOS runs: diff too large to inspect');
  assert.equal((await decide({ event: 'queue', files: [{ filename: 'web/a.ts', patch: '+x' }] })).run, 'false');
});

test('the queue skips macOS only for a lone PR that passed it', async () => {
  const sensitive = [{ filename: 'src/git/a.rs', patch: '+x' }];
  const cases = [
    ['passed on the PR', { prChecks: ['success'] }, 'false'],
    ['passed, with the label', { prChecks: ['success'], labels: ['ci-macos'] }, 'false'],
    ['skipped on the PR', { prChecks: ['skipped'] }, 'true'],
    ['latest PR attempt failed', { prChecks: ['success', 'failure'] }, 'true'],
    ['no PR check', {}, 'true'],
    ['queued behind another entry', { prChecks: ['success'], aheadBy: 2 }, 'true'],
  ];
  for (const [name, opts, run] of cases) {
    assert.equal((await decide({ event: 'queue', files: sensitive, ...opts })).run, run, name);
  }
});

test('an entry in a group with a fork PR does not repeat a macOS test its PR passed', async () => {
  const sensitive = { filename: 'src/git/a.rs', patch: '+x' };
  const many = Array.from({ length: 299 }, (_, i) => ({ filename: `web/${i}.ts`, patch: '+x' }));
  const cases = [
    ['green', {}, 'false'],
    ['green, with the label', { labels: ['ci-macos'] }, 'true'],
    ['red', { prChecks: ['failure'] }, 'true'],
    ['skipped', { prChecks: ['skipped'] }, 'true'],
    ['missing', { prChecks: [] }, 'true'],
    ['still running', { prChecks: [null] }, 'true'],
    ['green on an older head', { checksHead: 'o'.repeat(40) }, 'true'],
    ['changes .github', { files: [sensitive, { filename: '.github/workflows/tests.yml', patch: '+x' }] }, 'true'],
    ['moves a file out of .github', { files: [sensitive, { filename: 'a.cjs', previous_filename: '.github/scripts/a.cjs', patch: '+x' }] }, 'true'],
    ['diff too large to inspect', { files: [sensitive, ...many] }, 'true'],
    ['failing request', { checksFail: true }, 'true'],
    ['failing request, nothing macOS-sensitive', { checksFail: true, files: [{ filename: 'web/a.ts', patch: '+x' }] }, 'false'],
    ['group on the mini', { picked: { runner: 'aoe-mini' } }, 'true'],
    ['mini switched off', { picked: { runner: '', untrusted: '' } }, 'true'],
  ];
  for (const [name, opts, run] of cases) {
    const got = await decide({ event: 'queue', files: [sensitive], aheadBy: 3, prChecks: ['success'], picked: { runner: 'macos-latest', untrusted: 'true' }, ...opts });
    assert.equal(got.run, run, name);
  }
  assert.equal((await decide({ files: [sensitive], prChecks: ['success'], picked: { untrusted: 'true' } })).run, 'true', 'a PR run');
});

test('only a known fork or Dependabot PR lets a stacked entry skip, not a failed lookup', async () => {
  const queue = nodes => async () => ({ repository: { mergeQueue: { entries: { totalCount: nodes.length, nodes } } } });
  const cases = [
    ['lookup fails', { graphql: async () => { throw new Error('502'); } }, 'true'],
    ['group not listed', { graphql: queue([]) }, 'true'],
    ['queued by Dependabot', { actor: 'dependabot[bot]' }, 'false'],
  ];
  for (const [name, { graphql, actor = 'dev' }, run] of cases) {
    const picked = {};
    await pick({
      github: { graphql },
      context: { repo: {}, actor, payload: { merge_group: { base_ref: 'refs/heads/main', head_sha: 'h' } } },
      core: { notice() {}, warning() {}, setOutput: (k, v) => { picked[k] = v; } },
    });
    assert.equal(picked.runner, 'macos-latest', name);
    const files = [{ filename: 'src/git/a.rs', patch: '+x' }];
    assert.equal((await decide({ event: 'queue', files, aheadBy: 3, prChecks: ['success'], picked })).run, run, name);
  }
});

test('an exempt module is read at the tested head', async () => {
  const wire = [{ filename: 'aoe-daemon-client/src/wire.rs', patch: '@@\n+x' }];
  const path = 'aoe-daemon-client/src/wire.rs';
  const cases = [
    ['body-only edit in a module that already has a Unix cfg', { [path]: '#[cfg(unix)]\nfn f() {}\n' }, 'true'],
    ['body-only edit in a module that already imports std::os', { [path]: 'use std::os::linux::fs::MetadataExt;\n' }, 'true'],
    ['body-only edit in a clean module', { [path]: '#[cfg(test)]\nmod tests {}\n' }, 'false'],
    ['body-only edit below a grouped os import', { [path]: 'use std::{\n    io,\n    os::unix::fs::PermissionsExt,\n};\n' }, 'true'],
    ['body-only edit below a bare os group item', { [path]: 'use std::{\n    fs,\n    os,\n};\n' }, 'true'],
    ['body-only edit below a std root glob', { [path]: 'use std::*;\n' }, 'true'],
    ['clean grouped std import', { [path]: 'use std::{fmt, io};\n' }, 'false'],
    ['unreadable module', {}, 'true'],
  ];
  for (const event of ['pr', 'queue']) {
    for (const [name, contents, run] of cases) {
      assert.equal((await decide({ event, files: wire, contents })).run, run, `${event}: ${name}`);
    }
  }
});
