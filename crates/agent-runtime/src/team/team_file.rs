//! Team file persistence — config.json I/O for team coordination.
//!
//! Team files live at `~/.codesmith/teams/{sanitized_name}/config.json`.
//! Each file holds the team metadata, leader identity, and member roster.

use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Sanitize a team name for use in directory/file paths.
/// Replaces non-ASCII-alphanumeric chars with hyphens, lowercased.
///
/// ASCII-only: the old `is_alphanumeric()` accepted non-ASCII letters
/// (é, Ω, 中) that `to_ascii_lowercase()` left untouched, producing
/// filesystem-hostile, platform-inconsistent paths (macOS NFD vs Linux).
/// Known limitation: distinct names can still collide ("My Team" and
/// "my_team" both sanitize to "my-team") — creation therefore goes
/// through [`create_team_file_exclusive`], which surfaces a collision as
/// an error instead of silently overwriting the other team's roster.
pub fn sanitize_name(name: &str) -> String {
    name.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect()
}

/// Deterministic leader agent ID: "team-lead@{teamName}"
pub fn format_lead_agent_id(team_name: &str) -> String {
    format!("team-lead@{}", sanitize_name(team_name))
}

const TEAM_LEAD_NAME: &str = "team-lead";

/// Get the canonical team lead name.
pub fn team_lead_name() -> &'static str {
    TEAM_LEAD_NAME
}

/// Sanitized team directory segment, rejecting names that sanitize to
/// empty: `Path::join("")` yields the parent, so an unvalidated `""` made
/// `team_dir`/`team_task_dir` resolve to the shared `teams/`/`tasks/`
/// roots — `create_team_file` would write into them and
/// `delete_team_directories` would `remove_dir_all` EVERY team.
fn sanitized_team_segment(team_name: &str) -> anyhow::Result<String> {
    let sanitized = sanitize_name(team_name);
    if sanitized.is_empty() {
        anyhow::bail!("team name '{team_name}' sanitizes to an empty directory name");
    }
    Ok(sanitized)
}

/// Path to a team directory under `~/.codesmith/teams/`.
pub fn team_dir(team_name: &str) -> anyhow::Result<PathBuf> {
    let base = codesmith_config::codesmith_home()?;
    Ok(base.join("teams").join(sanitized_team_segment(team_name)?))
}

/// Path to the team config.json file.
pub fn team_config_path(team_name: &str) -> anyhow::Result<PathBuf> {
    Ok(team_dir(team_name)?.join("config.json"))
}

/// Path to the team's task directory under `~/.codesmith/tasks/`.
pub fn team_task_dir(team_name: &str) -> anyhow::Result<PathBuf> {
    let base = codesmith_config::codesmith_home()?;
    Ok(base.join("tasks").join(sanitized_team_segment(team_name)?))
}

/// An allowed path entry for team-level permission overrides.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamAllowedPath {
    pub path: String,
    pub tool_name: String,
    pub added_by: String,
    pub added_at: i64,
}

/// A single team member record.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamMember {
    pub agent_id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    pub joined_at: i64,
    #[serde(default)]
    pub cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    // Legacy records predating this field were all-active rosters, so a
    // missing `is_active` defaults to true (a plain `#[serde(default)]`
    // loaded every legacy member as inactive). Explicit `false` values
    // round-trip unchanged.
    #[serde(default = "default_true")]
    pub is_active: bool,
}

fn default_true() -> bool {
    true
}

/// The team config file stored at `config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeamFile {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub created_at: i64,
    pub lead_agent_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lead_session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team_allowed_paths: Option<Vec<TeamAllowedPath>>,
    #[serde(default)]
    pub members: Vec<TeamMember>,
}

/// Create the team directory and write an initial config.json.
///
/// Overwrites any existing config at the path — kept for callers that
/// genuinely mean replace; team CREATION should use
/// [`create_team_file_exclusive`] so a name collision (including the
/// sanitize collisions documented on [`sanitize_name`]) fails instead of
/// destroying another team's roster.
pub fn create_team_file(team_file: &TeamFile) -> anyhow::Result<PathBuf> {
    use anyhow::Context as _;
    let dir = team_dir(&team_file.name)?;
    fs::create_dir_all(&dir)
        .with_context(|| format!("failed to create team dir {}", dir.display()))?;
    let config_path = dir.join("config.json");
    let json = serde_json::to_string_pretty(team_file)?;
    crate::utils::write_atomic(&config_path, json.as_bytes())
        .with_context(|| format!("failed to write team config {}", config_path.display()))?;
    // Also create the inboxes subdirectory.
    fs::create_dir_all(dir.join("inboxes"))
        .with_context(|| format!("failed to create team inboxes dir {}", dir.display()))?;
    // Create the team-scoped task directory.
    let task_dir = team_task_dir(&team_file.name)?;
    fs::create_dir_all(&task_dir)
        .with_context(|| format!("failed to create team task dir {}", task_dir.display()))?;
    Ok(config_path)
}

