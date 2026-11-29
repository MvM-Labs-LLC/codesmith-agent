# CodeSmith Release Runbook

This runbook is the source of truth for shipping Rust crates, GitHub release assets,
and the `codesmith` npm wrapper.

Current packaging note:
- `codesmith-cli` is the single end-user crate; it ships the `codesmith`
  binary (interactive REPL + headless subcommands) plus the `codes` launcher
  alias (`src/bin/codes.rs`, which re-executes `codesmith`). The former
  `codesmith-tui` companion crate was removed in 0.10.0.

## Canonical Publish Targets

- End-user crates:
  - `codesmith-cli`
- Supporting crates published from this workspace (order matches `scripts/release/crates.sh`):
  - `codesmith-secrets`
  - `codesmith-config`
  - `codesmith-protocol`
  - `codesmith-state`
  - `codesmith-agent`
  - `codesmith-execpolicy`
  - `codesmith-hooks`
  - `codesmith-mcp`
  - `codesmith-tools`
  - `codesmith-core`
  - `codesmith-app-server`
- The remaining workspace crates (`codesmith-agent-runtime`, `codesmith-providers`,
  `codesmith-tool-impls`, `codesmith-index`, `codesmith-extensions`,
  `codesmith-release`) are **not** published — they are consumed via path
  dependencies by the published binaries.

## Version Coordination

- Rust crates inherit the shared workspace version from [Cargo.toml](../Cargo.toml).
- Internal path dependency versions should match the shared workspace version; stale older pins are release blockers once the workspace version moves.
- The npm wrapper version lives in [npm/codesmith/package.json](../npm/codesmith/package.json).
- `codesmithBinaryVersion` controls which GitHub release binaries the npm wrapper downloads.
- Packaging-only npm releases are allowed:
  - bump the npm package version
  - leave `codesmithBinaryVersion` pinned to the previously released Rust binaries
  - rerun `npm pack` smoke checks before `npm publish`

## Preflight

Run these from the repository root before cutting a tag:

```bash
./scripts/release/check-versions.sh   # version drift between workspace, npm, lockfile
cargo fmt --all -- --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
cargo test --workspace --all-features --locked
cargo publish --dry-run --locked --allow-dirty -p codesmith-cli
./scripts/release/publish-crates.sh dry-run
```

`check-versions.sh` also runs in CI on every push/PR (the `versions` job in
`.github/workflows/ci.yml`), so drift between `Cargo.toml`, the per-crate
manifests, `npm/codesmith/package.json`, and `Cargo.lock` is caught before
release time rather than at it.

Linux workspace tests and the Linux npm-wrapper smoke run in GitHub Actions
(`test` and `npm-wrapper-smoke` in `.github/workflows/ci.yml`, on
`ubuntu-latest` alongside macOS and Windows). They previously skipped on
Linux while pointing at a CNB mirror lane that does not operate — see
"CNB Cool mirror" below. Linux clippy and fmt have their own GitHub carrier
in the `lint` job on `ubuntu-latest`.

Every CI lane builds with the toolchain pinned in `rust-toolchain.toml`:
the `dtolnay/rust-toolchain` step only supplies rustup, and rustup resolves
that pin for each later cargo/rustc step (installing it on first use), so
local and CI builds are the same version by construction — see the header
comment in that file.

`publish-crates.sh dry-run` performs a full `cargo publish --dry-run` for crates
without unpublished workspace dependencies and a packaging preflight for dependent
workspace crates. That avoids false negatives from crates.io not yet containing the
new workspace version while still validating package contents before publish.

For npm wrapper verification, build the shipped binary and run the
cross-platform smoke harness. This packs the npm wrapper, installs it into a
clean temporary project, serves local release assets over HTTP, and checks
`codesmith doctor --help` and `codesmith --help`.

```bash
cargo build --release --locked -p codesmith-cli
node scripts/release/npm-wrapper-smoke.js
```

