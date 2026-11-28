//! Schema migration framework for `~/.codesmith/` persisted records.
//!
//! Every persistence layer in `crates/cli/src/` (sessions, threads,
//! tasks, automations, offline queue) gates `schema_version > CURRENT_*`
//! to prevent silent truncation when an older binary tries to load a
//! record from a newer one. What was missing — and what this module
//! fixes — is the **upgrade path**: when `schema_version < CURRENT_*`,
//! the load function should run forward migrations rather than loading
//! a partially-correct record.
//!
//! ## Domain registration
//!
//! Each persistence type implements [`SchemaMigration`]:
//!
//! ```ignore
//! pub struct SessionMigration;
//!
//! impl SchemaMigration for SessionMigration {
//!     const CURRENT_VERSION: u32 = 1;
//!     const DOMAIN: &'static str = "session";
//!     const MIGRATIONS: &'static [MigrationFn] = &[
//!         // index i migrates from version (i+1) to (i+2)
//!         migrate_session_v1_to_v2,
//!     ];
//! }
//! ```
//!
//! ## Load-site usage
//!
//! Inside the load function, after deserialization. The whole
//! check–migrate–backup–write cycle must hold an advisory cross-process
//! lock ([`lock_record`]) — two concurrent CLI invocations loading the
//! same record would otherwise both pass the version check against the
//! same on-disk bytes, and their backup/write interleaving would let the
//! second writer's `.bak` capture already-migrated content (destroying
//! the true original) while last-writer-wins drops the other's update:
//!
//! ```ignore
//! let mut lock = lock_record(&path)?;
//! let _guard = lock.write()?;
//! // Re-read under the lock: another process may have migrated the
//! // record between the initial read and here.
//! let raw = std::fs::read_to_string(&path)?;
//! let mut record: SessionRecord = serde_json::from_str(&raw)?;
//! if record.schema_version < SessionMigration::CURRENT_VERSION {
//!     let mut value: serde_json::Value = serde_json::from_str(&raw)?;
//!     let _final = SessionMigration::migrate(
//!         &mut value,
//!         record.schema_version,
//!     )?;
//!     backup_before_migrate(&path, SessionMigration::DOMAIN)?;
//!     write_atomic(&path, serde_json::to_string_pretty(&value)?.as_bytes())?;
//!     // Re-deserialize with the migrated value into the up-to-date struct.
//!     record = serde_json::from_value(value)?;
//! }
//! ```
//!
//! ## Migration step contract
//!
//! Each step takes a mutable JSON value at version `N` and mutates it
//! into version `N+1`. Steps must be idempotent in the sense that a
//! re-run of the migration on an already-migrated value should be a
//! no-op (because `serde_json::Value` is cheap to introspect, this
//! usually means "if field already exists with the new shape, skip").
//!
//! Steps must NOT call `write_atomic` themselves — the framework writes
//! once at the end. They must NOT log credentials or other sensitive
//! material from the value being migrated.

use std::fs;
use std::path::{Path, PathBuf};

/// Result returned when a migration step fails.
#[derive(Debug)]
pub struct MigrationError {
    pub from_version: u32,
    pub to_version: u32,
    pub reason: String,
    /// Optional underlying error (e.g. a serde parse/reshape failure),
    /// preserved for diagnostics instead of being pre-formatted into
    /// `reason`; wired into [`std::error::Error::source`].
    pub source: Option<Box<dyn std::error::Error + Send + Sync>>,
}

impl std::fmt::Display for MigrationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "schema migration {} → {} failed: {}",
            self.from_version, self.to_version, self.reason
        )
    }
}

impl std::error::Error for MigrationError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source.as_ref().map(|err| &**err as _)
    }
}

/// Signature of a single forward migration step.
#[allow(dead_code)] // Public surface; first concrete migrator lands when v2 ships.
pub type MigrationFn = fn(&mut serde_json::Value) -> Result<(), MigrationError>;