/// Create a team config.json exclusively: fails with
/// [`std::io::ErrorKind::AlreadyExists`] if the sanitized name is taken.
///
/// The old `.exists()` pre-check in callers was a TOCTOU across
/// sessions/processes — two sessions racing on names that sanitize
/// identically both passed and the second silently clobbered the first
/// team's roster on disk.
pub fn create_team_file_exclusive(team_file: &TeamFile) -> std::io::Result<PathBuf> {
    let dir = team_dir(&team_file.name).map_err(|err| std::io::Error::other(format!("{}", err)))?;
    fs::create_dir_all(&dir)?;
    let config_path = dir.join("config.json");
    if sanitize_name(&team_file.name).is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "team name '{}' sanitizes to an empty directory name",
                team_file.name
            ),
        ));
    }
    let json = serde_json::to_string_pretty(team_file)
        .map_err(|err| std::io::Error::other(format!("{err}")))?;
    // O_EXCL creation: a pre-existing config.json (or a symlink planted at
    // that path) fails instead of being followed and overwritten.
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&config_path)?;
        file.write_all(json.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&config_path)?;
        file.write_all(json.as_bytes())?;
    }
    fs::create_dir_all(dir.join("inboxes"))?;
    let task_dir =
        team_task_dir(&team_file.name).map_err(|err| std::io::Error::other(format!("{}", err)))?;
    fs::create_dir_all(&task_dir)?;
    Ok(config_path)
}

/// Read the team config.json from disk.
pub fn read_team_file(team_name: &str) -> anyhow::Result<TeamFile> {
    use anyhow::Context as _;
    let path = team_config_path(team_name)?;
    let json = fs::read_to_string(&path)
        .with_context(|| format!("failed to read team config {}", path.display()))?;
    let team_file: TeamFile = serde_json::from_str(&json)
        .with_context(|| format!("failed to parse team config {}", path.display()))?;
    Ok(team_file)
}

/// Run `mutate` as one serialized read-modify-write on the team config.
///
/// The persistence model is caller-driven (`read_team_file` → mutate →
/// `write_team_file`), and this module exists for multi-process
/// coordination — two agent processes running an unguarded sequence
/// silently lost updates (last writer wins, the other's roster change is
/// erased). Holding the lock across the WHOLE sequence is the point;
/// locking only the write would still let both reads happen first. The
/// fd-lock helper is the same one the config/settings stores use
/// (sibling `config.json.lock`), so every `with_team_file` caller across
/// processes serializes. `mutate` returning `Err` leaves the file
/// untouched.
///
/// Known limitation: the lock waits on the calling thread (up to 10 s
/// under contention); call sites on async executors currently inline it
/// alongside their other blocking team-file IO (pre-existing posture —
/// these sequences were already blocking inline).
pub fn with_team_file<T>(
    team_name: &str,
    mutate: impl FnOnce(&mut TeamFile) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let path = team_config_path(team_name)?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    crate::settings_file::with_settings_lock(&path, || {
        use anyhow::Context as _;
        let json = fs::read_to_string(&path)
            .with_context(|| format!("failed to read team config {}", path.display()))?;
        let mut team_file: TeamFile = serde_json::from_str(&json)
            .with_context(|| format!("failed to parse team config {}", path.display()))?;
        let result = mutate(&mut team_file)?;
        let body =
            serde_json::to_string_pretty(&team_file).context("failed to encode team config")?;
        crate::utils::write_atomic(&path, body.as_bytes())
            .with_context(|| format!("failed to write team config {}", path.display()))?;
        Ok(result)
    })
}

/// Write the team config.json back to disk (full overwrite).
///
/// NOTE: does NOT take the team fd-lock. A read_team_file → mutate →
/// write_team_file sequence races with a concurrent `with_team_file`
/// cycle across processes and silently loses one side's roster change
/// (last writer wins). Mutate existing teams only via `with_team_file`;
/// this entry point is for creation and restore, which have no prior
/// state to lose.
pub fn write_team_file(team_file: &TeamFile) -> anyhow::Result<()> {
    use anyhow::Context as _;
    let path = team_config_path(&team_file.name)?;
    let json = serde_json::to_string_pretty(team_file)?;
    crate::utils::write_atomic(&path, json.as_bytes())
        .with_context(|| format!("failed to write team config {}", path.display()))?;
    Ok(())
}

/// Delete the entire team directory and task directory.
pub fn delete_team_directories(team_name: &str) -> anyhow::Result<()> {
    // Task dir first: a mid-way failure leaves the team config intact and
    // the whole delete retryable (deleting the team dir first would orphan
    // task files with the config already gone).
    let task_dir = team_task_dir(team_name)?;
    remove_dir_all_if_exists(&task_dir)?;
    let dir = team_dir(team_name)?;
    remove_dir_all_if_exists(&dir)?;
    Ok(())
}

/// `fs::remove_dir_all` that treats `NotFound` as success. Removes the
/// exists()-then-remove TOCTOU window (the directory can disappear between
/// the check and the removal) by removing unconditionally and matching the
/// error kind instead.
fn remove_dir_all_if_exists(dir: &Path) -> anyhow::Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(anyhow::Error::new(e).context(format!("failed to delete {}", dir.display()))),
    }
}

