//! Memory curator — P3-8 step 3, the deterministic half of "sleep learning".
//!
//! The online loop only ever *appends* to memory (`remember` dedupes exact
//! lines, nothing prunes). Over a long life the MEMORY.md entrypoint
//! therefore collects exact-duplicate pointer lines, pointers to topic
//! files that no longer exist, and drifts over the budget that
//! `entrypoint.rs` enforces by truncating. This module is the offline
//! counterpart: a deterministic consolidation pass over the index plus a
//! validator for LLM-proposed rewrites. It never runs inside a session —
//! the caller is an explicit offline command (`codesmith memory
//! consolidate`), honoring the dual-loop separation from P3-8: the online
//! execution loop records; only the offline evolution loop rewrites.
//!
//! Deterministic passes (no LLM, no judgment):
//! 1. exact-duplicate pointer-line removal (first occurrence wins);
//! 2. stale-pointer removal (target topic file missing on disk);
//! 3. orphan topic files reported (present on disk, unreferenced — never
//!    deleted; content deletions are semantic decisions for the human);
//! 4. budget check against [`MAX_ENTRYPOINT_LINES`] / [`MAX_ENTRYPOINT_BYTES`].
//!
//! The LLM half (merge/description rewrite proposals) lives in the CLI
//! command; whatever it produces must pass [`validate_proposed_index`]
//! before anyone writes it: every existing topic file still referenced
//! exactly once, no unknown files introduced, pointer syntax intact,
//! budget respected. A validator the proposal cannot buy is the whole
//! point — 睡眠学习 without a gate is just an unattended rewrite.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use super::budget::{MAX_ENTRYPOINT_BYTES, MAX_ENTRYPOINT_LINES};

/// Policy-read ceilings for the entrypoint budgets — over-ceiling values
/// warn and fall back to the compiled defaults (a mod bug must not
/// unbound the index).
const MAX_ENTRYPOINT_LINES_CEILING: usize = 10_000;
const MAX_ENTRYPOINT_BYTES_CEILING: usize = 1_000_000;

/// The entrypoint budgets this pass enforces (`max_entrypoint_lines`,
/// `max_entrypoint_bytes` of the `knowledge-on-demand` policy kind) —
/// ambient read with the compiled fallbacks, same posture as
/// micro-compaction's `policy_read`. Reads twice per call site pair; the
/// values are only consulted after the deterministic passes.
fn entrypoint_budgets_read() -> (usize, usize) {
    let kind = codesmith_agent::policy::PolicyKind::KnowledgeOnDemand;
    (
        codesmith_agent::policy::policy_usize(
            kind,
            "max_entrypoint_lines",
            MAX_ENTRYPOINT_LINES,
            MAX_ENTRYPOINT_LINES_CEILING,
        ),
        codesmith_agent::policy::policy_usize(
            kind,
            "max_entrypoint_bytes",
            MAX_ENTRYPOINT_BYTES,
            MAX_ENTRYPOINT_BYTES_CEILING,
        ),
    )
}

/// Result of the deterministic consolidation pass.
#[derive(Debug, Clone)]
pub struct CuratorReport {
    /// The MEMORY.md path the pass ran over.
    pub index_path: PathBuf,
    /// Index content after the deterministic passes (dedupe + stale
    /// removal). This is what `--apply` writes when no (valid) LLM
    /// proposal supersedes it.
    pub cleaned_index: String,
    /// Total pointer lines found in the input index.
    pub pointer_lines_total: usize,
    /// Exact-duplicate pointer lines removed.
    pub duplicate_pointers_removed: usize,
    /// Pointer lines removed because their target file is gone.
    pub stale_pointers_removed: Vec<String>,
    /// Topic files on disk that the index does not reference.
    pub orphan_topic_files: Vec<String>,
    /// Index (post-cleanup) exceeds [`MAX_ENTRYPOINT_LINES`].
    pub over_line_budget: bool,
    /// Index (post-cleanup) exceeds [`MAX_ENTRYPOINT_BYTES`].
    pub over_byte_budget: bool,
    /// The index file did not exist — nothing to curate.
    pub index_missing: bool,
    /// The pass could not read its inputs (index or directory). Set instead
    /// of classifying an unreadable directory as "every pointer stale" —
    /// callers must abort rather than apply a cleanup built on a read
    /// failure.
    pub read_error: Option<String>,
}

