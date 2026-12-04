//! CLAUDE.md four-tier memory loading + `@include` expansion.
//!
//! Mirrors Claude Code's tiered trust model for memory/config files (finding
//! F1 of the extra-findings analysis): instructions are collected from four
//! trust tiers in priority order — Managed (`/etc/...`), User (`~/.codesmith/…`),
//! Project (`{cwd}/AGENTS.md`/`CLAUDE.md`/…), Local
//! (`.claude/rules/*.md`, `.codesmith/rules/*.md`) — and `@include <path>`
//! directives are expanded inline with a hard depth cap, symlink-stable
//! deduplication, and an exclude list.
//!
//! The merged result is labelled per tier (`<!-- tier: … -->`) so the model
//! can tell which level any rule comes from when two tiers disagree; the
//! later (more specific) tier wins the last word, matching Claude Code's
//! "project overrides global" semantics.
//!
//! CodeSmith previously loaded only two tiers (Project + User global) via
//! [`crate::project_docs`], picked the first matching project file, had
//! no Managed tier, no Local rules glob, and no `@include` support. This
//! module generalizes the merge from two tiers to N and is wired into
//! `project_context::load_project_context_with_parents_and_home`.

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use crate::project_docs::{
    GLOBAL_AGENTS_RELATIVE_PATH, GLOBAL_AGENTS_VENDOR_NEUTRAL_PATH, PROJECT_CONTEXT_FILES,
    load_context_file,
};
use crate::workspace_trust::{canonicalize_or_keep, expand_path};

/// Process-global exclude list published by the engine at construction (from
/// `EngineConfig.memory_excludes`). Kept here — not on `EngineConfig` at read
/// time — so config-less load sites (the per-turn prompt reloader in
/// `prompts.rs`, `Session::new`) can honour excludes without threading
/// `EngineConfig` through every call. `OnceLock` keeps the publish safe
/// under the `#![deny(unsafe_code)]` crate policy.
static MEMORY_EXCLUDES: OnceLock<Vec<String>> = OnceLock::new();

/// Publish the memory exclude list for the process. Called once by
/// `Engine::new_runtime` from `EngineConfig.memory_excludes`. A second call
/// (e.g. engine rebuild in-process) is a no-op: excludes are config-time
/// data and a stale value is preferable to a race. The drop is logged —
/// excludes are security-relevant configuration, so silently ignoring an
/// updated (e.g. stricter) list must at least be diagnosable.
pub fn set_memory_excludes(excludes: Vec<String>) {
    if let Some(existing) = MEMORY_EXCLUDES.get()
        && *existing != excludes
    {
        tracing::warn!(
            target: "codesmith::memory",
            "set_memory_excludes called again with different values; keeping the first: {:?}",
            existing
        );
    }
    let _ = MEMORY_EXCLUDES.set(excludes);
}

/// The effective exclude list: the published config value merged with the
/// `CODESMITH_MEMORY_EXCLUDES` env var (`:`-separated; `;` on Windows, the
/// `PATH` convention, so `C:\...` exclude paths do not split at the drive
/// colon), so users can also override at the shell without editing config.
/// Duplicates are dropped.
pub fn memory_excludes() -> Vec<String> {
    let mut out: Vec<String> = MEMORY_EXCLUDES
        .get()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect();
    if let Ok(env_val) = std::env::var("CODESMITH_MEMORY_EXCLUDES") {
        #[cfg(windows)]
        let separator = ';';
        #[cfg(not(windows))]
        let separator = ':';
        out.extend(
            env_val
                .split(separator)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
        );
    }
    dedup_preserve_order(&mut out);
    out
}

fn dedup_preserve_order(v: &mut Vec<String>) {
    let mut seen: HashSet<String> = HashSet::new();
    v.retain(|s| seen.insert(s.clone()));
}

/// Maximum nesting depth for `@include` expansion. A chain longer than this
/// is silently truncated to bound recursion and keep prompt assembly
/// cache-friendly. Mirrors Claude Code's `MAX_INCLUDE_DEPTH = 5`: the root
/// file plus up to five include levels load; the sixth include level is
/// dropped.
pub const MAX_INCLUDE_DEPTH: usize = 5;

