//! LSP integration: post-edit diagnostics injection (#136).
//!
//! After the agent performs a successful file edit (`edit_file`,
//! `apply_patch`, or `write_file`) the engine asks the [`LspManager`] for
//! diagnostics on that file. The manager spawns the appropriate LSP server
//! lazily on first use, sends `didOpen`/`didChange`, waits up to a bounded
//! timeout for `publishDiagnostics`, normalizes the result, and returns it
//! to the engine.
//!
//! Failure modes are non-blocking by design: a missing LSP binary, a
//! crashed server, or a timeout all degrade to "no diagnostics this turn"
//! rather than stalling the agent. A server that cannot be spawned
//! (binary missing, wrong command, dead on arrival) is reported once per
//! language on the CLI's verbose channel (`--verbose` /
//! `CODESMITH_LOG_LEVEL`).
//!
//! # Wiring
//!
//! ```text
//! Engine  ── after successful edit ──▶  LspManager.diagnostics_for(path, seq)
//!                                              │
//!                                              ▼
//!                                       per-language LspClient
//!                                              │
//!                                              ▼
//!                                      LspTransport (stdio)
//! ```
//!
//! # Configuration
//!
//! The `[lsp]` table in `~/.codesmith/config.toml` controls behavior:
//! `enabled`, `poll_after_edit_ms`, `max_diagnostics_per_file`,
//! `include_warnings`, and an optional `servers` override. See
//! [`LspConfig`] for defaults and `config.example.toml` for documentation.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use codesmith_agent_runtime::host_services::LspNavigationMethod;
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::timeout;

pub mod client;
pub mod diagnostics;
pub use client::{LspTransport, StdioLspTransport};
pub use diagnostics::{Diagnostic, DiagnosticBlock, Severity};
// Only the test module below consumes this re-export today; the cfg gate
// keeps the non-test bin pass from flagging it as an unused import.
pub use codesmith_agent_runtime::lsp_registry::Language;
#[cfg(test)]
pub use diagnostics::render_blocks;

/// `[lsp]` config schema. Re-exported from
/// `codesmith_agent_runtime::lsp_config` so `EngineConfig` and the LSP
/// manager share one definition. `resolve_command` is `pub` cross-crate
/// because the manager (still in the CLI) calls it via the re-export.
pub use codesmith_agent_runtime::host_services::LspManagerApi;
pub use codesmith_agent_runtime::lsp_config::LspConfig;

/// The LspManager holds a lazily populated map of `Language -> Transport`.
/// One transport is reused across files of the same language for the
/// session's lifetime.
pub struct LspManager {
    config: LspConfig,
    workspace: PathBuf,
    /// Per-language transports. Wrapped in `Arc` so we can release the outer
    /// lock before driving I/O on a single transport.
    transports: AsyncMutex<HashMap<Language, Arc<dyn LspTransport>>>,
    /// Per-language "we already warned the user that the binary is missing"
    /// guard so we do not spam the audit log on every edit.
    missing_warned: AsyncMutex<HashSet<Language>>,
    /// Test seam: when set, `diagnostics_for` uses these instead of spawning
    /// real LSP processes. Keyed by language.
    test_transports: AsyncMutex<HashMap<Language, Arc<dyn LspTransport>>>,
}

/// Manual `Debug`: the transports are runtime-held `Arc<dyn LspTransport>`
/// (not `Debug`) and are not useful to inspect, so we surface only the
/// resolved config + workspace. Required so `EngineHost` (which holds an
/// `Arc<LspManager>`) can keep its `derive(Debug)`.
impl std::fmt::Debug for LspManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LspManager")
            .field("enabled", &self.config.enabled)
            .field("workspace", &self.workspace)
            .finish()
    }
}

