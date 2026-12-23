# brokkr check: what makes it fast, and what keeps it fast

This page records how `brokkr check` spends its wall time in this workspace,
why `brokkr.toml` configures the test profile and sweeps as it does, and the
rules that prevent test wall time from growing back. The sweeps themselves
and their coverage live in `AGENTS.md`; `brokkr man sweeps` and
`brokkr man test-lanes` are the authority on the tool.

## Measurements

Warm runs on one host (`plantasjen`), recorded from `brokkr check-history`
and `brokkr check --timings` on 2026-12-03:

| Metric | Before | After |
|---|---|---|
| Warm `brokkr check` | 2m09s | 17.2s |
| Test phase | 1m58s | 13.7s |
| Clippy phase | 2.6s | 2.5s |
| Test executions | 22603 | 22603 |
| Slowest test | 5.002s | 0.88s |

The warm check is almost entirely the test phase. Compilation only matters
after an edit, and this workspace has no build scripts (`build.rs`), so
nothing rebuilds on a no-edit run.

Re-measure with `brokkr check --timings` on a warm tree and compare against
`brokkr check-history`. `scripts/timing_by_sweep.py` sums a saved
`--timings` output by sweep and lists every test at or above 1s.

## Where the time went

Two causes accounted for the pre-fix wall time, both in the test phase.

**Tests waiting out real budgets.** Five tests each ran for 5.002s in both
the `workspace` and `install-shape` sweeps, accounting for half of all test
time. None of them tested a timeout. Each left a handle or peer alive that
teardown waited on, so the teardown budget expired instead:

- Three `bifrost-sync` reattach tests kept a `WriterHandle` across `detach`,
  holding the ack writer's request channel open until `detach_timeout`.
- An IMAP driver test kept the connection handle alive, so the driver never
  exited and `finish_or_abort` waited for `LOGOUT_DRAIN_TIMEOUT`.
- An IMAP search test's scripted server never answered `LOGOUT`, so the
  driver drain waited for `LOGOUT_DRAIN_TIMEOUT`.

**Serial execution.** With no test profile, brokkr runs every plain libtest
lane with `--test-threads=1`, so all 22603 test executions ran one at a time.

## The configuration

`[test] default_profile = "edit"` in `brokkr.toml` names every `[[check]]`
entry and sets `test_threads = 0`, so tests run concurrently inside each
test binary. Binaries within a sweep, and sweeps themselves, still run one
after another.

`parallel` lanes, which also run binaries concurrently, are not used. A
`parallel` lane has no doctest pass of its own. Pairing it with a `doc_only`
entry runs `cargo test --doc`, which overrides a manifest's `doctest = false`
and makes brokkr refuse forwarded target selectors such as
`brokkr check -p bifrost-net -- --test auth_single_flight`. A
`certifies = "complete"` default profile derives exact doctest carriers but
refuses `-p` and forwarded test arguments. Plain lanes keep doctests inline
under `[test] doctests = true`, honouring each manifest, and keep both
commands working. Revisit this if the serial tail across binaries becomes
the dominant cost by measuring each sweep's wall time against its slowest
binary.

Entries that select different packages with each package's own features fold
into one `feature_unification = "package"` entry (`no-default` and
`sync-pim-off-and-smtp-tokio`). Brokkr runs entries strictly one after
another, and package mode already resolves each package independently.
Entries over the same package with different features cannot fold. Use
package-qualified feature tokens in a folded entry so a token cannot enable
a same-named feature on another package in that entry.

An optimized test profile is not enabled because no test spends enough time
in CPU work for optimization to pay back its compile cost.

## Rules that keep it fast

Follow these rules when adding tests, sweeps, or scripts to the workspace:

- **Never wait out a real timer to pass a test.** A test that expects a
  teardown or drain to finish on its own bounds it well inside the
  production budget and fails on expiry: the sync reattach fixture calls
  `detach_promptly` under a one-hour `detach_timeout`, the recovery
  attribution tests call `detach_promptly` under the default timeout, and
  the IMAP driver and search tests join the driver task under
  `LOGOUT_DRAIN_TIMEOUT / 2`. A test that exercises a deadline runs on a
  paused Tokio clock (`start_paused = true`) and asserts the expiry outcome.
  For example, `deferred_inventory_fusion_waits_for_its_admission` in
  `crates/sync/tests/scheduler_admission.rs` runs with `start_paused = true`
  and checks that the worker reaches the admission queue before releasing
  the held permit. Nothing enforces this rule mechanically (a grep finds
  `std::thread::sleep`, not a production timeout). Check the slowest-tests
  list in `--timings`: a test near a whole number of seconds is the
  signature.
- **Make every test safe to run concurrently in its binary.** Because
  `test_threads = 0`, any test that mutates process-global state (a
  registry, a shared `Net` resource, or a meter) uses keys no other test
  uses. A test that needs concurrent tasks to meet in a window uses a paused
  clock instead of a real sleep: `crates/net/tests/auth_single_flight.rs`
  uses `start_paused = true` instead of a 50 ms wall-clock window.
- **Keep the default profile's sweep list complete.** An entry missing from
  `[test.profiles.edit] sweeps` is silently skipped. The `profile-sweeps`
  `[[script_check]]` (`scripts/check_profile_sweeps.py`) fails `brokkr check`
  unless `sweeps` equals the `[[check]]` names in order.
- **Run read-only script checks in the background stage.** Setting
  `stage = "background"` keeps script checks (`http-free` and
  `profile-sweeps`) from running in series ahead of clippy.
- **Never emit per-commit or per-run values from a build script.**
  `cargo:rustc-env` reaches every target of its package and recompiles that
  package and everything downstream on every check. The workspace has no
  build scripts; if build identity is ever needed, read it with `option_env!`
  at an executable entry point.