/// The four memory trust tiers, in ascending specificity (later tiers
/// override earlier ones when they conflict).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum MemoryTier {
    /// Organisation-managed policy (`/etc/codesmith/CLAUDE.md`).
    Managed,
    /// User-wide preferences (`~/.codesmith/AGENTS.md`, …).
    User,
    /// Project-local instructions (`{cwd}/AGENTS.md`, `CLAUDE.md`,
    /// …, including a parent-directory walk).
    Project,
    /// Workspace-local rule snippets (`.claude/rules/*.md`,
    /// `.codesmith/rules/*.md`).
    Local,
}

impl MemoryTier {
    /// Lowercase label emitted in the `<!-- tier: … -->` merge comment.
    #[must_use]
    pub fn as_label(self) -> &'static str {
        match self {
            Self::Managed => "managed",
            Self::User => "user",
            Self::Project => "project",
            Self::Local => "local",
        }
    }
}

/// If `line` is an `@include <path>` directive, return the raw target text
/// (pre-`~`/env expansion). Returns `None` for prose or empty targets. A
/// whitespace separator is required so prose like "see @include" in a
/// sentence is not treated as a directive.
fn match_include_directive(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let rest = trimmed.strip_prefix("@include")?;
    if !rest.starts_with(char::is_whitespace) {
        return None;
    }
    let target = rest.trim();
    if target.is_empty() {
        return None;
    }
    Some(target)
}

/// Resolve an `@include` target (raw text from [`match_include_directive`])
/// against `base`: `~`-expanded via [`workspace_trust::expand_path`] (no
/// `$VAR` expansion),
/// then treated as relative to `base` unless already absolute.
fn resolve_include_target(target: &str, base: &Path) -> PathBuf {
    let expanded = expand_path(target);
    if expanded.is_absolute() {
        expanded
    } else {
        base.join(expanded)
    }
}

/// Whether an `@include` resolved target is permitted: it must stay within
/// the *tier root* — workspace for Project/Local files, home for User,
/// `/etc/codesmith` for Managed — compared canonically, so symlinks can't
/// sidestep it. Any target — absolute, `~`, or `..`-relative —
/// whose canonical form escapes that root (`@include ../../secrets.md`) is
/// rejected: an untrusted workspace memory file must not be able to pull
/// arbitrary files (`~/.ssh/…`, `/etc/…`) into the system prompt. (An
/// absolute target that resolves *inside* the root does pass — the
/// containment is the security property, not the spelling.)
///
/// Returns the canonicalized path the check actually verified. Callers must
/// open **that** path, not the original spelling — re-resolving the original
/// re-opens the symlink-swap TOCTOU window the check just closed (and keeps
/// `..`/symlink components out of lexical `starts_with` comparisons).
fn include_target_permitted(resolved: &Path, base: &Path) -> Option<PathBuf> {
    let canon_resolved = canonicalize_or_keep(resolved);
    let canon_base = canonicalize_or_keep(base);
    canon_resolved
        .starts_with(&canon_base)
        .then_some(canon_resolved)
}

