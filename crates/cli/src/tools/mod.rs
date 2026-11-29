//! Tool system modules and re-exports.

// Tools run inside the interactive REPL. Raw `print!` / `eprintln!`
// inside this module tree writes straight to the terminal, around the
// REPL's own output (the "scroll demon" regression, #1085 / v0.8.27,
// was first seen against the ratatui TUI this binary no longer ships).
// Route status/error reporting through `tracing::*` instead — the
// binary's file log (`logging::file_log`) captures it in
// `~/.codesmith/logs/`.
//
// Scope: these denies lint only code lexically defined in `crate::tools`
// (and they fire under `cargo clippy`, not plain `cargo build`). The
// re-exported tool surfaces are enforced at their source:
// `codesmith-tool-impls` (crate root) and `codesmith-agent-runtime::tools`
// (module root) carry the same deny pair.
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]

pub mod agent_memory;
pub use codesmith_tool_impls::tools::apply_patch;
pub mod automation;
pub use codesmith_tool_impls::tools::diagnostics;
pub mod file;
pub use codesmith_tool_impls::tools::file_search;
pub use codesmith_tool_impls::tools::finance;

pub use codesmith_tool_impls::tools::fetch_url;
pub use codesmith_tool_impls::tools::fim;
pub use codesmith_tool_impls::tools::git;
pub use codesmith_tool_impls::tools::git_history;
pub mod github;
pub mod goal;
pub use codesmith_tool_impls::tools::handle;
pub use codesmith_tool_impls::tools::image_ocr;
pub use codesmith_tool_impls::tools::knowledge_recall;
pub use codesmith_tool_impls::tools::notify;
pub use codesmith_tool_impls::tools::pandoc;
pub use codesmith_tool_impls::tools::plan;
pub use codesmith_tool_impls::tools::plan_mode;
pub mod mods;
pub mod plugin;
pub use codesmith_tool_impls::tools::project;
pub use codesmith_tool_impls::tools::recall_archive;
pub mod registry;
pub use codesmith_tool_impls::tools::lsp_navigate;
pub use codesmith_tool_impls::tools::remember;
pub use codesmith_tool_impls::tools::revert_turn;
pub use codesmith_tool_impls::tools::review;
pub use codesmith_tool_impls::tools::rlm;
pub use codesmith_tool_impls::tools::search;
pub use codesmith_tool_impls::tools::session_search;
pub use codesmith_tool_impls::tools::symbols;
pub mod shell;
mod shell_output;
pub mod skill;
// `spec` (ToolSpec, ToolContext, RuntimeToolServices, …) physically lives in
// `codesmith_agent_runtime::tools::spec`. Historical `crate::tools::spec::X`
// paths keep resolving through this module re-export.
pub use codesmith_agent_runtime::tools::spec;
pub mod subagent;
pub mod task_v2;
pub mod tasks;
pub mod team;
pub use codesmith_tool_impls::tools::test_runner;
pub use codesmith_tool_impls::tools::todo;
pub use codesmith_tool_impls::tools::tool_result_retrieval;
pub use codesmith_tool_impls::tools::user_input;
pub use codesmith_tool_impls::tools::validate_data;
pub use codesmith_tool_impls::tools::web_run;
pub mod web_search;
pub use codesmith_tool_impls::tools::worktree;
pub mod workflow;

pub use registry::{ToolRegistry, ToolRegistryBuilder, ToolRegistryPluginExt};
pub use spec::ToolContext;