/// Each persistence domain implements this trait.
///
/// `MIGRATIONS[i]` migrates from version `i + 1` to version `i + 2`. So
/// `MIGRATIONS[0]` is the v1 → v2 step, `MIGRATIONS[1]` is v2 → v3, etc.
/// `CURRENT_VERSION` must be greater than `MIGRATIONS.len()`. A domain
/// whose writers stamp a version directly, with no step for the gap
/// (runtime/task at v2 today), rejects records older than that stamped
/// version instead of migrating them; once a step covers every version
/// from 1, `len() + 1` is the contract.
#[allow(dead_code)] // Public surface; first concrete domain lands when v2 ships.
pub trait SchemaMigration {
    /// The current schema version for this domain.
    const CURRENT_VERSION: u32;

    /// Human-readable domain label for logging (e.g. "session", "thread").
    const DOMAIN: &'static str;

    /// Ordered list of migration step functions.
    const MIGRATIONS: &'static [MigrationFn];

    /// Run all required migrations to bring `version` up to
    /// [`CURRENT_VERSION`](SchemaMigration::CURRENT_VERSION).
    ///
    /// Returns the final stamped version. Stamps each intermediate
    /// version onto `value["schema_version"]` so a partial migration
    /// failure leaves a record at a known state rather than mixed.
    fn migrate(value: &mut serde_json::Value, version: u32) -> Result<u32, MigrationError> {
        if version > Self::CURRENT_VERSION {
            // Caller's responsibility to reject newer-than-supported
            // records — the framework's job is forward migration only.
            return Err(MigrationError {
                from_version: version,
                to_version: Self::CURRENT_VERSION,
                reason: format!(
                    "{} record at v{version} is newer than current v{}",
                    Self::DOMAIN,
                    Self::CURRENT_VERSION
                ),
                source: None,
            });
        }

        // A record stamped 0 (or missing `schema_version` and defaulted)
        // is invalid input, not a misordered step list — reject it here
        // so the error names the domain and the bad version instead of
        // surfacing as a bogus "migration list is non-contiguous at
        // index 0" / "migrated to v0 but expected v1".
        if version < 1 {
            return Err(MigrationError {
                from_version: version,
                to_version: Self::CURRENT_VERSION,
                reason: format!(
                    "{} record has invalid schema_version {version} (expected >= 1)",
                    Self::DOMAIN
                ),
                source: None,
            });
        }

        let mut current = version;
        for (idx, step) in Self::MIGRATIONS.iter().enumerate() {
            let step_from = (idx as u32) + 1;
            if current > step_from {
                // Already past this step — the value was loaded at a
                // newer-than-step version, skip.
                continue;
            }
            if current < step_from {
                // Underflow: Self's MIGRATIONS are dense from 1, and
                // the loop should never see a record older than the
                // first step. If we get here the const list is misordered.
                return Err(MigrationError {
                    from_version: current,
                    to_version: step_from + 1,
                    reason: format!(
                        "{} migration list is non-contiguous at index {idx}",
                        Self::DOMAIN
                    ),
                    source: None,
                });
            }
            step(value)?;
            current = step_from + 1;
            // serde_json's IndexMut panics for a non-object top level
            // (array/string/number record files); surface a typed error.
            let obj = value.as_object_mut().ok_or_else(|| MigrationError {
                from_version: current,
                to_version: step_from + 1,
                reason: format!(
                    "{} record is not a JSON object; cannot stamp schema_version",
                    Self::DOMAIN
                ),
                source: None,
            })?;
            obj.insert("schema_version".to_string(), serde_json::json!(current));
        }

        if current != Self::CURRENT_VERSION {
            // Distinguish the no-steps-registered gap: a record older than
            // the version the writers stamp runs zero steps and dead-ends
            // here — that needs its own message instead of a misleading
            // "migrated to v1 but expected v2".
            let reason = if Self::MIGRATIONS.is_empty() {
                format!(
                    "{} record predates the migration baseline (v{current}); no migration steps are registered for this domain",
                    Self::DOMAIN
                )
            } else {
                format!(
                    "{} migrated to v{current} but expected v{}",
                    Self::DOMAIN,
                    Self::CURRENT_VERSION
                )
            };
            return Err(MigrationError {
                from_version: version,
                to_version: Self::CURRENT_VERSION,
                reason,
                source: None,
            });
        }

        Ok(current)
    }
}