/// Read a single memory file and recursively expand `@include` directives
/// inline at their positions, returning the file's full text (with includes
/// spliced in) tagged with its `tier`.
///
/// `tier_root` is the trust boundary for include targets (workspace for
/// Project/Local, home for User, `/etc/codesmith` for Managed) — an include
/// may reference anywhere within its tier, so a local rule can pull
/// repo-root shared docs (`@include ../../docs/style.md`), but nothing
/// outside the tier's root.
///
/// Bounding rules (all silent — a skipped include simply contributes nothing,
/// matching Claude Code's behaviour so a broken include never aborts the
/// whole tier):
///
/// - `depth > MAX_INCLUDE_DEPTH` → truncated.
/// - Symlink-stable dedup via [`canonicalize_or_keep`] into `processed`; a
///   file already seen in this merge is not loaded again (cycle safe).
/// - A path whose canonical form matches any entry in `excludes` is dropped.
/// - Targets that escape the tier root ([`include_target_permitted`]) are
///   dropped with a warning.
/// - Directives inside markdown code fences (``` and ~~~ blocks) are inert
///   prose.
/// - Files failing [`load_context_file`] (missing, oversized, empty) are
///   skipped.
fn process_memory_file(
    path: &Path,
    tier: MemoryTier,
    tier_root: &Path,
    processed: &mut HashSet<PathBuf>,
    excludes: &[PathBuf],
    depth: usize,
) -> Option<(MemoryTier, String)> {
    if depth > MAX_INCLUDE_DEPTH {
        return None;
    }
    // The tier's root files are held to the same containment as include
    // targets: a symlinked `AGENTS.md -> ~/.ssh/id_rsa` (or a rule file
    // pointing at `/etc/passwd`) must not pull out-of-tier content into
    // the system prompt just because `exists()`/`is_file()` follow links.
    // The check returns the canonical path it verified — load that, not the
    // original spelling, so a symlink swapped after the check cannot escape.
    let Some(canon) = include_target_permitted(path, tier_root) else {
        tracing::warn!(
            target: "codesmith::memory",
            path = %path.display(),
            "memory file resolves outside its tier root; skipped"
        );
        return None;
    };
    if !processed.insert(canon.clone()) {
        return None;
    }
    if excludes.iter().any(|e| e == &canon) {
        return None;
    }
    let content = match load_context_file(&canon) {
        Ok(content) => content,
        Err(err) => {
            // A typo'd, oversized, or transiently unreadable include must
            // not vanish silently (escape targets warn; so does this).
            tracing::warn!(
                target: "codesmith::memory",
                path = %canon.display(),
                error = ?err,
                "memory file failed to load; skipped"
            );
            // A failed load cannot recurse, so removing the path from the
            // dedup set is cycle-safe — and the same file stays loadable
            // when it later appears as a tier root or the failure was
            // transient.
            processed.remove(&canon);
            return None;
        }
    };
    let base = canon.parent().unwrap_or(Path::new(".")).to_path_buf();
    let mut out = String::new();
    // Track ``` / ~~~ fence state so `@include` lines shown inside a code
    // block (documentation examples) are treated as the prose they are.
    // `Some(marker)` while inside a fence opened with that marker char.
    let mut fence: Option<char> = None;
    // `split_inclusive('\n')` keeps the trailing newline so non-directive
    // lines round-trip byte-for-byte; directive lines are dropped and
    // replaced by the included file's expanded text.
    for line in content.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        // CommonMark fence rules, reduced to what fence tracking needs.
        // Opening: a run of >=3 marker chars (` or ~) followed by an info
        // string containing no marker char — so a same-line span like
        // ```code``` is prose, not a fence, and must not toggle the state
        // (a single toggle there inverts tracking for the rest of the
        // file). Closing: the SAME marker char as the opening fence and a
        // bare rest (markers + optional trailing whitespace, no info
        // string) — a documented nested example like ```sh inside an open
        // fence is content, not a closer.
        //
        // Indentation matters (CommonMark): fences open only when indented
        // <= 3 spaces; a line indented >= 4 OUTSIDE a fence is
        // indented-code-block content and must stay inert for both fence
        // toggling and `@include` directive matching — otherwise an
        // indented example fence desynchronizes tracking and an indented
        // `@include` (documentation prose) gets expanded into the prompt.
        let trimmed = body.trim_start();
        let indent = body.len() - trimmed.len();
        let inert = fence.is_none() && indent >= 4;
        let after_marker = |marker: char| trimmed.trim_start_matches(marker);
        if !inert {
            match fence {
                Some(active) => {
                    let rest = after_marker(active);
                    if trimmed.len() - rest.len() >= 3 && rest.trim().is_empty() {
                        fence = None;
                    }
                }
                None => {
                    for marker in ['`', '~'] {
                        let rest = after_marker(marker);
                        if trimmed.len() - rest.len() >= 3 && !rest.contains(marker) {
                            fence = Some(marker);
                            break;
                        }
                    }
                }
            }
        }
        if fence.is_none()
            && !inert
            && let Some(target) = match_include_directive(body)
        {
            let resolved = resolve_include_target(target, &base);
            let Some(resolved_canon) = include_target_permitted(&resolved, tier_root) else {
                tracing::warn!(
                    target: "codesmith::memory",
                    path = %resolved.display(),
                    "@include target escapes the tier root; skipped"
                );
                continue;
            };
            if let Some((_, inc_text)) = process_memory_file(
                &resolved_canon,
                tier,
                tier_root,
                processed,
                excludes,
                depth + 1,
            ) {
                out.push_str(&inc_text);
                if !inc_text.ends_with('\n') {
                    out.push('\n');
                }
            }
            continue;
        }
        out.push_str(body);
        out.push_str(nl);
    }
    Some((tier, out))
}

