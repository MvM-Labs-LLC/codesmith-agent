//! Runs the unit tests inside `crates/cli/build.rs` under the normal
//! `cargo test` selection.
//!
//! A build script's `#[cfg(test)]` module belongs to no cargo target, and
//! the pinned toolchain's `--all-targets` does not compile it either (that
//! flag only adds examples and benches, and drops the doctests). So these
//! four tests — `parse_symbolic_ref` and its siblings — never ran in CI
//! before this file existed; including the script as a module is the only
//! way `cargo test` reaches them.
//!
//! Known limitation: the script's `main` and its build-only helpers are
//! unreachable from here (they are live only in the build-script binary),
//! so the module carries one dead-code allowance, counted in
//! `scripts/verify-deadcode-budget.py`.

// The entry points are live in the build-script binary; the tests inside
// reach the rest.
#[allow(dead_code)]
#[path = "../build.rs"]
mod build_script_build;