impl LspManager {
    /// Build a new manager. Does not spawn any LSP servers — that is lazy.
    #[must_use]
    pub fn new(config: LspConfig, workspace: PathBuf) -> Self {
        Self {
            config,
            workspace,
            transports: AsyncMutex::new(HashMap::new()),
            missing_warned: AsyncMutex::new(HashSet::new()),
            test_transports: AsyncMutex::new(HashMap::new()),
        }
    }

    /// Read-only access to the resolved config. Used by the engine to skip
    /// the post-edit hook entirely when `enabled = false`.
    #[must_use]
    pub fn config(&self) -> &LspConfig {
        &self.config
    }

    /// Inject a fake transport for a language. Used by tests so we never
    /// fork a real LSP server in CI.
    #[cfg(test)]
    pub async fn install_test_transport(&self, lang: Language, transport: Arc<dyn LspTransport>) {
        self.test_transports.lock().await.insert(lang, transport);
    }

    /// Poll the LSP server for diagnostics on `file`. Returns the rendered
    /// [`DiagnosticBlock`] (already truncated to the configured per-file
    /// max) or `None` when the manager is disabled / has no server / the
    /// poll times out.
    ///
    /// The `_edit_seq` argument is currently a no-op; it exists in the
    /// signature so the engine can correlate diagnostics back to a specific
    /// edit when we add request batching in v0.7.x.
    pub async fn diagnostics_for(&self, file: &Path, _edit_seq: u64) -> Option<DiagnosticBlock> {
        if !self.config.enabled {
            return None;
        }
        let lang = codesmith_agent_runtime::lsp_registry::detect_language(file);
        if lang == Language::Other {
            return None;
        }

        let text = match tokio::fs::read_to_string(file).await {
            Ok(text) => text,
            Err(err) => {
                tracing::debug!(?err, file = %file.display(), "lsp: read file failed");
                return None;
            }
        };

        let transport = match self.transport_for(lang).await {
            Some(t) => t,
            None => return None,
        };

        let wait = Duration::from_millis(self.config.poll_after_edit_ms);
        let inner_wait = wait;
        let raw = match timeout(wait, transport.diagnostics_for(file, &text, inner_wait)).await {
            Ok(Ok(items)) => items,
            Ok(Err(err)) => {
                tracing::debug!(?err, file = %file.display(), "lsp: diagnostics call failed");
                // Evict the (presumably dead) transport: keeping it cached
                // would hand out the same failed server for the rest of the
                // session, silently degrading diagnostics permanently. The
                // next edit lazily respawns a fresh one.
                self.transports.lock().await.remove(&lang);
                return None;
            }
            Err(_) => {
                tracing::debug!(file = %file.display(), "lsp: diagnostics timed out");
                return None;
            }
        };

        // Filter, sort, and truncate.
        let include_warnings = self.config.include_warnings;
        let mut items: Vec<Diagnostic> = raw
            .into_iter()
            .filter(|d| match d.severity {
                Severity::Error => true,
                Severity::Warning => include_warnings,
                _ => false,
            })
            .collect();
        items.sort_by_key(|d| match d.severity {
            Severity::Error => 0u8,
            Severity::Warning => 1u8,
            Severity::Information => 2u8,
            Severity::Hint => 3u8,
        });
        let mut block = DiagnosticBlock {
            file: relative_to_workspace(&self.workspace, file).await,
            items,
        };
        block.truncate(self.config.max_diagnostics_per_file);
        if block.items.is_empty() {
            None
        } else {
            Some(block)
        }
    }