/// Create a `.bak` copy of `path` before mutation and return the backup
/// path. Fails closed: a copy or sync failure is an `Err` so the caller
/// can abort the migration — `write_atomic` only protects against torn
/// writes on *crash*, while the `.bak` is the only recovery artifact if a
/// buggy migration persists well-formed-but-corrupted JSON. The copy is
/// fsync'd so the backup is durable before the record is overwritten.
///
/// The `.bak` file is left on disk after a successful migration so a
/// user who notices a regression can manually restore it. No automatic
/// garbage collection — bak files are user-visible recovery artifacts.
#[allow(dead_code)] // Public surface; first call site lands when v2 ships.
pub fn backup_before_migrate(path: &Path, domain: &str) -> std::io::Result<PathBuf> {
    let bak = path.with_extension(
        path.extension()
            .map(|ext| format!("{}.bak", ext.to_string_lossy()))
            .unwrap_or_else(|| "bak".to_string()),
    );
    let result = fs::copy(path, &bak).and_then(|_| fs::File::open(&bak)?.sync_all());
    match &result {
        Ok(()) => tracing::info!(
            domain,
            from = %path.display(),
            to = %bak.display(),
            "schema backup created"
        ),
        Err(e) => tracing::warn!(
            domain,
            from = %path.display(),
            error = %e,
            "schema backup failed; migration must not proceed without it"
        ),
    }
    result.map(|()| bak)
}

/// Take an advisory cross-process lock covering a record's whole
/// read–migrate–backup–write cycle. Call `lock.write()?` on the returned
/// value and hold the guard until the migrated record has been written —
/// without it, two concurrent CLI processes loading the same file can
/// both pass the version check against the same on-disk bytes and race
/// their backup/write interleavings (the second `.bak` then captures
/// already-migrated content and last-writer-wins drops the other's
/// update). The lock file lives next to the record (same directory ⇒
/// same filesystem), mirroring the `task_v2` `.lock` idiom.
#[allow(dead_code)] // Public surface; first concrete migrator lands when v2 ships.
pub fn lock_record(path: &Path) -> std::io::Result<fd_lock::RwLock<fs::File>> {
    let lock_path = path.with_extension(
        path.extension()
            .map(|ext| format!("{}.lock", ext.to_string_lossy()))
            .unwrap_or_else(|| "lock".to_string()),
    );
    // Open ONCE, read+write+create, and lock that handle: the old
    // create→drop→reopen sequence locked a read-only descriptor (an
    // exclusive fd-lock wants a write-capable handle) and left a TOCTOU
    // window where a recreated lock file gave two processes different
    // inodes — voiding the mutual exclusion this function exists for.
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    Ok(fd_lock::RwLock::new(file))
}

/// Per-domain migration registrations.
///
/// Each persistence type below points at the same `CURRENT_*` constant
/// the original module already gates on. The `MIGRATIONS` list is empty
/// today because no schema bumps have shipped yet — but the framework is
/// in place so the next bump only needs to:
///
/// 1. Add a `migrate_<domain>_v<N>_to_v<N+1>` function in this module.
/// 2. Append it to the matching `MIGRATIONS` list.
/// 3. Bump `CURRENT_VERSION` to match.
/// 4. Wire `<Domain>Migration::migrate(...)` into the load function in
///    the owning module.
pub mod registry {
    use super::{MigrationFn, SchemaMigration};

    /// Sessions: `~/.codesmith/sessions/<id>.json` and the latest
    /// checkpoint at `~/.codesmith/sessions/checkpoints/latest.json`.
    #[allow(dead_code)]
    pub struct SessionMigration;
    impl SchemaMigration for SessionMigration {
        const CURRENT_VERSION: u32 = 1;
        const DOMAIN: &'static str = "session";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }

    /// Offline queue: `~/.codesmith/sessions/checkpoints/offline_queue.json`.
    #[allow(dead_code)]
    pub struct OfflineQueueMigration;
    impl SchemaMigration for OfflineQueueMigration {
        const CURRENT_VERSION: u32 = 1;
        const DOMAIN: &'static str = "offline_queue";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }

    /// Runtime threads / turns / items / events / store state — all
    /// share `CURRENT_RUNTIME_SCHEMA_VERSION`.
    #[allow(dead_code)]
    pub struct RuntimeMigration;
    impl SchemaMigration for RuntimeMigration {
        const CURRENT_VERSION: u32 = 2;
        const DOMAIN: &'static str = "runtime";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }

