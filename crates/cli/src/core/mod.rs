//! Core engine module for `DeepSeek` CLI.
//!
//! This module provides the event-driven architecture that separates
//! the UI from the AI interaction logic:
//!
//! - `engine`: The main engine that processes operations
//! - `events`: Events emitted by the engine to the UI
//! - `ops`: Operations submitted by the UI to the engine
//! - `session`: Session state management
//! - `turn`: Turn context and tracking
//! - `capacity` / `capacity_memory`: Context-window capacity tracking
//! - `coherence`: Conversation coherence checks
//! - `tool_catalog`: Catalog of tools available to the engine

// Engine code runs inside the interactive REPL — raw stdio prints must not
// appear here. Use `tracing::*` instead: the binary's file log
// (`logging::file_log`) records those events in `~/.codesmith/logs/`.
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]

pub mod capacity;
pub mod coherence;
pub mod engine;
pub mod events;
pub mod session;
pub mod tool_catalog;