    /// Read-only navigation request (round-4 TODO-45): sync `file`'s
    /// document (didOpen/didChange) and issue one JSON-RPC request
    /// (`textDocument/definition` / `references` / `hover`). `params`
    /// carries the request position in wire form; the document URI is
    /// filled in here (URI encoding is transport-side knowledge). Returns
    /// `None` when unavailable — disabled, unknown language, unreadable
    /// file, no server, or the request failed/timed out — and
    /// `Some(result)` for any server answer.
    ///
    /// Known limitation: every call re-syncs the document (a didChange with
    /// the full text once the file was opened) — correctness over
    /// bandwidth; see `lsp_navigate`'s known-limitations note.
    pub async fn navigation_request(
        &self,
        file: &Path,
        method: LspNavigationMethod,
        params: Value,
    ) -> Option<Value> {
        if !self.config.enabled {
            return None;
        }
        let lang = codesmith_agent_runtime::lsp_registry::detect_language(file);
        if lang == Language::Other {
            return None;
        }

        let text = match tokio::fs::read_to_string(file).await {
            Ok(text) => text,
            Err(err) => {
                tracing::debug!(?err, file = %file.display(), "lsp: read file failed");
                return None;
            }
        };

        let transport = self.transport_for(lang).await?;

        // didOpen-on-demand: a zero-wait diagnostics call performs the
        // didOpen/didChange document sync through the transport's single
        // document-sync path and returns before waiting (the wait loop's
        // first deadline check breaks out immediately).
        if let Err(err) = transport.diagnostics_for(file, &text, Duration::ZERO).await {
            tracing::debug!(?err, file = %file.display(), "lsp: document sync failed");
            // The transport's writer is gone: it cannot send again. Same
            // rule as `diagnostics_for` — drop it so the next call lazily
            // respawns instead of handing out the dead server all session.
            self.transports.lock().await.remove(&lang);
            return None;
        }

        // Fill in the document URI the caller cannot build.
        let mut params = params;
        // A non-object `params`/`textDocument` is a caller bug; say so
        // instead of returning the same `None` as "server unavailable".
        let Some(obj) = params.as_object_mut() else {
            tracing::warn!("lsp: navigation params must be a JSON object");
            return None;
        };
        let Some(text_document) = obj
            .entry("textDocument")
            .or_insert_with(|| json!({}))
            .as_object_mut()
        else {
            tracing::warn!("lsp: navigation params.textDocument must be a JSON object");
            return None;
        };
        text_document.insert(
            "uri".to_string(),
            Value::String(client::uri_from_path(file).await),
        );

        // The enum→wire mapping happens here, at the host boundary: the
        // trait accepts only the three read-only navigation requests, so
        // a mutating LSP method can never reach the transport from
        // model-supplied input.
        let method = method.wire_name();
        match transport.request(method, params).await {
            Ok(result) => Some(result),
            Err(err) => {
                tracing::debug!(?err, method, file = %file.display(), "lsp: navigation request failed");
                None
            }
        }
    }

    /// Resolve (and lazily spawn) the transport for `lang`. Tests can
    /// short-circuit this via `install_test_transport` (cfg-test only).
    async fn transport_for(&self, lang: Language) -> Option<Arc<dyn LspTransport>> {
        if let Some(t) = self.test_transports.lock().await.get(&lang) {
            return Some(t.clone());
        }

        // Hold the cache lock across the spawn: releasing it between the
        // lookup and the insert (spawn can take up to the 30 s init
        // timeout) let two concurrent callers of the same language both
        // miss, both fork a server, and blindly overwrite each other's
        // Arc — duplicate servers and two callers talking to different
        // instances for one language.
        let mut transports = self.transports.lock().await;
        if let Some(t) = transports.get(&lang) {
            return Some(t.clone());
        }

        let (cmd, args) = self.config.resolve_command(lang)?;
        match StdioLspTransport::spawn(&cmd, &args, lang, self.workspace.clone()).await {
            Ok(transport) => {
                let arc: Arc<dyn LspTransport> = Arc::new(transport);
                transports.insert(lang, arc.clone());
                Some(arc)
            }
            Err(err) => {
                self.warn_missing_once(lang, &cmd, &err).await;
                None
            }
        }
    }

