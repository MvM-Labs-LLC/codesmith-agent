#### Test Code Review Principles
> For dedicated test files and test-only support modules (`tests.rs`, `tests/`, `*_tests.rs`, `test_support*`, `*.test.*`, `*.spec.*`, `test_*.py`). This group replaces the language's general rule for these files: rustc, clippy and the formatter already own compile-level defects. A red test needs no review. Look for green tests that do not do their job, and for tests that damage things. Favor precision over recall: report a finding only together with the concrete way the test passes while the behaviour it names is broken. A test that is narrow but truthful is not a finding; do not report naming, style, or missing coverage on its own.

#### Test Blocks Inside Production Files
Path matching cannot see a `#[cfg(test)] mod tests` that sits inside a production file: that file arrives under the language's general rule. When a diff touches a test block, apply this whole checklist to those lines: `#[cfg(test)]` modules and `#[test]` functions in Rust; `describe` / `it` / `test(...)` blocks in JS and TS; `unittest` / pytest cases and `if __name__ == "__main__"` blocks in Python. The first review round skipped inline modules for exactly this reason.

#### Cannot Fail for What Its Name Claims
- The behaviour under test is never asserted: its result is discarded (`let _ = f()`, `.ok();`, `if let Ok(v) = f()` with no `Err` arm), only `Ok(())` is checked, or a smoke test never looks at the output it is named for. It passes for every implementation.
- The expected value comes from the code under test or from the test itself: one production function computes both sides, a hand-copied list or a test-local re-implementation is the oracle, a constant is compared with its own serialization, or a literal with itself. It pins today's output, not the contract, and stays green when the production path regresses.
- The name or doc comment promises X (`round_trips`, `persists`, `caps`, `last_factory_wins`, `validates`, `decides`) but the body never exercises X, or asserts only the easy half. The reader trusts coverage that does not exist.
- The whole oracle is a loose substring or a bare count: the needle also matches an unrelated error's wrapper or a failure hint; `len()` alone lets an inverted order, or a filter that matched nothing, pass.
- A mock or fake answers every input the same way where the test's name implies a refusal was exercised, or skips a validation the real component performs in a test that claims to cover it. The test proves the mock.

#### Fixture Cannot Tell the Guard From No Guard
- A regression test has to fail without the fix. For each guard the test names, ask whether it would still pass with that guard deleted, inverted or skipped. It would when both inputs give the same output (same-second timestamps, identical reads, ASCII where char and byte units coincide, a pass-through inner step), when the value sits below the threshold the guard enforces, when a decoy sits where the code never looks, or when the list being filtered is already empty.
- A "does not do X" test with no control: nothing shows that X is reachable, so the test also passes when the scoped call fails outright.
- The body exercises code that exists only under `cfg(test)`, or a branch no production path reaches. Production can regress while the test stays green.

#### Silent Skip
- An early `return` when a precondition is missing (a binary not on `PATH`, an unset env var, a platform or `cfg` mismatch, a fixture that could not be created, a host younger than a TTL), with neither an assertion nor `#[ignore = "reason"]`. It reports `ok` exactly in the environments, every CI runner included, where the behaviour is unverified.
- A `#[cfg(...)]`-gated body that compiles to nothing on a platform CI runs, so the test reports PASS there having asserted nothing.
- A fixture path that does not exist or is git-ignored, so the test can never run.
- `#[ignore]` without a reason, or an opt-in test that returns silently instead of asserting when its switch is off.
- No target or filter ever runs it: it compiles only under `--all-targets`, or the documented `cargo test <filter>` matches zero tests. That command exits 0.

#### Damages Real State
- Writes under the real `~/.codesmith` or the real checkout: only `HOME` is redirected while the session store, runtime store and config resolve `CODESMITH_HOME`, `CODESMITH_RUNTIME_DIR` or `CODESMITH_CONFIG_PATH` first; output lands in the repository and is then removed by a glob; a developer marker or token file is deleted.
- An unmocked network call (a public registry, a provider API, `git clone` of an external host), untimed and unasserted. It breaks offline runs and spends real credentials.
- Depends on the ambient environment: an exported provider key decides the result, and the failure message prints the key.
- Leaks on every run: temp directories under the system temp that are never removed (`TempDir::keep()`, `Box::leak`), or fixed shared paths that a reused pid reads back.

#### Shared Process State
- Mutates process-global state (an env var, the working directory, a global static or policy store) without the process-wide test lock. A private mutex does not serialize against the holders of `lock_test_env()`. It fails only as a cross-test race in a whole-crate run, which is where it is hardest to attribute.
- Restores the variable after releasing the lock, so another test can read or clobber the redirected value.

#### Time and Synchronization
- A `sleep` is the only synchronization between two racing steps, and losing the race turns into a silent no-op instead of a failure.
- Wall-clock bounds with thin slack, per-receive timeouts a loaded disk exceeds, or a wait with no deadline that hangs instead of failing.
- A timeout whose expiry yields the same value as the condition under test, so a hang passes.
- Depends on host state (time since boot, host age, the wall clock) instead of taking `now` as a parameter.

#### Wrong Contract, Wrong Cost
- The assertion contradicts documented product intent (AGENTS.md, the module's own doc, a known-limitations note) or preserves retired behaviour. Fix the product or the test: never bend production code to keep a test green, and never weaken a real safety or data-integrity assertion to make a gate pass.
- Costs more than the risk it covers: duplicates an existing test, freezes internals, overspecifies copy or layout, or needs a real child process or a multi-second wait for a low-risk behaviour. Tests are selective evidence; keep one only when it cheaply protects a high-risk behaviour.
- A hand-rolled scorer or checker whose verdict line is trusted without the counts it evaluated. A matcher that matched nothing still reports success.
- Dead test code: a helper or fixture that no test uses, or a test that cannot compile in any test build.