/// Managed tier: `/etc/codesmith/CLAUDE.md`, mirroring the
/// `default_managed_config_path` convention. Absent on platforms without `/etc`.
fn load_managed_tier(
    excludes: &[PathBuf],
    processed: &mut HashSet<PathBuf>,
) -> Option<(MemoryTier, String)> {
    let candidates = [Path::new("/etc/codesmith/CLAUDE.md")];
    // Managed tier root: the file's own directory — org-administered
    // content, bounded like the pre-tier-root behavior.
    let tier_root = Path::new("/etc/codesmith");
    for candidate in candidates {
        if candidate.exists()
            && candidate.is_file()
            && let Some(found) = process_memory_file(
                candidate,
                MemoryTier::Managed,
                tier_root,
                processed,
                excludes,
                0,
            )
        {
            return Some(found);
        }
    }
    None
}

/// User tier: reuse the `project_context` global candidate list (`.codesmith`
/// → `.agents`).
fn load_user_tier(
    home: &Path,
    excludes: &[PathBuf],
    processed: &mut HashSet<PathBuf>,
) -> Option<(MemoryTier, String)> {
    let candidates: &[&[&str]] = &[
        GLOBAL_AGENTS_RELATIVE_PATH,
        GLOBAL_AGENTS_VENDOR_NEUTRAL_PATH,
    ];
    for candidate in candidates {
        let mut path = home.to_path_buf();
        for component in *candidate {
            path.push(component);
        }
        if path.exists()
            && path.is_file()
            && let Some(found) =
                process_memory_file(&path, MemoryTier::User, home, processed, excludes, 0)
        {
            return Some(found);
        }
    }
    None
}

/// First match of [`PROJECT_CONTEXT_FILES`] in `workspace`, then a
/// parent-directory walk (monorepo root support), reusing the existing
/// `project_context` parent-walk behaviour.
///
/// The walk is bounded by the user's home directory: a planted
/// `/AGENTS.md` (or `/tmp/AGENTS.md` for a workspace under `/tmp`) must not
/// load into the system prompt from a world-writable ancestor. `HOME=/`
/// (valid in minimal containers) would make the prefix test vacuously true
/// and re-enable the walk all the way to `/`, so it is treated as no home.
/// Home and workspace are canonicalized before comparing — a symlinked home
/// or a workspace reached through a symlinked ancestor must not end the walk
/// one level early over a spelling mismatch. When home cannot be
/// established, or the workspace lives outside it, the walk is skipped
/// entirely — the fail-safe direction. Include targets of a walked file
/// are bounded by the walked directory itself (the tier root), not the
/// innermost workspace: the walk already trusts that directory enough to
/// load instructions from it, and bounding at the workspace would drop
/// legitimate monorepo includes (a root `CLAUDE.md` pulling
/// `docs/style.md` at the same root).
fn load_project_tier(
    workspace: &Path,
    home: Option<&Path>,
    excludes: &[PathBuf],
    processed: &mut HashSet<PathBuf>,
) -> Option<(MemoryTier, String)> {
    if let Some(c) = load_project_file(workspace, processed, excludes) {
        return Some(c);
    }
    let Some(raw_home) = home else {
        tracing::debug!(
            target: "codesmith::memory",
            "no home directory; skipping the project parent walk"
        );
        return None;
    };
    if raw_home == Path::new("/") {
        tracing::debug!(
            target: "codesmith::memory",
            "home is /; skipping the project parent walk"
        );
        return None;
    }
    let home = canonicalize_or_keep(raw_home);
    let canon_workspace = canonicalize_or_keep(workspace);
    let mut current = canon_workspace.parent();
    while let Some(parent) = current {
        if !parent.starts_with(&home) {
            tracing::debug!(
                target: "codesmith::memory",
                parent = %parent.display(),
                "parent outside home; stopping the project walk"
            );
            break;
        }
        if let Some(c) = load_project_file(parent, processed, excludes) {
            return Some(c);
        }
        current = parent.parent();
    }
    None
}

/// The first project-context file in `dir` that loads, by
/// `PROJECT_CONTEXT_FILES` priority. A name that exists but cannot be used
/// (empty, oversized, excluded, a symlink out of the tier) is skipped: the
/// tier used to give up on the whole directory there, and the valid file
/// beside it never reached the model.
fn load_project_file(
    dir: &Path,
    processed: &mut HashSet<PathBuf>,
    excludes: &[PathBuf],
) -> Option<(MemoryTier, String)> {
    for filename in PROJECT_CONTEXT_FILES {
        let path = dir.join(filename);
        if !path.is_file() {
            continue;
        }
        if let Some(c) =
            process_memory_file(&path, MemoryTier::Project, dir, processed, excludes, 0)
        {
            return Some(c);
        }
    }
    None
}