Set `CODESMITH_KEEP_SMOKE_DIR=1` to keep the temporary pack/install
directory for inspection.

To exercise `npm run release:check` locally as well, regenerate the local asset
directory with a full asset matrix fixture before starting the server:

```bash
CODESMITH_PREPARE_ALL_ASSETS=1 node scripts/release/prepare-local-release-assets.js
cd npm/codesmith
CODESMITH_VERSION=X.Y.Z CODESMITH_RELEASE_BASE_URL=http://127.0.0.1:8123/ npm run release:check
```

Set `CODESMITH_VERSION` to the npm package version you are verifying for that local run.

The Linux leg of the npm wrapper smoke runs in the same `npm-wrapper-smoke`
job (PRs exercise it on `ubuntu-latest`; pushes add macOS and Windows).

After publishing, prove the release is visible in both registries:

```bash
./scripts/release/check-published.sh X.Y.Z
```

Do not mark a Rust release complete until that command sees `codesmith@X.Y.Z`
on npm and every `codesmith-*` crate at `X.Y.Z` on crates.io. For a rare
npm packaging-only release, run with `--allow-npm-binary-mismatch` and keep the
release notes explicit that no new Rust binary version shipped.

## Performance Budgets (bench dry-run → enforcement)

`codesmith bench` (CI lane: Linux, artifact `benchmark-report`) measures three
user paths — session-open, turn-first-token, session-search-warm — with
budgets that are source constants (`crates/cli/src/bench.rs`; deliberately
not env-overridable). Enforcement is **dry-run**: breaches are recorded in
`report.json` and printed, but never fail the lane.

Promoting a budget to enforcement requires, in order:

1. At least two weeks of `benchmark-report` artifacts showing the mean
   stable within the repeatability bound (cv ≤ 0.35) on the Linux lane.
2. Budgets re-baselined from the **release** profile (`cargo run --release
   … -- bench`); the shipped constants' debug-profile baselines are in the
   source comments next to them.
3. An explicit approval recorded in the PR that flips the lane from
   dry-run to enforcing (the repo's "new enforcement starts dry-run" rule).
4. A fix-first policy once enforcing: a red budget lane is a release
   blocker, not a dial to loosen — loosen only with a written regression
   rationale in the same PR.

## Rust Crates Release

Crate publishing to crates.io is **manual** — there is no automated
`crates-publish` GitHub workflow. Operators run the helpers in
`scripts/release/` from a developer workstation that has `cargo login`
configured.

1. Update the workspace version in [Cargo.toml](../Cargo.toml).
2. Run `./scripts/release/check-versions.sh` and
   `./scripts/release/publish-crates.sh dry-run` locally; both must be clean.
3. Tag the release as `vX.Y.Z` (typically by pushing the version bump to
   `main` and letting `auto-tag.yml` create the tag — see the npm wrapper
   release section below for the `RELEASE_TAG_PAT` requirement).
4. Publish crates in this order with `./scripts/release/publish-crates.sh publish`:
   - `codesmith-secrets`
   - `codesmith-config`
   - `codesmith-protocol`
   - `codesmith-state`
   - `codesmith-agent`
   - `codesmith-execpolicy`
   - `codesmith-hooks`
   - `codesmith-mcp`
   - `codesmith-tools`
   - `codesmith-core`
   - `codesmith-app-server`
   - `codesmith-cli`
5. Wait for each published crate version to appear on crates.io before publishing dependents.

The publish helper is idempotent for reruns: already-published crate versions are skipped.

## GitHub Release Assets

`.github/workflows/release.yml` builds these binaries:

- `codesmith-linux-x64`
- `codesmith-linux-arm64`
- `codesmith-linux-riscv64`
- `codesmith-macos-x64`
- `codesmith-macos-arm64`
- `codesmith-windows-x64.exe`

The release job also uploads `codesmith-artifacts-sha256.txt`. The npm installer and
release verification script both depend on that checksum manifest.

The npm wrapper's asset list (`ASSET_MATRIX` in
`npm/codesmith/scripts/artifacts.js`) is those six binaries plus one extra:
`codesmith.bat`, a Windows launcher that ships beside `codesmith-windows-x64.exe`
but is never installed as the binary. No release workflow builds it and the
installer never downloads it, yet `prepublishOnly` treats it as required — the
release has to carry the file and its line in `codesmith-artifacts-sha256.txt`
before `npm publish` passes. Today only
`scripts/release/prepare-local-release-assets.js` produces it (it writes the
launcher and the manifest line whenever `codesmith-windows-x64.exe` is among the
prepared assets); whoever publishes the npm wrapper has to generate and upload
it themselves.

