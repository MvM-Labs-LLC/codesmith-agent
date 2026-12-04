//! Tool infrastructure: specs, registry, and shared utilities.
//!
//! Tool code runs inside the host's runtime (the interactive REPL today): raw
//! `print!` / `eprintln!` in tool infrastructure corrupts the host's
//! rendering (#1085). Route output through `tracing_*` or the tool result
//! instead. Fires under `cargo clippy`, not plain `cargo build`.
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]
//!
//! This module hosts the terminal-agnostic tool infrastructure that both the
//! engine body (in `codesmith-agent-runtime`) and concrete tool implementations
//! (in `codesmith-tool-impls`) depend on:
//!
//! - `spec` — `ToolSpec` trait, `ToolContext`, `RuntimeToolServices`
//! - `registry` — `ToolRegistry`, `ToolRegistryBuilder`
//! - `framework_adapter` — bridges `ToolSpec`+`ToolContext` onto the
//!   framework-core `codesmith_agent::tools::Tool` (ROADMAP §E)
//! - `extension` — bridges an extension's `ToolDefinition` onto `ToolSpec`
//!   (ROADMAP §F1; mirrors `framework_adapter`'s wrap pattern)
//! - Utility modules (`schema_sanitize`, …)
//!
//! Concrete `impl ToolSpec` blocks live in the downstream `codesmith-tool-impls`
//! crate so agent-runtime never depends on them (avoiding a circular dependency).

pub mod approval_cache;
pub mod automation_types;
pub mod cargo_failure_summary;
pub mod diff_format;
pub mod extension;
pub mod framework_adapter;
pub mod freshness;
pub mod git_env;
pub mod handle;
pub mod large_output_router;
pub mod output_policy;
pub mod parse_gate;
pub mod registry;
pub mod replacement;
pub mod schema_sanitize;
pub mod shell_output;
pub mod shell_types;
pub mod spec;
pub mod task_types;
pub mod tool_catalog;
pub use codesmith_session::spillover as truncate;

// Re-export the default active native tool set so callers can write
// `crate::tools::default_active_native_tool_names()` without qualifying
// into the `tool_catalog` submodule.
pub use tool_catalog::*;
