//! Slop Ledger — durable tracking of unresolved architectural residue.
//!
//! AI agents often leave behind invisible "slop" after a task:
//! compatibility shims, unmigrated callers, duplicated concepts,
//! naming drift, stale docs/tests, suspected dead code, and tool gaps.
//!
//! The Slop Ledger makes this residue **visible and queryable** so the
//! next agent (or human) doesn't rediscover it, amplify it, or mistake
//! it for intended architecture.
//!
//! ## Design
//!
//! - **Storage**: `~/.codesmith/slop_ledger/slop_ledger.json` (a JSON object
//!   holding an `entries` array).
//! - **Schema**: each entry has a bucket, severity, confidence, owner,
//!   source links, status, cleanup recommendation, and timestamps.
//! - **Tools**: `slop_ledger_append`, `slop_ledger_query`,
//!   `slop_ledger_update`, `slop_ledger_export`.
//! - **Integration**: entries can link to durable tasks and threads;
//!   the export path produces a redacted Markdown handoff suitable for
//!   GitHub issues or compaction relays.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io;
use std::path::PathBuf;
use uuid::Uuid;

use crate::tools::spec::{
    ApprovalRequirement, ToolCapability, ToolContext, ToolError, ToolResult, ToolSpec, required_str,
};

// ── Enums ──────────────────────────────────────────────────────────────────

/// Classification bucket for a slop entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlopBucket {
    RetainedCompatibility,
    UnmigratedCallers,
    DuplicateConcepts,
    NamingDrift,
    StaleDocs,
    StaleTests,
    SuspectedDeadCode,
    UnverifiedPublicBehavior,
    ToolGaps,
    AcceptedDebt,
}

impl SlopBucket {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RetainedCompatibility => "retained_compatibility",
            Self::UnmigratedCallers => "unmigrated_callers",
            Self::DuplicateConcepts => "duplicate_concepts",
            Self::NamingDrift => "naming_drift",
            Self::StaleDocs => "stale_docs",
            Self::StaleTests => "stale_tests",
            Self::SuspectedDeadCode => "suspected_dead_code",
            Self::UnverifiedPublicBehavior => "unverified_public_behavior",
            Self::ToolGaps => "tool_gaps",
            Self::AcceptedDebt => "accepted_debt",
        }
    }

    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "retained_compatibility" => Some(Self::RetainedCompatibility),
            "unmigrated_callers" => Some(Self::UnmigratedCallers),
            "duplicate_concepts" => Some(Self::DuplicateConcepts),
            "naming_drift" => Some(Self::NamingDrift),
            "stale_docs" => Some(Self::StaleDocs),
            "stale_tests" => Some(Self::StaleTests),
            "suspected_dead_code" => Some(Self::SuspectedDeadCode),
            "unverified_public_behavior" => Some(Self::UnverifiedPublicBehavior),
            "tool_gaps" => Some(Self::ToolGaps),
            "accepted_debt" => Some(Self::AcceptedDebt),
            _ => None,
        }
    }

    #[allow(dead_code)]
    pub fn all_buckets() -> &'static [SlopBucket] {
        &[
            Self::RetainedCompatibility,
            Self::UnmigratedCallers,
            Self::DuplicateConcepts,
            Self::NamingDrift,
            Self::StaleDocs,
            Self::StaleTests,
            Self::SuspectedDeadCode,
            Self::UnverifiedPublicBehavior,
            Self::ToolGaps,
            Self::AcceptedDebt,
        ]
    }
}

/// Severity of the residue.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlopSeverity {
    Critical,
    High,
    Medium,
    Low,
    Info,
}

impl SlopSeverity {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "critical" => Some(Self::Critical),
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            "info" => Some(Self::Info),
            _ => None,
        }
    }
}

/// Confidence in the assessment.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlopConfidence {
    Certain,
    High,
    Medium,
    Low,
}

impl SlopConfidence {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "certain" => Some(Self::Certain),
            "high" => Some(Self::High),
            "medium" => Some(Self::Medium),
            "low" => Some(Self::Low),
            _ => None,
        }
    }
}

/// Lifecycle status of a slop entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlopEntryStatus {
    Open,
    InProgress,
    Resolved,
    Accepted,
    WontFix,
}

impl SlopEntryStatus {
    #[allow(clippy::should_implement_trait)]
    pub fn from_str(s: &str) -> Option<Self> {
        match s.trim().to_lowercase().as_str() {
            "open" => Some(Self::Open),
            "in_progress" | "inprogress" => Some(Self::InProgress),
            "resolved" | "done" => Some(Self::Resolved),
            "accepted" => Some(Self::Accepted),
            "wontfix" | "wont_fix" => Some(Self::WontFix),
            _ => None,
        }
    }
}

// ── Core data structures ───────────────────────────────────────────────────

/// A single slop ledger entry.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlopEntry {
    /// Unique identifier (UUID v4).
    pub id: String,
    /// Classification bucket.
    pub bucket: SlopBucket,
    /// How severe is this residue?
    pub severity: SlopSeverity,
    /// How confident is the assessment?
    pub confidence: SlopConfidence,
    /// Who owns cleaning this up (person, team, or "auto").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<String>,
    /// Source file paths, URLs, or line references.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub source_links: Vec<String>,
    /// Short title (one line).
    pub title: String,
    /// Detailed description.
    pub description: String,
    /// Current lifecycle status.
    pub status: SlopEntryStatus,
    /// Suggested cleanup action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cleanup_recommendation: Option<String>,
    /// ISO 8601 creation timestamp.
    pub created_at: String,
    /// ISO 8601 last-updated timestamp.
    pub updated_at: String,
    /// Optional linked durable task id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Optional linked thread id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
}

impl SlopEntry {
    pub fn new(
        bucket: SlopBucket,
        severity: SlopSeverity,
        confidence: SlopConfidence,
        title: String,
        description: String,
    ) -> Self {
        let now = chrono::Utc::now().to_rfc3339();
        Self {
            id: Uuid::new_v4().to_string(),
            bucket,
            severity,
            confidence,
            owner: None,
            source_links: Vec::new(),
            title,
            description,
            status: SlopEntryStatus::Open,
            cleanup_recommendation: None,
            created_at: now.clone(),
            updated_at: now,
            task_id: None,
            thread_id: None,
        }
    }
}

// ── Query filter ───────────────────────────────────────────────────────────

/// Filter for querying ledger entries.
#[derive(Debug, Clone, Default)]
pub struct SlopLedgerFilter {
    pub bucket: Option<SlopBucket>,
    pub severity: Option<SlopSeverity>,
    pub status: Option<SlopEntryStatus>,
    pub search: Option<String>, // fuzzy match title + description
    pub limit: Option<usize>,
}

/// Parse an optional enum filter for the query/export tools: absent →
/// `None`; present-but-invalid → `invalid_input`. The old
/// `.and_then(from_str)` chain silently dropped a typo'd value
/// ("staledoc") to `None`, making the query return ALL entries — the
/// opposite of what the caller asked for.
fn parse_enum_filter<T>(
    input: &Value,
    key: &'static str,
    parse: fn(&str) -> Option<T>,
) -> Result<Option<T>, ToolError> {
    match input.get(key) {
        None => Ok(None),
        Some(v) => {
            let s = v.as_str().ok_or_else(|| {
                ToolError::invalid_input(format!("invalid '{key}' (must be a string): {v}"))
            })?;
            parse(s).map(Some).ok_or_else(|| {
                ToolError::invalid_input(format!("invalid value for '{key}': {s:?}"))
            })
        }
    }
}

// ── Ledger (collection + persistence) ──────────────────────────────────────

/// The slop ledger — a collection of entries with JSON file persistence.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlopLedger {
    entries: Vec<SlopEntry>,
    #[serde(skip)]
    ledger_path: PathBuf,
}

impl SlopLedger {
    /// Resolve the default ledger path.
    pub fn default_path() -> io::Result<PathBuf> {
        codesmith_config::resolve_state_dir("slop_ledger")
            .map(|p| p.join("slop_ledger.json"))
            .map_err(io::Error::other)
    }