    /// Durable tasks under `~/.codesmith/tasks/`.
    #[allow(dead_code)]
    pub struct TaskMigration;
    impl SchemaMigration for TaskMigration {
        const CURRENT_VERSION: u32 = 2;
        const DOMAIN: &'static str = "task";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }

    /// Automation records and their per-run history.
    #[allow(dead_code)]
    pub struct AutomationMigration;
    impl SchemaMigration for AutomationMigration {
        const CURRENT_VERSION: u32 = 1;
        const DOMAIN: &'static str = "automation";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }

    #[allow(dead_code)]
    pub struct AutomationRunMigration;
    impl SchemaMigration for AutomationRunMigration {
        const CURRENT_VERSION: u32 = 1;
        const DOMAIN: &'static str = "automation_run";
        const MIGRATIONS: &'static [MigrationFn] = &[];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Test harness: a fake "thread" domain at v3 with two migrations
    /// (v1 → v2 adds an `archived` field; v2 → v3 adds a `kind` field).
    struct TestThreadMigration;

    fn add_archived_field(value: &mut serde_json::Value) -> Result<(), MigrationError> {
        if value.get("archived").is_none() {
            value["archived"] = serde_json::json!(false);
        }
        Ok(())
    }

    fn add_kind_field(value: &mut serde_json::Value) -> Result<(), MigrationError> {
        if value.get("kind").is_none() {
            value["kind"] = serde_json::json!("standard");
        }
        Ok(())
    }

    impl SchemaMigration for TestThreadMigration {
        const CURRENT_VERSION: u32 = 3;
        const DOMAIN: &'static str = "test_thread";
        const MIGRATIONS: &'static [MigrationFn] = &[add_archived_field, add_kind_field];
    }

    #[test]
    fn migrate_no_op_when_already_current() {
        let mut value = serde_json::json!({
            "schema_version": 3,
            "id": "abc",
            "archived": true,
            "kind": "feature_branch"
        });
        let final_version = TestThreadMigration::migrate(&mut value, 3).expect("ok");
        assert_eq!(final_version, 3);
        // Existing values must be untouched (we don't reset to defaults).
        assert_eq!(value["archived"], serde_json::json!(true));
        assert_eq!(value["kind"], serde_json::json!("feature_branch"));
    }

    #[test]
    fn migrate_runs_all_steps_from_v1() {
        let mut value = serde_json::json!({
            "schema_version": 1,
            "id": "abc"
        });
        let final_version = TestThreadMigration::migrate(&mut value, 1).expect("ok");
        assert_eq!(final_version, 3);
        assert_eq!(value["schema_version"], serde_json::json!(3));
        assert_eq!(value["archived"], serde_json::json!(false));
        assert_eq!(value["kind"], serde_json::json!("standard"));
    }

    #[test]
    fn migrate_runs_only_remaining_steps_from_v2() {
        let mut value = serde_json::json!({
            "schema_version": 2,
            "id": "abc",
            "archived": true
        });
        let final_version = TestThreadMigration::migrate(&mut value, 2).expect("ok");
        assert_eq!(final_version, 3);
        // archived was already set; migration must NOT overwrite to default.
        assert_eq!(value["archived"], serde_json::json!(true));
        assert_eq!(value["kind"], serde_json::json!("standard"));
    }

    #[test]
    fn migrate_rejects_newer_than_current() {
        let mut value = serde_json::json!({
            "schema_version": 99
        });
        let err = TestThreadMigration::migrate(&mut value, 99).expect_err("must reject");
        assert_eq!(err.from_version, 99);
        assert_eq!(err.to_version, 3);
        assert!(err.reason.contains("newer than current"));
    }

    #[test]
    fn migrate_rejects_version_zero_with_explicit_error() {
        use std::error::Error;

        // A v0 record (invalid input, e.g. missing schema_version
        // defaulted to 0) must be blamed as such — not as a
        // "non-contiguous migration list" or a "migrated to v0" mismatch.
        let mut value = serde_json::json!({ "id": "abc" });
        let err = TestThreadMigration::migrate(&mut value, 0).expect_err("must reject");
        assert_eq!(err.from_version, 0);
        assert!(err.reason.contains("invalid schema_version 0"));
        assert!(err.reason.contains("test_thread"));
        assert!(err.source().is_none());
    }