/// A parsed pointer line: `- [label](target.md) — description` (the
/// `remember` tool's format, remember.rs `append_to_entrypoint`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointerLine {
    /// The line verbatim.
    pub raw: String,
    /// Link target filename including the `.md` extension.
    pub target: String,
}

/// Parse one index line as a remember-style pointer line.
/// `None` for headers, prose, blank lines, or malformed links. The closing
/// paren is searched only after the `](` marker, so a label containing `)`
/// (e.g. `- [Vim (editor)](editor.md) — …`, which `remember` can emit from
/// a model-supplied name) still parses.
pub fn parse_pointer_line(line: &str) -> Option<PointerLine> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("- [")?;
    let bracket_end = rest.find("](")?;
    let target_start = bracket_end + 2;
    let close_paren = target_start + rest[target_start..].find(')')?;
    let target = &rest[target_start..close_paren];
    if target.is_empty() || !target.ends_with(".md") || target.contains("..") {
        return None;
    }
    Some(PointerLine {
        raw: line.to_string(),
        target: target.to_string(),
    })
}

/// List the topic files (top-level `.md`, excluding the index itself) in
/// `memory_dir`. `Err` when the directory cannot be listed — callers must
/// never validate or curate against a fabricated empty set (an empty set
/// classifies every real pointer as stale and lets pointer-less proposals
/// pass validation).
fn topic_files_on_disk(memory_dir: &Path) -> std::io::Result<HashSet<String>> {
    let mut files = HashSet::new();
    for entry in fs::read_dir(memory_dir)? {
        // Per-entry errors surface instead of being dropped: a silently
        // shrunk set misclassifies live pointers as stale.
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(".md") && name != "MEMORY.md" {
            files.insert(name);
        }
    }
    Ok(files)
}

/// Run the deterministic consolidation pass over `<memory_dir>/MEMORY.md`.
/// Topic files are discovered from the directory (top-level `.md`,
/// excluding the index itself), matching `remember`'s flat layout.
pub fn curate_index(memory_dir: &Path) -> CuratorReport {
    let index_path = memory_dir.join("MEMORY.md");
    let mut report = CuratorReport {
        index_path: index_path.clone(),
        cleaned_index: String::new(),
        pointer_lines_total: 0,
        duplicate_pointers_removed: 0,
        stale_pointers_removed: Vec::new(),
        orphan_topic_files: Vec::new(),
        over_line_budget: false,
        over_byte_budget: false,
        index_missing: false,
        read_error: None,
    };
    // Read the index: `NotFound` is the ordinary "nothing to curate" case;
    // any other failure is surfaced as `read_error` instead of masked as
    // data — an unreadable index read as "" would look like an
    // already-clean (or wipe-worthy) one.
    let original = match fs::read_to_string(&index_path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            report.index_missing = true;
            return report;
        }
        Err(err) => {
            report.read_error = Some(format!("cannot read {}: {err}", index_path.display()));
            return report;
        }
    };
    // An unlistable directory read as {} strips every pointer under
    // `--apply` while looking like mass staleness — surface it instead.
    let topic_files_on_disk = match topic_files_on_disk(memory_dir) {
        Ok(files) => files,
        Err(err) => {
            report.read_error = Some(format!("cannot list {}: {err}", memory_dir.display()));
            return report;
        }
    };

    let mut seen_lines: HashSet<String> = HashSet::new();
    let mut referenced: HashSet<String> = HashSet::new();
    let mut cleaned_lines: Vec<&str> = Vec::new();
    for line in original.lines() {
        match parse_pointer_line(line) {
            Some(pointer) => {
                report.pointer_lines_total += 1;
                if !seen_lines.insert(pointer.raw.clone()) {
                    report.duplicate_pointers_removed += 1;
                    continue;
                }
                if !topic_files_on_disk.contains(&pointer.target) {
                    report.stale_pointers_removed.push(pointer.raw);
                    continue;
                }
                referenced.insert(pointer.target);
                cleaned_lines.push(line);
            }
            None => cleaned_lines.push(line),
        }
    }

    let mut orphans: Vec<String> = topic_files_on_disk
        .difference(&referenced)
        .cloned()
        .collect();
    orphans.sort();
    report.orphan_topic_files = orphans;

    report.cleaned_index = if cleaned_lines.is_empty() {
        String::new()
    } else {
        let mut out = cleaned_lines.join("\n");
        out.push('\n');
        out
    };
    let (max_lines, max_bytes) = entrypoint_budgets_read();
    report.over_line_budget = report.cleaned_index.lines().count() > max_lines;
    report.over_byte_budget = report.cleaned_index.len() > max_bytes;
    report
}