    async fn warn_missing_once(&self, lang: Language, cmd: &str, err: &anyhow::Error) {
        let mut warned = self.missing_warned.lock().await;
        if warned.insert(lang) {
            tracing::warn!(
                language = %lang.as_key(),
                command = %cmd,
                error = %err,
                "lsp: server unavailable; diagnostics disabled for this language"
            );
            // The CLI installs no `tracing` subscriber, so the `tracing`
            // event alone reaches nobody: the warning is for the user, so it
            // also goes through the verbose channel.
            crate::logging::warn(format!(
                "lsp: server unavailable for `{}` (`{cmd}`); diagnostics and navigation are off \
                 for this language: {err:#}",
                lang.as_key()
            ));
        }
    }

    /// Best-effort shutdown of every spawned transport. Called when the
    /// session ends.
    #[allow(dead_code)]
    pub async fn shutdown_all(&self) {
        let transports: Vec<Arc<dyn LspTransport>> =
            self.transports.lock().await.values().cloned().collect();
        for transport in transports {
            transport.shutdown().await;
        }
    }
}

/// Render `path` relative to the workspace when possible. Neither input is
/// guaranteed canonical (symlinked workspaces such as `/tmp` vs
/// `/private/tmp`, relative vs absolute spellings), so a failed
/// `strip_prefix` is retried on best-effort canonical forms before falling
/// back to the full canonical path — never to a bare file name, which made
/// two `mod.rs` files in different directories indistinguishable in the
/// rendered `DiagnosticBlock`.
async fn relative_to_workspace(workspace: &Path, path: &Path) -> PathBuf {
    if let Ok(rel) = path.strip_prefix(workspace) {
        return rel.to_path_buf();
    }
    // Async: the caller is on the Tokio runtime, and `canonicalize` is a
    // syscall that stalls for the filesystem's latency.
    let canonical_workspace = tokio::fs::canonicalize(workspace)
        .await
        .unwrap_or_else(|_| workspace.to_path_buf());
    let canonical_path = tokio::fs::canonicalize(path)
        .await
        .unwrap_or_else(|_| path.to_path_buf());
    if let Ok(rel) = canonical_path.strip_prefix(&canonical_workspace) {
        return rel.to_path_buf();
    }
    canonical_path
}

