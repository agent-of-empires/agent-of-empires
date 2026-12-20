# Debugging CI flakes

A flaky test leaves only its failing run as evidence, and a plain rerun usually passes. Gather more from the failing run itself.

## Rerun with debug logging

In the GitHub Actions run, use **Re-run jobs, Enable debug logging**. The test jobs then set `RUST_BACKTRACE=full`, print each Rust failure immediately, record a Playwright trace for every test with `DEBUG=pw:api` logging, run Vitest with the verbose reporter and console traces, and, in the live Playwright job only, keep the server's output (`.github/actions/debug-rerun`). A normal run records no extra data except a mocked Playwright trace on a retry.

## A test that hangs

nextest ends a test after 5 minutes and reports it as `TIMEOUT` (`.config/nextest.toml`). Tests that CI runs with plain `cargo test` have only the job's own limit.

## Print state when a test fails

A unit test under `src/` that touches processes, ports or timing should hold a `test_diag` guard (`src/test_diag.rs`). Integration tests under `tests/` cannot use it; put their state in the assertion message instead.

```rust
let _diag = crate::test_diag::on_panic("what this test checks", || {
    format!("rows: {:?}", read_rows())
});
```

If the test panics, the run prints the machine load, the busiest processes and the TCP listeners, followed by whatever the closure returns. It is always on, because a rerun often does not hit the flake again. Declare the guard after the values the closure borrows so it drops first.

## Reproduce locally

Run the test many times under CPU load before and after a fix, and put both counts in the PR:

```sh
cargo nextest run -E 'test(=path::to::test)' --stress-count 100
```

The flakes seen so far fail only on the self-hosted macOS runner, so a passing Linux run does not show a test is fixed.

## Web tests

- A failed Playwright test keeps a screenshot and a trace (mocked: from its retry; live: always) in the uploaded `playwright-report` or `playwright-live-report` artifact. Open the trace with `npx playwright show-trace <trace.zip>`.
- In a debug rerun, a failed live test also attaches the `aoe serve` output as `serve.log`.
- Repeat a Playwright test to reproduce a flake: `npx playwright test --repeat-each 50 <file> -g "<title>"`.
- Repeat a Vitest test with `npx vitest run <file> -t "<title>" --retry 0`, in a loop under load.
