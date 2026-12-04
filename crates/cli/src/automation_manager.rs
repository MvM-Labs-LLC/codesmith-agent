//! Durable automation records and scheduler support.
//!
//! Automations are local-first recurring jobs that enqueue standard background
//! tasks. This module stores automation definitions and run history under
//! `~/.codesmith/automations` (or `CODESMITH_AUTOMATIONS_DIR` override).

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use chrono::{DateTime, Datelike, Duration, Local, TimeZone, Timelike, Utc, Weekday};
use serde::Serialize;
use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::task_manager::{NewTaskRequest, SharedTaskManager, TaskStatus, wrap_task_manager};
use codesmith_agent_runtime::utils::spawn_supervised;

pub use codesmith_agent_runtime::host_services::{AutomationManagerHost, TaskManagerHost};
pub use codesmith_agent_runtime::tools::automation_types::{
    AutomationRecord, AutomationRunRecord, AutomationRunStatus, AutomationStatus,
    CURRENT_AUTOMATION_SCHEMA_VERSION, CURRENT_RUN_SCHEMA_VERSION, CreateAutomationRequest,
    UpdateAutomationRequest,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutomationFrequency {
    Hourly,
    Weekly,
}

#[derive(Debug, Clone)]
pub enum AutomationSchedule {
    Hourly {
        interval_hours: u32,
        byday: Option<Vec<Weekday>>,
    },
    Weekly {
        byday: Vec<Weekday>,
        byhour: u32,
        byminute: u32,
    },
}

impl AutomationSchedule {
    pub fn parse_rrule(rrule: &str) -> Result<Self> {
        let mut parts: BTreeMap<String, String> = BTreeMap::new();
        for raw in rrule.split(';') {
            let item = raw.trim();
            if item.is_empty() {
                continue;
            }
            let Some((k, v)) = item.split_once('=') else {
                bail!("Invalid RRULE segment '{item}'");
            };
            parts.insert(k.trim().to_ascii_uppercase(), v.trim().to_ascii_uppercase());
        }

        let freq = match parts.get("FREQ").map(String::as_str) {
            Some("HOURLY") => AutomationFrequency::Hourly,
            Some("WEEKLY") => AutomationFrequency::Weekly,
            Some(other) => bail!("Unsupported RRULE FREQ '{other}'. Supported: HOURLY and WEEKLY"),
            None => bail!("RRULE must include FREQ"),
        };

        match freq {
            AutomationFrequency::Hourly => {
                for key in parts.keys() {
                    if key != "FREQ" && key != "INTERVAL" && key != "BYDAY" {
                        bail!(
                            "Unsupported RRULE field '{key}' for HOURLY. Allowed: FREQ,INTERVAL,BYDAY"
                        );
                    }
                }
                let interval_hours = parts
                    .get("INTERVAL")
                    .map(|v| v.parse::<u32>())
                    .transpose()
                    .context("Failed to parse INTERVAL")?
                    .unwrap_or(1);
                if interval_hours == 0 {
                    bail!("INTERVAL must be >= 1 for HOURLY schedules");
                }
                let byday = parts
                    .get("BYDAY")
                    .map(|value| parse_byday(value))
                    .transpose()?;
                Ok(Self::Hourly {
                    interval_hours,
                    byday,
                })
            }
            AutomationFrequency::Weekly => {
                for key in parts.keys() {
                    if key != "FREQ" && key != "BYDAY" && key != "BYHOUR" && key != "BYMINUTE" {
                        bail!(
                            "Unsupported RRULE field '{key}' for WEEKLY. Allowed: FREQ,BYDAY,BYHOUR,BYMINUTE"
                        );
                    }
                }
                let byday_raw = parts
                    .get("BYDAY")
                    .ok_or_else(|| anyhow::anyhow!("WEEKLY schedules require BYDAY"))?;
                let byday = parse_byday(byday_raw)?;
                if byday.is_empty() {
                    bail!("BYDAY cannot be empty for WEEKLY schedules");
                }
                let byhour = parts
                    .get("BYHOUR")
                    .ok_or_else(|| anyhow::anyhow!("WEEKLY schedules require BYHOUR"))?
                    .parse::<u32>()
                    .context("Failed to parse BYHOUR")?;
                let byminute = parts
                    .get("BYMINUTE")
                    .ok_or_else(|| anyhow::anyhow!("WEEKLY schedules require BYMINUTE"))?
                    .parse::<u32>()
                    .context("Failed to parse BYMINUTE")?;

                if byhour > 23 {
                    bail!("BYHOUR must be between 0 and 23");
                }
                if byminute > 59 {
                    bail!("BYMINUTE must be between 0 and 59");
                }

                Ok(Self::Weekly {
                    byday,
                    byhour,
                    byminute,
                })
            }
        }
    }

    pub fn next_after(&self, after: DateTime<Utc>) -> Result<DateTime<Utc>> {
        let local_after = after.with_timezone(&Local);
        match self {
            Self::Hourly {
                interval_hours,
                byday,
            } => {
                // Checked arithmetic throughout: a tool-supplied INTERVAL
                // like 4294967295 pushes `DateTime + Duration` past
                // chrono's year cap, and the panicking Add/AddAssign impls
                // would take down the API on a user-facing input.
                let step = Duration::try_hours(i64::from(*interval_hours))
                    .context("INTERVAL out of range")?;
                let mut candidate = local_after
                    .checked_add_signed(step)
                    .context("INTERVAL pushes the schedule past the supported date range")?
                    - Duration::seconds(i64::from(local_after.second()))
                    - Duration::nanoseconds(i64::from(local_after.nanosecond()));

                if let Some(days) = byday {
                    for _ in 0..(24 * 21) {
                        if days.contains(&candidate.weekday()) {
                            return Ok(candidate.with_timezone(&Utc));
                        }
                        candidate = candidate.checked_add_signed(step).context(
                            "INTERVAL pushes the schedule past the supported date range",
                        )?;
                    }
                    bail!("Unable to compute next HOURLY run for BYDAY filter");
                }

                Ok(candidate.with_timezone(&Utc))
            }
            Self::Weekly {
                byday,
                byhour,
                byminute,
            } => {
                for day_offset in 0..15 {
                    let date = local_after.date_naive() + Duration::days(i64::from(day_offset));
                    if !byday.contains(&date.weekday()) {
                        continue;
                    }
                    let Some(candidate_naive) = date.and_hms_opt(*byhour, *byminute, 0) else {
                        continue;
                    };
                    if let Some(candidate) = resolve_local_datetime(candidate_naive)
                        && candidate > local_after
                    {
                        return Ok(candidate.with_timezone(&Utc));
                    }
                }
                bail!("Unable to compute next WEEKLY run");
            }
        }
    }
}

fn resolve_local_datetime(naive: chrono::NaiveDateTime) -> Option<DateTime<Local>> {
    Local
        .from_local_datetime(&naive)
        .single()
        .or_else(|| Local.from_local_datetime(&naive).earliest())
        .or_else(|| Local.from_local_datetime(&naive).latest())
}

fn parse_byday(value: &str) -> Result<Vec<Weekday>> {
    let mut days = Vec::new();
    for token in value.split(',') {
        let day = match token.trim().to_ascii_uppercase().as_str() {
            "MO" => Weekday::Mon,
            "TU" => Weekday::Tue,
            "WE" => Weekday::Wed,
            "TH" => Weekday::Thu,
            "FR" => Weekday::Fri,
            "SA" => Weekday::Sat,
            "SU" => Weekday::Sun,
            other => bail!("Invalid BYDAY value '{other}'"),
        };
        if !days.contains(&day) {
            days.push(day);
        }
    }
    Ok(days)
}

#[derive(Debug, Clone)]
pub struct AutomationManager {
    automations_dir: PathBuf,
    runs_dir: PathBuf,
    /// Deployment-level containment roots for automation cwds (empty =
    /// no containment policy yet; existence + canonicalization still
    /// apply to every entry via `codesmith_agent_runtime::tools::automation_types::validate_cwds`).
    allowed_cwd_roots: Vec<PathBuf>,
    /// Ceiling in bytes on the run records kept for one automation (the
    /// summed size of its `runs/<id>/*.json`); see
    /// [`AutomationManager::with_max_run_record_bytes`].
    max_run_record_bytes: u64,
}

/// A due run planned by [`AutomationManager::plan_due_runs`]: the run
/// is already persisted as `Queued` and the automation's `next_run_at`
/// already advanced, so the caller may await `add_task` WITHOUT holding
/// the manager lock (a user-facing tool call on the same lock is not
/// stalled for the round-trip, and the task-manager path can never
/// re-enter the automation host while the guard is held). A crash
/// between planning and enqueueing at worst leaves a `Queued` run with
/// no task, which `reconcile_run_statuses` later fails as "enqueue
/// interrupted" — never a double enqueue.
pub struct PlannedRun {
    pub run: AutomationRunRecord,
    pub request: NewTaskRequest,
}

impl AutomationManager {
    pub fn open(root: PathBuf) -> Result<Self> {
        let automations_dir = root.join("automations");
        let runs_dir = root.join("runs");
        fs::create_dir_all(&automations_dir)
            .with_context(|| format!("Failed to create {}", automations_dir.display()))?;
        fs::create_dir_all(&runs_dir)
            .with_context(|| format!("Failed to create {}", runs_dir.display()))?;
        Ok(Self {
            automations_dir,
            runs_dir,
            allowed_cwd_roots: Vec::new(),
            max_run_record_bytes: crate::config::AUTOMATION_DEFAULT_MAX_RUN_RECORD_BYTES,
        })
    }

    /// Ceiling in bytes on the run records kept for one automation: the
    /// summed size of the files under `runs/<automation-id>/`. Every record
    /// write checks it ([`AutomationManager::save_run`]) and, past it,
    /// deletes that automation's oldest finished records until it fits.
    /// Each automation gets the full ceiling. `0` keeps every record —
    /// run history is never pruned.
    #[must_use]
    pub fn with_max_run_record_bytes(mut self, max_run_record_bytes: u64) -> Self {
        self.max_run_record_bytes = max_run_record_bytes;
        self
    }

    pub fn default_location() -> Result<Self> {
        Self::open(default_automations_dir())
    }

    /// Ids joined into record/run paths (`<dir>/<id>.json`,
    /// `<runs>/<id>/`) come straight from tool input — validate at the
    /// join itself so no in-module caller can bypass the traversal guard
    /// by forgetting the pre-check.
    fn automation_path(&self, id: &str) -> Result<PathBuf> {
        require_safe_automation_id(id)?;
        Ok(self.automations_dir.join(format!("{id}.json")))
    }

    fn runs_dir_for(&self, automation_id: &str) -> Result<PathBuf> {
        require_safe_automation_id(automation_id)?;
        Ok(self.runs_dir.join(automation_id))
    }

    fn run_path(&self, automation_id: &str, run_id: &str) -> Result<PathBuf> {
        require_safe_automation_id(run_id)?;
        Ok(self
            .runs_dir_for(automation_id)?
            .join(format!("{run_id}.json")))
    }

    pub fn create_automation(&self, req: CreateAutomationRequest) -> Result<AutomationRecord> {
        validate_name_and_prompt(&req.name, &req.prompt)?;
        // Validate cwds at the shared boundary (existence + canonical form;
        // containment when the deployment carries allowed roots): they
        // become auto-approved task workspaces downstream.
        let cwds = codesmith_agent_runtime::tools::automation_types::validate_cwds(
            &req.cwds,
            &self.allowed_cwd_roots,
        )?;
        let schedule = AutomationSchedule::parse_rrule(&req.rrule)?;
        let now = Utc::now();
        let status = req.status.unwrap_or(AutomationStatus::Active);
        let next_run_at = if matches!(status, AutomationStatus::Active) {
            Some(schedule.next_after(now)?)
        } else {
            None
        };

        let record = AutomationRecord {
            schema_version: CURRENT_AUTOMATION_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            name: req.name.trim().to_string(),
            prompt: req.prompt.trim().to_string(),
            rrule: req.rrule.trim().to_ascii_uppercase(),
            cwds,
            status,
            created_at: now,
            updated_at: now,
            next_run_at,
            last_run_at: None,
        };

        self.save_automation(&record)?;
        Ok(record)
    }

    pub fn get_automation(&self, id: &str) -> Result<AutomationRecord> {
        let path = self.automation_path(id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read automation {}", path.display()))?;
        let record: AutomationRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse automation {}", path.display()))?;
        if record.schema_version > CURRENT_AUTOMATION_SCHEMA_VERSION {
            bail!(
                "Automation schema v{} is newer than supported v{}",
                record.schema_version,
                CURRENT_AUTOMATION_SCHEMA_VERSION
            );
        }
        // The record's own id reaches Path::join downstream (save_automation,
        // run_path) and never has to match the (validated) filename it was
        // read from — a hand-edited `automations/<uuid>.json` with
        // `"id": "../../x"` would otherwise traverse out of the store.
        // (The joins validate too; this fails loud at read time instead.)
        require_safe_automation_id(&record.id)?;
        Ok(record)
    }

    /// Tolerant read for the delete path: validates the requested id
    /// (that is what gets joined for removal) but tolerates a record
    /// whose internal fields would quarantine it elsewhere — a
    /// hand-edited `automations/<uuid>.json` with an unsafe or
    /// newer-schema internal id is skipped by `list_automations` and
    /// bounces off `get_automation`, so without this the file (and its
    /// runs dir) could only be removed by hand.
    fn get_automation_tolerant(&self, id: &str) -> Result<AutomationRecord> {
        let path = self.automation_path(id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Failed to read automation {}", path.display()))?;
        let record: AutomationRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse automation {}", path.display()))?;
        Ok(record)
    }

    pub fn save_automation(&self, record: &AutomationRecord) -> Result<()> {
        write_json_atomic(&self.automation_path(&record.id)?, record)
    }

    pub fn list_automations(&self) -> Result<Vec<AutomationRecord>> {
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.automations_dir)
            .with_context(|| format!("Failed to read {}", self.automations_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            // Skip-and-warn (the documented quarantine posture): one
            // hand-edited/corrupt/newer-version record must not halt
            // scheduling for every other automation.
            let record: AutomationRecord = match serde_json::from_str(&raw) {
                Ok(record) => record,
                Err(err) => {
                    tracing::warn!(
                        "skipping unparseable automation record {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            if record.schema_version > CURRENT_AUTOMATION_SCHEMA_VERSION {
                tracing::warn!(
                    "skipping automation record {}: schema v{} is newer than supported v{}",
                    path.display(),
                    record.schema_version,
                    CURRENT_AUTOMATION_SCHEMA_VERSION
                );
                continue;
            }
            // A record-carried id that is not a safe path component would
            // poison the scheduler tick downstream (save/run path joins);
            // skip + warn instead of failing the whole listing — one
            // hand-edited file must not halt scheduling for the rest.
            if !codesmith_agent_runtime::utils::is_safe_path_component(&record.id) {
                tracing::warn!(
                    "skipping automation record {} with unsafe id {:?}",
                    path.display(),
                    record.id
                );
                continue;
            }
            out.push(record);
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.updated_at));
        Ok(out)
    }

    pub fn update_automation(
        &self,
        id: &str,
        req: UpdateAutomationRequest,
    ) -> Result<AutomationRecord> {
        let mut existing = self.get_automation(id)?;

        // Reject a no-op patch before it bumps `updated_at` and rewrites the
        // file — a silent touch misleads users scanning `updated_at`.
        if req.name.is_none()
            && req.prompt.is_none()
            && req.rrule.is_none()
            && req.cwds.is_none()
            && req.status.is_none()
        {
            bail!("update request must set at least one field");
        }

        if let Some(name) = req.name {
            if name.trim().is_empty() {
                bail!("Automation name cannot be empty");
            }
            existing.name = name.trim().to_string();
        }
        if let Some(prompt) = req.prompt {
            if prompt.trim().is_empty() {
                bail!("Automation prompt cannot be empty");
            }
            existing.prompt = prompt.trim().to_string();
        }
        if let Some(rrule) = req.rrule {
            let normalized = rrule.trim().to_ascii_uppercase();
            AutomationSchedule::parse_rrule(&normalized)?;
            existing.rrule = normalized;
            if matches!(existing.status, AutomationStatus::Active) {
                let schedule = AutomationSchedule::parse_rrule(&existing.rrule)?;
                existing.next_run_at = Some(schedule.next_after(Utc::now())?);
            }
        }
        if let Some(cwds) = req.cwds {
            existing.cwds = codesmith_agent_runtime::tools::automation_types::validate_cwds(
                &cwds,
                &self.allowed_cwd_roots,
            )?;
        }
        if let Some(status) = req.status {
            existing.status = status;
            if matches!(status, AutomationStatus::Paused) {
                existing.next_run_at = None;
            } else {
                let schedule = AutomationSchedule::parse_rrule(&existing.rrule)?;
                existing.next_run_at = Some(schedule.next_after(Utc::now())?);
            }
        }

        existing.updated_at = Utc::now();
        self.save_automation(&existing)?;
        Ok(existing)
    }

    pub fn pause_automation(&self, id: &str) -> Result<AutomationRecord> {
        self.update_automation(
            id,
            UpdateAutomationRequest {
                status: Some(AutomationStatus::Paused),
                ..UpdateAutomationRequest::default()
            },
        )
    }

    pub fn resume_automation(&self, id: &str) -> Result<AutomationRecord> {
        self.update_automation(
            id,
            UpdateAutomationRequest {
                status: Some(AutomationStatus::Active),
                ..UpdateAutomationRequest::default()
            },
        )
    }

    pub fn delete_automation(&self, id: &str) -> Result<AutomationRecord> {
        // Tolerant read: the file and runs dir removed below are keyed on
        // the validated *requested* id; the record's own (possibly
        // hand-edited, quarantined) internal id never reaches a join
        // here, so it must not block eviction either.
        let existing = self.get_automation_tolerant(id)?;
        let path = self.automation_path(id)?;
        fs::remove_file(&path)
            .with_context(|| format!("Failed to delete automation {}", path.display()))?;

        let runs_dir = self.runs_dir_for(id)?;
        if runs_dir.exists() {
            fs::remove_dir_all(&runs_dir).with_context(|| {
                format!("Failed to delete automation runs {}", runs_dir.display())
            })?;
        }

        Ok(existing)
    }

    pub fn list_runs(
        &self,
        automation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<AutomationRunRecord>> {
        let dir = self.runs_dir_for(automation_id)?;
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut out = Vec::new();
        for entry in
            fs::read_dir(&dir).with_context(|| format!("Failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("Failed to read {}", path.display()))?;
            // Same skip-and-warn quarantine as `list_automations`: one
            // corrupt run record must not fail the whole listing.
            let run: AutomationRunRecord = match serde_json::from_str(&raw) {
                Ok(run) => run,
                Err(err) => {
                    tracing::warn!("skipping unparseable run record {}: {err}", path.display());
                    continue;
                }
            };
            // Same posture as the unparseable record above and as
            // `list_automations`: a record from a newer build is skipped, not
            // fatal — one such file used to abort every scheduler tick for
            // every automation after it.
            if run.schema_version > CURRENT_RUN_SCHEMA_VERSION {
                tracing::warn!(
                    "skipping automation run record {} with schema v{} (newer than supported v{})",
                    path.display(),
                    run.schema_version,
                    CURRENT_RUN_SCHEMA_VERSION
                );
                continue;
            }
            // Same posture as list_automations: a record-carried unsafe id
            // (run.id / run.automation_id reach Path::join in save_run)
            // skips with a warn instead of failing the whole listing.
            if !codesmith_agent_runtime::utils::is_safe_path_component(&run.id)
                || !codesmith_agent_runtime::utils::is_safe_path_component(&run.automation_id)
            {
                tracing::warn!(
                    "skipping automation run record {} with unsafe id ({:?} / {:?})",
                    path.display(),
                    run.id,
                    run.automation_id
                );
                continue;
            }
            out.push(run);
        }

        out.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        if let Some(limit) = limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    fn save_run(&self, run: &AutomationRunRecord) -> Result<()> {
        // `run.automation_id` / `run.id` come from the JSON file on disk
        // (never have to match the validated filename it was listed
        // under); the join helpers validate them at the join.
        let dir = self.runs_dir_for(&run.automation_id)?;
        fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
        let path = self.run_path(&run.automation_id, &run.id)?;
        write_json_atomic(&path, run)?;
        self.prune_run_records(&dir, &path);
        Ok(())
    }

    /// Keep one automation's run records under
    /// [`Self::max_run_record_bytes`]: once the summed size of `dir`'s
    /// record files exceeds it, delete records oldest-modified first until
    /// it fits. Never deletes `just_written`, a record that has not
    /// finished (`Queued` / `Running` — the scheduler still updates it), or
    /// a file this build does not understand (one that does not parse, or
    /// is from a newer schema). Runs after every record write and reads no
    /// file unless the ceiling is already exceeded, so a write under the
    /// ceiling costs one directory listing. Failures are logged, never
    /// propagated: the record itself is already on disk.
    ///
    /// Known limitation: the ceiling is per automation, and "oldest" is the
    /// file's last-modified time — when the run last changed state, not
    /// when it was scheduled.
    fn prune_run_records(&self, dir: &Path, just_written: &Path) {
        if self.max_run_record_bytes == 0 {
            return;
        }
        let mut files = match run_record_files(dir) {
            Ok(files) => files,
            Err(err) => {
                tracing::warn!("run records under {} were not pruned: {err}", dir.display());
                return;
            }
        };
        let mut total: u64 = files.iter().map(|file| file.len).sum();
        if total <= self.max_run_record_bytes {
            return;
        }
        // Ties keep directory order: records written within one clock tick
        // are equally old, and only finished ones go.
        files.sort_unstable_by_key(|file| file.modified);
        for file in files {
            if total <= self.max_run_record_bytes {
                break;
            }
            if file.path == just_written {
                continue;
            }
            let finished = fs::read_to_string(&file.path)
                .ok()
                .and_then(|raw| serde_json::from_str::<AutomationRunRecord>(&raw).ok())
                .is_some_and(|record| {
                    record.schema_version <= CURRENT_RUN_SCHEMA_VERSION
                        && matches!(
                            record.status,
                            AutomationRunStatus::Completed
                                | AutomationRunStatus::Canceled
                                | AutomationRunStatus::Failed
                        )
                });
            if !finished {
                continue;
            }
            match fs::remove_file(&file.path) {
                Ok(()) => total = total.saturating_sub(file.len),
                Err(err) => tracing::warn!(
                    "could not delete automation run record {}: {err}",
                    file.path.display()
                ),
            }
        }
    }

    async fn enqueue_run_task(
        &self,
        automation: &AutomationRecord,
        run: &mut AutomationRunRecord,
        task_manager: &Arc<dyn TaskManagerHost>,
    ) -> Result<()> {
        let workspace = automation.cwds.first().cloned();

        let new_task = NewTaskRequest {
            prompt: automation.prompt.clone(),
            model: None,
            workspace,
            mode: Some("agent".to_string()),
            allow_shell: Some(false),
            trust_mode: Some(false),
            auto_approve: Some(true),
        };

        match task_manager.add_task(new_task).await {
            Ok(task) => {
                run.status = AutomationRunStatus::Running;
                run.started_at = Some(Utc::now());
                run.task_id = Some(task.id.clone());
                run.thread_id = task.thread_id.clone();
                run.turn_id = task.turn_id.clone();
                run.error = None;
                Ok(())
            }
            Err(err) => {
                run.status = AutomationRunStatus::Failed;
                run.ended_at = Some(Utc::now());
                run.error = Some(format!("Failed to enqueue task: {err}"));
                Ok(())
            }
        }
    }

    pub async fn run_now(
        &self,
        automation_id: &str,
        task_manager: &Arc<dyn TaskManagerHost>,
    ) -> Result<AutomationRunRecord> {
        let mut automation = self.get_automation(automation_id)?;
        let now = Utc::now();
        let mut run = AutomationRunRecord {
            schema_version: CURRENT_RUN_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            automation_id: automation.id.clone(),
            scheduled_for: now,
            status: AutomationRunStatus::Queued,
            created_at: now,
            started_at: None,
            ended_at: None,
            task_id: None,
            thread_id: None,
            turn_id: None,
            error: None,
        };

        self.enqueue_run_task(&automation, &mut run, task_manager)
            .await?;
        self.save_run(&run)?;

        automation.updated_at = Utc::now();
        if matches!(
            run.status,
            AutomationRunStatus::Completed
                | AutomationRunStatus::Failed
                | AutomationRunStatus::Canceled
        ) {
            automation.last_run_at = run.ended_at.or(Some(Utc::now()));
        }
        self.save_automation(&automation)?;

        Ok(run)
    }

    /// Plan the runs that are due right now: sync filesystem work only, no
    /// awaits. Slot idempotency scans ALL runs of the automation (the old
    /// 25-run window let a slot double-enqueue once 25+ newer runs existed,
    /// e.g. after downtime catch-up).
    pub fn plan_due_runs(&self) -> Result<Vec<PlannedRun>> {
        let now = Utc::now();
        let mut automations = self.list_automations()?;
        let mut planned = Vec::new();

        for automation in &mut automations {
            if !matches!(automation.status, AutomationStatus::Active) {
                continue;
            }

            // One automation with an unparseable/unsatisfiable rrule must
            // not abort the tick for every remaining automation — it would
            // fail again on every 15 s tick and effectively halt all
            // scheduling.
            let schedule = match AutomationSchedule::parse_rrule(&automation.rrule) {
                Ok(schedule) => schedule,
                Err(err) => {
                    tracing::warn!(
                        "skipping automation {} ({}): rrule '{}' unusable: {err}",
                        automation.id,
                        automation.name,
                        automation.rrule
                    );
                    continue;
                }
            };
            if automation.next_run_at.is_none() {
                match schedule.next_after(now) {
                    Ok(next) => automation.next_run_at = Some(next),
                    Err(err) => {
                        tracing::warn!(
                            "skipping automation {} ({}): next run uncomputable: {err}",
                            automation.id,
                            automation.name
                        );
                        continue;
                    }
                }
                automation.updated_at = now;
                self.save_automation(automation)?;
                continue;
            }

            let due_at = automation.next_run_at.expect("checked above");
            if due_at > now {
                continue;
            }

            // Idempotency: if a run already exists for this schedule slot,
            // skip enqueue and advance next_run_at. All runs, not a recent
            // window — see the method doc.
            let existing_for_slot = self
                .list_runs(&automation.id, None)?
                .into_iter()
                .any(|run| run.scheduled_for == due_at);

            if existing_for_slot {
                automation.next_run_at = Some(schedule.next_after(due_at)?);
                automation.updated_at = now;
                self.save_automation(automation)?;
                continue;
            }

            let run = AutomationRunRecord {
                schema_version: CURRENT_RUN_SCHEMA_VERSION,
                id: Uuid::new_v4().to_string(),
                automation_id: automation.id.clone(),
                scheduled_for: due_at,
                status: AutomationRunStatus::Queued,
                created_at: now,
                started_at: None,
                ended_at: None,
                task_id: None,
                thread_id: None,
                turn_id: None,
                error: None,
            };

            // Persist the slot anchor and advance the schedule BEFORE the
            // caller enqueues: a crash past this point skips the slot (the
            // idempotency scan finds the run) instead of double-running it.
            self.save_run(&run)?;
            automation.updated_at = now;
            automation.next_run_at = Some(schedule.next_after(due_at)?);
            self.save_automation(automation)?;

            let request = NewTaskRequest {
                prompt: automation.prompt.clone(),
                model: None,
                workspace: automation.cwds.first().cloned(),
                mode: Some("agent".to_string()),
                allow_shell: Some(false),
                trust_mode: Some(false),
                auto_approve: Some(true),
            };
            planned.push(PlannedRun { run, request });
        }

        Ok(planned)
    }

    /// Record a successful enqueue of a planned run (called after
    /// `add_task` resolved, under the manager lock).
    pub fn record_run_enqueued(
        &self,
        run: &mut AutomationRunRecord,
        task: &codesmith_agent_runtime::tools::task_types::TaskRecord,
    ) -> Result<()> {
        run.status = AutomationRunStatus::Running;
        run.started_at = Some(Utc::now());
        run.task_id = Some(task.id.clone());
        run.thread_id = task.thread_id.clone();
        run.turn_id = task.turn_id.clone();
        run.error = None;
        self.save_run(run)
    }

    /// Record a failed enqueue of a planned run; mirrors `run_now`'s
    /// terminal bookkeeping so the failure shows up in `last_run_at`.
    pub fn record_run_enqueue_failed(
        &self,
        run: &mut AutomationRunRecord,
        err: &str,
    ) -> Result<()> {
        run.status = AutomationRunStatus::Failed;
        run.ended_at = Some(Utc::now());
        run.error = Some(format!("Failed to enqueue task: {err}"));
        self.save_run(run)?;
        if let Ok(mut automation) = self.get_automation(&run.automation_id) {
            automation.last_run_at = run.ended_at.or(Some(Utc::now()));
            automation.updated_at = Utc::now();
            self.save_automation(&automation)?;
        }
        Ok(())
    }

    pub async fn reconcile_run_statuses(
        &self,
        task_manager: &Arc<dyn TaskManagerHost>,
    ) -> Result<()> {
        let automations = self.list_automations()?;
        for automation in automations {
            let runs = self.list_runs(&automation.id, Some(100))?;
            for mut run in runs {
                if !matches!(
                    run.status,
                    AutomationRunStatus::Queued | AutomationRunStatus::Running
                ) {
                    continue;
                }
                let Some(task_id) = run.task_id.clone() else {
                    // A planned run whose enqueue never happened (crash
                    // between plan_due_runs and add_task). Grace period
                    // covers an in-flight enqueue on this very tick; past
                    // it, fail the run so it does not linger as a phantom
                    // `Queued` entry forever.
                    const ENQUEUE_GRACE: chrono::Duration = chrono::Duration::minutes(10);
                    if run.status == AutomationRunStatus::Queued
                        && Utc::now() - run.created_at > ENQUEUE_GRACE
                    {
                        run.status = AutomationRunStatus::Failed;
                        run.ended_at = Some(Utc::now());
                        run.error = Some("enqueue interrupted (scheduler restart?)".to_string());
                        self.save_run(&run)?;
                    }
                    continue;
                };
                let task = match task_manager.get_task(&task_id).await {
                    Ok(task) => task,
                    Err(_) => continue,
                };

                run.thread_id = task.thread_id.clone();
                run.turn_id = task.turn_id.clone();

                let mut changed = false;
                match task.status {
                    TaskStatus::Queued => {
                        if !matches!(run.status, AutomationRunStatus::Queued) {
                            run.status = AutomationRunStatus::Queued;
                            changed = true;
                        }
                    }
                    TaskStatus::Running => {
                        if !matches!(run.status, AutomationRunStatus::Running) {
                            run.status = AutomationRunStatus::Running;
                            changed = true;
                        }
                        if run.started_at.is_none() {
                            run.started_at = Some(task.started_at.unwrap_or_else(Utc::now));
                            changed = true;
                        }
                    }
                    TaskStatus::Completed => {
                        run.status = AutomationRunStatus::Completed;
                        run.started_at = run.started_at.or(task.started_at);
                        run.ended_at = task.ended_at.or(Some(Utc::now()));
                        run.error = None;
                        changed = true;
                    }
                    TaskStatus::Failed => {
                        run.status = AutomationRunStatus::Failed;
                        run.started_at = run.started_at.or(task.started_at);
                        run.ended_at = task.ended_at.or(Some(Utc::now()));
                        run.error = task.error.clone();
                        changed = true;
                    }
                    TaskStatus::Canceled => {
                        run.status = AutomationRunStatus::Canceled;
                        run.started_at = run.started_at.or(task.started_at);
                        run.ended_at = task.ended_at.or(Some(Utc::now()));
                        changed = true;
                    }
                }

                if changed {
                    self.save_run(&run)?;
                    if matches!(
                        run.status,
                        AutomationRunStatus::Completed
                            | AutomationRunStatus::Failed
                            | AutomationRunStatus::Canceled
                    ) {
                        let mut updated_automation = self.get_automation(&automation.id)?;
                        updated_automation.last_run_at = run.ended_at.or(Some(Utc::now()));
                        updated_automation.updated_at = Utc::now();
                        self.save_automation(&updated_automation)?;
                    }
                }
            }
        }

        Ok(())
    }
}

/// One run-record file of an automation's `runs/<id>/` directory, as the
/// prune pass sees it: path, size and last-modified time.
struct RunRecordFile {
    path: PathBuf,
    len: u64,
    modified: SystemTime,
}

/// List `dir`'s run-record files (`*.json`) with their size and mtime.
fn run_record_files(dir: &Path) -> std::io::Result<Vec<RunRecordFile>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let metadata = entry.metadata()?;
        if !metadata.is_file() {
            continue;
        }
        files.push(RunRecordFile {
            path,
            len: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
        });
    }
    Ok(files)
}

/// Automation ids are joined into record/run paths (`<dir>/<id>.json`,
/// `<runs>/<id>/`). Tool input reaches these joins directly, so require a
/// single safe path component — no separators, `..`, or absolute paths.
fn require_safe_automation_id(id: &str) -> Result<()> {
    if !codesmith_agent_runtime::utils::is_safe_path_component(id) {
        bail!("invalid automation id {id:?}: must be a single safe path component");
    }
    Ok(())
}

fn validate_name_and_prompt(name: &str, prompt: &str) -> Result<()> {
    if name.trim().is_empty() {
        bail!("Automation name is required");
    }
    if prompt.trim().is_empty() {
        bail!("Automation prompt is required");
    }
    Ok(())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let content = serde_json::to_string_pretty(value)?;
    // The shared atomic-write helper: a unique temp file per call (a fixed
    // pid-suffixed name would still collide between concurrent writes from
    // this process), auto-cleaned when an error propagates, and fsynced
    // before the persist-rename — same convention as the rest of the crate.
    codesmith_agent_runtime::utils::write_atomic(path, content.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

pub fn default_automations_dir() -> PathBuf {
    if let Ok(path) = std::env::var("CODESMITH_AUTOMATIONS_DIR") {
        let trimmed = path.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    codesmith_config::codesmith_home()
        .ok()
        .map(|home| home.join("automations"))
        .unwrap_or_else(|| PathBuf::from(".codesmith").join("automations"))
}

pub type SharedAutomationManager = Arc<Mutex<AutomationManager>>;

#[derive(Debug, Clone)]
pub struct AutomationSchedulerConfig {
    pub tick_interval_secs: u64,
}

impl Default for AutomationSchedulerConfig {
    fn default() -> Self {
        Self {
            tick_interval_secs: 15,
        }
    }
}

pub fn spawn_scheduler(
    automations: SharedAutomationManager,
    task_manager: SharedTaskManager,
    cancel: CancellationToken,
    config: AutomationSchedulerConfig,
) -> tokio::task::JoinHandle<()> {
    spawn_supervised(
        "automation-scheduler",
        std::panic::Location::caller(),
        async move {
            let task_manager: Arc<dyn TaskManagerHost> = wrap_task_manager(task_manager);
            let interval = config.tick_interval_secs.max(5);
            loop {
                if cancel.is_cancelled() {
                    break;
                }

                // Plan under the lock (sync fs work only), then await the
                // task-manager round-trips WITHOUT the automation lock:
                // holding it across `add_task` stalled every user-facing
                // automation tool call for the tick and could deadlock if
                // the task-manager path ever re-entered the automation
                // host.
                // The manager is fs-backed (directory reads, fsync'd
                // writes): its sync sections run on the blocking pool, the
                // lock taken there for the call's duration only.
                let planned = {
                    let manager = Arc::clone(&automations);
                    tokio::task::spawn_blocking(move || {
                        match manager.blocking_lock().plan_due_runs() {
                            Ok(planned) => planned,
                            Err(err) => {
                                tracing::warn!("automation scheduler tick failed: {err}");
                                Vec::new()
                            }
                        }
                    })
                    .await
                    .unwrap_or_else(|err| {
                        tracing::warn!("automation scheduler tick panicked: {err}");
                        Vec::new()
                    })
                };
                for mut item in planned {
                    let outcome = task_manager.add_task(item.request).await;
                    let manager = Arc::clone(&automations);
                    let (run_id, recorded) = tokio::task::spawn_blocking(move || {
                        let manager = manager.blocking_lock();
                        let recorded = match &outcome {
                            Ok(task) => manager.record_run_enqueued(&mut item.run, task),
                            Err(err) => {
                                manager.record_run_enqueue_failed(&mut item.run, &err.to_string())
                            }
                        };
                        (item.run.id.clone(), recorded)
                    })
                    .await
                    .unwrap_or_else(|err| {
                        (
                            String::new(),
                            Err(anyhow::anyhow!("commit task failed: {err}")),
                        )
                    });
                    if let Err(err) = recorded {
                        tracing::warn!("automation run {run_id} commit failed: {err}");
                    }
                }

                // The reconcile awaits task-manager lookups between its
                // reads and writes while holding the lock: it runs whole on
                // the blocking pool, its awaits driven from there.
                {
                    let manager = Arc::clone(&automations);
                    let task_manager = Arc::clone(&task_manager);
                    let reconciled = tokio::task::spawn_blocking(move || {
                        tokio::runtime::Handle::current().block_on(
                            manager
                                .blocking_lock()
                                .reconcile_run_statuses(&task_manager),
                        )
                    })
                    .await
                    .unwrap_or_else(|err| Err(anyhow::anyhow!("reconcile task failed: {err}")));
                    if let Err(err) = reconciled {
                        tracing::warn!("automation reconcile failed: {err}");
                    }
                }

                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = sleep(std::time::Duration::from_secs(interval)) => {}
                }
            }
        },
    )
}

/// Bridge that adapts the concrete `SharedAutomationManager`
/// (`Arc<Mutex<AutomationManager>>`, tokio `Mutex`) to the portable
/// [`AutomationManagerHost`] trait. Each method locks the inner manager and
/// forwards — matching the pre-trait `.lock().await.method()` call sites.
/// `run_now` is held across its await (as before) because it enqueues a task
/// through `task_manager` while the automation lock is taken.
pub(crate) struct AutomationManagerHostBridge(pub SharedAutomationManager);

impl AutomationManagerHostBridge {
    /// Run one manager call on the blocking pool: the manager is fs-backed
    /// (`read_dir`, `read_to_string`, `write_json_atomic`), and its lock is
    /// held only for the call's duration, as before.
    async fn off_thread<T: Send + 'static>(
        &self,
        call: impl FnOnce(&AutomationManager) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let manager = Arc::clone(&self.0);
        tokio::task::spawn_blocking(move || call(&manager.blocking_lock()))
            .await
            .map_err(|e| anyhow::anyhow!("automation manager call failed: {e}"))?
    }
}

#[async_trait]
impl AutomationManagerHost for AutomationManagerHostBridge {
    async fn create_automation(&self, req: CreateAutomationRequest) -> Result<AutomationRecord> {
        self.off_thread(move |manager| manager.create_automation(req))
            .await
    }
    async fn list_automations(&self) -> Result<Vec<AutomationRecord>> {
        self.off_thread(|manager| manager.list_automations()).await
    }
    async fn get_automation(&self, id: &str) -> Result<AutomationRecord> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.get_automation(&id))
            .await
    }
    async fn list_runs(&self, id: &str, limit: Option<usize>) -> Result<Vec<AutomationRunRecord>> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.list_runs(&id, limit))
            .await
    }
    async fn update_automation(
        &self,
        id: &str,
        req: UpdateAutomationRequest,
    ) -> Result<AutomationRecord> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.update_automation(&id, req))
            .await
    }
    async fn pause_automation(&self, id: &str) -> Result<AutomationRecord> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.pause_automation(&id))
            .await
    }
    async fn resume_automation(&self, id: &str) -> Result<AutomationRecord> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.resume_automation(&id))
            .await
    }
    async fn delete_automation(&self, id: &str) -> Result<AutomationRecord> {
        let id = id.to_string();
        self.off_thread(move |manager| manager.delete_automation(&id))
            .await
    }
    async fn run_now(
        &self,
        automation_id: &str,
        task_manager: &Arc<dyn TaskManagerHost>,
    ) -> Result<AutomationRunRecord> {
        // The fs-backed run record is written while the task is enqueued:
        // the whole call runs on the blocking pool, its await driven there.
        let manager = Arc::clone(&self.0);
        let task_manager = Arc::clone(task_manager);
        let automation_id = automation_id.to_string();
        tokio::task::spawn_blocking(move || {
            tokio::runtime::Handle::current().block_on(
                manager
                    .blocking_lock()
                    .run_now(&automation_id, &task_manager),
            )
        })
        .await
        .map_err(|e| anyhow::anyhow!("automation manager call failed: {e}"))?
    }
}