/// Used for tests / no-op runs. Builds an empty manager that always returns
/// `None`. Needed because the engine constructs an `LspManager` even when
/// the user has disabled LSP, so the field is always present.
impl LspManager {
    #[must_use]
    pub fn disabled() -> Self {
        Self::new(
            LspConfig {
                enabled: false,
                ..LspConfig::default()
            },
            PathBuf::new(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use async_trait::async_trait;
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// Fake transport: returns a fixed list of diagnostics. Used by
    /// integration tests so we never spawn a real LSP server in CI.
    /// `navigation_request` tests script the generic-request path through
    /// `with_responses` (popped in order; an empty queue fails).
    pub(crate) struct FakeTransport {
        items: Vec<Diagnostic>,
        calls: AtomicUsize,
        responses: AsyncMutex<VecDeque<Result<Value, anyhow::Error>>>,
    }

    impl FakeTransport {
        pub(crate) fn new(items: Vec<Diagnostic>) -> Self {
            Self {
                items,
                calls: AtomicUsize::new(0),
                responses: AsyncMutex::new(VecDeque::new()),
            }
        }

        pub(crate) fn with_responses(
            items: Vec<Diagnostic>,
            responses: Vec<Result<Value, anyhow::Error>>,
        ) -> Self {
            Self {
                items,
                calls: AtomicUsize::new(0),
                responses: AsyncMutex::new(VecDeque::from(responses)),
            }
        }

        pub(crate) fn call_count(&self) -> usize {
            self.calls.load(Ordering::Relaxed)
        }
    }

    #[async_trait]
    impl LspTransport for FakeTransport {
        async fn diagnostics_for(
            &self,
            _path: &Path,
            _text: &str,
            _wait: Duration,
        ) -> anyhow::Result<Vec<Diagnostic>> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Ok(self.items.clone())
        }

        async fn request(&self, method: &str, _params: Value) -> anyhow::Result<Value> {
            match self.responses.lock().await.pop_front() {
                Some(response) => response,
                None => Err(anyhow::anyhow!(
                    "fake transport: no scripted response for `{method}`"
                )),
            }
        }

        async fn shutdown(&self) {}
    }

    /// The `enabled = false` guard alone answers `None`: a transport that
    /// would report an error if reached is installed, so with the guard
    /// gone the result is a block — and no real server is forked either way.
    #[tokio::test]
    async fn returns_none_when_disabled() {
        let mgr = LspManager::new(
            LspConfig {
                enabled: false,
                ..LspConfig::default()
            },
            PathBuf::from("/tmp"),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();
        let fake = Arc::new(FakeTransport::new(vec![Diagnostic {
            line: 1,
            column: 1,
            severity: Severity::Error,
            message: "must not be reported while disabled".to_string(),
        }]));
        mgr.install_test_transport(Language::Rust, fake.clone())
            .await;

        assert!(mgr.diagnostics_for(&path, 1).await.is_none());
        assert_eq!(
            fake.call_count(),
            0,
            "a disabled manager must not consult the server"
        );
    }

    #[tokio::test]
    async fn returns_none_for_unknown_language() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("notes.txt");
        tokio::fs::write(&path, b"hi").await.unwrap();
        assert!(mgr.diagnostics_for(&path, 1).await.is_none());
    }

    #[tokio::test]
    async fn forwards_errors_through_fake_transport() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"let x: i32 = \"oops\";")
            .await
            .unwrap();

        let fake = Arc::new(FakeTransport::new(vec![Diagnostic {
            line: 1,
            column: 14,
            severity: Severity::Error,
            message: "expected i32, found &str".to_string(),
        }]));
        mgr.install_test_transport(Language::Rust, fake.clone())
            .await;

        let block = mgr.diagnostics_for(&path, 1).await.expect("has block");
        let rendered = block.render();
        assert!(rendered.contains("ERROR [1:14] expected i32, found &str"));
        assert!(rendered.contains("foo.rs"));
        assert_eq!(fake.call_count(), 1);
    }

    #[tokio::test]
    async fn drops_warnings_by_default() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        let fake = Arc::new(FakeTransport::new(vec![
            Diagnostic {
                line: 1,
                column: 1,
                severity: Severity::Warning,
                message: "unused import".to_string(),
            },
            Diagnostic {
                line: 2,
                column: 1,
                severity: Severity::Error,
                message: "type error".to_string(),
            },
        ]));
        mgr.install_test_transport(Language::Rust, fake).await;