/// Local tier: `*.md` rule snippets under `.claude/rules/` and
/// `.codesmith/rules/` (depth 1, sorted). Each file is read via
/// [`process_memory_file`] so `@include` works inside rules too.
fn load_local_tier(
    workspace: &Path,
    excludes: &[PathBuf],
    processed: &mut HashSet<PathBuf>,
) -> Vec<(MemoryTier, String)> {
    let dirs = [
        workspace.join(".claude").join("rules"),
        workspace.join(".codesmith").join("rules"),
    ];
    let mut files: Vec<PathBuf> = Vec::new();
    for dir in dirs {
        if let Ok(read_dir) = std::fs::read_dir(&dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("md") && path.is_file() {
                    files.push(path);
                }
            }
        }
    }
    files.sort();
    let mut out = Vec::new();
    for file in files {
        if let Some(found) =
            process_memory_file(&file, MemoryTier::Local, workspace, processed, excludes, 0)
        {
            out.push(found);
        }
    }
    out
}

/// Collect Managed → User → Project → Local tiers, expand `@include`, apply
/// symlink-stable dedup and the exclude list, and merge the results with
/// `<!-- tier: … -->` labels. Returns an empty `String` when no tier
/// resolves to non-empty content, so callers can fall back to other sources.
///
/// `excludes` is a list of raw path strings (`~`-expanded and canonicalized
/// internally; `$VAR` is not expanded); entries that don't resolve to a
/// real file are simply never matched.
#[must_use]
pub fn load_all_memory_tiers(workspace: &Path, home: Option<&Path>, excludes: &[String]) -> String {
    let exclude_paths: Vec<PathBuf> = excludes
        .iter()
        .map(|s| canonicalize_or_keep(&expand_path(s)))
        .collect();
    let mut processed: HashSet<PathBuf> = HashSet::new();
    let mut blocks: Vec<(MemoryTier, String)> = Vec::new();

    if let Some(managed) = load_managed_tier(&exclude_paths, &mut processed) {
        blocks.push(managed);
    }
    if let Some(home) = home
        && let Some(user) = load_user_tier(home, &exclude_paths, &mut processed)
    {
        blocks.push(user);
    }
    if let Some(project) = load_project_tier(workspace, home, &exclude_paths, &mut processed) {
        blocks.push(project);
    }
    blocks.extend(load_local_tier(workspace, &exclude_paths, &mut processed));

    if blocks.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (tier, content) in blocks {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        let _ = write!(out, "<!-- tier: {} -->\n{}", tier.as_label(), trimmed);
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::path_buf_push_overwrite)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn write(path: &Path, body: &str) {
        fs::write(path, body).unwrap();
    }

    #[test]
    fn four_tiers_merge_in_priority_order_with_labels() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();

        // User tier (fake home).
        let home = tmp.path().join("home");
        fs::create_dir_all(home.join(".codesmith")).unwrap();
        write(
            &home.join(".codesmith").join("AGENTS.md"),
            "# User rules\nuser-only",
        );

        // Project tier.
        write(&ws.join("AGENTS.md"), "# Project rules\nproject-only");

        // Local tier.
        let rules = ws.join(".codesmith").join("rules");
        fs::create_dir_all(&rules).unwrap();
        write(&rules.join("01.md"), "# Local rule one");
        write(&rules.join("02.md"), "# Local rule two");

        let merged = load_all_memory_tiers(ws, Some(&home), &[]);

        // Priority order: user before project before local.
        let user_pos = merged.find("user-only").unwrap();
        let project_pos = merged.find("project-only").unwrap();
        let local_pos = merged.find("Local rule two").unwrap();
        assert!(user_pos < project_pos);
        assert!(project_pos < local_pos);

        // Tier labels present.
        assert!(merged.contains("<!-- tier: user -->"));
        assert!(merged.contains("<!-- tier: project -->"));
        assert!(merged.contains("<!-- tier: local -->"));
        // Managed label absent (no /etc file).
        assert!(!merged.contains("<!-- tier: managed -->"));
    }

    #[test]
    fn include_directive_resolves_an_external_file_inline() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        let included = ws.join("extra.md");
        write(&included, "INCLUDED_BODY");
        write(&ws.join("AGENTS.md"), "before\n@include extra.md\nafter");

        let merged = load_all_memory_tiers(ws, None, &[]);
        let before = merged.find("before").unwrap();
        let inc = merged.find("INCLUDED_BODY").unwrap();
        let after = merged.find("after").unwrap();
        assert!(before < inc);
        assert!(inc < after);
        // The directive line itself is dropped.
        assert!(!merged.contains("@include extra.md"));
    }

    #[test]
    fn include_escape_targets_are_dropped() {
        let tmp = tempdir().unwrap();
        // The workspace is a subdirectory; the secret lives OUTSIDE it so
        // `..` genuinely escapes the including file's directory.
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let secret_dir = tmp.path().join("secrets");
        fs::create_dir_all(&secret_dir).unwrap();
        write(&secret_dir.join("token.md"), "SECRET_BODY");
        write(&ws.join("AGENTS.md"), "@include ../secrets/token.md\nplain");

        let merged = load_all_memory_tiers(&ws, None, &[]);
        assert!(
            !merged.contains("SECRET_BODY"),
            "`..` include escaping the file's directory must be dropped"
        );
        assert!(merged.contains("plain"));

        // Absolute targets are rejected the same way.
        let abs = secret_dir.join("token.md");
        write(
            &ws.join("AGENTS.md"),
            &format!("@include {}", abs.display()),
        );
        let merged = load_all_memory_tiers(&ws, None, &[]);
        assert!(!merged.contains("SECRET_BODY"));
    }

    #[test]
    fn include_directive_inside_code_fence_is_inert() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("extra.md"), "INCLUDED_BODY");
        write(
            &ws.join("AGENTS.md"),
            "intro\n```md\n@include extra.md\n```\nafter",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(
            !merged.contains("INCLUDED_BODY"),
            "an @include shown inside a code fence is prose, not a directive"
        );
        assert!(merged.contains("@include extra.md"));
    }

    #[test]
    fn include_directive_inside_tilde_fence_is_inert() {
        // `~~~` fences are CommonMark fences too; only recognizing ``` would
        // expand a directive shown inside a tilde documentation block.
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("extra.md"), "INCLUDED_BODY");
        write(
            &ws.join("AGENTS.md"),
            "intro\n~~~md\n@include extra.md\n~~~\nafter",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(
            !merged.contains("INCLUDED_BODY"),
            "an @include shown inside a ~~~ fence is prose, not a directive"
        );
        assert!(merged.contains("@include extra.md"));
    }

    #[test]
    fn same_line_backtick_span_does_not_toggle_fence_state() {
        // CommonMark: a backtick fence's info string cannot contain
        // backticks, so ` ```code``` ` is prose. Treating it as a fence
        // opener inverts tracking for the rest of the file and silently
        // suppresses every later legitimate @include.
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("extra.md"), "INCLUDED_BODY");
        write(
            &ws.join("AGENTS.md"),
            "use ```code``` inline\n@include extra.md\nroot",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(
            merged.contains("INCLUDED_BODY"),
            "the include after a same-line span must still expand"
        );
    }

    #[test]
    fn fence_closes_only_on_matching_marker() {
        // CommonMark: the closing fence uses the same marker as the opening
        // one — a ``` line inside a ~~~ fence is content, so the @include
        // shown after it is still fenced prose and must not expand.
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("extra.md"), "INCLUDED_BODY");
        write(
            &ws.join("AGENTS.md"),
            "intro\n~~~\n```\n@include extra.md\n~~~\nafter",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(
            !merged.contains("INCLUDED_BODY"),
            "an @include inside a ~~~ fence stays inert across a ``` line"
        );
        assert!(merged.contains("@include extra.md"));
    }

    #[test]
    fn fence_closer_must_be_bare_not_an_info_string() {
        // CommonMark: a closing fence is markers + optional whitespace; a
        // fenced example of a shell block (```sh) inside an open fence is
        // content, so the @include shown after it stays inert.
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("extra.md"), "INCLUDED_BODY");
        write(
            &ws.join("AGENTS.md"),
            "intro\n```text\nusage:\n```sh\n@include extra.md\n```\nafter",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(
            !merged.contains("INCLUDED_BODY"),
            "an @include after an info-string line inside an open fence stays inert"
        );
        assert!(merged.contains("@include extra.md"));
    }

    #[test]
    fn parent_walked_root_file_can_include_within_its_own_root() {
        // Monorepo shape: the workspace is a sub-package, the project file
        // is found by the parent walk at the repo root, and its @include
        // targets the root's docs/ — outside the innermost workspace but
        // inside the walked directory. Bounding the walked file at the
        // workspace dropped exactly this include.
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("repo").join("apps").join("client");
        let docs = tmp.path().join("repo").join("docs");
        fs::create_dir_all(&ws).unwrap();
        fs::create_dir_all(&docs).unwrap();
        write(&docs.join("style.md"), "SHARED_STYLE");
        write(
            &tmp.path().join("repo").join("CLAUDE.md"),
            "@include docs/style.md\nroot body",
        );

        let merged = load_all_memory_tiers(&ws, Some(tmp.path()), &[]);
        assert!(
            merged.contains("SHARED_STYLE"),
            "a parent-walked root file may include within its own root"
        );
        assert!(merged.contains("root body"));
    }

    #[test]
    fn local_rule_can_include_repo_root_docs_via_tier_root() {
        // The documented shape: `.claude/rules/x.md` referencing shared docs
        // at the repo root (`../../docs/style.md`). Bounding at the
        // workspace (the Local tier root) permits it; bounding at the
        // including file's own directory dropped it.
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        let docs = ws.join("docs");
        let rules = ws.join(".claude").join("rules");
        fs::create_dir_all(&docs).unwrap();
        fs::create_dir_all(&rules).unwrap();
        write(&docs.join("style.md"), "SHARED_STYLE");
        write(
            &rules.join("x.md"),
            "@include ../../docs/style.md\nrule body",
        );

        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(merged.contains("SHARED_STYLE"));
        assert!(merged.contains("rule body"));
    }

    #[test]
    #[cfg(unix)]
    fn symlink_escape_out_of_the_tier_root_is_dropped() {
        // Pins the canonicalized comparison: a symlink INSIDE the workspace
        // whose target resolves outside must not smuggle the target in.
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let secret_dir = tmp.path().join("secrets");
        fs::create_dir_all(&secret_dir).unwrap();
        write(&secret_dir.join("token.md"), "SECRET_BODY");
        std::os::unix::fs::symlink(secret_dir.join("token.md"), ws.join("link.md")).unwrap();
        write(&ws.join("AGENTS.md"), "@include link.md\nroot");

        let merged = load_all_memory_tiers(&ws, None, &[]);
        assert!(
            !merged.contains("SECRET_BODY"),
            "a symlink resolving outside the tier root must be dropped"
        );
        assert!(merged.contains("root"));
    }

    /// An `AGENTS.md` that exists but cannot be used (here a whitespace
    /// placeholder) used to make the tier give up on the whole directory, so
    /// the valid `CLAUDE.md` beside it never reached the model.
    #[test]
    fn an_unusable_top_priority_file_falls_through_to_the_next_name() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("AGENTS.md"), "   \n");
        write(&ws.join("CLAUDE.md"), "# Claude rules");

        let merged = load_all_memory_tiers(ws, None, &[]);

        assert!(merged.contains("<!-- tier: project -->"), "{merged}");
        assert!(merged.contains("Claude rules"), "{merged}");
    }

    #[test]
    #[cfg(unix)]
    fn symlinked_tier_root_file_is_dropped() {
        // The tier's root file itself must obey the same containment as
        // include targets: `AGENTS.md -> ~/.ssh/id_rsa`-style symlinks (or
        // symlinked `.claude/rules` entries) must not load out-of-tier
        // content even though exists()/is_file() follow links.
        let tmp = tempdir().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let secret_dir = tmp.path().join("secrets");
        fs::create_dir_all(&secret_dir).unwrap();
        write(&secret_dir.join("id_rsa.md"), "PRIVATE_KEY_BODY");
        std::os::unix::fs::symlink(secret_dir.join("id_rsa.md"), ws.join("AGENTS.md")).unwrap();

        let merged = load_all_memory_tiers(&ws, None, &[]);
        assert!(
            !merged.contains("PRIVATE_KEY_BODY"),
            "a tier-root file resolving outside the workspace must be dropped"
        );
    }

    #[test]
    fn include_depth_limit_truncates_the_sixth_level() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        // Chain: AGENTS -> f1 -> f2 -> f3 -> f4 -> f5 -> f6 -> f7.
        // process_memory_file depths: AGENTS=0, f1=1, …, f5=5 (loads),
        // f6=6 (truncated, since 6 > MAX_INCLUDE_DEPTH), f7 unreachable.
        for i in 1..=6 {
            write(
                &ws.join(format!("f{i}.md")),
                &format!("@include f{}.md\nL{i}", i + 1),
            );
        }
        write(&ws.join("f7.md"), "L7");
        write(&ws.join("AGENTS.md"), "@include f1.md\nroot");

        let merged = load_all_memory_tiers(ws, None, &[]);

        assert!(merged.contains("root"), "root (depth 0) should load");
        // Five include levels (depth 1..=5) load.
        for i in 1..=5 {
            assert!(
                merged.contains(&format!("L{i}")),
                "include level {i} (depth {i}) should load"
            );
        }
        // The sixth include level (depth 6) is truncated.
        assert!(
            !merged.contains("L6"),
            "L6 (depth 6, beyond MAX_INCLUDE_DEPTH) must be truncated"
        );
        assert!(!merged.contains("L7"));
    }

    #[test]
    fn include_cycle_does_not_infinite_loop() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("a.md"), "a-start\n@include b.md\na-end");
        write(&ws.join("b.md"), "b-start\n@include a.md\nb-end");
        write(&ws.join("AGENTS.md"), "@include a.md\nroot");

        let merged = load_all_memory_tiers(ws, None, &[]);
        // a is inlined once (via the root include); the b -> a back-edge is
        // deduped, so "a-start" appears exactly once.
        assert_eq!(merged.matches("a-start").count(), 1);
        assert_eq!(merged.matches("b-start").count(), 1);
    }

    #[test]
    #[cfg(unix)]
    fn symlink_dedup_loads_a_file_once() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        let real = ws.join("real.md");
        write(&real, "REAL_BODY");
        // Two project candidates that both resolve to the same canonical file
        // via a symlink, plus a second include of the same path directly.
        std::os::unix::fs::symlink(&real, ws.join("link.md")).unwrap();
        write(
            &ws.join("AGENTS.md"),
            "@include real.md\n@include link.md\nroot",
        );
        let merged = load_all_memory_tiers(ws, None, &[]);
        // Symlink dedup: the body appears once despite two include paths.
        assert_eq!(merged.matches("REAL_BODY").count(), 1);
    }

    #[test]
    fn exclude_list_drops_a_matched_path() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        let secret = ws.join("secret.md");
        write(&secret, "SECRET_BODY");
        write(&ws.join("AGENTS.md"), "@include secret.md\nroot");

        let excluded = vec![secret.to_string_lossy().to_string()];
        let merged = load_all_memory_tiers(ws, None, &excluded);
        assert!(!merged.contains("SECRET_BODY"));
        assert!(merged.contains("root"));
    }

    #[test]
    fn local_rules_glob_loads_multiple_files_sorted() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        let rules = ws.join(".claude").join("rules");
        fs::create_dir_all(&rules).unwrap();
        write(&rules.join("zebra.md"), "# Z");
        write(&rules.join("apple.md"), "# A");
        write(&rules.join("notmd.txt"), "ignore me");

        let merged = load_all_memory_tiers(ws, None, &[]);
        let a = merged.find("# A").unwrap();
        let z = merged.find("# Z").unwrap();
        assert!(a < z, "rules must be sorted: apple before zebra");
        assert!(!merged.contains("ignore me"));
    }

    #[test]
    fn managed_tier_absent_without_etc_file() {
        let tmp = tempdir().unwrap();
        let ws = tmp.path();
        write(&ws.join("AGENTS.md"), "project-only");
        let merged = load_all_memory_tiers(ws, None, &[]);
        assert!(!merged.contains("<!-- tier: managed -->"));
        assert!(merged.contains("<!-- tier: project -->"));
    }

    #[test]
    fn empty_workspace_returns_empty_string() {
        let tmp = tempdir().unwrap();
        let merged = load_all_memory_tiers(tmp.path(), None, &[]);
        assert!(merged.is_empty());
    }

    #[test]
    fn match_include_directive_extracts_targets() {
        // Directive with relative + home-anchored targets.
        assert_eq!(
            match_include_directive("@include ../other.md"),
            Some("../other.md")
        );
        assert_eq!(
            match_include_directive("  @include ~/notes.md"),
            Some("~/notes.md")
        );
        // Prose / no-separator / empty target are not directives.
        assert_eq!(match_include_directive("see @include in the docs"), None);
        assert_eq!(match_include_directive("@includex"), None);
        assert_eq!(match_include_directive("@include   "), None);
        assert_eq!(match_include_directive("plain text"), None);
    }

    #[test]
    fn resolve_include_target_relative_and_absolute() {
        let base = Path::new("/repo/sub");
        // Relative target joins onto base.
        assert_eq!(
            resolve_include_target("../other.md", base),
            Path::new("/repo/sub/../other.md")
        );
        // Absolute target is used as-is.
        assert_eq!(
            resolve_include_target("/etc/notes.md", base),
            Path::new("/etc/notes.md")
        );
    }
}