/// Trait-erase a concrete [`SharedAutomationManager`] into the portable
/// [`AutomationManagerHost`] surface used by `RuntimeToolServices`. Wraps the
/// handle in the [`AutomationManagerHostBridge`] since the concrete manager
/// sits behind a tokio `Mutex`.
#[must_use]
pub fn wrap_automation_manager(am: SharedAutomationManager) -> Arc<dyn AutomationManagerHost> {
    Arc::new(AutomationManagerHostBridge(am))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hourly_rrule() {
        let parsed =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=2;BYDAY=MO,TU").expect("parse");
        match parsed {
            AutomationSchedule::Hourly {
                interval_hours,
                byday,
            } => {
                assert_eq!(interval_hours, 2);
                assert_eq!(byday.expect("byday").len(), 2);
            }
            _ => panic!("expected hourly"),
        }
    }

    #[test]
    fn parses_weekly_rrule() {
        let parsed =
            AutomationSchedule::parse_rrule("FREQ=WEEKLY;BYDAY=MO,WE;BYHOUR=9;BYMINUTE=30")
                .expect("parse");
        match parsed {
            AutomationSchedule::Weekly {
                byday,
                byhour,
                byminute,
            } => {
                assert_eq!(byday.len(), 2);
                assert_eq!(byhour, 9);
                assert_eq!(byminute, 30);
            }
            _ => panic!("expected weekly"),
        }
    }

    #[test]
    fn rejects_invalid_rrule_fields() {
        let err =
            AutomationSchedule::parse_rrule("FREQ=WEEKLY;BYSECOND=5").expect_err("should fail");
        assert!(err.to_string().contains("Unsupported RRULE field"));
    }

    #[test]
    fn deletes_automation_and_runs() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Delete me".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                status: Some(AutomationStatus::Active),
            })
            .expect("create");

        let run = AutomationRunRecord {
            schema_version: CURRENT_RUN_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            automation_id: created.id.clone(),
            scheduled_for: Utc::now(),
            status: AutomationRunStatus::Queued,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            task_id: None,
            thread_id: None,
            turn_id: None,
            error: None,
        };
        manager.save_run(&run).expect("save run");
        assert!(
            manager
                .runs_dir_for(&created.id)
                .expect("runs dir")
                .exists()
        );

        manager
            .delete_automation(&created.id)
            .expect("delete automation");

        assert!(manager.get_automation(&created.id).is_err());
        assert!(
            !manager
                .runs_dir_for(&created.id)
                .expect("runs dir")
                .exists()
        );
    }

    /// A run record written by a newer build used to fail the whole
    /// listing, and with it every scheduler tick for every automation
    /// sorted after the affected one.
    #[test]
    fn list_runs_skips_a_record_from_a_newer_schema() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Runs".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                status: Some(AutomationStatus::Active),
            })
            .expect("create");
        let run = AutomationRunRecord {
            schema_version: CURRENT_RUN_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            automation_id: created.id.clone(),
            scheduled_for: Utc::now(),
            status: AutomationRunStatus::Queued,
            created_at: Utc::now(),
            started_at: None,
            ended_at: None,
            task_id: None,
            thread_id: None,
            turn_id: None,
            error: None,
        };
        manager.save_run(&run).expect("save run");
        let mut newer = serde_json::to_value(&run).expect("record as json");
        newer["schema_version"] = serde_json::json!(999);
        std::fs::write(
            manager
                .run_path(&created.id, "run_from_the_future")
                .expect("path"),
            newer.to_string(),
        )
        .expect("write the newer record");

        let runs = manager
            .list_runs(&created.id, None)
            .expect("the readable record is still listed");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run.id);
    }

    #[test]
    fn deletes_quarantined_record_with_unsafe_internal_id() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Poisoned".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                status: Some(AutomationStatus::Active),
            })
            .expect("create");

        // Hand-edit the record on disk to carry a traversal internal id:
        // strict reads bounce off it and listings skip it — but delete
        // must still be able to evict the file and its runs dir.
        let path = tempdir
            .path()
            .join("automations")
            .join(format!("{}.json", created.id));
        let mut record: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read record"))
                .expect("parse record");
        record["id"] = serde_json::json!("../../evil");
        std::fs::write(&path, record.to_string()).expect("rewrite record");
        let runs_dir = manager.runs_dir_for(&created.id).expect("runs dir");
        std::fs::create_dir_all(&runs_dir).expect("runs dir");

        assert!(manager.get_automation(&created.id).is_err());
        assert!(manager.list_automations().expect("list").is_empty());

        manager.delete_automation(&created.id).expect("delete");

        assert!(!path.exists());
        assert!(!runs_dir.exists());
    }

    #[test]
    fn rejects_all_none_update_request() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Keep me".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                status: Some(AutomationStatus::Active),
            })
            .expect("create");

        let before = manager.get_automation(&created.id).expect("read back");
        let err = manager
            .update_automation(&created.id, UpdateAutomationRequest::default())
            .expect_err("all-None update must be rejected");
        assert!(
            err.to_string().contains("at least one field"),
            "unexpected error: {err}"
        );

        // The no-op must not bump `updated_at` or otherwise touch the record.
        let after = manager.get_automation(&created.id).expect("read back");
        assert_eq!(after.updated_at, before.updated_at);
    }

    fn hourly_automation(manager: &AutomationManager) -> AutomationRecord {
        manager
            .create_automation(CreateAutomationRequest {
                name: "Runs".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                status: Some(AutomationStatus::Active),
            })
            .expect("create")
    }

    /// A run at a whole-second timestamp, so every record of one status
    /// serializes to the same number of bytes.
    fn run_record(
        automation_id: &str,
        at: DateTime<Utc>,
        status: AutomationRunStatus,
    ) -> AutomationRunRecord {
        let finished = status == AutomationRunStatus::Completed;
        AutomationRunRecord {
            schema_version: CURRENT_RUN_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            automation_id: automation_id.to_string(),
            scheduled_for: at,
            status,
            created_at: at,
            started_at: finished.then_some(at),
            ended_at: finished.then_some(at),
            task_id: None,
            thread_id: None,
            turn_id: None,
            error: None,
        }
    }

    /// Write `run` and stamp its file's mtime to `at`: the prune order is
    /// oldest-modified first, and real writes land within one clock tick.
    /// Returns the record's size in bytes.
    fn save_run_dated(
        manager: &AutomationManager,
        run: &AutomationRunRecord,
        at: DateTime<Utc>,
    ) -> u64 {
        manager.save_run(run).expect("save run");
        let path = manager.run_path(&run.automation_id, &run.id).expect("path");
        let file = fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("open the record");
        file.set_modified(at.into()).expect("stamp the mtime");
        fs::metadata(&path).expect("metadata").len()
    }

    fn runs_dir_bytes(manager: &AutomationManager, automation_id: &str) -> u64 {
        fs::read_dir(manager.runs_dir_for(automation_id).expect("runs dir"))
            .expect("read the runs dir")
            .map(|entry| {
                fs::metadata(entry.expect("entry").path())
                    .expect("metadata")
                    .len()
            })
            .sum()
    }

    fn run_at(base: DateTime<Utc>, minutes: i64) -> DateTime<Utc> {
        base + Duration::minutes(minutes)
    }

    /// Run records were never pruned. `0` keeps every record; past a
    /// ceiling the automation's oldest finished records go, the newest
    /// stay, and the total ends under it.
    #[test]
    fn prunes_oldest_finished_run_records_past_the_ceiling() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let unbounded = AutomationManager::open(tempdir.path().to_path_buf())
            .expect("manager")
            .with_max_run_record_bytes(0);
        let created = hourly_automation(&unbounded);
        let base = Utc.timestamp_opt(1_700_000_000, 0).unwrap();

        let mut runs = Vec::new();
        let mut record_bytes = 0;
        for minutes in 0..5 {
            let at = run_at(base, minutes);
            let run = run_record(&created.id, at, AutomationRunStatus::Completed);
            record_bytes = save_run_dated(&unbounded, &run, at);
            runs.push(run);
        }
        assert_eq!(runs_dir_bytes(&unbounded, &created.id), 5 * record_bytes);

        let bounded = AutomationManager::open(tempdir.path().to_path_buf())
            .expect("manager")
            .with_max_run_record_bytes(3 * record_bytes);
        for minutes in 5..7 {
            let at = run_at(base, minutes);
            let run = run_record(&created.id, at, AutomationRunStatus::Completed);
            save_run_dated(&bounded, &run, at);
            runs.push(run);
        }

        for (index, run) in runs.iter().enumerate() {
            let path = bounded.run_path(&created.id, &run.id).expect("path");
            assert_eq!(
                path.exists(),
                index >= 4,
                "record #{} (oldest first)",
                index + 1
            );
        }
        assert_eq!(runs_dir_bytes(&bounded, &created.id), 3 * record_bytes);
        let listed = bounded.list_runs(&created.id, None).expect("list runs");
        let listed_ids: Vec<&str> = listed.iter().map(|run| run.id.as_str()).collect();
        let kept_ids: Vec<&str> = runs[4..].iter().rev().map(|run| run.id.as_str()).collect();
        assert_eq!(
            listed_ids, kept_ids,
            "the newest three remain, newest first"
        );
    }

    /// A queued or running record is the scheduler's to update: past the
    /// ceiling the prune skips it and takes finished records instead.
    #[test]
    fn prune_never_deletes_an_unfinished_run_record() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let unbounded = AutomationManager::open(tempdir.path().to_path_buf())
            .expect("manager")
            .with_max_run_record_bytes(0);
        let base = Utc.timestamp_opt(1_700_000_000, 0).unwrap();
        // A finished record under a sibling automation measures the byte
        // size every finished record has.
        let sibling = hourly_automation(&unbounded);
        let finished_bytes = save_run_dated(
            &unbounded,
            &run_record(&sibling.id, base, AutomationRunStatus::Completed),
            base,
        );

        let bounded = AutomationManager::open(tempdir.path().to_path_buf())
            .expect("manager")
            .with_max_run_record_bytes(2 * finished_bytes);
        let created = hourly_automation(&bounded);
        let mut runs = Vec::new();
        for (minutes, status) in [
            (0, AutomationRunStatus::Queued),
            (1, AutomationRunStatus::Queued),
            (2, AutomationRunStatus::Completed),
            (3, AutomationRunStatus::Completed),
            (4, AutomationRunStatus::Completed),
        ] {
            let at = run_at(base, minutes);
            let run = run_record(&created.id, at, status);
            save_run_dated(&bounded, &run, at);
            runs.push(run);
        }

        for (index, run) in runs.iter().enumerate() {
            let path = bounded.run_path(&created.id, &run.id).expect("path");
            // The two queued records and the last finished one remain; the
            // two finished records between them went.
            assert_eq!(
                path.exists(),
                matches!(index, 0 | 1 | 4),
                "record #{} (oldest first)",
                index + 1
            );
        }
    }
}
