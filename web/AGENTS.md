# Web Dashboard Guidelines

> `CLAUDE.md` links to this file. Root rules remain in `../AGENTS.md`.

## Commands

```sh
cargo build --features web
cargo xtask dev
cd web
npm run format:check
npm run lint
npx tsc -b
npm run typecheck:tests
```

`cargo xtask dev` runs the debug server on 8081 and Vite on 5173. A build
without `--features web` needs no JavaScript tooling. Use `npm run format` to fix oxfmt output;
Prettier is not used.

The lint command checks Rust environment reads against the live fixture's
isolation contract using `scripts/check-env-isolation.mjs`. The source-inventory
test in `isolatedEnv.test.ts` invokes the same guard with a 30-second budget;
the remaining Vitest cases exercise actual hostile-value isolation.

## Where state lives

The Daemon owns persistent state; see "Daemon and Clients" in `../AGENTS.md`.

- A preference, or anything that should survive a reload or follow the user
  to another browser, is a Daemon setting (`#[setting(web_only)]` for one only
  the dashboard reads; see `docs/development/adding-settings.md`) or an
  `app_state` field for bookkeeping such as "already shown". Read it from
  `/api/settings` and write it through the settings API or a dedicated
  endpoint.
- `localStorage` is for per-browser view state (sizes, scroll, a folded
  section, a draft) and caches of Daemon state. Comment why where the key is
  defined. Do not add preferences to the `aoe-web-settings` blob or the
  `webUiSync.ts` mirror.
- The one preference that belongs to the device rather than the user is the
  default surface (`surfacePreference.ts`, ADR 0009): the point of it is one
  browser on cards while another stays on the terminal for the same Session,
  which a Daemon setting cannot express.
- Remove per-Session keys when the Session is gone (`useOrphanSweep`).

## Tests

- Vitest with RTL and MSW: component logic and request payloads.
- Mocked Playwright: browser-only behavior such as focus, keyboard, drag and
  drop, touch, and viewports.
- Live Playwright: backend persistence, auth, sessions, tmux, git, read-only
  behavior, and structured-view round trips.

Vitest runs each file in a fresh VM context, but files share their worker's
process: restore anything you change on a host object such as `AbortSignal` or
`process.env`. A file that needs what a VM context lacks, such as replacing
`window.location` ("Cannot redefine property"), goes in `forkTests` in
`vite.config.ts`.

Run `npm run test:unit` for Vitest,
`npx playwright test --config=playwright.config.ts` for mocked browser tests,
and `npx playwright test --config=playwright.live.config.ts` for live tests.
Live tests use `tests/helpers/aoeServe.ts`, which gives each test an isolated
home, tmux socket, and port. Use its existing fixtures instead of launching a
shared server.
For a flaky web test, see [debugging CI flakes](../docs/development/debugging-ci-flakes.md#web-tests).
Async React race tests must await request start and the relevant commits.
Timer counts do not prove completion; `act` may close the race being exercised.

[When a test is worth having](../AGENTS.md#when-a-test-is-worth-having) applies
here too. `tests/coverage-matrix.json` has one entry per feature, not per
change: edit it for a new feature, a new component file, or a spec file or
listed path (Rust ones too) that moves or goes away.