    #[test]
    fn backup_creates_bak_file_alongside_original() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session_abc.json");
        std::fs::write(&path, r#"{"id":"abc"}"#).expect("write");
        let bak = backup_before_migrate(&path, "test_session").expect("backup succeeds");
        assert!(bak.exists(), "bak file must exist at {}", bak.display());
        assert_eq!(
            std::fs::read_to_string(&bak).expect("read bak"),
            r#"{"id":"abc"}"#
        );
        // Bak is path.json.bak (extension append, not replace).
        assert!(
            bak.to_string_lossy().ends_with(".json.bak"),
            "bak suffix must be `.json.bak`; got {}",
            bak.display()
        );
    }

    #[test]
    fn backup_failure_is_an_error_not_a_silent_path() {
        // Pointing at a non-existent source: copy fails, and the caller
        // must learn it (the .bak is the only recovery artifact against a
        // buggy migration step) rather than receive a path that was never
        // written.
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("does_not_exist.json");
        assert!(backup_before_migrate(&path, "test_session").is_err());
    }
    #[test]
    fn lock_record_creates_lock_file_and_grants_write_guard() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("session_abc.json");
        std::fs::write(&path, r#"{"id":"abc"}"#).expect("write");

        let mut lock = lock_record(&path).expect("lock file opens");
        let guard = lock.write().expect("write guard acquired");
        let lock_path = tmp.path().join("session_abc.json.lock");
        assert!(lock_path.exists(), "lock file must exist beside the record");
        drop(guard);

        // Re-acquirable after release (sequential, same process).
        let mut lock = lock_record(&path).expect("lock file reopens");
        drop(lock.write().expect("write guard re-acquired"));
    }

    #[test]
    fn migration_lists_and_versions_are_consistent() {
        // Two regimes, one guard each. With NO migration steps shipped,
        // CURRENT_VERSION is whatever the on-disk writers stamp directly
        // (session=1, runtime/task=2): lowering it to satisfy the textbook
        // `len + 1` invariant would make every existing record fail
        // `migrate()` as "newer than supported". Once a step covers every
        // version from 1, `len + 1` is the contract EXACTLY — a version
        // that outruns its steps dead-ends every stored record of the
        // domain at "migrated to vN but expected vN+1". The old assertion
        // (`> len`) saw only the first drift.
        fn check<M: SchemaMigration>() -> Result<(), String> {
            if M::MIGRATIONS.is_empty() {
                return (M::CURRENT_VERSION >= 1)
                    .then_some(())
                    .ok_or_else(|| format!("{}: CURRENT_VERSION is 0 with no steps", M::DOMAIN));
            }
            (M::CURRENT_VERSION as usize == M::MIGRATIONS.len() + 1)
                .then_some(())
                .ok_or_else(|| {
                    format!(
                        "{}: CURRENT_VERSION {} does not match {} migration step(s) + 1",
                        M::DOMAIN,
                        M::CURRENT_VERSION,
                        M::MIGRATIONS.len()
                    )
                })
        }
        let checked = [
            check::<registry::SessionMigration>(),
            check::<registry::OfflineQueueMigration>(),
            check::<registry::RuntimeMigration>(),
            check::<registry::TaskMigration>(),
            check::<registry::AutomationMigration>(),
            check::<registry::AutomationRunMigration>(),
            check::<TestThreadMigration>(),
        ];
        assert!(
            checked.iter().all(Result::is_ok),
            "inconsistent domain registrations: {checked:?}"
        );
        // Positive control for the steps regime, which no shipped domain
        // exercises yet: one step registered, CURRENT_VERSION one past it.
        struct Drifted;
        impl SchemaMigration for Drifted {
            const CURRENT_VERSION: u32 = 3;
            const DOMAIN: &'static str = "drifted";
            const MIGRATIONS: &'static [MigrationFn] = &[add_archived_field];
        }
        let drift = check::<Drifted>().expect_err("an outrun step list is caught");
        assert!(
            drift.contains("drifted") && drift.contains("1 migration step"),
            "{drift}"
        );
    }
}
