//! Per-workspace SQLite store for the index.
//!
//! Location: `~/.codesmith/index/<ws-hash>/index.db` where `<ws-hash>` is
//! the first 16 hex chars of SHA-256 over the canonical workspace path.
//! The index is derived data: a schema-version mismatch drops and rebuilds
//! every table instead of migrating, and freshness is tracked by
//! mtime+size only (no content hashing).

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};

use crate::types::{
    FileEntry, FileQuery, GlobMatcher, Language, Location, Occurrence, OccurrenceRole, Symbol,
    SymbolKind, SymbolQuery,
};

/// Current store schema version. Bump on any breaking shape change; older
/// databases are dropped and rebuilt on open.
pub const SCHEMA_VERSION: i64 = 3;

const CREATE_SCHEMA_SQL: &str = "
CREATE TABLE meta(key TEXT PRIMARY KEY, value TEXT NOT NULL);
CREATE TABLE files(
    id INTEGER PRIMARY KEY,
    path TEXT NOT NULL UNIQUE,
    mtime_ms INTEGER NOT NULL,
    size INTEGER NOT NULL,
    language TEXT,
    symbol_count INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE symbols(
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    kind TEXT NOT NULL,
    container TEXT,
    line INTEGER NOT NULL,
    col INTEGER NOT NULL,
    end_line INTEGER NOT NULL,
    end_col INTEGER NOT NULL,
    signature TEXT,
    name_lower TEXT NOT NULL
);
CREATE INDEX idx_symbols_name ON symbols(name);
CREATE INDEX idx_symbols_kind ON symbols(kind);
CREATE INDEX idx_symbols_file ON symbols(file_id);
CREATE TABLE occurrences(
    id INTEGER PRIMARY KEY,
    file_id INTEGER NOT NULL REFERENCES files(id) ON DELETE CASCADE,
    name TEXT NOT NULL,
    role TEXT NOT NULL,
    line INTEGER NOT NULL,
    name_lower TEXT NOT NULL
);
CREATE INDEX idx_occurrences_name ON occurrences(name);
CREATE INDEX idx_occurrences_file ON occurrences(file_id);
";
// `name_lower` is the name lowercased in Rust: SQLite's `lower()`
// folds A-Z only, so a capital outside that range could not be
// found by a case-insensitive lookup.

/// Stable on-disk directory key for a workspace root.
#[must_use]
pub fn workspace_hash(workspace_root: &Path) -> String {
    use sha2::{Digest, Sha256};
    let canonical =
        fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let hex: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    hex[..16].to_string()
}

/// A stored file row: surrogate id plus the inventory entry.
#[derive(Debug, Clone)]
pub struct FileRecord {
    pub id: i64,
    pub entry: FileEntry,
}

/// SQLite-backed index store. One instance per workspace; safe to share
/// across threads (the connection sits behind a mutex — every operation is
/// short, and refresh work happens outside on a blocking thread before
/// writing).
///
/// Known limitation — poison policy: this mutex *panics* on poison
/// (`.expect("index store mutex poisoned")`), deliberately unlike
/// `service.rs`'s stats lock, which recovers. A poisoned guard here may
/// hold a `Connection` mid-transaction with unknown on-disk state;
/// continuing on it risks writing through a half-applied transaction, so
/// fail-loud is the safer failure mode for the conn. (SQLite itself
/// recovers via WAL on the next open.)
pub struct IndexStore {
    conn: Mutex<Connection>,
}

impl IndexStore {
    /// Open (or create) the index database at an explicit `db_path`,
    /// rebuilding from scratch when the stored schema version differs from
    /// [`SCHEMA_VERSION`].
    pub fn open(workspace_root: &Path, db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("creating index dir {}", db_path.display()))?;
        }
        let conn = Connection::open(db_path)
            .with_context(|| format!("opening index db {}", db_path.display()))?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA foreign_keys=ON;
             PRAGMA busy_timeout=5000;",
        )?;
        let store = Self {
            conn: Mutex::new(conn),
        };
        store.init_schema(workspace_root)?;
        Ok(store)
    }

    /// Open the default on-disk location for `workspace_root`:
    /// `~/.codesmith/index/<workspace_hash>/index.db`.
    pub fn open_default(workspace_root: &Path) -> Result<Self> {
        let home = codesmith_config::codesmith_home()
            .context("cannot resolve CodeSmith home for index storage")?;
        // `codesmith_home()` already resolves to `~/.codesmith` — joining
        // ".codesmith" again double-nested to
        // `~/.codesmith/.codesmith/index/…`.
        let db_path = home
            .join("index")
            .join(workspace_hash(workspace_root))
            .join("index.db");
        Self::open(workspace_root, &db_path)
    }

    fn init_schema(&self, workspace_root: &Path) -> Result<()> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let has_meta: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'meta')",
                [],
                |row| row.get::<_, i64>(0),
            )
            .map(|v| v != 0)
            .context("checking index schema state")?;
        let stored: Option<i64> = if has_meta {
            conn.query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("reading index schema version")?
            .and_then(|v| v.parse().ok())
        } else {
            None
        };
        match stored {
            Some(v) if v == SCHEMA_VERSION => {}
            Some(v) => {
                tracing::info!(
                    stored = v,
                    current = SCHEMA_VERSION,
                    "index schema changed; rebuilding"
                );
                conn.execute_batch(
                    "DROP TABLE IF EXISTS occurrences;
                     DROP TABLE IF EXISTS symbols;
                     DROP TABLE IF EXISTS files;
                     DROP TABLE IF EXISTS meta;",
                )?;
                Self::create_schema(&conn, workspace_root)?;
            }
            None => Self::create_schema(&conn, workspace_root)?,
        }
        Ok(())
    }

    fn create_schema(conn: &Connection, workspace_root: &Path) -> Result<()> {
        conn.execute_batch(CREATE_SCHEMA_SQL)?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('schema_version', ?1)",
            params![SCHEMA_VERSION.to_string()],
        )?;
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('workspace_path', ?1)",
            params![workspace_root.to_string_lossy().to_string()],
        )?;
        Ok(())
    }

    /// The backend id recorded for the current symbol data, if any.
    pub fn backend_id(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let id = conn
            .query_row("SELECT value FROM meta WHERE key = 'backend'", [], |row| {
                row.get::<_, String>(0)
            })
            .map(Some)
            .or_else(|err| match err {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(other),
            })?;
        Ok(id)
    }

    /// Delete every inventory row, cascading to its symbols and
    /// occurrences. Dirty detection is (mtime, size)-only, so a backend
    /// change must purge stale extractor output — and the inventory rows
    /// with it, or the unchanged files are never dirty again and the
    /// index stays empty until each one changes.
    pub fn clear_symbols(&self) -> Result<()> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        conn.execute("DELETE FROM files", [])?;
        Ok(())
    }

    /// Record which backend produced the current symbol data.
    pub fn set_backend(&self, backend_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        conn.execute(
            "INSERT OR REPLACE INTO meta(key, value) VALUES ('backend', ?1)",
            params![backend_id],
        )?;
        Ok(())
    }

    /// Transactionally replace one file's inventory row and its extraction
    /// output (symbols + occurrences). Called for every new or dirty file.
    pub fn replace_file(
        &self,
        entry: &FileEntry,
        extraction: &crate::backend::Extraction,
    ) -> Result<()> {
        let mut conn = self.conn.lock().expect("index store mutex poisoned");
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM files WHERE path = ?1", params![entry.path])?;
        tx.execute(
            "INSERT INTO files(path, mtime_ms, size, language, symbol_count)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                entry.path,
                entry.mtime_ms,
                entry.size,
                entry.language.map(|l| l.as_str().to_string()),
                extraction.symbols.len() as i64,
            ],
        )?;
        let file_id = tx.last_insert_rowid();
        for symbol in &extraction.symbols {
            tx.execute(
                "INSERT INTO symbols(file_id, name, kind, container, line, col, end_line, end_col, signature, name_lower)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    file_id,
                    symbol.name,
                    symbol.kind.as_str(),
                    symbol.container,
                    symbol.location.line,
                    symbol.location.col,
                    symbol.location.end_line,
                    symbol.location.end_col,
                    symbol.signature,
                    symbol.name.to_lowercase(),
                ],
            )?;
        }
        for occurrence in &extraction.occurrences {
            tx.execute(
                "INSERT INTO occurrences(file_id, name, role, line, name_lower)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    file_id,
                    occurrence.name,
                    match occurrence.role {
                        OccurrenceRole::Definition => "definition",
                        OccurrenceRole::Reference => "reference",
                    },
                    occurrence.line,
                    occurrence.name.to_lowercase(),
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every distinct symbol name the index defines.
    pub fn symbol_names(&self) -> Result<HashSet<String>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let mut stmt = conn.prepare("SELECT DISTINCT name FROM symbols")?;
        let names = stmt
            .query_map([], |row| row.get::<_, String>(0))?
            .collect::<std::result::Result<HashSet<String>, _>>()?;
        Ok(names)
    }

    /// Make a file look changed, so the next refresh re-extracts it.
    pub fn mark_stale(&self, path: &str) -> Result<()> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        conn.execute("UPDATE files SET mtime_ms = -1 WHERE path = ?1", [path])?;
        Ok(())
    }

    /// Snapshot of every inventory row (used by the freshness diff).
    pub fn all_files(&self) -> Result<Vec<FileRecord>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let mut stmt = conn.prepare("SELECT id, path, mtime_ms, size, language FROM files")?;
        let rows = stmt.query_map([], |row| {
            Ok(FileRecord {
                id: row.get(0)?,
                entry: file_entry_from_row(row)?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Delete inventory rows whose path is not in `live`; cascades to
    /// symbols and occurrences. Returns how many files were purged.
    pub fn delete_missing(&self, live: &HashSet<String>) -> Result<usize> {
        // One transaction (mirroring `replace_file`): per-id DELETEs
        // outside a transaction left the store half-purged on mid-loop
        // failure, and `filter_map(Result::ok)` made a transient read
        // error silently spare every stale row.
        let mut conn = self.conn.lock().expect("index store mutex poisoned");
        let tx = conn.transaction()?;
        let stale: Vec<(i64, String)> = {
            let mut stmt = tx.prepare("SELECT id, path FROM files")?;
            stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<std::result::Result<Vec<_>, _>>()?
        };
        let mut purged = 0;
        for (id, _) in stale.iter().filter(|(_, path)| !live.contains(path)) {
            tx.execute("DELETE FROM files WHERE id = ?1", params![id])?;
            purged += 1;
        }
        tx.commit()?;
        Ok(purged)
    }

    /// Case-insensitive substring search over symbol definitions with
    /// exact → prefix → substring ranking. Kind filtering and ranking
    /// happen in SQL; the file glob is applied here while the ranked rows
    /// stream.
    pub fn search_symbols(&self, query: &SymbolQuery) -> Result<Vec<Symbol>> {
        if query.query.is_empty() {
            bail!("symbol search query must not be empty");
        }
        let needle = query.query.to_lowercase();
        let conn = self.conn.lock().expect("index store mutex poisoned");
        // Ranked in SQL — exact name, then prefix, then substring; a
        // shorter name and an earlier path break ties — so a LIMIT cannot
        // cut a better match. With a file glob nothing is cut in SQL: the
        // glob only applies after the read.
        let base_sql = "SELECT s.name, s.kind, s.container, f.path, s.line, s.col, s.end_line, s.end_col, s.signature
                        FROM symbols s JOIN files f ON f.id = s.file_id
                        WHERE instr(s.name_lower, ?1) > 0";
        let order_sql = "ORDER BY (s.name_lower = ?1) DESC,
                        (substr(s.name_lower, 1, length(?1)) = ?1) DESC,
                        length(s.name),
                        f.path";
        let kind = query.kind.as_ref().map(|kind| kind.as_str());
        let sql = match (&kind, query.file_glob.as_deref()) {
            (Some(_), None) => format!("{base_sql} AND s.kind = ?2 {order_sql} LIMIT ?3"),
            (None, None) => format!("{base_sql} {order_sql} LIMIT ?2"),
            (Some(_), Some(_)) => format!("{base_sql} AND s.kind = ?2 {order_sql}"),
            (None, Some(_)) => format!("{base_sql} {order_sql}"),
        };
        let mut stmt = conn.prepare(&sql)?;
        let map_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Symbol> {
            Ok(Symbol {
                name: row.get(0)?,
                kind: kind_from_str(&row.get::<_, String>(1)?).unwrap_or(SymbolKind::Function),
                container: row.get(2)?,
                path: row.get(3)?,
                location: Location {
                    line: row.get(4)?,
                    col: row.get(5)?,
                    end_line: row.get(6)?,
                    end_col: row.get(7)?,
                },
                signature: row.get(8)?,
            })
        };
        let glob = query.file_glob.as_deref().map(GlobMatcher::new);
        let mut candidates = Vec::new();
        {
            let mut rows = match (&kind, query.file_glob.as_deref()) {
                (Some(kind), None) => {
                    stmt.query_map(params![needle, kind, query.limit], map_row)?
                }
                (None, None) => stmt.query_map(params![needle, query.limit], map_row)?,
                (Some(kind), Some(_)) => stmt.query_map(params![needle, kind], map_row)?,
                (None, Some(_)) => stmt.query_map(params![needle], map_row)?,
            };
            for row in rows.by_ref() {
                let symbol = row?;
                if glob
                    .as_ref()
                    .is_some_and(|matcher| !matcher.matches(&symbol.path))
                {
                    continue;
                }
                if candidates.len() >= query.limit {
                    break;
                }
                candidates.push(symbol);
            }
        }
        Ok(candidates)
    }

    /// Definitions whose name case-insensitively equals `name`.
    pub fn find_definition(&self, name: &str) -> Result<Vec<Symbol>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT s.name, s.kind, s.container, f.path, s.line, s.col, s.end_line, s.end_col, s.signature
             FROM symbols s JOIN files f ON f.id = s.file_id
             WHERE s.name_lower = ?1
             ORDER BY f.path, s.line",
        )?;
        let symbols = stmt
            .query_map(params![name.to_lowercase()], |row| {
                Ok(Symbol {
                    name: row.get(0)?,
                    kind: kind_from_str(&row.get::<_, String>(1)?).unwrap_or(SymbolKind::Function),
                    container: row.get(2)?,
                    path: row.get(3)?,
                    location: Location {
                        line: row.get(4)?,
                        col: row.get(5)?,
                        end_line: row.get(6)?,
                        end_col: row.get(7)?,
                    },
                    signature: row.get(8)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(symbols)
    }

    /// Lexical occurrences (definitions + references) of `name`, ordered by
    /// path then line.
    pub fn find_occurrences(&self, name: &str) -> Result<Vec<Occurrence>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT o.name, o.role, f.path, o.line
             FROM occurrences o JOIN files f ON f.id = o.file_id
             WHERE o.name_lower = ?1
             ORDER BY f.path, o.line",
        )?;
        let occurrences = stmt
            .query_map(params![name.to_lowercase()], |row| {
                Ok(Occurrence {
                    name: row.get(0)?,
                    role: if row.get::<_, String>(1)?.as_str() == "definition" {
                        OccurrenceRole::Definition
                    } else {
                        OccurrenceRole::Reference
                    },
                    path: row.get(2)?,
                    line: row.get(3)?,
                })
            })?
            .collect::<std::result::Result<Vec<_>, _>>()?;
        Ok(occurrences)
    }

    /// File inventory listing with glob / extension filters applied while
    /// rows stream out of SQLite (stops at `limit`). The glob matcher is
    /// precompiled once per query — this loop runs under the store mutex
    /// and a non-matching glob scans the whole files table.
    pub fn list_files(&self, query: &FileQuery) -> Result<Vec<FileEntry>> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT path, mtime_ms, size, language FROM files ORDER BY path")?;
        let glob = query.glob.as_deref().map(GlobMatcher::new);
        let mut out = Vec::new();
        let mut rows = stmt.query_map([], file_entry_from_row)?;
        for row in rows.by_ref() {
            let entry = row?;
            if let Some(ext) = query.extension.as_deref() {
                let matches_ext = Path::new(&entry.path)
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case(ext));
                if !matches_ext {
                    continue;
                }
            }
            if let Some(matcher) = glob.as_ref()
                && !matcher.matches(&entry.path)
            {
                continue;
            }
            if out.len() >= query.limit {
                break;
            }
            out.push(entry);
        }
        Ok(out)
    }

    /// Row counts for `IndexStats` (`codesmith_tools::index_api`).
    pub fn counts(&self) -> Result<(u64, u64)> {
        let conn = self.conn.lock().expect("index store mutex poisoned");
        let files: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        let symbols: i64 = conn.query_row("SELECT COUNT(*) FROM symbols", [], |r| r.get(0))?;
        Ok((files.unsigned_abs(), symbols.unsigned_abs()))
    }
}

fn file_entry_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<FileEntry> {
    Ok(FileEntry {
        path: row.get("path")?,
        mtime_ms: row.get("mtime_ms")?,
        size: row.get::<_, i64>("size")?.unsigned_abs(),
        language: row
            .get::<_, Option<String>>("language")?
            .and_then(|l| language_from_str(&l)),
    })
}

fn language_from_str(value: &str) -> Option<Language> {
    Language::all()
        .iter()
        .copied()
        .find(|l| l.as_str() == value)
}

fn kind_from_str(value: &str) -> Option<SymbolKind> {
    SymbolKind::all()
        .iter()
        .copied()
        .find(|k| k.as_str() == value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::Extraction;
    use crate::types::{Occurrence, OccurrenceRole};

    fn store_in(tmp: &tempfile::TempDir) -> IndexStore {
        IndexStore::open(tmp.path(), &tmp.path().join("index.db")).expect("open store")
    }

    fn extraction_fixture() -> Extraction {
        Extraction {
            symbols: vec![
                Symbol {
                    name: "ToolRegistry".into(),
                    kind: SymbolKind::Struct,
                    container: None,
                    path: "src/registry.rs".into(),
                    location: Location {
                        line: 10,
                        col: 1,
                        end_line: 40,
                        end_col: 2,
                    },
                    signature: Some("struct ToolRegistry".into()),
                },
                Symbol {
                    name: "build".into(),
                    kind: SymbolKind::Method,
                    container: Some("ToolRegistry".into()),
                    path: "src/registry.rs".into(),
                    location: Location {
                        line: 20,
                        col: 5,
                        end_line: 30,
                        end_col: 6,
                    },
                    signature: Some("fn build(&self) -> Result<()>".into()),
                },
                Symbol {
                    name: "RegistryBuilder".into(),
                    kind: SymbolKind::Struct,
                    container: None,
                    path: "src/other.rs".into(),
                    location: Location {
                        line: 5,
                        col: 1,
                        end_line: 15,
                        end_col: 2,
                    },
                    signature: None,
                },
            ],
            occurrences: vec![
                Occurrence {
                    name: "ToolRegistry".into(),
                    role: OccurrenceRole::Definition,
                    path: "src/registry.rs".into(),
                    line: 10,
                },
                Occurrence {
                    name: "ToolRegistry".into(),
                    role: OccurrenceRole::Reference,
                    path: "src/main.rs".into(),
                    line: 3,
                },
            ],
        }
    }

    fn file_entry(path: &str) -> FileEntry {
        FileEntry {
            path: path.into(),
            mtime_ms: 1_000,
            size: 42,
            language: Some(Language::Rust),
        }
    }

    #[test]
    fn open_creates_schema_and_meta() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("nested").join("index.db");
        let store = IndexStore::open(tmp.path(), &db_path).expect("open");
        let conn = store.conn.lock().unwrap();
        let version: String = conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .expect("schema_version row");
        assert_eq!(version, SCHEMA_VERSION.to_string());
    }

    #[test]
    fn replace_file_roundtrip_and_replacement() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/registry.rs"), &extraction_fixture())
            .expect("insert");
        store
            .replace_file(&file_entry("src/other.rs"), &extraction_fixture())
            .expect("insert second file");

        let files = store.all_files().expect("all_files");
        assert_eq!(files.len(), 2);

        // Replacing the same path must not duplicate symbols.
        store
            .replace_file(&file_entry("src/registry.rs"), &extraction_fixture())
            .expect("replace");
        let (files, symbols) = store.counts().expect("counts");
        // both files share the fixture's symbol set (3 symbols each)
        assert_eq!((files, symbols), (2, 6));

        let occurrences = store.find_occurrences("toolregistry").expect("occ");
        assert_eq!(occurrences.len(), 4, "definition + reference per file copy");
        assert!(
            occurrences
                .iter()
                .any(|o| o.role == OccurrenceRole::Reference)
        );
    }

    #[test]
    fn search_symbols_large_limit_does_not_panic() {
        // `Ord::clamp` panicked when caller limit > 500 (min > max); a
        // large — not malformed — limit must not crash the search API.
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/a.rs"), &extraction_fixture())
            .expect("insert");
        let hits = store
            .search_symbols(&SymbolQuery {
                query: "registry".into(),
                kind: None,
                file_glob: None,
                limit: 100_000,
            })
            .expect("search with a large limit");
        assert!(!hits.is_empty());
    }

    #[test]
    fn search_symbols_ranks_exact_prefix_substring() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/a.rs"), &extraction_fixture())
            .expect("insert");
        let hits = store
            .search_symbols(&SymbolQuery {
                query: "registry".into(),
                kind: None,
                file_glob: None,
                limit: 10,
            })
            .expect("search");
        assert_eq!(hits.len(), 2, "ToolRegistry + RegistryBuilder");
        assert_eq!(
            hits[0].name, "RegistryBuilder",
            "prefix match beats mid-name substring"
        );
        assert_eq!(hits[1].name, "ToolRegistry");

        let exact = store
            .search_symbols(&SymbolQuery {
                query: "toolregistry".into(),
                kind: None,
                file_glob: None,
                limit: 10,
            })
            .expect("search exact");
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].name, "ToolRegistry");

        let kind_hits = store
            .search_symbols(&SymbolQuery {
                query: "registry".into(),
                kind: Some(SymbolKind::Method),
                file_glob: None,
                limit: 10,
            })
            .expect("search kind");
        assert!(kind_hits.is_empty(), "no method contains 'registry'");

        store
            .replace_file(&file_entry("src/other.rs"), &extraction_fixture())
            .expect("insert second file");
        let glob_hits = store
            .search_symbols(&SymbolQuery {
                query: "registry".into(),
                kind: None,
                file_glob: Some("src/other.rs".into()),
                limit: 10,
            })
            .expect("search glob");
        assert_eq!(
            glob_hits.len(),
            2,
            "both fixture symbols filed under src/other.rs"
        );
        assert!(glob_hits.iter().all(|s| s.path == "src/other.rs"));
    }

    /// The SQL LIMIT used to cut rows in insertion order, before the
    /// ranking and before the file glob: an exact match in a late file
    /// was dropped behind hundreds of substring hits, and a glob on that
    /// file reported nothing.
    #[test]
    fn search_symbols_ranks_before_cutting_and_streams_a_glob() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        let symbol = |name: &str| Symbol {
            name: name.into(),
            kind: SymbolKind::Struct,
            container: None,
            path: String::new(),
            location: Location {
                line: 1,
                col: 1,
                end_line: 1,
                end_col: 1,
            },
            signature: None,
        };
        let mut many = Extraction::default();
        for i in 0..250 {
            many.symbols.push(symbol(&format!("config_{i}")));
        }
        store
            .replace_file(&file_entry("a.rs"), &many)
            .expect("insert a.rs");
        store
            .replace_file(
                &file_entry("z.rs"),
                &Extraction {
                    symbols: vec![symbol("Config"), symbol("z_config")],
                    ..Extraction::default()
                },
            )
            .expect("insert z.rs");

        let query = |file_glob: Option<&str>| SymbolQuery {
            query: "config".into(),
            kind: None,
            file_glob: file_glob.map(Into::into),
            limit: 50,
        };
        let hits = store.search_symbols(&query(None)).expect("search");
        assert_eq!(hits.len(), 50);
        assert_eq!(hits[0].name, "Config", "the exact match ranks first");

        let globbed = store
            .search_symbols(&query(Some("z.rs")))
            .expect("glob search");
        let names: Vec<&str> = globbed.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Config", "z_config"], "both z.rs symbols are kept");
    }

    #[test]
    fn find_definition_is_case_insensitive() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/a.rs"), &extraction_fixture())
            .expect("insert");
        let defs = store.find_definition("BUILD").expect("defs");
        assert_eq!(defs.len(), 1);
        assert_eq!(defs[0].name, "build");
        assert_eq!(defs[0].container.as_deref(), Some("ToolRegistry"));
    }

    /// SQLite's `lower()` folds A-Z only: a Cyrillic capital (or any
    /// other non-ASCII one) used to make its symbol unfindable by a
    /// case-insensitive lookup.
    #[test]
    fn matching_folds_non_ascii_letters() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(
                &file_entry("src/a.rs"),
                &Extraction {
                    symbols: vec![Symbol {
                        name: "Модуль".into(),
                        kind: SymbolKind::Struct,
                        container: None,
                        path: "src/a.rs".into(),
                        location: Location {
                            line: 1,
                            col: 1,
                            end_line: 2,
                            end_col: 2,
                        },
                        signature: None,
                    }],
                    occurrences: vec![Occurrence {
                        name: "Модуль".into(),
                        role: OccurrenceRole::Definition,
                        path: "src/a.rs".into(),
                        line: 1,
                    }],
                },
            )
            .expect("insert");
        let defs = store.find_definition("МОДУЛЬ").expect("defs");
        assert_eq!(defs.len(), 1, "found under different case");
        assert_eq!(defs[0].name, "Модуль");
        let hits = store
            .search_symbols(&SymbolQuery {
                query: "модуль".into(),
                kind: None,
                file_glob: None,
                limit: 10,
            })
            .expect("search");
        assert_eq!(hits.len(), 1, "found by a lowercased needle");
        assert_eq!(
            store.find_occurrences("модуль").expect("occurrences").len(),
            1
        );
    }

    #[test]
    fn delete_missing_purges_and_cascades() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/a.rs"), &extraction_fixture())
            .expect("insert");
        store
            .replace_file(&file_entry("src/gone.rs"), &extraction_fixture())
            .expect("insert");
        let purged = store
            .delete_missing(&HashSet::from(["src/a.rs".to_string()]))
            .expect("purge");
        assert_eq!(purged, 1);
        let files = store.all_files().expect("files");
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].entry.path, "src/a.rs");
        // symbols of the purged file cascaded away
        let defs = store.find_definition("RegistryBuilder").expect("defs");
        assert_eq!(defs.len(), 1, "only the surviving file's copy remains");
    }

    /// Each re-extracted or deleted file cascades through both child
    /// tables; without an index on `file_id` every one of those deletes
    /// scanned them whole.
    #[test]
    fn deleting_a_file_goes_through_the_file_id_indexes() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        let conn = store.conn.lock().unwrap();
        let plan: Vec<String> = conn
            .prepare("EXPLAIN QUERY PLAN DELETE FROM files WHERE path = 'x'")
            .expect("prepare")
            .query_map([], |row| row.get::<_, String>(3))
            .expect("plan rows")
            .collect::<std::result::Result<_, _>>()
            .expect("plan");
        let plan = plan.join("\n");
        assert!(plan.contains("INDEX idx_symbols_file"), "{plan}");
        assert!(plan.contains("INDEX idx_occurrences_file"), "{plan}");
    }

    #[test]
    fn list_files_filters_extension_glob_and_limit() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = store_in(&tmp);
        store
            .replace_file(&file_entry("src/a.rs"), &Extraction::default())
            .expect("insert");
        store
            .replace_file(&file_entry("src/b.py"), &Extraction::default())
            .expect("insert");
        store
            .replace_file(&file_entry("src/c.rs"), &Extraction::default())
            .expect("insert");

        let rs = store
            .list_files(&FileQuery {
                extension: Some("rs".into()),
                limit: 10,
                ..Default::default()
            })
            .expect("list");
        assert_eq!(rs.len(), 2);
        assert!(rs.iter().all(|f| f.path.ends_with(".rs")));

        let globbed = store
            .list_files(&FileQuery {
                glob: Some("src/b.*".into()),
                limit: 10,
                ..Default::default()
            })
            .expect("list");
        assert_eq!(globbed.len(), 1);
        assert_eq!(globbed[0].path, "src/b.py");

        let limited = store
            .list_files(&FileQuery {
                limit: 2,
                ..Default::default()
            })
            .expect("list");
        assert_eq!(limited.len(), 2);

        let zero = store
            .list_files(&FileQuery {
                limit: 0,
                ..Default::default()
            })
            .expect("list");
        assert!(zero.is_empty(), "limit 0 means no rows, not one");
    }

    #[test]
    fn schema_version_mismatch_rebuilds() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("index.db");
        {
            let store = IndexStore::open(tmp.path(), &db_path).expect("open");
            store
                .replace_file(&file_entry("src/a.rs"), &extraction_fixture())
                .expect("insert");
        }
        {
            let conn = Connection::open(&db_path).expect("reopen raw");
            conn.execute(
                "UPDATE meta SET value = '99' WHERE key = 'schema_version'",
                [],
            )
            .expect("bump version");
        }
        let store = IndexStore::open(tmp.path(), &db_path).expect("reopen");
        let (files, symbols) = store.counts().expect("counts");
        assert_eq!(
            (files, symbols),
            (0, 0),
            "mismatched version dropped derived data"
        );
        let version: String = {
            let conn = store.conn.lock().unwrap();
            conn.query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .expect("version")
        };
        assert_eq!(version, SCHEMA_VERSION.to_string());
    }

    #[test]
    fn workspace_hash_is_stable_and_path_sensitive() {
        let a = workspace_hash(Path::new("/repos/alpha"));
        let b = workspace_hash(Path::new("/repos/beta"));
        assert_eq!(a.len(), 16);
        assert_ne!(a, b);
        assert_eq!(a, workspace_hash(Path::new("/repos/alpha")));
    }

    #[test]
    fn backend_id_round_trips_and_clear_symbols_empties() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let store = IndexStore::open(tmp.path(), &tmp.path().join("index.db")).expect("open");
        assert_eq!(store.backend_id().expect("backend id"), None);
        store.set_backend("tree-sitter").expect("set backend");
        assert_eq!(
            store.backend_id().expect("backend id").as_deref(),
            Some("tree-sitter")
        );
        // The purge empties the index: the inventory rows, and the symbols
        // and occurrences that cascade from them.
        store
            .replace_file(&file_entry("src/registry.rs"), &extraction_fixture())
            .expect("insert");
        assert_eq!(store.counts().expect("counts"), (1, 3));
        assert_eq!(
            store
                .find_occurrences("toolregistry")
                .expect("occurrences")
                .len(),
            2
        );
        store.clear_symbols().expect("clear");
        assert_eq!(
            store.counts().expect("counts"),
            (0, 0),
            "the purge empties the index"
        );
        assert!(
            store
                .find_occurrences("toolregistry")
                .expect("occurrences")
                .is_empty()
        );
        assert!(store.symbol_names().expect("symbol names").is_empty());
        // clear_symbols is a symbol purge, not a meta purge:
        assert_eq!(
            store.backend_id().expect("backend id").as_deref(),
            Some("tree-sitter")
        );
    }

    #[test]
    fn open_default_creates_the_workspace_hashed_dir() {
        let _env = codesmith_agent_runtime::test_support::lock_test_env();
        let home = tempfile::tempdir().expect("tempdir");
        let codesmith_home = home.path().join(".codesmith");
        std::fs::create_dir_all(&codesmith_home).expect("mkdir");
        let _g = codesmith_agent_runtime::test_support::EnvVarGuard::set(
            "CODESMITH_HOME",
            &codesmith_home,
        );
        let ws = tempfile::tempdir().expect("tempdir");
        let _store = IndexStore::open_default(ws.path()).expect("open default");
        let expected = codesmith_home
            .join("index")
            .join(workspace_hash(ws.path()))
            .join("index.db");
        assert!(
            expected.is_file(),
            "the index should live at {}, and nothing was created there",
            expected.display()
        );
    }
}