/// Validate an LLM-proposed rewrite of the index before it may be written.
///
/// Contract (any violation rejects the proposal — the caller falls back to
/// the deterministic result):
/// * every topic file currently on disk is referenced exactly once;
/// * no pointer references a file that does not exist;
/// * every pointer line parses (remember-style syntax preserved);
/// * the result fits the entrypoint budgets.
pub fn validate_proposed_index(memory_dir: &Path, proposed: &str) -> Result<(), String> {
    // Never validate against a fabricated empty file set — a pointer-less
    // proposal would otherwise pass the "every topic file referenced" check
    // vacuously and could be written under `--apply`.
    let topic_files_on_disk =
        topic_files_on_disk(memory_dir).map_err(|err| format!("cannot read memory dir: {err}"))?;

    let mut referenced: HashSet<String> = HashSet::new();
    let mut pointer_count = 0usize;
    for line in proposed.lines() {
        if let Some(pointer) = parse_pointer_line(line) {
            pointer_count += 1;
            if !topic_files_on_disk.contains(&pointer.target) {
                return Err(format!(
                    "proposal references unknown topic file '{}'",
                    pointer.target
                ));
            }
            if !referenced.insert(pointer.target.clone()) {
                return Err(format!(
                    "proposal references '{}' more than once",
                    pointer.target
                ));
            }
        }
    }
    if pointer_count == 0 && !topic_files_on_disk.is_empty() {
        return Err("proposal drops every pointer line".to_string());
    }
    let missing: Vec<String> = topic_files_on_disk
        .difference(&referenced)
        .cloned()
        .collect();
    if !missing.is_empty() {
        return Err(format!(
            "proposal drops pointers for existing topic files: {}",
            missing.join(", ")
        ));
    }
    let (max_lines, max_bytes) = entrypoint_budgets_read();
    if proposed.lines().count() > max_lines {
        return Err(format!(
            "proposal exceeds the {max_lines}-line entrypoint budget"
        ));
    }
    if proposed.len() > max_bytes {
        return Err(format!(
            "proposal exceeds the {max_bytes}-byte entrypoint budget"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    fn setup_dir() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        fs::write(
            dir.join("rust-role.md"),
            "---\nname: rust\ndescription: Rust\n---\nbody",
        )
        .unwrap();
        fs::write(
            dir.join("editor.md"),
            "---\nname: ed\ndescription: editor\n---\nbody",
        )
        .unwrap();
        fs::write(
            dir.join("MEMORY.md"),
            "# Agent Memory\n\n\
             - [Rust role](rust-role.md) — User is a Rust developer\n\
             - [Rust role](rust-role.md) — User is a Rust developer\n\
             - [Gone](gone.md) — topic file was deleted\n\
             - [Editor](editor.md) — prefers vim\n",
        )
        .unwrap();
        tmp
    }

    #[test]
    fn parse_pointer_line_accepts_remember_format() {
        let pointer = parse_pointer_line("- [Rust role](rust-role.md) — User is a Rust developer")
            .expect("parses");
        assert_eq!(pointer.target, "rust-role.md");
        assert!(parse_pointer_line("# Agent Memory").is_none());
        assert!(parse_pointer_line("plain prose").is_none());
        assert!(parse_pointer_line("- [x](../escape.md) — traversal").is_none());
        assert!(parse_pointer_line("- [x](noext) — missing extension").is_none());
    }

    #[test]
    fn parse_pointer_line_accepts_parens_in_the_label() {
        // Regression: `remember` passes model-supplied names through with
        // parens intact, and the old first-`)`-search classified these lines
        // as prose — silently escaping dedupe, stale removal, and orphan
        // accounting.
        let pointer =
            parse_pointer_line("- [Vim (editor)](editor.md) — prefers vim").expect("parses");
        assert_eq!(pointer.target, "editor.md");
    }

    #[test]
    fn curate_reports_read_error_instead_of_mass_staleness() {
        // A file where the memory dir should be: reading `<file>/MEMORY.md`
        // and listing the "directory" both fail with ENOTDIR, and the pass
        // must surface that rather than treat the topic set as empty
        // (which would classify every pointer as stale and, under
        // `--apply`, strip the index).
        let tmp = tempfile::tempdir().unwrap();
        let not_a_dir = tmp.path().join("blocker");
        fs::write(&not_a_dir, "occupied").unwrap();
        let report = curate_index(&not_a_dir);
        assert!(
            report
                .read_error
                .as_deref()
                .is_some_and(|e| e.starts_with("cannot read")),
            "got: {:?}",
            report.read_error
        );
        assert!(report.stale_pointers_removed.is_empty());
        assert!(report.cleaned_index.is_empty());
        assert!(!report.index_missing);
    }

    #[test]
    fn validate_rejects_when_memory_dir_cannot_be_read() {
        // Never validate against a fabricated empty file set — a
        // pointer-less proposal would otherwise pass vacuously.
        let tmp = tempfile::tempdir().unwrap();
        let not_a_dir = tmp.path().join("blocker");
        fs::write(&not_a_dir, "occupied").unwrap();
        let err = validate_proposed_index(&not_a_dir, "no pointers at all\n").unwrap_err();
        assert!(err.contains("cannot read memory dir"), "got: {err}");
    }

    #[test]
    fn curate_removes_duplicates_and_stale_pointers() {
        let tmp = setup_dir();
        let report = curate_index(tmp.path());
        assert_eq!(report.pointer_lines_total, 4);
        assert_eq!(report.duplicate_pointers_removed, 1);
        assert_eq!(report.stale_pointers_removed.len(), 1);
        assert!(report.stale_pointers_removed[0].contains("gone.md"));
        assert!(report.cleaned_index.contains("rust-role.md"));
        assert!(report.cleaned_index.contains("editor.md"));
        assert!(!report.cleaned_index.contains("gone.md"));
        // The header line survives in place.
        assert!(report.cleaned_index.starts_with("# Agent Memory"));
        assert!(!report.over_line_budget);
        assert!(!report.over_byte_budget);
    }

    #[test]
    fn curate_reports_orphan_topic_files() {
        let tmp = setup_dir();
        fs::write(tmp.path().join("unreferenced.md"), "content").unwrap();
        let report = curate_index(tmp.path());
        assert_eq!(
            report.orphan_topic_files,
            vec!["unreferenced.md".to_string()]
        );
    }

    #[test]
    fn curate_handles_missing_index() {
        let tmp = tempfile::tempdir().unwrap();
        let report = curate_index(tmp.path());
        assert!(report.index_missing);
        assert_eq!(report.pointer_lines_total, 0);
    }

    #[test]
    fn validate_accepts_complete_proposal() {
        let tmp = setup_dir();
        let proposal = "# Agent Memory\n\n\
             - [Editor](editor.md) — prefers vim\n\
             - [Rust role](rust-role.md) — User is a Rust developer\n";
        assert!(validate_proposed_index(tmp.path(), proposal).is_ok());
    }

    #[test]
    fn validate_rejects_dropped_and_unknown_pointers() {
        let tmp = setup_dir();
        // Drops the editor pointer.
        let dropped = "- [Rust role](rust-role.md) — User is a Rust developer\n";
        let err = validate_proposed_index(tmp.path(), dropped).unwrap_err();
        assert!(err.contains("editor.md"), "got: {err}");

        // References a file that does not exist.
        let unknown = "- [Editor](editor.md) — vim\n- [Ghost](ghost.md) — nope\n";
        let err = validate_proposed_index(tmp.path(), unknown).unwrap_err();
        assert!(err.contains("unknown topic file"), "got: {err}");

        // Duplicate pointer for the same file.
        let dup = "- [Editor](editor.md) — vim\n- [Editor again](editor.md) — dup\n- [Rust role](rust-role.md) — dev\n";
        let err = validate_proposed_index(tmp.path(), dup).unwrap_err();
        assert!(err.contains("more than once"), "got: {err}");
    }

    #[test]
    fn validate_rejects_over_budget_proposals() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("only.md"), "content").unwrap();
        // One pointer + enough prose lines to cross the line budget (a
        // proposal full of duplicate pointers would be rejected by the
        // duplicate check before the budget check ever runs).
        let mut huge = String::from("- [Only](only.md) — x\n");
        for _ in 0..MAX_ENTRYPOINT_LINES {
            huge.push_str("filler prose line\n");
        }
        let err = validate_proposed_index(tmp.path(), &huge).unwrap_err();
        assert!(err.contains("line"), "got: {err}");
    }

    /// End-to-end for the `knowledge-on-demand` entrypoint budgets: a
    /// tighter published policy changes what the curator reports and
    /// what the validator accepts. Scoped to a private store so sibling
    /// tests' ambient reads never see this registration.
    #[tokio::test]
    async fn tighter_entrypoint_budget_changes_curator_output() {
        let tmp = setup_dir();
        let proposal = "# Agent Memory\n\n\
             - [Editor](editor.md) — prefers vim\n\
             - [Rust role](rust-role.md) — User is a Rust developer\n";

        // Lines: the cleaned index (header + blank + 2 pointers) crosses
        // a 2-line budget; the byte check keeps its default.
        let lines_store = kod_store(&[("max_entrypoint_lines", json!(2))]);
        lines_store
            .scope({
                let tmp = tmp.path().to_path_buf();
                let proposal = proposal.to_string();
                async move {
                    let report = curate_index(&tmp);
                    assert!(report.over_line_budget, "line budget must trip");
                    assert!(!report.over_byte_budget);
                    let err = validate_proposed_index(&tmp, &proposal).unwrap_err();
                    assert!(err.contains("line"), "got: {err}");
                }
            })
            .await;

        // Bytes: a 40-byte budget rejects the same proposal the compiled
        // default accepts (validate_accepts_complete_proposal); lines
        // keep their default.
        let bytes_store = kod_store(&[("max_entrypoint_bytes", json!(40))]);
        bytes_store
            .scope({
                let tmp = tmp.path().to_path_buf();
                let proposal = proposal.to_string();
                async move {
                    let report = curate_index(&tmp);
                    assert!(report.over_byte_budget, "byte budget must trip");
                    assert!(!report.over_line_budget);
                    let err = validate_proposed_index(&tmp, &proposal).unwrap_err();
                    assert!(err.contains("byte"), "got: {err}");
                }
            })
            .await;
    }

    /// Over-ceiling knob values warn and fall back: the compiled-default
    /// behavior the sibling tests pin stays in force. The index is grown past
    /// the compiled defaults first, so only the fallback reads it as over
    /// budget — an honored 999_999 / 999_999_999 would accept it.
    #[tokio::test]
    async fn over_ceiling_entrypoint_budgets_fall_back() {
        let tmp = setup_dir();
        let store = kod_store(&[
            ("max_entrypoint_lines", json!(999_999)),
            ("max_entrypoint_bytes", json!(999_999_999)),
        ]);
        store
            .scope({
                let tmp = tmp.path().to_path_buf();
                async move {
                    let index = tmp.join("MEMORY.md");
                    let original = fs::read_to_string(&index).unwrap();
                    // Lines: the index grown one line past the compiled 200.
                    let mut over_lines = original.clone();
                    for _ in 0..=MAX_ENTRYPOINT_LINES {
                        over_lines.push_str("filler prose line\n");
                    }
                    // Bytes: one line past the compiled 25_000 (five lines in all).
                    let over_bytes = format!("{original}{}\n", "x".repeat(MAX_ENTRYPOINT_BYTES));

                    fs::write(&index, over_lines).unwrap();
                    let report = curate_index(&tmp);
                    assert!(
                        report.over_line_budget,
                        "999_999 must fall back to the compiled line budget"
                    );
                    assert!(!report.over_byte_budget);
                    let err = validate_proposed_index(&tmp, &report.cleaned_index).unwrap_err();
                    assert!(err.contains("line"), "got: {err}");

                    fs::write(&index, over_bytes).unwrap();
                    let report = curate_index(&tmp);
                    assert!(
                        report.over_byte_budget,
                        "999_999_999 must fall back to the compiled byte budget"
                    );
                    assert!(!report.over_line_budget);
                    let err = validate_proposed_index(&tmp, &report.cleaned_index).unwrap_err();
                    assert!(err.contains("byte"), "got: {err}");
                }
            })
            .await;
    }

    /// One `knowledge-on-demand` registration over the given knob pairs.
    fn kod_store(knobs: &[(&str, serde_json::Value)]) -> codesmith_agent::policy::PolicyStore {
        let mut map = serde_json::Map::new();
        for (field, value) in knobs {
            map.insert((*field).to_string(), value.clone());
        }
        let mut set = std::collections::HashMap::new();
        set.insert(
            codesmith_agent::policy::PolicyKind::KnowledgeOnDemand,
            serde_json::Value::Object(map),
        );
        let store = codesmith_agent::policy::PolicyStore::new();
        store.publish(set);
        store
    }
}