    /// Load ledger from the default path, returning an empty ledger if the
    /// file doesn't exist.
    pub fn load() -> io::Result<Self> {
        let path = Self::default_path()?;
        Self::load_at(&path)
    }

    /// Load ledger from a specific path.
    pub fn load_at(path: &std::path::Path) -> io::Result<Self> {
        if !path.exists() {
            return Ok(Self {
                entries: Vec::new(),
                ledger_path: path.to_path_buf(),
            });
        }
        let data = fs::read_to_string(path)?;
        let mut ledger: SlopLedger = serde_json::from_str(&data).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("failed to parse slop ledger JSON: {e}"),
            )
        })?;
        ledger.ledger_path = path.to_path_buf();
        Ok(ledger)
    }

    /// Persist the ledger to disk.
    pub fn save(&self) -> io::Result<()> {
        if let Some(parent) = self.ledger_path.parent() {
            fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(self)
            .map_err(|e| io::Error::other(format!("serialization error: {e}")))?;
        crate::utils::write_atomic(&self.ledger_path, data.as_bytes())
    }

    /// Append one or more entries. Returns the new entry count and
    /// the short ids of the appended entries.
    pub fn append(&mut self, entries: Vec<SlopEntry>) -> (usize, Vec<String>) {
        let ids: Vec<String> = entries.iter().map(|e| short_id(&e.id)).collect();
        self.entries.extend(entries);
        (self.entries.len(), ids)
    }

    /// Return the total number of entries.
    #[must_use]
    #[allow(dead_code)]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether the ledger is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Query entries matching the filter.
    pub fn query(&self, filter: &SlopLedgerFilter) -> Vec<&SlopEntry> {
        let mut results: Vec<&SlopEntry> = self
            .entries
            .iter()
            .filter(|e| {
                if let Some(bucket) = &filter.bucket
                    && e.bucket != *bucket
                {
                    return false;
                }
                if let Some(severity) = &filter.severity
                    && e.severity != *severity
                {
                    return false;
                }
                if let Some(status) = &filter.status
                    && e.status != *status
                {
                    return false;
                }
                if let Some(search) = &filter.search {
                    let q = search.to_lowercase();
                    if !e.title.to_lowercase().contains(&q)
                        && !e.description.to_lowercase().contains(&q)
                    {
                        return false;
                    }
                }
                true
            })
            .collect();

        if let Some(limit) = filter.limit {
            results.truncate(limit);
        }
        results
    }

    /// Find an entry by id (first prefix match). Prefer
    /// [`Self::resolve_mut`], which rejects empty, unknown, and ambiguous
    /// id prefixes instead of silently updating an arbitrary entry.
    pub fn find_mut(&mut self, id: &str) -> Option<&mut SlopEntry> {
        self.entries.iter_mut().find(|e| e.id.starts_with(id))
    }

    /// Resolve an id or unique prefix; fails on empty (which matched EVERY
    /// entry), unknown, and ambiguous prefixes (which silently updated an
    /// arbitrary first match).
    pub fn resolve_mut(&mut self, id: &str) -> Result<&mut SlopEntry, String> {
        if id.is_empty() {
            return Err("entry id prefix must not be empty".to_string());
        }
        let matches: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.id.starts_with(id))
            .map(|(index, _)| index)
            .collect();
        match matches.as_slice() {
            &[index] => Ok(&mut self.entries[index]),
            [] => Err(format!("no slop ledger entry matches id '{id}'")),
            _ => Err(format!(
                "slop ledger id '{id}' is ambiguous ({} matches); use the full id",
                matches.len()
            )),
        }
    }

    /// How many entries an id or prefix matches.
    fn count_matches(&self, id: &str) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.id.starts_with(id))
            .count()
    }

    /// Update an entry's status (and optionally other fields) and save.
    ///
    /// `Ok(None)` means no entry matches `id`. An empty or ambiguous prefix
    /// is refused with an [`io::ErrorKind::InvalidInput`] error carrying the
    /// reason: reported as "no entry found" it denied that the entries
    /// exist, and a retry with the same prefix failed the same way.
    pub fn update_status(
        &mut self,
        id: &str,
        status: SlopEntryStatus,
        cleanup_recommendation: Option<String>,
    ) -> io::Result<Option<&SlopEntry>> {
        let full_id = {
            let entry = match self.resolve_mut(id) {
                Ok(e) => e,
                Err(reason) => {
                    return if id.is_empty() || self.count_matches(id) > 1 {
                        Err(io::Error::new(io::ErrorKind::InvalidInput, reason))
                    } else {
                        Ok(None)
                    };
                }
            };
            entry.status = status;
            entry.updated_at = chrono::Utc::now().to_rfc3339();
            if let Some(rec) = cleanup_recommendation {
                entry.cleanup_recommendation = Some(rec);
            }
            entry.id.clone()
        };
        self.save()?;
        // Return a shared ref to the updated entry.
        Ok(self.entries.iter().find(|e| e.id == full_id))
    }

    /// Export all entries as a Markdown string suitable for handoff or
    /// GitHub issue body.
    pub fn export_markdown(
        &self,
        title: Option<&str>,
        filter: Option<&SlopLedgerFilter>,
    ) -> String {
        let entries: Vec<&SlopEntry> = match filter {
            Some(f) => self.query(f),
            None => self.entries.iter().collect(),
        };

        let heading = title.unwrap_or("Slop Ledger Export");
        let mut out = format!("# {heading}\n\n");
        out.push_str(&format!(
            "_Generated at {} — {} entries_\n\n",
            chrono::Utc::now().format("%Y-%m-%d %H:%M UTC"),
            entries.len()
        ));

        if entries.is_empty() {
            out.push_str("_(no entries)_\n");
            return out;
        }

        // Group by bucket
        use std::collections::BTreeMap;
        let mut by_bucket: BTreeMap<&str, Vec<&&SlopEntry>> = BTreeMap::new();
        for e in &entries {
            by_bucket.entry(e.bucket.as_str()).or_default().push(e);
        }

        for (bucket_name, bucket_entries) in &by_bucket {
            out.push_str(&format!("## {bucket_name}\n\n"));
            out.push_str("| ID | Severity | Confidence | Status | Title | Source |\n");
            out.push_str("|---|---|---|---|---|---|\n");
            for e in bucket_entries {
                let source = e.source_links.first().map(|s| s.as_str()).unwrap_or("-");
                let title = truncate_str(&e.title, 60);
                out.push_str(&format!(
                    "| {} | {:?} | {:?} | {:?} | {} | {} |\n",
                    short_id(&e.id),
                    e.severity,
                    e.confidence,
                    e.status,
                    md_table_cell(&title),
                    md_table_cell(source),
                ));
            }
            out.push('\n');

            // Detailed entries
            for e in bucket_entries {
                out.push_str(&format!("### {} — {}\n\n", short_id(&e.id), e.title));
                out.push_str(&format!("- **Severity**: {:?}\n", e.severity));
                out.push_str(&format!("- **Confidence**: {:?}\n", e.confidence));
                out.push_str(&format!("- **Status**: {:?}\n", e.status));
                if let Some(ref owner) = e.owner {
                    out.push_str(&format!("- **Owner**: {owner}\n"));
                }
                if !e.source_links.is_empty() {
                    out.push_str("- **Sources**:\n");
                    for link in &e.source_links {
                        out.push_str(&format!("  - {link}\n"));
                    }
                }
                out.push_str(&format!("\n{}\n", e.description));
                if let Some(ref rec) = e.cleanup_recommendation {
                    out.push_str(&format!("\n**Cleanup**: {rec}\n"));
                }
                out.push_str("\n---\n\n");
            }
        }

        redact_exported_text(&mut out);
        out
    }

    /// Summary counts by bucket and status — useful for quick display.
    pub fn summary(&self) -> String {
        use std::collections::BTreeMap;
        let mut by_bucket: BTreeMap<&str, usize> = BTreeMap::new();
        let mut open_count = 0usize;
        let mut resolved_count = 0usize;
        let mut accepted_count = 0usize;

        for e in &self.entries {
            *by_bucket.entry(e.bucket.as_str()).or_default() += 1;
            match e.status {
                SlopEntryStatus::Resolved => resolved_count += 1,
                SlopEntryStatus::Accepted | SlopEntryStatus::WontFix => accepted_count += 1,
                _ => open_count += 1,
            }
        }

        let mut out = format!(
            "Slop Ledger: {} total | {} open | {} resolved | {} accepted\n",
            self.entries.len(),
            open_count,
            resolved_count,
            accepted_count
        );
        for (bucket, count) in &by_bucket {
            out.push_str(&format!("  {bucket}: {count}\n"));
        }
        redact_exported_text(&mut out);
        out
    }
}