/// Find a member by name in the team file. Returns cloned member.
pub fn find_member_by_name(team_file: &TeamFile, name: &str) -> Option<TeamMember> {
    team_file.members.iter().find(|m| m.name == name).cloned()
}

/// Find a member by agent_id in the team file. Returns cloned member.
pub fn find_member_by_agent_id(team_file: &TeamFile, agent_id: &str) -> Option<TeamMember> {
    team_file
        .members
        .iter()
        .find(|m| m.agent_id == agent_id)
        .cloned()
}

/// Remove a member by name from the team file, returning the removed member
/// if found. Persist inside a `with_team_file` closure — an unlocked
/// `write_team_file()` after this races a concurrent roster update.
pub fn remove_member_by_name(team_file: &mut TeamFile, name: &str) -> Option<TeamMember> {
    let idx = team_file.members.iter().position(|m| m.name == name)?;
    Some(team_file.members.remove(idx))
}

/// List active (non-lead) teammates from the team file. Returns cloned members.
pub fn active_teammates(team_file: &TeamFile) -> Vec<TeamMember> {
    team_file
        .members
        .iter()
        .filter(|m| m.name != TEAM_LEAD_NAME && m.is_active)
        .cloned()
        .collect()
}

/// Count active teammates (excluding the lead).
pub fn active_teammate_count(team_file: &TeamFile) -> usize {
    active_teammates(team_file).len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{ScopedCodeSmithHome, lock_test_env};

    #[test]
    fn empty_sanitizing_names_are_rejected_at_path_resolution() {
        // An empty name sanitizes to an empty segment, and
        // `Path::join("")` yields the parent — without this guard every
        // read/write/delete path resolved to the shared `teams/`/`tasks/`
        // roots (and `delete_team_directories` would have removed EVERY
        // team). Punctuation-only names sanitize to dashes (a valid, if
        // ugly, directory name) and stay accepted.
        assert!(
            team_dir("").is_err(),
            "team_dir(\"\") must reject an empty sanitized segment"
        );
        assert!(
            team_task_dir("").is_err(),
            "team_task_dir(\"\") must reject an empty sanitized segment"
        );
        assert!(team_dir("!!!").is_ok());
    }

    fn member(name: &str) -> TeamMember {
        TeamMember {
            agent_id: format!("{name}@t"),
            name: name.to_string(),
            agent_type: None,
            model: None,
            prompt: None,
            color: None,
            joined_at: 1,
            cwd: String::new(),
            worktree_path: None,
            session_id: None,
            is_active: true,
        }
    }

    #[test]
    fn with_team_file_mutates_and_persists() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let team = TeamFile {
            name: "lock-basic".to_string(),
            description: None,
            created_at: 0,
            lead_agent_id: format_lead_agent_id("lock-basic"),
            lead_session_id: None,
            team_allowed_paths: None,
            members: vec![],
        };
        create_team_file(&team).expect("create");

        with_team_file("lock-basic", |tf| {
            tf.members.push(member("w1"));
            Ok(())
        })
        .expect("mutate");

        assert_eq!(read_team_file("lock-basic").expect("read").members.len(), 1);
    }

    #[test]
    fn with_team_file_mutate_error_leaves_file_untouched() {
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let team = TeamFile {
            name: "lock-err".to_string(),
            description: None,
            created_at: 0,
            lead_agent_id: format_lead_agent_id("lock-err"),
            lead_session_id: None,
            team_allowed_paths: None,
            members: vec![],
        };
        create_team_file(&team).expect("create");

        // Mutate before bailing: a persist-then-propagate regression would
        // write this member, and only then does the assertion below bite.
        with_team_file("lock-err", |tf| -> anyhow::Result<()> {
            tf.members.push(member("ghost"));
            anyhow::bail!("mutator refused")
        })
        .expect_err("error propagates");

        assert!(
            read_team_file("lock-err").expect("read").members.is_empty(),
            "a failed mutator must not persist anything"
        );
    }

    #[test]
    fn concurrent_with_team_file_calls_do_not_lose_members() {
        // Without the lock, two threads doing read→push→write could both
        // read the empty roster and one's member is erased by the other's
        // write. The fd-lock serializes the whole cycle.
        let _guard = lock_test_env();
        let _home = ScopedCodeSmithHome::new();
        let team = TeamFile {
            name: "lock-race".to_string(),
            description: None,
            created_at: 0,
            lead_agent_id: format_lead_agent_id("lock-race"),
            lead_session_id: None,
            team_allowed_paths: None,
            members: vec![],
        };
        create_team_file(&team).expect("create");

        let barrier = std::sync::Arc::new(std::sync::Barrier::new(4));
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    with_team_file("lock-race", |tf| {
                        tf.members.push(member(&format!("w{i}")));
                        Ok(())
                    })
                    .expect("mutate")
                })
            })
            .collect();
        for handle in handles {
            handle.join().expect("thread");
        }

        let members = read_team_file("lock-race").expect("read").members;
        assert_eq!(
            members.len(),
            4,
            "every concurrent join survives: {members:?}"
        );
    }
}