## npm Wrapper Release

**The npm publish step is manual.** `release.yml` does not run `npm publish`
because the npm account requires 2FA OTP on every publish, and an automation
token that bypasses 2FA has not been provisioned. The GitHub Release flow
is fully automated; only the npm wrapper publish requires a developer
on a workstation with `npm login` and an authenticator app.

### Steps

1. Set the npm package version in [npm/codesmith/package.json](../npm/codesmith/package.json) to match the workspace `Cargo.toml`. CI's version-drift guard will catch mismatches before tag.
2. Set `codesmithBinaryVersion` to the GitHub release tag that should supply binaries.
3. Push the version bump to `main`. `auto-tag.yml` creates the matching `vX.Y.Z` tag, and `release.yml` builds the binary matrix and drafts the GitHub Release.
4. **Wait for the GitHub Release to finalize** with every signed release asset plus `codesmith-artifacts-sha256.txt`. The npm `prepublishOnly` hook (`scripts/verify-release-assets.js`) requires every asset to be present — including `codesmith.bat`, which the workflow does not build (see "GitHub Release Assets" above).
5. From a developer machine, publish the npm wrapper manually:

```bash
cd npm/codesmith
npm publish --access public
# (you will be prompted for the npm OTP from your authenticator)
```

### Why not automated?

- `release.yml`'s old `publish-npm` job used `secrets.NPM_TOKEN`, but npm's 2FA-by-default policy means a publish token must be either an automation token with "Bypass 2FA for token authentication" enabled OR an account-level 2FA-disabled state. We don't have either configured.
- The standalone `publish-npm.yml` and `crates-publish.yml` workflows have been removed; no inert automation plumbing remains. A future move to npm Trusted Publishing (OIDC) would re-introduce a dedicated workflow at that point.

### If you fix the token later

To re-enable automated publish: provision an npm automation token with "Bypass 2FA for token authentication" enabled (or set up npm Trusted Publishing via OIDC), store the corresponding secret on the repo, and re-add a `publish-npm` job to `release.yml` (or a dedicated workflow) along with reverting this section's "manual" framing.

## CNB Cool mirror

There is no `Sync to CNB` workflow: the `CNB_GIT_TOKEN` secret is not
configured, so mirrored pushes cannot run. The copy at
`cnb.cool/codesmith.net/codesmith` may be missing or stale — installs from
it will not see new releases, and there is
no mirror to verify after a release tag. To update it by hand, or if
mirroring ever returns:

```bash
git remote add cnb https://cnb.cool/codesmith.net/codesmith.git
git push cnb <ref>   # e.g. main or vX.Y.Z
```

## Recovery and Rollback

- Crates publish partially:
  - rerun `./scripts/release/publish-crates.sh publish`
  - already-published crate versions will be skipped
- GitHub assets missing or checksum manifest incomplete:
  - fix `.github/workflows/release.yml`
  - retag or upload corrected assets before `npm publish`
- npm packaging-only problem:
  - bump only the npm package version
  - keep `codesmithBinaryVersion` on the last known-good Rust release
  - repack and republish the wrapper
- A bad npm publish cannot be overwritten:
  - publish a new npm version with corrected metadata or install logic