// ── Tools ──────────────────────────────────────────────────────────────────

/// `slop_ledger_append` — append one or more entries to the slop ledger.
pub struct SlopLedgerAppendTool;

#[async_trait]
impl ToolSpec for SlopLedgerAppendTool {
    fn name(&self) -> &'static str {
        "slop_ledger_append"
    }

    fn description(&self) -> &'static str {
        "Append one or more entries to the slop ledger — a durable record of \
         unresolved architectural residue (compatibility shims, unmigrated \
         callers, duplicate concepts, stale docs/tests, suspected dead code, \
         tool gaps, etc.). Use this when you complete a task and notice \
         residue that should be tracked for future cleanup. Each entry needs \
         a bucket, severity, confidence, title, and description."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "entries": {
                    "type": "array",
                    "description": "One or more slop entries to append.",
                    "items": {
                        "type": "object",
                        "properties": {
                            "bucket": {
                                "type": "string",
                                "description": "One of: retained_compatibility, unmigrated_callers, duplicate_concepts, naming_drift, stale_docs, stale_tests, suspected_dead_code, unverified_public_behavior, tool_gaps, accepted_debt"
                            },
                            "severity": {
                                "type": "string",
                                "description": "critical | high | medium | low | info"
                            },
                            "confidence": {
                                "type": "string",
                                "description": "certain | high | medium | low"
                            },
                            "title": {
                                "type": "string",
                                "description": "Short title (one line)"
                            },
                            "description": {
                                "type": "string",
                                "description": "Detailed description of the residue"
                            },
                            "owner": {
                                "type": "string",
                                "description": "Optional: who should clean this up?"
                            },
                            "source_links": {
                                "type": "array",
                                "items": {"type": "string"},
                                "description": "Optional: file paths or URLs"
                            }
                        },
                        "required": ["bucket", "severity", "confidence", "title", "description"]
                    }
                }
            },
            "required": ["entries"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::WritesFiles]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, context: &ToolContext) -> Result<ToolResult, ToolError> {
        let entries_val = input
            .get("entries")
            .and_then(|v| v.as_array())
            // `[]` would append nothing yet still save the file and report
            // "Appended 0 slop ledger entries (N total): " with a dangling
            // colon — reject it like the schema text says.
            .filter(|a| !a.is_empty())
            .ok_or_else(|| ToolError::invalid_input("'entries' must be a non-empty array"))?;

        let mut appended = Vec::new();
        for entry_val in entries_val {
            let bucket_str = required_str(entry_val, "bucket")?;
            let bucket = SlopBucket::from_str(bucket_str).ok_or_else(|| {
                ToolError::invalid_input(format!("unknown bucket: '{bucket_str}'"))
            })?;

            let severity = SlopSeverity::from_str(required_str(entry_val, "severity")?)
                .ok_or_else(|| {
                    ToolError::invalid_input("invalid severity (use critical|high|medium|low|info)")
                })?;

            let confidence = SlopConfidence::from_str(required_str(entry_val, "confidence")?)
                .ok_or_else(|| {
                    ToolError::invalid_input("invalid confidence (use certain|high|medium|low)")
                })?;

            let title = required_str(entry_val, "title")?.to_string();
            let description = required_str(entry_val, "description")?.to_string();

            let mut entry = SlopEntry::new(bucket, severity, confidence, title, description);

            if let Some(owner) = entry_val.get("owner").and_then(|v| v.as_str()) {
                entry.owner = Some(owner.to_string());
            }
            if let Some(links) = entry_val.get("source_links").and_then(|v| v.as_array()) {
                entry.source_links = links
                    .iter()
                    .filter_map(|v| v.as_str().map(String::from))
                    .collect();
            }

            // Attach active task/thread context if available
            if let Some(ref task_id) = context.runtime.active_task_id {
                entry.task_id = Some(task_id.clone());
            }
            if let Some(ref thread_id) = context.runtime.active_thread_id {
                entry.thread_id = Some(thread_id.clone());
            }

            appended.push(entry);
        }

        // load/save touch the disk (save fsyncs via write_atomic), so the
        // whole serialized read-append-write runs on the blocking pool.
        let (total, ids) =
            tokio::task::spawn_blocking(move || -> Result<(usize, Vec<String>), ToolError> {
                let _io_guard = ledger_io_lock();
                let mut ledger = SlopLedger::load().map_err(|e| {
                    ToolError::execution_failed(format!("failed to load slop ledger: {e}"))
                })?;
                let appended = ledger.append(appended);
                ledger.save().map_err(|e| {
                    ToolError::execution_failed(format!("failed to save slop ledger: {e}"))
                })?;
                Ok(appended)
            })
            .await
            .map_err(|e| {
                ToolError::execution_failed(format!("slop ledger append task failed: {e}"))
            })??;
        let appended_count = ids.len();

        Ok(ToolResult::success(format!(
            "Appended {} slop ledger entr{} ({} total): {}",
            appended_count,
            if appended_count == 1 { "y" } else { "ies" },
            total,
            ids.join(", ")
        )))
    }
}

/// `slop_ledger_query` — query the slop ledger.
pub struct SlopLedgerQueryTool;

#[async_trait]
impl ToolSpec for SlopLedgerQueryTool {
    fn name(&self) -> &'static str {
        "slop_ledger_query"
    }

    fn description(&self) -> &'static str {
        "Query the slop ledger for unresolved architectural residue. \
         Filter by bucket, severity, status, or text search."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "bucket": {
                    "type": "string",
                    "description": "Optional: filter by bucket"
                },
                "severity": {
                    "type": "string",
                    "description": "Optional: filter by severity"
                },
                "status": {
                    "type": "string",
                    "description": "Optional: filter by status"
                },
                "search": {
                    "type": "string",
                    "description": "Optional: fuzzy text search in title and description"
                },
                "limit": {
                    "type": "integer",
                    "description": "Optional: max results (default 50)"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let filter = SlopLedgerFilter {
            bucket: parse_enum_filter(&input, "bucket", SlopBucket::from_str)?,
            severity: parse_enum_filter(&input, "severity", SlopSeverity::from_str)?,
            status: parse_enum_filter(&input, "status", SlopEntryStatus::from_str)?,
            search: input
                .get("search")
                .and_then(|v| v.as_str())
                .map(String::from),
            // A malformed limit (negative, fractional, string) is an error,
            // not a silent fallback to 50.
            limit: match input.get("limit") {
                None => Some(50),
                Some(v) => {
                    let n = v.as_u64().ok_or_else(|| {
                        ToolError::invalid_input(format!(
                            "invalid 'limit' (must be a non-negative integer): {v}"
                        ))
                    })?;
                    Some(n.min(usize::MAX as u64) as usize)
                }
            },
        };

        let ledger = tokio::task::spawn_blocking(SlopLedger::load)
            .await
            .map_err(|e| ToolError::execution_failed(format!("slop ledger load task failed: {e}")))?
            .map_err(|e| ToolError::execution_failed(format!("failed to load slop ledger: {e}")))?;

        if ledger.is_empty() {
            return Ok(ToolResult::success("Slop ledger is empty."));
        }

        // Report the pre-truncation match count: `query` truncates to
        // `limit`, and "Found N" on the truncated count misled the caller
        // about total matches.
        let mut count_filter = filter.clone();
        count_filter.limit = None;
        let total = ledger.query(&count_filter).len();
        let results = ledger.query(&filter);
        let mut out = if total > results.len() {
            format!(
                "Found {total} matching slop ledger entries (showing first {}):\n\n",
                results.len()
            )
        } else {
            format!("Found {total} matching slop ledger entries:\n\n")
        };
        for entry in &results {
            out.push_str(&format!(
                "- [{}] **{}** ({:?} | {:?} | {:?}) — {}\n",
                short_id(&entry.id),
                entry.bucket.as_str(),
                entry.severity,
                entry.confidence,
                entry.status,
                entry.title
            ));
            if let Some(ref desc) = entry.description.lines().next() {
                out.push_str(&format!("  {desc}\n"));
            }
        }
        // Entry titles/descriptions are captured from transcript text;
        // the other read paths (`export_markdown`, `summary`) redact, and
        // this tool output enters the model transcript too.
        redact_exported_text(&mut out);
        Ok(ToolResult::success(out))
    }
}

