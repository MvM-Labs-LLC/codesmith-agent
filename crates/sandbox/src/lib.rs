//! Execution-policy and sandbox plane — the general agent's `sandbox/*` +
//! policy-family counterpart, split out of `codesmith-agent-runtime` in
//! round 9.
//!
//! - [`runtime`]: portable policy/backend types (`SandboxPolicy`,
//!   `SandboxBackend` trait) and the platform executors — Seatbelt (macOS),
//!   Landlock / bwrap (Linux), the Windows contract stub — plus
//!   `SandboxManager`.
//! - [`command_safety`] / [`execpolicy`] / [`bash_ast`]: the command
//!   classifier (trust prefixes, danger patterns, tree-sitter-bash segment
//!   facts) and the exec-policy pattern language.
//! - [`network_policy`]: managed-domain network allowlisting.
//! - [`sanitization`]: untrusted-content demotion wrappers
//!   (`<external_content>`) and unicode sanitization.
//! - [`shell_dispatcher`]: shell dialect detection (bash / zsh / pwsh / cmd).
//!
//! The mode-coupled default policy (`sandbox_policy_for_mode`) stays with
//! the engine (it takes `AppMode`); everything here is mode-free.

pub mod bash_ast;
pub mod child_env;
pub mod command_safety;
pub mod execpolicy;
pub mod network_policy;
pub mod runtime;

pub mod sanitization;
pub mod shell_dispatcher;
// The Seatbelt tests and `child_env`'s tests mutate HOME / CARGO_HOME and
// share this lock on macOS; the other platforms compile neither and keep a
// module-private lock (`child_env::tests::env_lock`).
#[cfg(all(test, target_os = "macos"))]
mod test_support;

pub use runtime::{
    CommandSpec, ExecEnv, FsIsolation, NetworkControl, SandboxBackend, SandboxBackendCapabilities,
    SandboxDecision, SandboxExecRequest, SandboxKind, SandboxManager, SandboxOutput, SandboxPolicy,
    SandboxRuntimeConfig, SandboxTaskPlane, SandboxTaskSpawn, SandboxTaskStatus, SandboxType,
    WritableRoot,
};