        let block = mgr.diagnostics_for(&path, 1).await.expect("has block");
        assert_eq!(block.items.len(), 1);
        assert_eq!(block.items[0].severity, Severity::Error);
    }

    #[tokio::test]
    async fn keeps_warnings_when_opted_in() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(
            LspConfig {
                include_warnings: true,
                ..LspConfig::default()
            },
            dir.path().to_path_buf(),
        );
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        let fake = Arc::new(FakeTransport::new(vec![
            Diagnostic {
                line: 1,
                column: 1,
                severity: Severity::Warning,
                message: "unused".to_string(),
            },
            Diagnostic {
                line: 2,
                column: 1,
                severity: Severity::Error,
                message: "broken".to_string(),
            },
        ]));
        mgr.install_test_transport(Language::Rust, fake).await;

        let block = mgr.diagnostics_for(&path, 1).await.expect("has block");
        assert_eq!(block.items.len(), 2);
        // Errors come first after sorting.
        assert_eq!(block.items[0].severity, Severity::Error);
        assert_eq!(block.items[1].severity, Severity::Warning);
    }

    #[tokio::test]
    async fn truncates_to_max_per_file() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(
            LspConfig {
                max_diagnostics_per_file: 3,
                ..LspConfig::default()
            },
            dir.path().to_path_buf(),
        );
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        let fake = Arc::new(FakeTransport::new(
            (0..10)
                .map(|i| Diagnostic {
                    line: i + 1,
                    column: 1,
                    severity: Severity::Error,
                    message: format!("err {i}"),
                })
                .collect(),
        ));
        mgr.install_test_transport(Language::Rust, fake).await;

        let block = mgr.diagnostics_for(&path, 1).await.expect("has block");
        assert_eq!(block.items.len(), 3);
    }

    #[tokio::test]
    async fn render_blocks_concatenates() {
        let blocks = vec![
            DiagnosticBlock {
                file: PathBuf::from("a.rs"),
                items: vec![Diagnostic {
                    line: 1,
                    column: 1,
                    severity: Severity::Error,
                    message: "err in a".to_string(),
                }],
            },
            DiagnosticBlock {
                file: PathBuf::from("b.rs"),
                items: vec![Diagnostic {
                    line: 2,
                    column: 2,
                    severity: Severity::Error,
                    message: "err in b".to_string(),
                }],
            },
        ];
        let rendered = render_blocks(&blocks);
        assert!(rendered.contains("file=\"a.rs\""));
        assert!(rendered.contains("file=\"b.rs\""));
    }

    /// Outside the workspace the full path is kept — a bare file name made
    /// two `mod.rs` in different directories indistinguishable.
    #[tokio::test]
    async fn relative_path_keeps_full_path_when_outside_workspace() {
        let workspace = PathBuf::from("/foo/bar");
        let path = PathBuf::from("/baz/qux.rs");
        assert_eq!(
            relative_to_workspace(&workspace, &path).await,
            PathBuf::from("/baz/qux.rs")
        );
    }

    #[test]
    fn config_resolve_uses_overrides() {
        let mut cfg = LspConfig::default();
        cfg.servers.insert(
            "rust".to_string(),
            vec!["custom-rls".to_string(), "--lsp".to_string()],
        );
        let (cmd, args) = cfg.resolve_command(Language::Rust).unwrap();
        assert_eq!(cmd, "custom-rls");
        assert_eq!(args, vec!["--lsp".to_string()]);
    }

    #[test]
    fn config_resolve_falls_back_to_registry() {
        let cfg = LspConfig::default();
        let (cmd, _) = cfg.resolve_command(Language::Rust).unwrap();
        assert_eq!(cmd, "rust-analyzer");
    }

    // === round-4 TODO-45: navigation_request =================================

    /// Same guard on the navigation path: the scripted transport would
    /// answer if reached.
    #[tokio::test]
    async fn navigation_request_returns_none_when_disabled() {
        let mgr = LspManager::new(
            LspConfig {
                enabled: false,
                ..LspConfig::default()
            },
            PathBuf::from("/tmp"),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();
        let fake = Arc::new(FakeTransport::with_responses(
            Vec::new(),
            vec![Ok(json!({ "ok": true }))],
        ));
        mgr.install_test_transport(Language::Rust, fake.clone())
            .await;

        assert!(
            mgr.navigation_request(&path, LspNavigationMethod::Hover, json!({}))
                .await
                .is_none()
        );
        assert_eq!(
            fake.call_count(),
            0,
            "a disabled manager must not consult the server"
        );
    }

    #[tokio::test]
    async fn navigation_request_returns_none_for_unknown_language() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("notes.txt");
        tokio::fs::write(&path, b"hi").await.unwrap();
        assert!(
            mgr.navigation_request(&path, LspNavigationMethod::Hover, json!({}))
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn navigation_request_syncs_document_and_returns_scripted_result() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        let fake = Arc::new(FakeTransport::with_responses(
            Vec::new(),
            vec![Ok(json!([
                { "uri": "file:///elsewhere/bar.rs", "range": {
                    "start": { "line": 3, "character": 4 },
                    "end": { "line": 3, "character": 9 }
                }}
            ]))],
        ));
        mgr.install_test_transport(Language::Rust, fake.clone())
            .await;

        let result = mgr
            .navigation_request(
                &path,
                LspNavigationMethod::Definition,
                json!({ "position": { "line": 0, "character": 3 } }),
            )
            .await
            .expect("scripted response surfaces");
        assert_eq!(result[0]["uri"], json!("file:///elsewhere/bar.rs"));
        // The zero-wait diagnostics call performed the document sync.
        assert_eq!(fake.call_count(), 1);
    }

    #[tokio::test]
    async fn navigation_request_fills_document_uri_into_params() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        // Capture the params the transport actually received by bouncing
        // them back through the scripted response.
        let captured: Arc<AsyncMutex<Vec<Value>>> = Arc::new(AsyncMutex::new(Vec::new()));
        struct CapturingTransport {
            captured: Arc<AsyncMutex<Vec<Value>>>,
        }
        #[async_trait]
        impl LspTransport for CapturingTransport {
            async fn diagnostics_for(
                &self,
                _path: &Path,
                _text: &str,
                _wait: Duration,
            ) -> anyhow::Result<Vec<Diagnostic>> {
                Ok(Vec::new())
            }
            async fn request(&self, _method: &str, params: Value) -> anyhow::Result<Value> {
                self.captured.lock().await.push(params);
                Ok(Value::Null)
            }
            async fn shutdown(&self) {}
        }
        mgr.install_test_transport(
            Language::Rust,
            Arc::new(CapturingTransport {
                captured: captured.clone(),
            }),
        )
        .await;

        let result = mgr
            .navigation_request(
                &path,
                LspNavigationMethod::Hover,
                json!({ "position": { "line": 0, "character": 0 } }),
            )
            .await
            .expect("null is a server answer, not unavailability");
        assert!(result.is_null());

        let params = captured.lock().await.pop().expect("request captured");
        let uri = params["textDocument"]["uri"].as_str().expect("uri filled");
        assert!(
            uri.starts_with("file://"),
            "uri filled by the manager: {uri}"
        );
        assert!(uri.ends_with("foo.rs"), "uri names the file: {uri}");
    }

    #[tokio::test]
    async fn navigation_request_maps_transport_error_to_none() {
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();

        mgr.install_test_transport(
            Language::Rust,
            Arc::new(FakeTransport::with_responses(
                Vec::new(),
                vec![Err(anyhow::anyhow!("server exploded"))],
            )),
        )
        .await;

        assert!(
            mgr.navigation_request(&path, LspNavigationMethod::Definition, json!({}))
                .await
                .is_none()
        );
    }

    /// A transport whose document sync fails cannot send again. The
    /// navigation path used to answer `None` and keep it cached, so every
    /// later `lsp_navigate` hit the same dead server until an edit evicted it.
    #[tokio::test]
    async fn navigation_request_evicts_a_transport_that_cannot_send() {
        struct DeadWriter;
        #[async_trait]
        impl LspTransport for DeadWriter {
            async fn diagnostics_for(
                &self,
                _path: &Path,
                _text: &str,
                _wait: Duration,
            ) -> anyhow::Result<Vec<Diagnostic>> {
                Err(anyhow::anyhow!("LSP outbound channel closed"))
            }
            async fn request(&self, _method: &str, _params: Value) -> anyhow::Result<Value> {
                unreachable!("no request is sent after a failed document sync")
            }
            async fn shutdown(&self) {}
        }
        let dir = tempfile::tempdir().unwrap();
        let mgr = LspManager::new(LspConfig::default(), dir.path().to_path_buf());
        let path = dir.path().join("foo.rs");
        tokio::fs::write(&path, b"fn main() {}").await.unwrap();
        mgr.transports
            .lock()
            .await
            .insert(Language::Rust, Arc::new(DeadWriter));

        assert!(
            mgr.navigation_request(&path, LspNavigationMethod::Definition, json!({}))
                .await
                .is_none()
        );
        assert!(
            !mgr.transports.lock().await.contains_key(&Language::Rust),
            "the dead transport is dropped so the next call respawns"
        );
    }
}