/// `slop_ledger_update` — update an entry's status.
pub struct SlopLedgerUpdateTool;

#[async_trait]
impl ToolSpec for SlopLedgerUpdateTool {
    fn name(&self) -> &'static str {
        "slop_ledger_update"
    }

    fn description(&self) -> &'static str {
        "Update a slop ledger entry's status (e.g., mark as resolved, accepted, or in-progress)."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": {
                    "type": "string",
                    "description": "The entry ID (or prefix) to update"
                },
                "status": {
                    "type": "string",
                    "description": "New status: open | in_progress | resolved | accepted | wontfix"
                },
                "cleanup_recommendation": {
                    "type": "string",
                    "description": "Optional: cleanup notes when resolving or accepting"
                }
            },
            "required": ["id", "status"]
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![ToolCapability::WritesFiles]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let id = required_str(&input, "id")?.to_string();
        let status =
            SlopEntryStatus::from_str(required_str(&input, "status")?).ok_or_else(|| {
                ToolError::invalid_input(
                    "invalid status (use open|in_progress|resolved|accepted|wontfix)",
                )
            })?;

        let cleanup = input
            .get("cleanup_recommendation")
            .and_then(|v| v.as_str())
            .map(String::from);

        // load/save touch the disk (save fsyncs via write_atomic), so the
        // whole serialized load-update-save runs on the blocking pool.
        tokio::task::spawn_blocking(move || -> Result<ToolResult, ToolError> {
            let _io_guard = ledger_io_lock();
            let mut ledger = SlopLedger::load().map_err(|e| {
                ToolError::execution_failed(format!("failed to load slop ledger: {e}"))
            })?;

            match ledger.update_status(&id, status, cleanup) {
                Ok(Some(entry)) => Ok(ToolResult::success(format!(
                    "Updated slop ledger entry {} ({}) → {:?}",
                    short_id(&entry.id),
                    entry.title,
                    entry.status
                ))),
                Ok(None) => Ok(ToolResult::success(format!(
                    "No slop ledger entry found matching '{id}'. Use slop_ledger_query to list entries."
                ))),
                // A refused id (empty or ambiguous): the reason is for the model.
                Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => {
                    Err(ToolError::invalid_input(e.to_string()))
                }
                Err(e) => Err(ToolError::execution_failed(format!(
                    "failed to update slop ledger: {e}"
                ))),
            }
        })
        .await
        .map_err(|e| {
            ToolError::execution_failed(format!("slop ledger update task failed: {e}"))
        })?
    }
}

/// `slop_ledger_export` — export ledger as Markdown.
pub struct SlopLedgerExportTool;

#[async_trait]
impl ToolSpec for SlopLedgerExportTool {
    fn name(&self) -> &'static str {
        "slop_ledger_export"
    }

    fn description(&self) -> &'static str {
        "Export the slop ledger as a Markdown report. Use this for handoffs, \
         compaction relays, or GitHub issue creation. The output is suitable \
         for pasting directly into a GitHub issue body."
    }

    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "Optional: report title (default 'Slop Ledger Export')"
                },
                "bucket": {
                    "type": "string",
                    "description": "Optional: filter by bucket"
                },
                "severity": {
                    "type": "string",
                    "description": "Optional: filter by severity"
                },
                "status": {
                    "type": "string",
                    "description": "Optional: filter by status"
                }
            }
        })
    }

    fn capabilities(&self) -> Vec<ToolCapability> {
        vec![]
    }

    fn approval_requirement(&self) -> ApprovalRequirement {
        ApprovalRequirement::Auto
    }

    fn defer_loading(&self) -> bool {
        true
    }

    async fn execute(&self, input: Value, _context: &ToolContext) -> Result<ToolResult, ToolError> {
        let title = input.get("title").and_then(|v| v.as_str());

        let filter = if input.get("bucket").is_some()
            || input.get("severity").is_some()
            || input.get("status").is_some()
        {
            Some(SlopLedgerFilter {
                bucket: parse_enum_filter(&input, "bucket", SlopBucket::from_str)?,
                severity: parse_enum_filter(&input, "severity", SlopSeverity::from_str)?,
                status: parse_enum_filter(&input, "status", SlopEntryStatus::from_str)?,
                ..Default::default()
            })
        } else {
            None
        };

        let ledger = tokio::task::spawn_blocking(SlopLedger::load)
            .await
            .map_err(|e| ToolError::execution_failed(format!("slop ledger load task failed: {e}")))?
            .map_err(|e| ToolError::execution_failed(format!("failed to load slop ledger: {e}")))?;

        let markdown = ledger.export_markdown(title, filter.as_ref());
        Ok(ToolResult::success(markdown))
    }
}

/// Truncate a UTF-8 string to at most `max_chars` characters, appending '…'
/// when truncation occurs. Operates on char boundaries — never panics on
/// multi-byte characters.
fn truncate_str(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let truncated: String = s.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{truncated}…")
}

/// Escape a value destined for a markdown pipe-table cell: a raw `|` would
/// add a phantom column and a newline would break the row. The `{:?}`
/// columns (severity/confidence/status) are quoted by Debug and need no
/// escaping.
fn md_table_cell(s: &str) -> String {
    s.replace('|', "\\|").replace(['\n', '\r'], " ")
}

/// Return a display-safe short id without assuming byte offsets are char
/// boundaries. Ledger ids are normally UUIDs, but imported or hand-edited
/// ledgers may contain shorter or non-ASCII ids.
#[must_use]
pub fn short_id(id: &str) -> String {
    id.chars().take(8).collect()
}

/// Serializes load→mutate→save cycles across the ledger tools in this
/// process. `write_atomic` only makes the individual rename atomic — the
/// read-modify-write cycle around it is not: concurrent tool invocations
/// each loaded the same snapshot and the last save silently discarded the
/// other's entries. The section under the guard is fully synchronous, so
/// a std Mutex is safe on the async executor.
/// Known limitation: process-local — concurrent CLI processes on the same
/// `~/.codesmith` still race (a cross-process file lock would need a new
/// dependency).
fn ledger_io_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Redact sensitive patterns from exported text: API keys and secrets
/// paths. Scan the output for known key prefixes (`sk-`, `Bearer `, `dsk-`)
/// and replace the token until a whitespace / punctuation boundary with
/// `[REDACTED]`. Also normalises fully-qualified secrets directory paths
/// to the portable `~/.codesmith/secrets` form.
fn redact_exported_text(text: &mut String) {
    let prefixes: &[&[u8]] = &[b"sk-", b"Bearer ", b"dsk-"];
    let mut result = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let mut matched = false;
        // Real key prefixes are literal lowercase "sk-"/"Bearer " at a
        // token start; the old case-insensitive substring match mangled
        // ordinary words ("task-", "disk-", "whisk-", "bearer of").
        let at_token_start = i == 0
            || matches!(
                bytes[i - 1],
                b' ' | b'\t' | b'\n' | b'\r' | b'"' | b'\'' | b'(' | b'`' | b'['
            );
        for prefix in prefixes {
            if at_token_start
                && bytes[i..].len() >= prefix.len()
                && bytes[i..i + prefix.len()] == prefix[..]
            {
                // Scan forward to first whitespace or delimiter.
                let end = bytes[i + prefix.len()..]
                    .iter()
                    .position(|b| b.is_ascii_whitespace() || *b == b',' || *b == b';')
                    .map(|p| i + prefix.len() + p)
                    .unwrap_or(bytes.len());
                result.push_str("[REDACTED]");
                i = end;
                matched = true;
                break;
            }
        }
        if !matched {
            // Advance by one char (preserving multi-byte UTF-8 safety).
            let ch = text[i..].chars().next().unwrap();
            result.push(ch);
            i += ch.len_utf8();
        }
    }

    // Normalise secrets directory paths.
    if let Some(home) = dirs::home_dir() {
        {
            let leaf = ".codesmith/secrets";
            let dir = home.join(leaf);
            let prefix = dir.to_string_lossy().to_string();
            result = result.replace(&prefix, "~/.codesmith/secrets");
        }
    }
    *text = result;
}

impl SlopLedger {
    /// Completion-gate / verifier hook: returns `true` when there are
    /// unresolved slop entries (status `Open` or `InProgress`) that the
    /// agent should review before claiming the task is done.
    ///
    /// Tools and engine hooks can call this on claim-of-done to surface
    /// architectural residue the agent may have overlooked.
    #[allow(dead_code)]
    #[must_use]
    pub fn has_open_entries(&self) -> bool {
        self.entries.iter().any(|e| {
            matches!(
                e.status,
                SlopEntryStatus::Open | SlopEntryStatus::InProgress
            )
        })
    }

    /// Return a concise completion-gate summary suitable for a verifier
    /// sub-agent or the claim-of-done prompt. Returns `None` when all
    /// entries are resolved — the caller can then treat the gate as "pass".
    #[allow(dead_code)]
    #[must_use]
    pub fn completion_gate_summary(&self) -> Option<String> {
        let open: Vec<&SlopEntry> = self
            .entries
            .iter()
            .filter(|e| {
                matches!(
                    e.status,
                    SlopEntryStatus::Open | SlopEntryStatus::InProgress
                )
            })
            .collect();
        if open.is_empty() {
            return None;
        }
        let mut out = format!(
            "## ⚠️ SlopLedger gate — {} open slop entries\n\n",
            open.len()
        );
        out.push_str("Review these before claiming completion:\n\n");
        for e in open {
            out.push_str(&format!(
                "- **{}** `{}` ({:?}/{:?}): {}\n",
                e.bucket.as_str(),
                short_id(&e.id),
                e.severity,
                e.confidence,
                truncate_str(&e.title, 80),
            ));
        }
        Some(out)
    }
}

// ── Tests ──────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    // The env lock (`lock_test_env`) must span the async tool-execution
    // tests below: `ScopedCodeSmithHome` redirects `CODESMITH_HOME` and the
    // awaited tool executes read/write the ledger through it, so the guard
    // is deliberately held across await points. These tests run on
    // `#[tokio::test]`'s current-thread runtime, so no other task polled on
    // that thread can contend for the std mutex while it is held.
    #![allow(clippy::await_holding_lock)]

    use super::*;
    use crate::test_support::{ScopedCodeSmithHome, lock_test_env};
    use crate::tools::spec::RuntimeToolServices;
    use tempfile::TempDir;

    fn temp_ledger() -> (TempDir, SlopLedger) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("slop_ledger.json");
        let ledger = SlopLedger {
            entries: Vec::new(),
            ledger_path: path,
        };
        (tmp, ledger)
    }

    #[test]
    fn redaction_keeps_model_ids_and_redacts_keys() {
        // Every model id in the registry starts with `deepseek-`: listed as
        // a key prefix, it replaced the model name with `[REDACTED]` in
        // every ledger read path — the fact that identifies the failing
        // provider path.
        let mut text =
            "fails on `deepseek-v4-flash`; key sk-abcdef0123456789, header Bearer xyz.tmp"
                .to_string();
        redact_exported_text(&mut text);
        assert!(text.contains("fails on `deepseek-v4-flash`"), "{text}");
        assert!(!text.contains("abcdef0123456789"), "{text}");
        assert!(!text.contains("xyz.tmp"), "{text}");
        assert!(text.contains("[REDACTED]"), "{text}");
    }

    #[test]
    fn bucket_roundtrip() {
        for bucket in SlopBucket::all_buckets() {
            let s = bucket.as_str();
            let parsed = SlopBucket::from_str(s);
            assert_eq!(parsed, Some(*bucket), "roundtrip failed for {s}");
        }
    }

    #[test]
    fn append_and_save_load() {
        let (_tmp, mut ledger) = temp_ledger();

        let entry = SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Medium,
            SlopConfidence::High,
            "README is outdated".into(),
            "The README still references v0.7 APIs.".into(),
        );

        let _ = ledger.append(vec![entry]);
        assert_eq!(ledger.len(), 1);
        ledger.save().unwrap();

        let loaded = SlopLedger::load_at(&ledger.ledger_path).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.entries[0].title, "README is outdated");
    }

    #[test]
    fn short_id_handles_short_and_non_ascii_ids() {
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id("abcdefghi"), "abcdefgh");
        assert_eq!(short_id("残渣-ledger-entry"), "残渣-ledge");
    }

    #[test]
    fn display_paths_do_not_panic_on_short_or_non_ascii_ids() {
        let (_tmp, mut ledger) = temp_ledger();

        let mut short = SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Low,
            SlopConfidence::High,
            "short id".into(),
            "desc".into(),
        );
        short.id = "abc".into();

        let mut unicode = SlopEntry::new(
            SlopBucket::ToolGaps,
            SlopSeverity::Medium,
            SlopConfidence::Medium,
            "unicode id".into(),
            "desc".into(),
        );
        unicode.id = "残渣-ledger-entry".into();

        let (_total, ids) = ledger.append(vec![short, unicode]);
        assert_eq!(ids, vec!["abc", "残渣-ledge"]);

        let md = ledger.export_markdown(None, None);
        assert!(md.contains("| abc |"));
        assert!(md.contains("| 残渣-ledge |"));
        assert!(ledger.completion_gate_summary().is_some());
    }

    #[test]
    fn query_by_bucket() {
        let (_tmp, mut ledger) = temp_ledger();

        let _ = ledger.append(vec![
            SlopEntry::new(
                SlopBucket::StaleDocs,
                SlopSeverity::Low,
                SlopConfidence::Certain,
                "doc A".into(),
                "desc A".into(),
            ),
            SlopEntry::new(
                SlopBucket::ToolGaps,
                SlopSeverity::High,
                SlopConfidence::Medium,
                "gap B".into(),
                "desc B".into(),
            ),
        ]);

        let filter = SlopLedgerFilter {
            bucket: Some(SlopBucket::StaleDocs),
            ..Default::default()
        };
        let results = ledger.query(&filter);
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "doc A");
    }

    #[test]
    fn query_by_search() {
        let (_tmp, mut ledger) = temp_ledger();

        // Two entries: with one, the count is 1 whether the search clause
        // filters or is ignored.
        let _ = ledger.append(vec![
            SlopEntry::new(
                SlopBucket::SuspectedDeadCode,
                SlopSeverity::Medium,
                SlopConfidence::Low,
                "dead legacy handler".into(),
                "The legacy handler in src/old.rs appears unused.".into(),
            ),
            SlopEntry::new(
                SlopBucket::StaleDocs,
                SlopSeverity::Low,
                SlopConfidence::High,
                "unrelated note".into(),
                "Nothing to see here.".into(),
            ),
        ]);

        let search = |search: &str| SlopLedgerFilter {
            search: Some(search.to_string()),
            ..Default::default()
        };
        let results = ledger.query(&search("legacy"));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].title, "dead legacy handler");
        // A term neither entry carries: the clause filters, it is not ignored.
        assert_eq!(ledger.query(&search("zzz-no-such-text")).len(), 0);
    }

    #[test]
    fn update_status() {
        let (_tmp, mut ledger) = temp_ledger();

        let entry = SlopEntry::new(
            SlopBucket::NamingDrift,
            SlopSeverity::Low,
            SlopConfidence::High,
            "naming issue".into(),
            "desc".into(),
        );
        let id = entry.id.clone();
        let _ = ledger.append(vec![entry]);
        ledger.save().unwrap();

        let result = ledger
            .update_status(
                &id,
                SlopEntryStatus::Resolved,
                Some("Renamed in #1234".into()),
            )
            .unwrap();
        assert!(result.is_some());

        let loaded = SlopLedger::load_at(&ledger.ledger_path).unwrap();
        assert_eq!(loaded.entries[0].status, SlopEntryStatus::Resolved);
        assert_eq!(
            loaded.entries[0].cleanup_recommendation,
            Some("Renamed in #1234".into())
        );
    }

    #[test]
    fn resolve_mut_rejects_empty_and_ambiguous_ids() {
        let entry = |id: &str| SlopEntry {
            id: id.to_string(),
            ..SlopEntry::new(
                SlopBucket::NamingDrift,
                SlopSeverity::Low,
                SlopConfidence::High,
                "title".into(),
                "desc".into(),
            )
        };
        let mut ledger = SlopLedger {
            entries: vec![entry("slop-aaaa0001"), entry("slop-aaaa0002")],
            ledger_path: std::path::PathBuf::from("/nonexistent/slop.json"),
        };
        // Empty id used to match EVERY entry and mutate the first.
        assert!(ledger.resolve_mut("").is_err());
        // Ambiguous prefix used to silently update an arbitrary entry.
        assert!(ledger.resolve_mut("slop-aaaa").is_err());
        // Unique prefix still resolves.
        assert!(
            ledger
                .resolve_mut("slop-aaaa0001")
                .is_ok_and(|entry| entry.id == "slop-aaaa0001")
        );
    }

    #[test]
    fn update_status_returns_entry_for_prefix_match() {
        let (_tmp, mut ledger) = temp_ledger();

        let entry = SlopEntry::new(
            SlopBucket::NamingDrift,
            SlopSeverity::Low,
            SlopConfidence::High,
            "naming issue".into(),
            "desc".into(),
        );
        let id = entry.id.clone();
        let prefix = short_id(&id);
        let _ = ledger.append(vec![entry]);
        ledger.save().unwrap();

        let result = ledger
            .update_status(&prefix, SlopEntryStatus::Resolved, None)
            .unwrap();

        assert_eq!(result.map(|entry| entry.id.as_str()), Some(id.as_str()));
    }

    #[test]
    fn export_markdown() {
        let (_tmp, mut ledger) = temp_ledger();

        // Pipe and newline in title/source must not corrupt the table row.
        let mut entry = SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Medium,
            SlopConfidence::High,
            "Outdated README | flags\ncrossed lines".into(),
            "The README references removed flags.".into(),
        );
        entry.source_links = vec!["README.md:42 | L43".into()];
        let _ = ledger.append(vec![entry]);

        let md = ledger.export_markdown(Some("Test Export"), None);
        assert!(md.contains("Test Export"));
        assert!(md.contains("stale_docs"));
        assert!(md.contains("Outdated README"));
        assert!(md.contains("README.md:42"));
        // The table row carries the escaped forms: `|` as `\|`, newline as
        // a space (these exact strings cannot come from the raw title,
        // which has a real newline between "flags" and "crossed").
        assert!(md.contains("Outdated README \\| flags crossed lines"));
        assert!(md.contains("README.md:42 \\| L43"));
        // ...and the table row still has the expected 6 cells (count pipes
        // with the escaped `\|` pairs masked out).
        let table_row = md
            .lines()
            .find(|l| l.starts_with("| ") && l.contains("Outdated README"))
            .expect("table row for the entry");
        let unescaped = table_row.replace("\\|", "\u{0}");
        assert_eq!(unescaped.split('|').count(), 8); // 6 cells + 2 edge pipes
    }

    #[test]
    fn summary_counts() {
        let (_tmp, mut ledger) = temp_ledger();

        let mut e1 = SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Medium,
            SlopConfidence::High,
            "doc".into(),
            "desc".into(),
        );
        e1.status = SlopEntryStatus::Open;

        let mut e2 = SlopEntry::new(
            SlopBucket::ToolGaps,
            SlopSeverity::High,
            SlopConfidence::Certain,
            "gap".into(),
            "desc".into(),
        );
        e2.status = SlopEntryStatus::Resolved;

        let mut e3 = SlopEntry::new(
            SlopBucket::AcceptedDebt,
            SlopSeverity::Low,
            SlopConfidence::Medium,
            "debt".into(),
            "desc".into(),
        );
        e3.status = SlopEntryStatus::Accepted;

        let _ = ledger.append(vec![e1, e2, e3]);

        let summary = ledger.summary();
        assert!(summary.contains("3 total"));
        assert!(summary.contains("stale_docs: 1"));
        assert!(summary.contains("tool_gaps: 1"));
        assert!(summary.contains("accepted_debt: 1"));
    }

    // ── Enum parsing ──────────────────────────────────────────────────────

    #[test]
    fn severity_from_str_roundtrips_and_rejects_unknown() {
        for (s, variant) in [
            ("critical", SlopSeverity::Critical),
            ("high", SlopSeverity::High),
            ("medium", SlopSeverity::Medium),
            ("low", SlopSeverity::Low),
            ("info", SlopSeverity::Info),
        ] {
            assert_eq!(SlopSeverity::from_str(s), Some(variant), "exact: {s}");
            assert_eq!(
                SlopSeverity::from_str(&s.to_uppercase()),
                Some(variant),
                "case-insensitive: {s}"
            );
            assert_eq!(
                SlopSeverity::from_str(&format!("  {s}  ")),
                Some(variant),
                "trims whitespace: {s}"
            );
        }
        assert_eq!(SlopSeverity::from_str("urgent"), None);
        assert_eq!(SlopSeverity::from_str(""), None);
    }

    #[test]
    fn confidence_from_str_roundtrips_and_rejects_unknown() {
        for (s, variant) in [
            ("certain", SlopConfidence::Certain),
            ("high", SlopConfidence::High),
            ("medium", SlopConfidence::Medium),
            ("low", SlopConfidence::Low),
        ] {
            assert_eq!(SlopConfidence::from_str(s), Some(variant), "exact: {s}");
            assert_eq!(
                SlopConfidence::from_str(&s.to_uppercase()),
                Some(variant),
                "case-insensitive: {s}"
            );
        }
        assert_eq!(SlopConfidence::from_str("maybe"), None);
        assert_eq!(SlopConfidence::from_str(""), None);
    }

    #[test]
    fn status_from_str_roundtrips_aliases_and_rejects_unknown() {
        for (s, variant) in [
            ("open", SlopEntryStatus::Open),
            ("in_progress", SlopEntryStatus::InProgress),
            ("inprogress", SlopEntryStatus::InProgress),
            ("resolved", SlopEntryStatus::Resolved),
            ("done", SlopEntryStatus::Resolved),
            ("accepted", SlopEntryStatus::Accepted),
            ("wontfix", SlopEntryStatus::WontFix),
            ("wont_fix", SlopEntryStatus::WontFix),
        ] {
            assert_eq!(SlopEntryStatus::from_str(s), Some(variant), "alias: {s}");
        }
        assert_eq!(SlopEntryStatus::from_str("closed"), None);
        assert_eq!(SlopEntryStatus::from_str(""), None);
    }

    // ── Query-filter parsing ──────────────────────────────────────────────

    #[test]
    fn parse_enum_filter_absent_valid_invalid_and_non_string() {
        // Absent key → no filter.
        assert_eq!(
            parse_enum_filter(&json!({}), "severity", SlopSeverity::from_str).unwrap(),
            None
        );
        // Valid value parses.
        assert_eq!(
            parse_enum_filter(
                &json!({"severity": "high"}),
                "severity",
                SlopSeverity::from_str
            )
            .unwrap(),
            Some(SlopSeverity::High)
        );
        // A typo'd value is an error, not a silently-dropped filter that
        // would widen the query to ALL entries.
        let err = parse_enum_filter(
            &json!({"severity": "sevERE"}),
            "severity",
            SlopSeverity::from_str,
        )
        .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("invalid value for 'severity'"));
        // Non-string values are rejected before parsing.
        let err = parse_enum_filter(&json!({"severity": 3}), "severity", SlopSeverity::from_str)
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("must be a string"));
    }

    // ── Persistence ───────────────────────────────────────────────────────

    #[test]
    fn load_at_missing_file_is_empty_and_corrupt_json_fails_loud() {
        let tmp = TempDir::new().unwrap();

        // A missing ledger file is an empty ledger, not an error.
        let missing = tmp.path().join("absent.json");
        let mut ledger = SlopLedger::load_at(&missing).unwrap();
        assert!(ledger.is_empty());
        // The loaded ledger keeps the requested path: save() round-trips there.
        let _ = ledger.append(vec![SlopEntry::new(
            SlopBucket::StaleDocs,
            SlopSeverity::Low,
            SlopConfidence::High,
            "title".into(),
            "desc".into(),
        )]);
        ledger.save().unwrap();
        assert!(missing.exists());
        assert_eq!(SlopLedger::load_at(&missing).unwrap().len(), 1);

        // A corrupt file fails loud with InvalidData instead of answering
        // an empty ledger (which would read as "everything was resolved").
        let corrupt = tmp.path().join("corrupt.json");
        std::fs::write(&corrupt, "{ not json").unwrap();
        let err = SlopLedger::load_at(&corrupt).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
    }

    #[test]
    fn load_and_save_roundtrip_through_default_state_dir() {
        let _guard = lock_test_env();
        let home = ScopedCodeSmithHome::new();

        // No file yet: load() answers an empty ledger instead of failing.
        let mut ledger = SlopLedger::load().unwrap();
        assert!(ledger.is_empty());

        let _ = ledger.append(vec![SlopEntry::new(
            SlopBucket::NamingDrift,
            SlopSeverity::Low,
            SlopConfidence::High,
            "drift".into(),
            "desc".into(),
        )]);
        ledger.save().unwrap();

        // The file landed under the scoped CODESMITH_HOME, not the real one.
        let persisted = home.path().join("slop_ledger").join("slop_ledger.json");
        assert!(persisted.exists());

        let reloaded = SlopLedger::load().unwrap();
        assert_eq!(reloaded.len(), 1);
        assert_eq!(reloaded.entries[0].title, "drift");
    }

    // ── Prefix lookup and lifecycle gate ─────────────────────────────────

    #[test]
    fn find_mut_matches_id_prefix_and_misses_cleanly() {
        let entry = |id: &str| SlopEntry {
            id: id.to_string(),
            ..SlopEntry::new(
                SlopBucket::NamingDrift,
                SlopSeverity::Low,
                SlopConfidence::High,
                "title".into(),
                "desc".into(),
            )
        };
        let mut ledger = SlopLedger {
            entries: vec![entry("slop-aaaa0001"), entry("slop-bbbb0002")],
            ledger_path: std::path::PathBuf::from("/nonexistent/slop.json"),
        };
        assert!(
            ledger
                .find_mut("slop-aaaa")
                .is_some_and(|e| e.id == "slop-aaaa0001")
        );
        // The returned reference mutates the stored entry.
        ledger.find_mut("slop-bbbb").unwrap().title = "renamed".into();
        assert_eq!(ledger.entries[1].title, "renamed");
        // No match → None (no panic, no arbitrary first entry).
        assert!(ledger.find_mut("slop-zzzz").is_none());
    }

    #[test]
    fn has_open_entries_tracks_lifecycle_status() {
        let entry = |status| SlopEntry {
            status,
            ..SlopEntry::new(
                SlopBucket::StaleDocs,
                SlopSeverity::Low,
                SlopConfidence::High,
                "title".into(),
                "desc".into(),
            )
        };
        let mut ledger = SlopLedger::default();
        assert!(!ledger.has_open_entries(), "empty ledger passes the gate");

        let _ = ledger.append(vec![entry(SlopEntryStatus::InProgress)]);
        assert!(ledger.has_open_entries(), "in-progress blocks the gate");

        ledger.entries[0].status = SlopEntryStatus::Open;
        assert!(ledger.has_open_entries(), "open blocks the gate");

        ledger.entries[0].status = SlopEntryStatus::Resolved;
        assert!(!ledger.has_open_entries(), "resolved passes the gate");

        let _ = ledger.append(vec![
            entry(SlopEntryStatus::Accepted),
            entry(SlopEntryStatus::WontFix),
        ]);
        assert!(
            !ledger.has_open_entries(),
            "accepted/wont-fix never block the gate"
        );
    }

    #[test]
    fn ledger_io_lock_releases_and_recovers_from_poison() {
        // Acquire → release → re-acquire without deadlock. The re-acquired
        // guard must be dropped before the poison phase: the mutex is not
        // reentrant, so locking it again from this thread would deadlock.
        {
            let guard = ledger_io_lock();
            drop(guard);
            let _again = ledger_io_lock();
        }

        // A caller that panics while holding the lock poisons it; the next
        // acquisition must recover the guard (the documented stance) instead
        // of panicking here.
        let panicked = std::panic::catch_unwind(|| {
            let _held = ledger_io_lock();
            std::panic::panic_any("poison the slop ledger io lock");
        });
        assert!(panicked.is_err());
        let _recovered = ledger_io_lock();
    }

    // ── Tool surface ──────────────────────────────────────────────────────

    /// Tool context whose runtime services carry an active task/thread, so
    /// the append tool's context-attachment branch is observable.
    fn slop_tool_context() -> ToolContext {
        let mut ctx = ToolContext::new(std::path::PathBuf::from("/tmp/slop-ledger-test-ws"));
        ctx.runtime = RuntimeToolServices {
            active_task_id: Some("task-42".into()),
            active_thread_id: Some("thread-42".into()),
            ..RuntimeToolServices::default()
        };
        ctx
    }

    #[test]
    fn slop_tool_metadata_classifies_write_and_read_tools() {
        // Append/update write the ledger file; query/export are read-only.
        // Approval is Auto across the board: the ledger is product-owned
        // state, not user files.
        assert_eq!(
            SlopLedgerAppendTool.capabilities(),
            vec![ToolCapability::WritesFiles]
        );
        assert_eq!(
            SlopLedgerAppendTool.approval_requirement(),
            ApprovalRequirement::Auto
        );
        assert_eq!(
            SlopLedgerUpdateTool.capabilities(),
            vec![ToolCapability::WritesFiles]
        );
        assert_eq!(
            SlopLedgerUpdateTool.approval_requirement(),
            ApprovalRequirement::Auto
        );
        assert!(SlopLedgerQueryTool.capabilities().is_empty());
        assert_eq!(
            SlopLedgerQueryTool.approval_requirement(),
            ApprovalRequirement::Auto
        );
        assert!(SlopLedgerExportTool.capabilities().is_empty());
        assert_eq!(
            SlopLedgerExportTool.approval_requirement(),
            ApprovalRequirement::Auto
        );
    }

    #[tokio::test]
    async fn append_tool_persists_entries_with_context_links() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();

        let result = SlopLedgerAppendTool
            .execute(
                json!({
                    "entries": [{
                        "bucket": "stale_docs",
                        "severity": "medium",
                        "confidence": "high",
                        "title": "README drift",
                        "description": "README references removed flags.",
                        "owner": "docs-team",
                        "source_links": ["README.md:42"]
                    }]
                }),
                &slop_tool_context(),
            )
            .await
            .expect("append succeeds");
        assert!(result.success);
        assert!(
            result
                .content
                .starts_with("Appended 1 slop ledger entry (1 total): "),
            "{}",
            result.content
        );

        let ledger = SlopLedger::load().unwrap();
        assert_eq!(ledger.len(), 1);
        let entry = &ledger.entries[0];
        assert_eq!(entry.bucket, SlopBucket::StaleDocs);
        assert_eq!(entry.severity, SlopSeverity::Medium);
        assert_eq!(entry.confidence, SlopConfidence::High);
        assert_eq!(entry.title, "README drift");
        assert_eq!(entry.owner.as_deref(), Some("docs-team"));
        assert_eq!(entry.source_links, vec!["README.md:42".to_string()]);
        assert_eq!(entry.status, SlopEntryStatus::Open);
        // Active task/thread context rides the entry.
        assert_eq!(entry.task_id.as_deref(), Some("task-42"));
        assert_eq!(entry.thread_id.as_deref(), Some("thread-42"));
        // The reported short id matches the persisted entry.
        let reported = result.content.rsplit(": ").next().unwrap();
        assert_eq!(reported, short_id(&entry.id));
    }

    #[tokio::test]
    async fn append_tool_rejects_malformed_entries() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let ctx = slop_tool_context();

        // Missing or empty entries array.
        for input in [json!({}), json!({"entries": []})] {
            let err = SlopLedgerAppendTool.execute(input, &ctx).await.unwrap_err();
            assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
            assert!(err.to_string().contains("non-empty array"), "{err}");
        }

        let base = json!({
            "entries": [{
                "bucket": "stale_docs",
                "severity": "medium",
                "confidence": "high",
                "title": "t",
                "description": "d"
            }]
        });
        // Unknown enum values fail loud instead of being dropped.
        for (key, value) in [
            ("bucket", "mystery"),
            ("severity", "urgent"),
            ("confidence", "maybe"),
        ] {
            let mut bad = base.clone();
            bad["entries"].as_array_mut().unwrap()[0]
                .as_object_mut()
                .unwrap()
                .insert(key.to_string(), json!(value));
            let err = SlopLedgerAppendTool.execute(bad, &ctx).await.unwrap_err();
            assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
            assert!(err.to_string().contains(key), "{err}");
        }

        // Missing required field is reported by name (as an invalid-input
        // error carrying a provided-fields hint).
        let mut missing = base.clone();
        missing["entries"].as_array_mut().unwrap()[0]
            .as_object_mut()
            .unwrap()
            .remove("title");
        let err = SlopLedgerAppendTool
            .execute(missing, &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("title"), "{err}");

        // Nothing was persisted by the rejected calls.
        assert!(SlopLedger::load().unwrap().is_empty());
    }

    #[tokio::test]
    async fn query_tool_filters_counts_and_truncates() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();

        let mut ledger = SlopLedger::load().unwrap();
        let _ = ledger.append(vec![
            SlopEntry::new(
                SlopBucket::StaleDocs,
                SlopSeverity::Low,
                SlopConfidence::Certain,
                "Outdated README".into(),
                "mentions removed flags".into(),
            ),
            SlopEntry::new(
                SlopBucket::ToolGaps,
                SlopSeverity::High,
                SlopConfidence::Medium,
                "Missing gap tool".into(),
                "no coverage for workspaces".into(),
            ),
        ]);
        ledger.save().unwrap();

        let ctx = slop_tool_context();

        // Bucket filter narrows to matching entries.
        let result = SlopLedgerQueryTool
            .execute(json!({"bucket": "stale_docs"}), &ctx)
            .await
            .unwrap();
        assert!(
            result
                .content
                .contains("Found 1 matching slop ledger entries"),
            "{}",
            result.content
        );
        assert!(result.content.contains("Outdated README"));
        assert!(!result.content.contains("Missing gap tool"));

        // Text search matches titles case-insensitively.
        let result = SlopLedgerQueryTool
            .execute(json!({"search": "GAP TOOL"}), &ctx)
            .await
            .unwrap();
        assert!(result.content.contains("Missing gap tool"));
        assert!(!result.content.contains("Outdated README"));

        // Truncation reports the pre-truncation match count.
        let result = SlopLedgerQueryTool
            .execute(json!({"limit": 1}), &ctx)
            .await
            .unwrap();
        assert!(
            result
                .content
                .contains("Found 2 matching slop ledger entries (showing first 1)"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn query_tool_rejects_invalid_filters() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let ctx = slop_tool_context();

        // A typo'd bucket is an error, not a silently-dropped filter.
        let err = SlopLedgerQueryTool
            .execute(json!({"bucket": "staledoc"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("invalid value for 'bucket'"));

        // A malformed limit is an error, not a silent fallback to 50.
        let err = SlopLedgerQueryTool
            .execute(json!({"limit": "many"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("invalid 'limit'"));
    }

    #[tokio::test]
    async fn query_and_export_tools_report_empty_ledger() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let ctx = slop_tool_context();

        let result = SlopLedgerQueryTool.execute(json!({}), &ctx).await.unwrap();
        assert_eq!(result.content, "Slop ledger is empty.");

        let result = SlopLedgerExportTool.execute(json!({}), &ctx).await.unwrap();
        assert!(
            result.content.contains("(no entries)"),
            "{}",
            result.content
        );
    }

    #[tokio::test]
    async fn update_tool_persists_status_and_reports_unknown_ids() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();

        let entry = SlopEntry::new(
            SlopBucket::NamingDrift,
            SlopSeverity::Low,
            SlopConfidence::High,
            "naming issue".into(),
            "desc".into(),
        );
        let id = entry.id.clone();
        let mut ledger = SlopLedger::load().unwrap();
        let _ = ledger.append(vec![entry]);
        ledger.save().unwrap();

        let ctx = slop_tool_context();

        let result = SlopLedgerUpdateTool
            .execute(
                json!({
                    "id": id,
                    "status": "resolved",
                    "cleanup_recommendation": "renamed in #10"
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(result.content.contains("→ Resolved"), "{}", result.content);
        assert!(result.content.contains("naming issue"));

        let ledger = SlopLedger::load().unwrap();
        assert_eq!(ledger.entries[0].status, SlopEntryStatus::Resolved);
        assert_eq!(
            ledger.entries[0].cleanup_recommendation.as_deref(),
            Some("renamed in #10")
        );

        // Unknown id: success-shaped guidance pointing at the query tool.
        let result = SlopLedgerUpdateTool
            .execute(json!({"id": "deadbeef", "status": "open"}), &ctx)
            .await
            .unwrap();
        assert!(
            result
                .content
                .contains("No slop ledger entry found matching 'deadbeef'"),
            "{}",
            result.content
        );

        // Invalid status fails loud before touching the persisted ledger.
        let err = SlopLedgerUpdateTool
            .execute(json!({"id": id, "status": "closed"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("invalid status"));
        assert_eq!(
            SlopLedger::load().unwrap().entries[0].status,
            SlopEntryStatus::Resolved
        );

        // An ambiguous prefix is a refusal the model has to see, not "no
        // entry found": a retry with the same prefix fails the same way.
        let mut twin = SlopEntry::new(
            SlopBucket::NamingDrift,
            SlopSeverity::Low,
            SlopConfidence::High,
            "twin issue".into(),
            "desc".into(),
        );
        let ambiguous = id[..id.len() - 1].to_string();
        twin.id = format!("{ambiguous}0");
        let mut ledger = SlopLedger::load().unwrap();
        let _ = ledger.append(vec![twin]);
        ledger.save().unwrap();

        let err = SlopLedgerUpdateTool
            .execute(json!({"id": ambiguous, "status": "open"}), &ctx)
            .await
            .unwrap_err();
        assert!(matches!(err, ToolError::InvalidInput { .. }), "{err}");
        assert!(err.to_string().contains("ambiguous"), "{err}");
        assert_eq!(
            SlopLedger::load().unwrap().entries[0].status,
            SlopEntryStatus::Resolved,
            "a refused update changes nothing"
        );
    }

    #[tokio::test]
    async fn export_tool_renders_filtered_markdown() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();

        let mut ledger = SlopLedger::load().unwrap();
        let _ = ledger.append(vec![
            SlopEntry::new(
                SlopBucket::StaleDocs,
                SlopSeverity::Low,
                SlopConfidence::Certain,
                "Outdated README".into(),
                "mentions removed flags".into(),
            ),
            SlopEntry::new(
                SlopBucket::ToolGaps,
                SlopSeverity::High,
                SlopConfidence::Medium,
                "Missing gap tool".into(),
                "no coverage for workspaces".into(),
            ),
        ]);
        ledger.save().unwrap();

        let ctx = slop_tool_context();

        // Title + bucket filter: only the matching bucket's entries render.
        let result = SlopLedgerExportTool
            .execute(
                json!({"title": "Handoff Report", "bucket": "stale_docs"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            result.content.contains("# Handoff Report"),
            "{}",
            result.content
        );
        assert!(result.content.contains("## stale_docs"));
        assert!(result.content.contains("Outdated README"));
        assert!(!result.content.contains("Missing gap tool"));

        // No filter: default title, every bucket present.
        let result = SlopLedgerExportTool.execute(json!({}), &ctx).await.unwrap();
        assert!(
            result.content.contains("# Slop Ledger Export"),
            "{}",
            result.content
        );
        assert!(result.content.contains("Outdated README"));
        assert!(result.content.contains("Missing gap tool"));
    }
}
