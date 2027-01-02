//! Durable automation records and scheduler support.
//!
//! Automations are local-first recurring jobs that enqueue standard background
//! tasks. This module stores automation definitions and run history under
//! `~/.codewhale/automations` (or `DEEPSEEK_AUTOMATIONS_DIR` override).
//!
//! Deleting an automation keeps its terminal run history: terminal runs
//! (completed, failed, canceled) are moved under `<root>/archive/<id>/` before
//! the live paths are removed. The archive is bounded per automation — it
//! retains the most recent [`ARCHIVE_RETAINED_TERMINAL_RUNS`] terminal runs
//! and deletes older ones — and lives outside the `automations/`, `runs/`, and
//! `triggers/` trees, so live listings and scheduler scans never see it. The
//! per-automation cap is the only bound: the archive root keeps one capped
//! directory per deleted automation and is never compacted.

use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use chrono::{
    DateTime, Datelike, Duration, Local, NaiveDateTime, TimeZone, Timelike, Utc, Weekday,
};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tokio::time::sleep;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::task_manager::{NewTaskRequest, SharedTaskManager, TaskManager, TaskStatus};
use crate::utils::spawn_supervised;

/// Current automation record schema. `pub(crate)` so the Operate keepalive
/// can build a fixed-id record directly (no create/delete id swap).
// v2 pins provider identity. Older runtimes must reject a pinned definition
// instead of silently sending its model through their current provider.
pub(crate) const CURRENT_AUTOMATION_SCHEMA_VERSION: u32 = 2;
const CURRENT_RUN_SCHEMA_VERSION: u32 = 1;
const CURRENT_TRIGGER_SCHEMA_VERSION: u32 = 1;
const DEFAULT_AUTOMATION_MODE: &str = "agent";
const DEFAULT_AUTOMATION_ALLOW_SHELL: bool = false;
const DEFAULT_AUTOMATION_TRUST_MODE: bool = false;
const DEFAULT_AUTOMATION_AUTO_APPROVE: bool = false;
const AUTOMATION_MISFIRE_GRACE_SECS: i64 = 60;
/// Terminal runs retained in `<root>/archive/<automation_id>/` when an
/// automation is deleted; older archived runs are removed (newest-first by
/// `ended_at`, falling back to `created_at`).
pub(crate) const ARCHIVE_RETAINED_TERMINAL_RUNS: usize = 50;
const DEFAULT_AUTOMATION_DELIVERY_MODE: AutomationDeliveryMode = AutomationDeliveryMode::Task;
pub const AUTOMATION_WATCHER_NO_REPORT_SENTINEL: &str = "NOTHING_TO_REPORT";
const MAX_HOURLY_SEARCH_STEPS: usize = 24 * 21;
const MAX_CRON_SEARCH_MINUTES: usize = 60 * 24 * 366 * 5;

const fn default_automation_schema_version() -> u32 {
    CURRENT_AUTOMATION_SCHEMA_VERSION
}

const fn default_run_schema_version() -> u32 {
    CURRENT_RUN_SCHEMA_VERSION
}

const fn default_trigger_schema_version() -> u32 {
    CURRENT_TRIGGER_SCHEMA_VERSION
}

// ── Delayed-trigger types ──────────────────────────────────────────────────

/// Status of a one-shot delayed trigger.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum DelayedTriggerStatus {
    /// Waiting to fire.
    Pending,
    /// The trigger was fired and a task was enqueued.
    Fired,
    /// The trigger was explicitly canceled before it fired.
    Canceled,
    /// The trigger fired but failed to enqueue a task.
    Failed,
}

/// A durable one-shot delayed continuation record.
///
/// Stored under `~/.codewhale/automations/triggers/{trigger_id}.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelayedTriggerRecord {
    #[serde(default = "default_trigger_schema_version")]
    pub schema_version: u32,
    pub trigger_id: String,
    /// Absolute UTC time at which the trigger should fire.
    pub fire_at: DateTime<Utc>,
    /// The message that will be submitted as a new task when the trigger fires.
    pub message: String,
    /// Working directory for the task that fires when the trigger trips.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace: Option<PathBuf>,
    /// Session that scheduled this trigger. Missing legacy ownership fails closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_session_id: Option<String>,
    pub status: DelayedTriggerStatus,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fired_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Optional lineage: the trigger id that scheduled this one (for re-arm chains).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_trigger_id: Option<String>,
}

/// Input for creating a new delayed trigger.
#[derive(Debug, Clone)]
pub struct CreateDelayedTriggerRequest {
    /// Absolute fire time.  Callers must resolve `delay_minutes` → `fire_at`
    /// before calling this function.
    pub fire_at: DateTime<Utc>,
    /// Message to submit as a new task when the trigger fires.
    pub message: String,
    /// Optional workspace directory for the fired task.
    pub workspace: Option<PathBuf>,
    /// Session that owns controls and the task created when this trigger fires.
    pub owner_session_id: Option<String>,
    /// Optional parent trigger id for re-arm lineage tracking.
    pub parent_trigger_id: Option<String>,
}

// ── End delayed-trigger types ──────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AutomationStatus {
    Active,
    Paused,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AutomationRunStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AutomationDeliveryMode {
    #[default]
    Task,
    Watcher,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRecord {
    #[serde(default = "default_automation_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub name: String,
    pub prompt: String,
    pub rrule: String,
    #[serde(default)]
    pub cwds: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Exact provider provenance for a pinned model; absent on legacy records.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_provider_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allow_shell: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trust_mode: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_approve: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_mode: Option<AutomationDeliveryMode>,
    pub status: AutomationStatus,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_run_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_run_at: Option<DateTime<Utc>>,
}

impl AutomationRecord {
    fn task_mode(&self) -> String {
        self.mode
            .as_deref()
            .map(str::trim)
            .filter(|mode| !mode.is_empty())
            .unwrap_or(DEFAULT_AUTOMATION_MODE)
            .to_string()
    }

    fn task_allow_shell(&self) -> bool {
        self.allow_shell.unwrap_or(DEFAULT_AUTOMATION_ALLOW_SHELL)
    }

    fn task_trust_mode(&self) -> bool {
        self.trust_mode.unwrap_or(DEFAULT_AUTOMATION_TRUST_MODE)
    }

    fn task_auto_approve(&self) -> bool {
        self.auto_approve.unwrap_or(DEFAULT_AUTOMATION_AUTO_APPROVE)
    }

    fn delivery_mode(&self) -> AutomationDeliveryMode {
        self.delivery_mode
            .unwrap_or(DEFAULT_AUTOMATION_DELIVERY_MODE)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AutomationRunRecord {
    #[serde(default = "default_run_schema_version")]
    pub schema_version: u32,
    pub id: String,
    pub automation_id: String,
    pub scheduled_for: DateTime<Utc>,
    pub status: AutomationRunStatus,
    pub created_at: DateTime<Utc>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<DateTime<Utc>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateAutomationRequest {
    pub name: String,
    pub prompt: String,
    pub rrule: String,
    #[serde(default)]
    pub cwds: Vec<PathBuf>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub model_provider: Option<String>,
    #[serde(default)]
    pub model_provider_id: Option<String>,
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default)]
    pub allow_shell: Option<bool>,
    #[serde(default)]
    pub trust_mode: Option<bool>,
    #[serde(default)]
    pub auto_approve: Option<bool>,
    #[serde(default)]
    pub delivery_mode: Option<AutomationDeliveryMode>,
    #[serde(default)]
    pub status: Option<AutomationStatus>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct UpdateAutomationRequest {
    pub name: Option<String>,
    pub prompt: Option<String>,
    pub rrule: Option<String>,
    pub cwds: Option<Vec<PathBuf>>,
    pub model: Option<String>,
    pub model_provider: Option<String>,
    pub model_provider_id: Option<String>,
    pub mode: Option<String>,
    pub allow_shell: Option<bool>,
    pub trust_mode: Option<bool>,
    pub auto_approve: Option<bool>,
    pub delivery_mode: Option<AutomationDeliveryMode>,
    pub status: Option<AutomationStatus>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AutomationFrequency {
    Hourly,
    Weekly,
}

#[derive(Debug, Clone)]
pub enum AutomationSchedule {
    Once {
        at: DateTime<Utc>,
    },
    Hourly {
        interval_hours: u32,
        byday: Option<Vec<Weekday>>,
        anchor_hour: Option<u32>,
        anchor_minute: Option<u32>,
    },
    Weekly {
        byday: Vec<Weekday>,
        byhour: u32,
        byminute: u32,
    },
    Cron {
        expr: String,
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
            parts.insert(k.trim().to_ascii_uppercase(), v.trim().to_string());
        }

        let freq = match parts
            .get("FREQ")
            .map(|value| value.trim().to_ascii_uppercase())
            .as_deref()
        {
            Some("ONCE") => return parse_once_schedule(&parts),
            Some("HOURLY") => AutomationFrequency::Hourly,
            Some("WEEKLY") => AutomationFrequency::Weekly,
            Some("CRON") => return parse_cron_schedule(&parts),
            Some(other) => {
                bail!("Unsupported RRULE FREQ '{other}'. Supported: ONCE, HOURLY, WEEKLY, and CRON")
            }
            None => bail!("RRULE must include FREQ"),
        };

        match freq {
            AutomationFrequency::Hourly => {
                for key in parts.keys() {
                    if key != "FREQ"
                        && key != "INTERVAL"
                        && key != "BYDAY"
                        && key != "BYHOUR"
                        && key != "BYMINUTE"
                    {
                        bail!(
                            "Unsupported RRULE field '{key}' for HOURLY. Allowed: FREQ,INTERVAL,BYDAY,BYHOUR,BYMINUTE"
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
                    .map(|value| parse_byday(&value.to_ascii_uppercase()))
                    .transpose()?;
                let anchor_hour = parts
                    .get("BYHOUR")
                    .map(|value| value.parse::<u32>())
                    .transpose()
                    .context("Failed to parse BYHOUR")?;
                let anchor_minute = parts
                    .get("BYMINUTE")
                    .map(|value| value.parse::<u32>())
                    .transpose()
                    .context("Failed to parse BYMINUTE")?;
                if anchor_hour.is_some_and(|hour| hour > 23) {
                    bail!("BYHOUR must be between 0 and 23");
                }
                if anchor_minute.is_some_and(|minute| minute > 59) {
                    bail!("BYMINUTE must be between 0 and 59");
                }
                Ok(Self::Hourly {
                    interval_hours,
                    byday,
                    anchor_hour,
                    anchor_minute,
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
                let byday = parse_byday(&byday_raw.to_ascii_uppercase())?;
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

    pub(crate) fn next_after_with_anchor(
        &self,
        after: DateTime<Utc>,
        anchor_reference: DateTime<Utc>,
    ) -> Result<DateTime<Utc>> {
        self.next_after_in_timezone(after, anchor_reference, &Local)
    }

    fn next_after_in_timezone<Tz: TimeZone>(
        &self,
        after: DateTime<Utc>,
        anchor_reference: DateTime<Utc>,
        timezone: &Tz,
    ) -> Result<DateTime<Utc>> {
        let local_after = after.with_timezone(timezone);
        match self {
            Self::Once { at } => {
                if *at > after {
                    Ok(*at)
                } else {
                    bail!(
                        "Once schedule has no future run after {}",
                        after.to_rfc3339()
                    )
                }
            }
            Self::Hourly {
                interval_hours,
                byday,
                anchor_hour,
                anchor_minute,
            } => {
                if anchor_hour.is_some() || anchor_minute.is_some() {
                    let local_anchor_reference = anchor_reference.with_timezone(timezone);
                    let hour = anchor_hour.unwrap_or(local_anchor_reference.hour());
                    let minute = anchor_minute.unwrap_or(0);
                    let anchor_naive = local_anchor_reference
                        .date_naive()
                        .and_hms_opt(hour, minute, 0)
                        .ok_or_else(|| anyhow::anyhow!("Unable to construct HOURLY anchor"))?;
                    let interval_seconds = i64::from(*interval_hours) * 60 * 60;
                    let elapsed_seconds = local_after
                        .naive_local()
                        .signed_duration_since(anchor_naive)
                        .num_seconds();
                    let mut steps = if elapsed_seconds < 0 {
                        0
                    } else {
                        elapsed_seconds / interval_seconds + 1
                    };

                    for _ in 0..MAX_HOURLY_SEARCH_STEPS {
                        let hours = i64::from(*interval_hours)
                            .checked_mul(steps)
                            .ok_or_else(|| anyhow::anyhow!("HOURLY schedule exceeded its range"))?;
                        let delta = Duration::try_hours(hours)
                            .ok_or_else(|| anyhow::anyhow!("HOURLY schedule exceeded its range"))?;
                        let candidate_naive = anchor_naive
                            .checked_add_signed(delta)
                            .ok_or_else(|| anyhow::anyhow!("HOURLY schedule exceeded its range"))?;

                        if byday
                            .as_ref()
                            .is_none_or(|days| days.contains(&candidate_naive.weekday()))
                            && let Some(candidate) =
                                resolve_local_datetime(timezone, candidate_naive)
                        {
                            let candidate = candidate.with_timezone(&Utc);
                            if candidate > after {
                                return Ok(candidate);
                            }
                        }

                        steps = steps
                            .checked_add(1)
                            .ok_or_else(|| anyhow::anyhow!("HOURLY schedule exceeded its range"))?;
                    }
                    bail!("Unable to compute next anchored HOURLY run");
                }

                let after_second = local_after.second();
                let after_nanosecond = local_after.nanosecond();
                let mut candidate = local_after + Duration::hours(i64::from(*interval_hours))
                    - Duration::seconds(i64::from(after_second))
                    - Duration::nanoseconds(i64::from(after_nanosecond));

                if let Some(days) = byday {
                    for _ in 0..(24 * 21) {
                        if days.contains(&candidate.weekday()) {
                            return Ok(candidate.with_timezone(&Utc));
                        }
                        candidate += Duration::hours(i64::from(*interval_hours));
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
                    if let Some(candidate) = resolve_local_datetime(timezone, candidate_naive)
                        && candidate.with_timezone(&Utc) > after
                    {
                        return Ok(candidate.with_timezone(&Utc));
                    }
                }
                bail!("Unable to compute next WEEKLY run");
            }
            Self::Cron { expr } => {
                let cron = ParsedCronExpr::parse(expr)?;
                let mut candidate_naive = local_after
                    .naive_local()
                    .with_second(0)
                    .and_then(|dt| dt.with_nanosecond(0))
                    .ok_or_else(|| anyhow::anyhow!("Unable to round CRON search start"))?
                    .checked_add_signed(Duration::minutes(1))
                    .ok_or_else(|| anyhow::anyhow!("CRON schedule exceeded its range"))?;

                for _ in 0..MAX_CRON_SEARCH_MINUTES {
                    if cron.matches(candidate_naive)
                        && let Some(candidate) = resolve_local_datetime(timezone, candidate_naive)
                    {
                        let candidate = candidate.with_timezone(&Utc);
                        if candidate > after {
                            return Ok(candidate);
                        }
                    }
                    candidate_naive = candidate_naive
                        .checked_add_signed(Duration::minutes(1))
                        .ok_or_else(|| anyhow::anyhow!("CRON schedule exceeded its range"))?;
                }
                bail!("Unable to compute next CRON run within 5 years");
            }
        }
    }

    fn next_after_slot(
        &self,
        slot: DateTime<Utc>,
        anchor_reference: DateTime<Utc>,
    ) -> Result<Option<DateTime<Utc>>> {
        match self {
            Self::Once { .. } => Ok(None),
            _ => self
                .next_after_with_anchor(slot, anchor_reference)
                .map(Some),
        }
    }
}

/// Resolve one calendar-local schedule slot.
///
/// Nonexistent wall times in a forward clock change are skipped rather than
/// shifted to a different clock time. Ambiguous wall times in a backward clock
/// change use the first occurrence only, preventing a recurring automation from
/// running twice for one calendar slot.
fn resolve_local_datetime<Tz: TimeZone>(
    timezone: &Tz,
    naive: NaiveDateTime,
) -> Option<DateTime<Tz>> {
    timezone.from_local_datetime(&naive).earliest()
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

fn parse_once_schedule(parts: &BTreeMap<String, String>) -> Result<AutomationSchedule> {
    for key in parts.keys() {
        if key != "FREQ" && key != "AT" {
            bail!("Unsupported RRULE field '{key}' for ONCE. Allowed: FREQ,AT");
        }
    }
    let raw_at = parts
        .get("AT")
        .ok_or_else(|| anyhow::anyhow!("ONCE schedules require AT"))?;
    let at = parse_once_at(raw_at)?;
    Ok(AutomationSchedule::Once { at })
}

fn parse_cron_schedule(parts: &BTreeMap<String, String>) -> Result<AutomationSchedule> {
    for key in parts.keys() {
        if key != "FREQ" && key != "EXPR" {
            bail!("Unsupported RRULE field '{key}' for CRON. Allowed: FREQ,EXPR");
        }
    }
    let expr = parts
        .get("EXPR")
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| anyhow::anyhow!("CRON schedules require EXPR"))?;
    ParsedCronExpr::parse(&expr)?;
    Ok(AutomationSchedule::Cron { expr })
}

fn parse_once_at(raw: &str) -> Result<DateTime<Utc>> {
    let trimmed = raw.trim();
    if let Ok(at) = DateTime::parse_from_rfc3339(trimmed) {
        return Ok(at.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%dT%H:%M"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(trimmed, format) {
            return resolve_local_datetime(&Local, naive)
                .map(|value| value.with_timezone(&Utc))
                .ok_or_else(|| anyhow::anyhow!("ONCE local time does not exist: {trimmed}"));
        }
    }
    bail!("Failed to parse ONCE AT '{trimmed}'. Use local YYYY-MM-DDTHH:MM[:SS] or RFC3339")
}

#[derive(Debug, Clone)]
struct ParsedCronExpr {
    minute: CronField,
    hour: CronField,
    day_of_month: CronField,
    month: CronField,
    day_of_week: CronField,
}

impl ParsedCronExpr {
    fn parse(expr: &str) -> Result<Self> {
        let fields: Vec<&str> = expr.split_whitespace().collect();
        if fields.len() != 5 {
            bail!(
                "CRON EXPR must have exactly 5 fields: minute hour day-of-month month day-of-week"
            );
        }
        let parsed = Self {
            minute: CronField::parse(fields[0], 0, 59, CronNameMap::none(), "minute")?,
            hour: CronField::parse(fields[1], 0, 23, CronNameMap::none(), "hour")?,
            day_of_month: CronField::parse(fields[2], 1, 31, CronNameMap::none(), "day-of-month")?,
            month: CronField::parse(fields[3], 1, 12, CronNameMap::month(), "month")?,
            day_of_week: CronField::parse(fields[4], 0, 7, CronNameMap::weekday(), "day-of-week")?
                .normalized_day_of_week(),
        };
        parsed.validate_date_space()?;
        Ok(parsed)
    }

    fn matches(&self, candidate: NaiveDateTime) -> bool {
        if !self.minute.contains(candidate.minute())
            || !self.hour.contains(candidate.hour())
            || !self.month.contains(candidate.month())
        {
            return false;
        }

        let day_of_month = self.day_of_month.contains(candidate.day());
        let weekday = self
            .day_of_week
            .contains(weekday_to_cron(candidate.weekday()));
        if self.day_of_month.is_wildcard && self.day_of_week.is_wildcard {
            true
        } else if self.day_of_month.is_wildcard {
            weekday
        } else if self.day_of_week.is_wildcard {
            day_of_month
        } else {
            day_of_month || weekday
        }
    }

    fn validate_date_space(&self) -> Result<()> {
        if self.day_of_month.is_wildcard {
            return Ok(());
        }
        let months = self.month.values();
        let days = self.day_of_month.values();
        let valid = months.iter().copied().any(|month| {
            let common = days_in_month(2025, month);
            let leap = days_in_month(2024, month);
            days.iter().copied().any(|day| day <= common || day <= leap)
        });
        if valid {
            Ok(())
        } else {
            bail!("CRON EXPR day-of-month/month combination can never occur")
        }
    }
}

#[derive(Debug, Clone)]
struct CronField {
    values: Vec<u32>,
    is_wildcard: bool,
}

impl CronField {
    fn parse(raw: &str, min: u32, max: u32, names: CronNameMap, field_name: &str) -> Result<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("CRON {field_name} field must not be empty");
        }
        let mut values = Vec::new();
        let is_wildcard = trimmed == "*";
        for part in trimmed.split(',') {
            let part = part.trim();
            if part.is_empty() {
                bail!("CRON {field_name} field contains an empty list item");
            }
            let (base, step) = if let Some((base, step)) = part.split_once('/') {
                let step = step
                    .trim()
                    .parse::<u32>()
                    .with_context(|| format!("Failed to parse CRON {field_name} step"))?;
                if step == 0 {
                    bail!("CRON {field_name} step must be >= 1");
                }
                (base.trim(), step)
            } else {
                (part, 1)
            };

            let range = if base == "*" {
                (min, max)
            } else if let Some((start, end)) = base.split_once('-') {
                let start = parse_cron_atom(start.trim(), min, max, names, field_name)?;
                let end = parse_cron_atom(end.trim(), min, max, names, field_name)?;
                if start > end {
                    bail!("CRON {field_name} range start must be <= end");
                }
                (start, end)
            } else {
                let start = parse_cron_atom(base, min, max, names, field_name)?;
                if part.contains('/') {
                    (start, max)
                } else {
                    (start, start)
                }
            };

            let mut current = range.0;
            while current <= range.1 {
                if !values.contains(&current) {
                    values.push(current);
                }
                let Some(next) = current.checked_add(step) else {
                    break;
                };
                if next <= current {
                    break;
                }
                current = next;
            }
        }
        values.sort_unstable();
        Ok(Self {
            values,
            is_wildcard,
        })
    }

    fn normalized_day_of_week(mut self) -> Self {
        for value in &mut self.values {
            if *value == 7 {
                *value = 0;
            }
        }
        self.values.sort_unstable();
        self.values.dedup();
        self
    }

    fn contains(&self, value: u32) -> bool {
        self.values.binary_search(&value).is_ok()
    }

    fn values(&self) -> &[u32] {
        &self.values
    }
}

#[derive(Debug, Clone, Copy)]
struct CronNameMap(&'static [(&'static str, u32)]);

impl CronNameMap {
    const fn none() -> Self {
        Self(&[])
    }

    const fn month() -> Self {
        Self(&[
            ("JAN", 1),
            ("FEB", 2),
            ("MAR", 3),
            ("APR", 4),
            ("MAY", 5),
            ("JUN", 6),
            ("JUL", 7),
            ("AUG", 8),
            ("SEP", 9),
            ("OCT", 10),
            ("NOV", 11),
            ("DEC", 12),
        ])
    }

    const fn weekday() -> Self {
        Self(&[
            ("SUN", 0),
            ("MON", 1),
            ("TUE", 2),
            ("WED", 3),
            ("THU", 4),
            ("FRI", 5),
            ("SAT", 6),
        ])
    }

    fn lookup(self, token: &str) -> Option<u32> {
        let needle = token.trim().to_ascii_uppercase();
        self.0
            .iter()
            .find_map(|(name, value)| (*name == needle).then_some(*value))
    }
}

fn parse_cron_atom(
    raw: &str,
    min: u32,
    max: u32,
    names: CronNameMap,
    field_name: &str,
) -> Result<u32> {
    let value = names
        .lookup(raw)
        .or_else(|| raw.parse::<u32>().ok())
        .ok_or_else(|| anyhow::anyhow!("Invalid CRON {field_name} value '{raw}'"))?;
    if !(min..=max).contains(&value) {
        bail!("CRON {field_name} value {value} is out of range {min}-{max}");
    }
    Ok(value)
}

fn weekday_to_cron(day: Weekday) -> u32 {
    match day {
        Weekday::Sun => 0,
        Weekday::Mon => 1,
        Weekday::Tue => 2,
        Weekday::Wed => 3,
        Weekday::Thu => 4,
        Weekday::Fri => 5,
        Weekday::Sat => 6,
    }
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            let leap = (year % 4 == 0 && year % 100 != 0) || year % 400 == 0;
            if leap { 29 } else { 28 }
        }
        _ => 0,
    }
}

type SchedulerWork = (
    Vec<(AutomationRecord, AutomationRunRecord)>,
    Vec<AutomationRunRecord>,
);

#[derive(Debug, Clone)]
pub struct AutomationManager {
    automations_dir: PathBuf,
    runs_dir: PathBuf,
    triggers_dir: PathBuf,
    archive_dir: PathBuf,
    mutation_lock_path: PathBuf,
}

impl AutomationManager {
    pub fn open(root: PathBuf) -> Result<Self> {
        let automations_dir = root.join("automations");
        let runs_dir = root.join("runs");
        let triggers_dir = root.join("triggers");
        let archive_dir = root.join("archive");
        fs::create_dir_all(&automations_dir)
            .with_context(|| format!("Failed to create {}", automations_dir.display()))?;
        fs::create_dir_all(&runs_dir)
            .with_context(|| format!("Failed to create {}", runs_dir.display()))?;
        fs::create_dir_all(&triggers_dir)
            .with_context(|| format!("Failed to create {}", triggers_dir.display()))?;
        fs::create_dir_all(&archive_dir)
            .with_context(|| format!("Failed to create {}", archive_dir.display()))?;
        Ok(Self {
            automations_dir,
            runs_dir,
            triggers_dir,
            archive_dir,
            mutation_lock_path: root.join(".mutation.lock"),
        })
    }

    pub fn default_location() -> Result<Self> {
        Self::open(default_automations_dir())
    }

    fn mutation_lock(&self) -> Result<fd_lock::RwLock<fs::File>> {
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&self.mutation_lock_path)
            .with_context(|| {
                format!(
                    "Failed to open automation mutation lock {}",
                    self.mutation_lock_path.display()
                )
            })?;
        Ok(fd_lock::RwLock::new(file))
    }

    fn acquire_mutation_lock<'a>(
        &self,
        lock: &'a mut fd_lock::RwLock<fs::File>,
    ) -> Result<fd_lock::RwLockWriteGuard<'a, fs::File>> {
        lock.write().with_context(|| {
            format!(
                "Failed to acquire automation mutation lock {}",
                self.mutation_lock_path.display()
            )
        })
    }

    fn with_mutation_lock<T>(&self, operation: impl FnOnce() -> Result<T>) -> Result<T> {
        let mut lock = self.mutation_lock()?;
        let _guard = self.acquire_mutation_lock(&mut lock)?;
        operation()
    }

    fn automation_path(&self, id: &str) -> Result<PathBuf> {
        ensure_safe_storage_id("automation id", id)?;
        Ok(self.automations_dir.join(format!("{id}.json")))
    }

    fn runs_dir_for(&self, automation_id: &str) -> Result<PathBuf> {
        ensure_safe_storage_id("automation id", automation_id)?;
        Ok(self.runs_dir.join(automation_id))
    }

    fn trigger_path(&self, trigger_id: &str) -> Result<PathBuf> {
        ensure_safe_storage_id("trigger id", trigger_id)?;
        Ok(self.triggers_dir.join(format!("{trigger_id}.json")))
    }

    /// Current run file name: `{sortable-created-at}-{run_id}.json`. The
    /// fixed-width timestamp prefix makes directory listings sort
    /// chronologically without reading file contents (see [`Self::list_runs`]).
    fn run_path(&self, run: &AutomationRunRecord) -> Result<PathBuf> {
        ensure_safe_storage_id("run id", &run.id)?;
        Ok(self.runs_dir_for(&run.automation_id)?.join(format!(
            "{}-{}.json",
            run_file_stamp(run.created_at),
            run.id
        )))
    }

    /// Pre-sortable-name run file: `{run_id}.json` (run ids are UUIDs, so
    /// these carry no ordering hint and must be read to learn `created_at`).
    fn legacy_run_path(&self, automation_id: &str, run_id: &str) -> Result<PathBuf> {
        ensure_safe_storage_id("run id", run_id)?;
        Ok(self
            .runs_dir_for(automation_id)?
            .join(format!("{run_id}.json")))
    }

    /// Terminal-run archive for one automation. Lives beside — never inside —
    /// the live `runs/` tree so `list_runs` and scheduler scans cannot see it.
    fn archive_dir_for(&self, automation_id: &str) -> Result<PathBuf> {
        ensure_safe_storage_id("automation id", automation_id)?;
        Ok(self.archive_dir.join(automation_id))
    }

    /// Archived run file name: the same sortable `{stamp}-{run_id}.json` shape
    /// as live runs, so legacy-named runs are normalized when archived.
    fn archive_run_path(&self, run: &AutomationRunRecord) -> Result<PathBuf> {
        ensure_safe_storage_id("run id", &run.id)?;
        Ok(self.archive_dir_for(&run.automation_id)?.join(format!(
            "{}-{}.json",
            run_file_stamp(run.created_at),
            run.id
        )))
    }

    pub fn create_automation(&self, req: CreateAutomationRequest) -> Result<AutomationRecord> {
        validate_name_and_prompt(&req.name, &req.prompt)?;
        let schedule = AutomationSchedule::parse_rrule(&req.rrule)?;
        let now = Utc::now();
        let status = req.status.unwrap_or(AutomationStatus::Active);
        let next_run_at = if matches!(status, AutomationStatus::Active) {
            Some(schedule.next_after_with_anchor(now, now)?)
        } else {
            None
        };

        let record = AutomationRecord {
            schema_version: CURRENT_AUTOMATION_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            name: req.name.trim().to_string(),
            prompt: req.prompt.trim().to_string(),
            rrule: req.rrule.trim().to_ascii_uppercase(),
            cwds: req.cwds,
            model: normalize_optional_string(req.model),
            model_provider: normalize_optional_string(req.model_provider),
            model_provider_id: normalize_optional_string(req.model_provider_id),
            mode: normalize_optional_string(req.mode),
            allow_shell: req.allow_shell,
            trust_mode: req.trust_mode,
            auto_approve: req.auto_approve,
            delivery_mode: req.delivery_mode,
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
        Ok(record)
    }

    pub fn save_automation(&self, record: &AutomationRecord) -> Result<()> {
        self.with_mutation_lock(|| self.write_automation(record))
    }

    // Already protected by the same transaction as admission and deletion.
    fn write_automation(&self, record: &AutomationRecord) -> Result<()> {
        if record.model_provider.is_some() || record.model_provider_id.is_some() {
            if record
                .model
                .as_deref()
                .is_none_or(|model| model.trim().is_empty())
            {
                bail!("A pinned automation provider requires an explicit model");
            }
            let mut record = record.clone();
            record.schema_version = record.schema_version.max(CURRENT_AUTOMATION_SCHEMA_VERSION);
            return write_json_atomic(&self.automation_path(&record.id)?, &record);
        }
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
            let record: AutomationRecord = serde_json::from_str(&raw)
                .with_context(|| format!("Failed to parse {}", path.display()))?;
            if record.schema_version > CURRENT_AUTOMATION_SCHEMA_VERSION {
                bail!(
                    "Automation schema v{} is newer than supported v{}",
                    record.schema_version,
                    CURRENT_AUTOMATION_SCHEMA_VERSION
                );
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
        // Serialize the whole read-modify-write on the same file transaction
        // every other definition writer uses. The scheduler's run-now
        // completion holds this lock across its enqueue await and then
        // rewrites the whole record; pause/resume previously serialized only
        // on the shared manager mutex, so a pause landing inside the
        // completion's read-to-write window was acknowledged and then
        // silently overwritten back to Active (review 6255017535, P2-2).
        self.with_mutation_lock(|| {
            let mut existing = self.get_automation(id)?;
            let schedule_changed = req.rrule.is_some() || req.status.is_some();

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
            }
            if let Some(cwds) = req.cwds {
                existing.cwds = cwds;
            }
            if let Some(model) = req.model {
                existing.model = normalize_optional_string(Some(model));
            }
            if let Some(provider) = req.model_provider {
                existing.model_provider = normalize_optional_string(Some(provider));
            }
            if let Some(provider_id) = req.model_provider_id {
                existing.model_provider_id = normalize_optional_string(Some(provider_id));
            }
            if let Some(mode) = req.mode {
                existing.mode = normalize_optional_string(Some(mode));
            }
            if let Some(allow_shell) = req.allow_shell {
                existing.allow_shell = Some(allow_shell);
            }
            if let Some(trust_mode) = req.trust_mode {
                existing.trust_mode = Some(trust_mode);
            }
            if let Some(auto_approve) = req.auto_approve {
                existing.auto_approve = Some(auto_approve);
            }
            if let Some(delivery_mode) = req.delivery_mode {
                existing.delivery_mode = Some(delivery_mode);
            }
            if let Some(status) = req.status {
                existing.status = status;
            }
            // Evaluate the final status once: editing a schedule and pausing it is
            // one atomic update, and must not first schedule an active run.
            if schedule_changed {
                if matches!(existing.status, AutomationStatus::Paused) {
                    existing.next_run_at = None;
                } else {
                    let schedule = AutomationSchedule::parse_rrule(&existing.rrule)?;
                    existing.next_run_at =
                        Some(schedule.next_after_with_anchor(Utc::now(), existing.created_at)?);
                }
            }

            if existing.model_provider.is_some() || existing.model_provider_id.is_some() {
                existing.schema_version = CURRENT_AUTOMATION_SCHEMA_VERSION;
            }

            existing.updated_at = Utc::now();
            self.write_automation(&existing)?;
            Ok(existing)
        })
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

    /// Delete an automation, keeping its terminal run history. Terminal runs
    /// (completed, failed, canceled) are archived under
    /// `<root>/archive/<id>/` — bounded to the most recent
    /// [`ARCHIVE_RETAINED_TERMINAL_RUNS`] per automation — before the live
    /// paths are removed. The archive root itself is never compacted: every
    /// deleted automation keeps one capped directory.
    ///
    /// Deleting is refused while any run is queued or running, mirroring
    /// [`Self::delete_terminal_run`]. Both manual and scheduled execution
    /// persist the queued record before awaiting the task manager, so the
    /// in-flight enqueue window is visible to this check.
    ///
    /// As with every read of run files, a corrupt or newer-schema file in the
    /// live runs or the archive fails the delete until it is resolved
    /// externally. Reconciliation settles queued/running records whose task is
    /// absent so they no longer block deletion forever.
    pub fn delete_automation(&self, id: &str) -> Result<AutomationRecord> {
        self.with_mutation_lock(|| self.delete_automation_locked(id))
    }

    fn delete_automation_locked(&self, id: &str) -> Result<AutomationRecord> {
        let existing = self.get_automation(id)?;
        let runs = self.list_runs(id, None)?;
        if let Some(active) = runs.iter().find(|run| {
            matches!(
                run.status,
                AutomationRunStatus::Queued | AutomationRunStatus::Running
            )
        }) {
            bail!(
                "Refusing to delete automation {id}: run {} is still active",
                active.id
            );
        }

        // Archive before removing the live paths: `write_json_atomic` lands
        // each record in the archive first (rename-atomic, not fsynced), so a
        // process crash mid-delete leaves the history intact. The live tree
        // is removed before the definition so a cleanup error remains
        // retryable; if the process stops between those removals, archive
        // reads recognize the missing live runs directory and remain available.
        // Only the retained slice is written; the retention sweep below still
        // bounds any leftovers from an interrupted earlier attempt.
        let mut terminal: Vec<AutomationRunRecord> = runs
            .into_iter()
            .filter(|run| {
                matches!(
                    run.status,
                    AutomationRunStatus::Completed
                        | AutomationRunStatus::Failed
                        | AutomationRunStatus::Canceled
                )
            })
            .collect();
        terminal.sort_by_key(|run| std::cmp::Reverse(run.ended_at.unwrap_or(run.created_at)));
        for run in terminal.iter().take(ARCHIVE_RETAINED_TERMINAL_RUNS) {
            write_json_atomic(&self.archive_run_path(run)?, run)?;
        }
        self.enforce_archive_retention(id)?;

        let runs_dir = self.runs_dir_for(id)?;
        match fs::remove_dir_all(&runs_dir) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).with_context(|| {
                    format!("Failed to delete automation runs {}", runs_dir.display())
                });
            }
        }

        let path = self.automation_path(id)?;
        fs::remove_file(&path)
            .with_context(|| format!("Failed to delete automation {}", path.display()))?;

        Ok(existing)
    }

    /// Terminal runs archived for a deleted automation (see
    /// [`Self::delete_automation`]), newest-first by `ended_at` (falling back
    /// to `created_at`).
    ///
    /// An ordinary live automation reports an empty archive. Once deletion
    /// has removed the live runs directory, however, the archive is served
    /// even if removing the definition subsequently failed or the process
    /// crashed; this makes both state reads and delete retries useful. The
    /// mutation lock prevents readers from observing the intermediate archive
    /// writes. Definition and runs-directory checks distinguish confirmed
    /// absence from metadata failures instead of using [`Path::exists`].
    pub fn list_archived_runs(&self, automation_id: &str) -> Result<Vec<AutomationRunRecord>> {
        self.with_mutation_lock(|| {
            match fs::metadata(self.automation_path(automation_id)?) {
                Ok(_) => match fs::metadata(self.runs_dir_for(automation_id)?) {
                    Ok(_) => return Ok(Vec::new()),
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                    Err(err) => {
                        return Err(err).with_context(|| {
                            format!(
                                "Failed to check live runs for archive of automation {automation_id}"
                            )
                        });
                    }
                },
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!(
                            "Failed to check live definition for archive of automation {automation_id}"
                        )
                    });
                }
            }
            Ok(self
                .read_archive_entries(automation_id)?
                .into_iter()
                .map(|(_, run)| run)
                .collect())
        })
    }

    /// Archived runs paired with their file paths, newest-first by `ended_at`
    /// (falling back to `created_at`). An archive that cannot be stat'ed
    /// fails the read: an empty history is reported only for an empty
    /// archive or one confirmed absent, never for one that may exist but is
    /// unreadable.
    fn read_archive_entries(
        &self,
        automation_id: &str,
    ) -> Result<Vec<(PathBuf, AutomationRunRecord)>> {
        let dir = self.archive_dir_for(automation_id)?;
        match fs::metadata(&dir) {
            // Present: read the entries below.
            Ok(_) => {}
            // Confirmed absent: there is no archive yet.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            // Indeterminate: refuse to report an empty history for an
            // archive that may exist but cannot be stat'ed.
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to check archive at {}", dir.display()));
            }
        }
        let mut entries = Vec::new();
        for entry in
            fs::read_dir(&dir).with_context(|| format!("Failed to read {}", dir.display()))?
        {
            let path = entry?.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            let run = read_run_file(&path)?;
            entries.push((path, run));
        }
        entries.sort_by_key(|(_, run)| std::cmp::Reverse(run.ended_at.unwrap_or(run.created_at)));
        Ok(entries)
    }

    /// Drop archived terminal runs beyond the per-automation retention budget,
    /// keeping the most recent [`ARCHIVE_RETAINED_TERMINAL_RUNS`].
    fn enforce_archive_retention(&self, automation_id: &str) -> Result<()> {
        let entries = self.read_archive_entries(automation_id)?;
        for (path, _) in entries.into_iter().skip(ARCHIVE_RETAINED_TERMINAL_RUNS) {
            fs::remove_file(&path)
                .with_context(|| format!("Failed to delete archived run {}", path.display()))?;
        }
        Ok(())
    }

    /// Live run history for one automation, newest-first by `created_at`. A
    /// runs directory that cannot be stat'ed fails the read: an empty
    /// history is reported only for a confirmed-absent or genuinely empty
    /// directory, so callers — notably [`Self::delete_automation`]'s active
    /// run check and archive step — never proceed on a storage failure.
    pub fn list_runs(
        &self,
        automation_id: &str,
        limit: Option<usize>,
    ) -> Result<Vec<AutomationRunRecord>> {
        let dir = self.runs_dir_for(automation_id)?;
        match fs::metadata(&dir) {
            // Present: read the entries below.
            Ok(_) => {}
            // Confirmed absent: no run history yet.
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            // Indeterminate: refuse to treat unreadable live history as
            // empty.
            Err(err) => {
                return Err(err)
                    .with_context(|| format!("Failed to check runs at {}", dir.display()));
            }
        }

        // Split the listing into sortable-name files (newest-first by file
        // name alone, so reads stop after the newest `limit`) and legacy
        // `{uuid}.json` files, which must all be read to learn `created_at`.
        let mut sortable = Vec::new();
        let mut legacy = Vec::new();
        for entry in
            fs::read_dir(&dir).with_context(|| format!("Failed to read {}", dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            if path
                .file_stem()
                .and_then(|stem| stem.to_str())
                .is_some_and(has_sortable_run_stem)
            {
                sortable.push(path);
            } else {
                legacy.push(path);
            }
        }

        sortable.sort_by(|a, b| b.file_name().cmp(&a.file_name()));
        if let Some(limit) = limit {
            // Any sortable file dropped here is older than the `limit` newest
            // sortable files, so it can never make the merged top `limit`.
            sortable.truncate(limit);
        }

        let mut out = Vec::new();
        for path in sortable.into_iter().chain(legacy) {
            out.push(read_run_file(&path)?);
        }

        out.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        // A crash between the sortable-name write and the legacy-file removal
        // in `save_run` can leave one run under both names; keep the sortable
        // copy (chained first above, so it survives the stable sort).
        out.dedup_by(|a, b| a.id == b.id);
        if let Some(limit) = limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    /// Re-read specific runs by id without a full history pass. Run file
    /// names end in `-{run_id}.json` (or are legacy `{run_id}.json`), so a
    /// directory listing locates them and only those files are read. Used
    /// by the activity-band scan to keep watching runs this session saw go
    /// live even after newer runs push them past the newest-run window.
    pub fn get_runs_by_ids(
        &self,
        automation_id: &str,
        run_ids: &std::collections::BTreeSet<String>,
    ) -> Result<Vec<AutomationRunRecord>> {
        if run_ids.is_empty() {
            return Ok(Vec::new());
        }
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
            if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                continue;
            };
            let matches = run_ids
                .iter()
                .any(|id| stem == id.as_str() || stem.ends_with(&format!("-{id}")));
            if matches {
                out.push(read_run_file(&path)?);
            }
        }
        Ok(out)
    }

    /// Return terminal runs exceeding the per-automation retention budget.
    pub fn terminal_run_prune_candidates(
        &self,
        retain_terminal: usize,
    ) -> Result<Vec<AutomationRunRecord>> {
        let mut candidates = Vec::new();
        for automation in self.list_automations()? {
            let mut terminal = self
                .list_runs(&automation.id, None)?
                .into_iter()
                .filter(|run| {
                    matches!(
                        run.status,
                        AutomationRunStatus::Completed
                            | AutomationRunStatus::Failed
                            | AutomationRunStatus::Canceled
                    )
                })
                .collect::<Vec<_>>();
            terminal.sort_by_key(|run| std::cmp::Reverse(run.ended_at.unwrap_or(run.created_at)));
            candidates.extend(terminal.into_iter().skip(retain_terminal));
        }
        candidates.sort_by_key(|run| run.ended_at.unwrap_or(run.created_at));
        Ok(candidates)
    }

    /// Delete one terminal run and its execution task after the host removes
    /// the corresponding conversation.
    pub async fn delete_terminal_run(
        &self,
        expected: &AutomationRunRecord,
        task_manager: &SharedTaskManager,
    ) -> Result<bool> {
        let sortable_path = self.run_path(expected)?;
        let legacy_path = self.legacy_run_path(&expected.automation_id, &expected.id)?;
        let active_path = if sortable_path.exists() {
            &sortable_path
        } else if legacy_path.exists() {
            &legacy_path
        } else {
            return Ok(false);
        };
        let current = read_run_file(active_path)?;
        if current.automation_id != expected.automation_id || current.id != expected.id {
            bail!("Automation run changed identity before retention cleanup");
        }
        if matches!(
            current.status,
            AutomationRunStatus::Queued | AutomationRunStatus::Running
        ) {
            bail!("Refusing to delete active automation run {}", current.id);
        }
        if let Some(task_id) = current.task_id.as_deref() {
            task_manager.delete_terminal_task(task_id).await?;
        }
        self.delete_run(&current)?;
        Ok(true)
    }

    fn save_run(&self, run: &AutomationRunRecord) -> Result<()> {
        let dir = self.runs_dir_for(&run.automation_id)?;
        fs::create_dir_all(&dir).with_context(|| format!("Failed to create {}", dir.display()))?;
        let path = self.run_path(run)?;
        write_json_atomic(&path, run)?;
        // Rewrites of a legacy-named run migrate it to the sortable name; drop
        // the old file so the run never exists twice.
        let legacy = self.legacy_run_path(&run.automation_id, &run.id)?;
        if legacy != path && legacy.exists() {
            fs::remove_file(&legacy)
                .with_context(|| format!("Failed to remove legacy run {}", legacy.display()))?;
        }
        Ok(())
    }

    fn save_run_while_live(&self, run: &AutomationRunRecord) -> Result<bool> {
        let definition = self.automation_path(&run.automation_id)?;
        match fs::metadata(&definition) {
            Ok(_) => {
                self.save_run(run)?;
                Ok(true)
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| {
                format!("Failed to check live definition {}", definition.display())
            }),
        }
    }

    fn save_reconciled_run_locked(&self, run: &AutomationRunRecord) -> Result<()> {
        if !self.save_run_while_live(run)? {
            return Ok(());
        }
        if matches!(
            run.status,
            AutomationRunStatus::Completed
                | AutomationRunStatus::Failed
                | AutomationRunStatus::Canceled
        ) && let Ok(mut automation) = self.get_automation(&run.automation_id)
        {
            automation.last_run_at = run.ended_at.or(Some(Utc::now()));
            automation.updated_at = Utc::now();
            self.write_automation(&automation)?;
        }
        Ok(())
    }

    fn save_reconciled_run(&self, run: &AutomationRunRecord) -> Result<()> {
        self.with_mutation_lock(|| self.save_reconciled_run_locked(run))
    }

    fn delete_run(&self, run: &AutomationRunRecord) -> Result<()> {
        let sortable = self.run_path(run)?;
        if sortable.exists() {
            fs::remove_file(&sortable)
                .with_context(|| format!("Failed to delete run {}", sortable.display()))?;
        }
        let legacy = self.legacy_run_path(&run.automation_id, &run.id)?;
        if legacy.exists() {
            fs::remove_file(&legacy)
                .with_context(|| format!("Failed to delete run {}", legacy.display()))?;
        }
        Ok(())
    }

    /// Sweep all automations under one lock hold: initialize/advance schedule
    /// bookkeeping and return the (automation, run) pairs that must be
    /// enqueued. `next_run_at` for returned pairs is only advanced after the
    /// run is persisted (see [`scheduler_tick_shared`]) so a crash mid-enqueue
    /// retries the slot; the run-per-slot check keeps that idempotent — with
    /// one carve-out: a persisted reservation whose task never promoted does
    /// NOT prove the slot was dispatched, so the same reservation is retried
    /// instead of advancing past it (review 6255017535, P2-1). `task_manager`
    /// supplies the durable-task check; unit-test callers pass `None` and
    /// keep the legacy every-run-blocks semantics.
    fn collect_due_runs_and_pending(
        &self,
        now: DateTime<Utc>,
        task_manager: Option<&SharedTaskManager>,
    ) -> Result<SchedulerWork> {
        let mut due = Vec::new();
        let mut pending = Vec::new();
        for mut automation in self.list_automations()? {
            let runs = match self.list_runs(&automation.id, None) {
                Ok(runs) => runs,
                Err(err) => {
                    // Fail closed for THIS automation only: an unreadable or
                    // newer-schema run file must neither look like "no active
                    // runs" (which would enqueue a duplicate over a due slot)
                    // nor abort the tick ahead of healthy due schedules —
                    // its slot stays untouched and the automation is retried
                    // on the next tick (review 6255017535, P2-3).
                    tracing::warn!(
                        automation = %automation.id,
                        error = %err,
                        "skipping automation whose run history is unreadable"
                    );
                    continue;
                }
            };
            pending.extend(
                runs.iter()
                    .filter(|run| {
                        matches!(
                            run.status,
                            AutomationRunStatus::Queued | AutomationRunStatus::Running
                        )
                    })
                    .cloned(),
            );
            if !matches!(automation.status, AutomationStatus::Active) {
                continue;
            }

            let schedule = AutomationSchedule::parse_rrule(&automation.rrule)?;
            let Some(due_at) = automation.next_run_at else {
                automation.next_run_at =
                    match schedule.next_after_with_anchor(now, automation.created_at) {
                        Ok(next) => Some(next),
                        Err(err)
                            if matches!(schedule, AutomationSchedule::Once { .. })
                                && err.to_string().contains("Once schedule has no future run") =>
                        {
                            automation.status = AutomationStatus::Paused;
                            None
                        }
                        Err(err) => return Err(err),
                    };
                automation.updated_at = now;
                self.write_automation(&automation)?;
                continue;
            };
            if due_at > now {
                continue;
            }

            let existing_for_slot = runs
                .iter()
                .any(|run| run.scheduled_for == due_at && run_proves_dispatch(run, task_manager));
            let has_active_run = runs
                .iter()
                .any(|run| run_blocks_next_slot(run, task_manager));
            let missed_recurring_slot = !matches!(&schedule, AutomationSchedule::Once { .. })
                && now.signed_duration_since(due_at)
                    > Duration::seconds(AUTOMATION_MISFIRE_GRACE_SECS);

            // Every schedule avoids duplicate and overlapping attempts. Only
            // recurring tasks skip slots missed while the scheduler was
            // offline: a one-shot has no future slot to advance to, so it must
            // remain deliverable until its single run is durably enqueued.
            if existing_for_slot || has_active_run || missed_recurring_slot {
                self.advance_automation_after_slot(&mut automation, &schedule, now, now)?;
                continue;
            }

            // A slot only reaching this point because its persisted
            // reservation never promoted (crash between `save_run` and
            // `enqueue_run_task`; startup reconciliation fails such runs)
            // retries the SAME reservation — same run id, same preallocated
            // task id — instead of minting a fresh one.
            let run = runs
                .iter()
                .find(|run| {
                    run.scheduled_for == due_at
                        && matches!(run.status, AutomationRunStatus::Queued)
                        && !run_proves_dispatch(run, task_manager)
                })
                .cloned()
                .unwrap_or_else(|| new_run_record(&automation.id, due_at, now));
            due.push((automation, run));
        }
        Ok((due, pending))
    }

    #[cfg(test)]
    fn collect_due_runs(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Vec<(AutomationRecord, AutomationRunRecord)>> {
        self.collect_due_runs_and_pending(now, None)
            .map(|(due, _)| due)
    }

    fn prepare_scheduled_run_locked(
        &self,
        automation: &AutomationRecord,
        run: &AutomationRunRecord,
        now: DateTime<Utc>,
        task_manager: Option<&SharedTaskManager>,
    ) -> Result<Option<AutomationRecord>> {
        let Ok(mut current) = self.get_automation(&automation.id) else {
            return Ok(None);
        };
        if !matches!(current.status, AutomationStatus::Active)
            || current.next_run_at != Some(run.scheduled_for)
        {
            return Ok(None);
        }
        let schedule = AutomationSchedule::parse_rrule(&current.rrule)?;
        let runs = self.list_runs(&automation.id, None)?;
        let existing_for_slot = runs.iter().any(|candidate| {
            candidate.scheduled_for == run.scheduled_for
                && run_proves_dispatch(candidate, task_manager)
        });
        let has_active_run = runs
            .iter()
            .any(|run| run_blocks_next_slot(run, task_manager));
        let missed_recurring_slot = !matches!(&schedule, AutomationSchedule::Once { .. })
            && now.signed_duration_since(run.scheduled_for)
                > Duration::seconds(AUTOMATION_MISFIRE_GRACE_SECS);
        if existing_for_slot || has_active_run || missed_recurring_slot {
            self.advance_automation_after_slot(&mut current, &schedule, run.scheduled_for, now)?;
            return Ok(None);
        }
        self.save_run(run)?;
        Ok(Some(current))
    }

    /// Persist a completed enqueue attempt and advance the schedule slot while
    /// the definition remains live. A deletion that won the mutation race must
    /// not have its removed live history recreated by the enqueue completion.
    fn finish_scheduled_run_locked(
        &self,
        run: &AutomationRunRecord,
        now: DateTime<Utc>,
    ) -> Result<()> {
        if !self.save_run_while_live(run)? {
            return Ok(());
        }
        let Ok(mut automation) = self.get_automation(&run.automation_id) else {
            return Ok(());
        };
        let schedule = AutomationSchedule::parse_rrule(&automation.rrule)?;
        if automation.status != AutomationStatus::Active
            || automation.next_run_at != Some(run.scheduled_for)
            || !matches!(
                run.status,
                AutomationRunStatus::Running | AutomationRunStatus::Completed
            )
        {
            return Ok(());
        }
        self.advance_automation_after_slot(&mut automation, &schedule, run.scheduled_for, now)
    }

    #[cfg(test)]
    fn finish_scheduled_run(&self, run: &AutomationRunRecord, now: DateTime<Utc>) -> Result<()> {
        self.with_mutation_lock(|| self.finish_scheduled_run_locked(run, now))
    }

    fn advance_automation_after_slot(
        &self,
        automation: &mut AutomationRecord,
        schedule: &AutomationSchedule,
        slot: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> Result<()> {
        automation.updated_at = now;
        automation.next_run_at = schedule.next_after_slot(slot, automation.created_at)?;
        if automation.next_run_at.is_none() {
            automation.status = AutomationStatus::Paused;
        }
        self.write_automation(automation)
    }

    /// Snapshot every active run for reconciliation outside the lock. Taskless
    /// legacy records and preallocated IDs are included so crash recovery can
    /// settle them instead of leaving scheduling and deletion blocked forever.
    /// An automation whose history is unreadable or newer-schema is skipped
    /// with a warn — same fail-closed-per-automation isolation as the tick
    /// scan (review 6255017535, P2-3): its runs stay untouched for the next
    /// reconcile instead of aborting the pass ahead of healthy automations.
    fn collect_pending_runs(&self) -> Result<Vec<AutomationRunRecord>> {
        let mut pending = Vec::new();
        for automation in self.list_automations()? {
            let runs = match self.list_runs(&automation.id, None) {
                Ok(runs) => runs,
                Err(err) => {
                    tracing::warn!(
                        automation = %automation.id,
                        error = %err,
                        "skipping automation whose run history is unreadable"
                    );
                    continue;
                }
            };
            for run in runs {
                if matches!(
                    run.status,
                    AutomationRunStatus::Queued | AutomationRunStatus::Running
                ) {
                    pending.push(run);
                }
            }
        }
        Ok(pending)
    }

    // ── Delayed-trigger storage methods ──────────────────────────────────

    /// Persist a new delayed trigger and return the record.
    pub fn create_trigger(&self, req: CreateDelayedTriggerRequest) -> Result<DelayedTriggerRecord> {
        let now = Utc::now();
        if req.fire_at <= now {
            bail!(
                "fire_at must be in the future (got {}, now is {})",
                req.fire_at.to_rfc3339(),
                now.to_rfc3339()
            );
        }
        if req.message.trim().is_empty() {
            bail!("Trigger message must not be empty");
        }
        let record = DelayedTriggerRecord {
            schema_version: CURRENT_TRIGGER_SCHEMA_VERSION,
            trigger_id: format!("trig_{}", Uuid::new_v4().simple()),
            fire_at: req.fire_at,
            message: req.message.trim().to_string(),
            workspace: req.workspace,
            owner_session_id: req.owner_session_id,
            status: DelayedTriggerStatus::Pending,
            created_at: now,
            fired_at: None,
            task_id: None,
            thread_id: None,
            error: None,
            parent_trigger_id: req.parent_trigger_id,
        };
        self.save_trigger(&record)?;
        Ok(record)
    }

    /// Load a trigger by id.
    pub fn get_trigger(&self, trigger_id: &str) -> Result<DelayedTriggerRecord> {
        let path = self.trigger_path(trigger_id)?;
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("Trigger '{trigger_id}' not found"))?;
        let record: DelayedTriggerRecord = serde_json::from_str(&raw)
            .with_context(|| format!("Failed to parse trigger '{trigger_id}'"))?;
        if record.schema_version > CURRENT_TRIGGER_SCHEMA_VERSION {
            bail!(
                "Trigger schema v{} is newer than supported v{}",
                record.schema_version,
                CURRENT_TRIGGER_SCHEMA_VERSION
            );
        }
        Ok(record)
    }

    /// Load a trigger only when it belongs to the given session.
    ///
    /// Foreign, ownerless legacy, unreadable, and absent records share the same
    /// result so trigger existence cannot be disclosed across sessions.
    pub fn get_trigger_for_owner(
        &self,
        trigger_id: &str,
        owner_session_id: &str,
    ) -> Result<DelayedTriggerRecord> {
        self.get_trigger(trigger_id)
            .ok()
            .filter(|record| record.owner_session_id.as_deref() == Some(owner_session_id))
            .ok_or_else(|| anyhow::anyhow!("Trigger '{trigger_id}' not found"))
    }

    /// Atomically persist a trigger record.
    pub fn save_trigger(&self, record: &DelayedTriggerRecord) -> Result<()> {
        let path = self.trigger_path(&record.trigger_id)?;
        write_json_atomic(&path, record)
    }

    /// List triggers, newest first.  Pass `status_filter` to restrict results.
    pub fn list_triggers(
        &self,
        status_filter: Option<DelayedTriggerStatus>,
        limit: Option<usize>,
    ) -> Result<Vec<DelayedTriggerRecord>> {
        let mut out = Vec::new();
        if !self.triggers_dir.exists() {
            return Ok(out);
        }
        for entry in fs::read_dir(&self.triggers_dir)
            .with_context(|| format!("Failed to read {}", self.triggers_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "json") {
                continue;
            }
            match fs::read_to_string(&path)
                .ok()
                .and_then(|raw| serde_json::from_str::<DelayedTriggerRecord>(&raw).ok())
            {
                Some(record) => {
                    if let Some(filter) = status_filter
                        && record.status != filter
                    {
                        continue;
                    }
                    out.push(record);
                }
                None => {
                    tracing::warn!("Skipping unreadable trigger file {}", path.display());
                }
            }
        }
        out.sort_by_key(|r| std::cmp::Reverse(r.created_at));
        if let Some(limit) = limit {
            out.truncate(limit);
        }
        Ok(out)
    }

    /// List session-owned triggers, applying ownership before sorting and limit.
    pub fn list_triggers_for_owner(
        &self,
        status_filter: Option<DelayedTriggerStatus>,
        limit: Option<usize>,
        owner_session_id: &str,
    ) -> Result<Vec<DelayedTriggerRecord>> {
        let mut records = self.list_triggers(status_filter, None)?;
        records.retain(|record| record.owner_session_id.as_deref() == Some(owner_session_id));
        if let Some(limit) = limit {
            records.truncate(limit);
        }
        Ok(records)
    }

    /// Cancel a pending trigger owned by the given session.
    pub fn cancel_trigger_for_owner(
        &self,
        trigger_id: &str,
        owner_session_id: &str,
    ) -> Result<DelayedTriggerRecord> {
        let mut record = self.get_trigger_for_owner(trigger_id, owner_session_id)?;
        if !matches!(record.status, DelayedTriggerStatus::Pending) {
            bail!(
                "Trigger '{trigger_id}' cannot be canceled (status: {:?})",
                record.status
            );
        }
        record.status = DelayedTriggerStatus::Canceled;
        self.save_trigger(&record)?;
        Ok(record)
    }

    /// Return all pending triggers whose `fire_at` is at or before `now`.
    pub fn collect_due_triggers(&self, now: DateTime<Utc>) -> Result<Vec<DelayedTriggerRecord>> {
        let pending = self.list_triggers(Some(DelayedTriggerStatus::Pending), None)?;
        Ok(pending
            .into_iter()
            .filter(|trigger| trigger.owner_session_id.is_some() && trigger.fire_at <= now)
            .collect())
    }
}

fn new_run_record(
    automation_id: &str,
    scheduled_for: DateTime<Utc>,
    created_at: DateTime<Utc>,
) -> AutomationRunRecord {
    AutomationRunRecord {
        schema_version: CURRENT_RUN_SCHEMA_VERSION,
        id: Uuid::new_v4().to_string(),
        automation_id: automation_id.to_string(),
        scheduled_for,
        status: AutomationRunStatus::Queued,
        created_at,
        started_at: None,
        ended_at: None,
        task_id: Some(TaskManager::new_task_id()),
        thread_id: None,
        turn_id: None,
        error: None,
    }
}

/// Whether a persisted run proves its slot was dispatched. Only a durable
/// task record does: the scheduler persists the reservation (Queued,
/// preallocated id) *before* promoting the task, so a crash between those
/// writes leaves a run whose task never existed — startup reconciliation
/// fails it, and counting it as dispatch proof would let the first tick
/// advance a one-shot past its only slot (review 6255017535, P2-1). A
/// taskless legacy record was never dispatched either. Without a task
/// manager (unit-test harnesses) every run counts as dispatched — including
/// taskless legacy fixtures — keeping the legacy any-run-blocks semantics;
/// a task-existence check that itself errors is treated as dispatched
/// rather than retrying blind.
fn run_proves_dispatch(
    run: &AutomationRunRecord,
    task_manager: Option<&SharedTaskManager>,
) -> bool {
    match task_manager {
        None => true,
        Some(task_manager) => {
            let Some(task_id) = run.task_id.as_deref() else {
                return false;
            };
            task_manager.durable_task_exists(task_id).unwrap_or(true)
        }
    }
}

fn run_blocks_next_slot(run: &AutomationRunRecord, tasks: Option<&SharedTaskManager>) -> bool {
    matches!(
        run.status,
        AutomationRunStatus::Queued | AutomationRunStatus::Running
    ) && run_proves_dispatch(run, tasks)
        && !tasks
            .zip(run.task_id.as_deref())
            .is_some_and(|(tasks, id)| tasks.automation_task_finished(id, &run.automation_id))
}

/// Enqueue the automation's durable task, folding the outcome into `run`.
/// Free function (no `AutomationManager` receiver) so callers can await
/// task-manager latency without holding the shared manager mutex.
async fn enqueue_run_task(
    automation: &AutomationRecord,
    run: &mut AutomationRunRecord,
    task_manager: &SharedTaskManager,
) {
    let workspace = automation.cwds.first().cloned();
    if let Some(path) = workspace.as_ref().filter(|path| !path.is_absolute()) {
        tracing::warn!(
            automation = %automation.id,
            workspace = %path.display(),
            "refusing persisted relative automation workspace"
        );
        run.status = AutomationRunStatus::Failed;
        run.ended_at = Some(Utc::now());
        run.error = Some(format!(
            "Invalid persisted automation workspace `{}`: workspace must be an absolute path",
            path.display()
        ));
        return;
    }

    let new_task = NewTaskRequest {
        prompt: automation.prompt.clone(),
        model: automation.model.clone(),
        model_provider: automation.model_provider.clone(),
        model_provider_id: automation.model_provider_id.clone(),
        workspace,
        mode: Some(automation.task_mode()),
        allow_shell: Some(automation.task_allow_shell()),
        trust_mode: Some(automation.task_trust_mode()),
        auto_approve: Some(automation.task_auto_approve()),
        owner_session_id: None,
    };

    let task_id = run
        .task_id
        .get_or_insert_with(TaskManager::new_task_id)
        .clone();
    match task_manager
        .add_task_with_id_and_conversation_key(new_task, task_id, Some(automation.id.clone()))
        .await
    {
        Ok(task) => {
            run.status = AutomationRunStatus::Running;
            run.started_at = Some(Utc::now());
            run.task_id = Some(task.id.clone());
            run.thread_id = task.thread_id.clone();
            run.turn_id = task.turn_id.clone();
            run.error = None;
        }
        Err(err) => {
            run.status = AutomationRunStatus::Failed;
            run.ended_at = Some(Utc::now());
            run.error = Some(format!("Failed to enqueue task: {err}"));
        }
    }
}

/// Run an automation immediately. The shared manager mutex is never held
/// across the task-manager await, so listing/pausing/resuming stay responsive;
/// an independent manager holds only the fd transaction guard through enqueue.
pub async fn run_now_shared(
    automations: &SharedAutomationManager,
    automation_id: &str,
    task_manager: &SharedTaskManager,
) -> Result<AutomationRunRecord> {
    let task_manager = Arc::clone(task_manager);
    run_now_with(
        automations,
        automation_id,
        move |automation, mut run| async move {
            enqueue_run_task(&automation, &mut run, &task_manager).await;
            run
        },
    )
    .await
}

/// Lock-phased core of [`run_now_shared`], generic over the enqueue await so
/// tests can stub task-manager latency. The independent manager owns the file
/// transaction without retaining the shared Tokio mutex across the await.
async fn run_now_with<F, Fut>(
    automations: &SharedAutomationManager,
    automation_id: &str,
    enqueue: F,
) -> Result<AutomationRunRecord>
where
    F: FnOnce(AutomationRecord, AutomationRunRecord) -> Fut,
    Fut: Future<Output = AutomationRunRecord>,
{
    let (manager, mut mutation_lock) = {
        let manager = automations.lock().await;
        let mutation_lock = manager.mutation_lock()?;
        (manager.clone(), mutation_lock)
    };
    let _mutation_guard = manager.acquire_mutation_lock(&mut mutation_lock)?;

    let automation = manager.get_automation(automation_id)?;
    let now = Utc::now();
    let run = new_run_record(&automation.id, now, now);
    manager.save_run(&run)?;

    let run = enqueue(automation, run).await;

    if manager.save_run_while_live(&run)?
        && let Ok(mut automation) = manager.get_automation(automation_id)
    {
        automation.updated_at = Utc::now();
        if matches!(
            run.status,
            AutomationRunStatus::Completed
                | AutomationRunStatus::Failed
                | AutomationRunStatus::Canceled
        ) {
            automation.last_run_at = run.ended_at.or(Some(Utc::now()));
        }
        manager.write_automation(&automation)?;
    }

    Ok(run)
}

/// Reconcile published reservations without creating tasks. An embedding
/// host can restore its timer projection before admitting any new work.
pub async fn recover_scheduled_enqueue_receipts(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
) -> Result<()> {
    let mut published = Vec::new();
    for run in automations.lock().await.collect_pending_runs()? {
        let Some(id) = run.task_id.as_deref() else {
            continue;
        };
        if task_manager.durable_task_exists(id)? {
            published.push(run);
        }
    }
    reconcile_pending_runs_shared(automations, task_manager, published).await
}

async fn scheduler_tick_shared(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
) -> Result<Vec<AutomationRunRecord>> {
    let now = Utc::now();
    let (due_runs, pending) = {
        let manager = automations.lock().await;
        manager
            .with_mutation_lock(|| manager.collect_due_runs_and_pending(now, Some(task_manager)))?
    };

    for (automation, mut run) in due_runs {
        let (manager, mut mutation_lock) = {
            let manager = automations.lock().await;
            let mutation_lock = manager.mutation_lock()?;
            (manager.clone(), mutation_lock)
        };
        let _mutation_guard = manager.acquire_mutation_lock(&mut mutation_lock)?;
        let Some(automation) =
            manager.prepare_scheduled_run_locked(&automation, &run, now, Some(task_manager))?
        else {
            continue;
        };

        enqueue_run_task(&automation, &mut run, task_manager).await;
        manager.finish_scheduled_run_locked(&run, now)?;
    }

    Ok(pending)
}

/// Enqueue a fired delayed trigger as a durable task and persist the updated
/// trigger record.  The manager mutex is never held across the task-manager
/// await.
async fn fire_due_triggers_shared(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
) -> Result<()> {
    let now = Utc::now();

    // Phase 1: collect due triggers under the lock.
    let due_triggers = {
        let manager = automations.lock().await;
        manager.collect_due_triggers(now)?
    };

    for mut trigger in due_triggers {
        // Phase 2: enqueue without holding the lock. A pre-upgrade record
        // carrying a relative workspace is refused instead of re-resolved
        // against the process cwd.
        let workspace = trigger.workspace.clone();
        if let Some(path) = workspace.as_ref().filter(|path| !path.is_absolute()) {
            tracing::warn!(
                trigger = %trigger.trigger_id,
                workspace = %path.display(),
                "refusing persisted relative delayed-trigger workspace"
            );
            trigger.status = DelayedTriggerStatus::Failed;
            trigger.fired_at = Some(Utc::now());
            trigger.error = Some(format!(
                "Invalid persisted workspace `{}`: workspace must be an absolute path",
                path.display()
            ));
            let manager = automations.lock().await;
            manager.save_trigger(&trigger)?;
            continue;
        }
        let new_task = NewTaskRequest {
            prompt: trigger.message.clone(),
            model: None,
            model_provider: None,
            model_provider_id: None,
            workspace,
            mode: Some("agent".to_string()),
            allow_shell: Some(false),
            trust_mode: Some(false),
            auto_approve: Some(false),
            owner_session_id: trigger.owner_session_id.clone(),
        };

        match task_manager.add_task(new_task).await {
            Ok(task) => {
                trigger.status = DelayedTriggerStatus::Fired;
                trigger.fired_at = Some(Utc::now());
                trigger.task_id = Some(task.id.clone());
                trigger.thread_id = task.thread_id.clone();
                trigger.error = None;
            }
            Err(err) => {
                trigger.status = DelayedTriggerStatus::Failed;
                trigger.fired_at = Some(Utc::now());
                trigger.error = Some(format!("Failed to enqueue task: {err}"));
            }
        }

        // Phase 3: persist the outcome under the lock.
        let manager = automations.lock().await;
        manager.save_trigger(&trigger)?;
    }

    Ok(())
}

/// Fold a durable task's state back into its automation run. Returns whether
/// the run changed and needs persisting.
fn apply_task_status(
    run: &mut AutomationRunRecord,
    task: &crate::task_manager::TaskRecord,
) -> bool {
    let mut changed = run.thread_id != task.thread_id || run.turn_id != task.turn_id;
    run.thread_id = task.thread_id.clone();
    run.turn_id = task.turn_id.clone();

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
    changed
}

pub async fn reconcile_run_statuses_shared(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
) -> Result<()> {
    let pending = {
        let manager = automations.lock().await;
        manager.collect_pending_runs()?
    };
    reconcile_pending_runs_shared(automations, task_manager, pending).await
}

async fn reconcile_absent_run_shared(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
    snapshot: &AutomationRunRecord,
) -> Result<()> {
    let (manager, mut mutation_lock) = {
        let manager = automations.lock().await;
        let mutation_lock = manager.mutation_lock()?;
        (manager.clone(), mutation_lock)
    };
    let _mutation_guard = manager.acquire_mutation_lock(&mut mutation_lock)?;
    let wanted = [snapshot.id.clone()].into_iter().collect();
    let Some(mut run) = manager
        .get_runs_by_ids(&snapshot.automation_id, &wanted)?
        .into_iter()
        .find(|run| run.id == snapshot.id)
    else {
        return Ok(());
    };
    if !matches!(
        run.status,
        AutomationRunStatus::Queued | AutomationRunStatus::Running
    ) {
        return Ok(());
    }

    // A taskless record can only be legacy: current writers persist a
    // preallocated ID and hold this guard through task promotion. Failing it
    // after this fresh re-read is therefore best-effort legacy cleanup, not a
    // timeout or a judgment about an in-flight current writer.
    let task = match run.task_id.clone() {
        Some(task_id) => match task_manager.get_task(&task_id).await {
            Ok(task) => Some(task),
            Err(err) => {
                if task_manager.durable_task_exists(&task_id)? {
                    return Ok(());
                }
                run.status = AutomationRunStatus::Failed;
                run.ended_at = Some(Utc::now());
                run.error = Some(format!("Task record {task_id} is durably absent: {err}"));
                None
            }
        },
        None => {
            run.status = AutomationRunStatus::Failed;
            run.ended_at = Some(Utc::now());
            run.error = Some("Legacy active run has no task id".to_string());
            None
        }
    };
    if let Some(task) = task {
        if apply_task_status(&mut run, &task) {
            manager.save_reconciled_run_locked(&run)?;
        }
    } else {
        manager.save_reconciled_run_locked(&run)?;
    }
    Ok(())
}

async fn reconcile_pending_runs_shared(
    automations: &SharedAutomationManager,
    task_manager: &SharedTaskManager,
    pending: Vec<AutomationRunRecord>,
) -> Result<()> {
    for mut run in pending {
        let task = match run.task_id.clone() {
            Some(task_id) => match task_manager.get_task(&task_id).await {
                Ok(task) => task,
                Err(_) => {
                    reconcile_absent_run_shared(automations, task_manager, &run).await?;
                    continue;
                }
            },
            None => {
                reconcile_absent_run_shared(automations, task_manager, &run).await?;
                continue;
            }
        };

        let manager = { automations.lock().await.clone() };
        let watcher_noop =
            manager
                .get_automation(&run.automation_id)
                .ok()
                .is_some_and(|automation| {
                    automation.delivery_mode() == AutomationDeliveryMode::Watcher
                        && task.status == TaskStatus::Completed
                        && task.result_summary.as_deref().is_some_and(|summary| {
                            summary.trim() == AUTOMATION_WATCHER_NO_REPORT_SENTINEL
                        })
                });
        if watcher_noop {
            manager.with_mutation_lock(|| manager.delete_run(&run))?;
            continue;
        }

        if apply_task_status(&mut run, &task) {
            manager.save_reconciled_run(&run)?;
        }
    }

    Ok(())
}

/// Fixed-width, lexically-sortable UTC stamp for run file names, e.g.
/// `20260705T142530123Z` (millisecond precision; the run id suffix breaks
/// same-millisecond ties deterministically).
const RUN_STAMP_FORMAT: &str = "%Y%m%dT%H%M%S%3fZ";
const RUN_STAMP_LEN: usize = "20260705T142530123Z".len();

fn run_file_stamp(created_at: DateTime<Utc>) -> String {
    created_at.format(RUN_STAMP_FORMAT).to_string()
}

/// Shape check for `{stamp}-{run_id}` file stems. Ordering trusts the file
/// name only for pruning; the parsed record's `created_at` stays
/// authoritative for the final sort.
fn has_sortable_run_stem(stem: &str) -> bool {
    let Some((stamp, rest)) = stem.split_at_checked(RUN_STAMP_LEN) else {
        return false;
    };
    if !rest.starts_with('-') || rest.len() < 2 {
        return false;
    }
    stamp.char_indices().all(|(idx, ch)| match idx {
        8 => ch == 'T',
        18 => ch == 'Z',
        _ => ch.is_ascii_digit(),
    })
}

fn read_run_file(path: &Path) -> Result<AutomationRunRecord> {
    let raw =
        fs::read_to_string(path).with_context(|| format!("Failed to read {}", path.display()))?;
    let run: AutomationRunRecord = serde_json::from_str(&raw)
        .with_context(|| format!("Failed to parse {}", path.display()))?;
    if run.schema_version > CURRENT_RUN_SCHEMA_VERSION {
        bail!(
            "Automation run schema v{} is newer than supported v{}",
            run.schema_version,
            CURRENT_RUN_SCHEMA_VERSION
        );
    }
    Ok(run)
}

fn ensure_safe_storage_id(kind: &str, value: &str) -> Result<()> {
    let mut components = Path::new(value).components();
    let Some(component) = components.next() else {
        bail!("{kind} must not be empty");
    };
    if components.next().is_some() || !matches!(component, std::path::Component::Normal(_)) {
        bail!("{kind} must be a single path component");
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

fn normalize_optional_string(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("Failed to create {}", parent.display()))?;
    }
    let content = serde_json::to_string_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, content).with_context(|| format!("Failed to write {}", tmp.display()))?;
    fs::rename(&tmp, path).with_context(|| {
        format!(
            "Failed to move temporary file {} to {}",
            tmp.display(),
            path.display()
        )
    })?;
    Ok(())
}

pub fn default_automations_dir() -> PathBuf {
    // Most-specific override: an explicit automations dir.
    for var in ["CODEWHALE_AUTOMATIONS_DIR", "DEEPSEEK_AUTOMATIONS_DIR"] {
        if let Ok(path) = std::env::var(var) {
            let trimmed = path.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed);
            }
        }
    }
    // $CODEWHALE_HOME is a hard override of the base data directory
    // (docs/CONFIGURATION.md): when SET, automations live under it and we do
    // NOT fall back to the legacy ~/.deepseek path — silent fallback would
    // defeat the isolation the override promises. Check the env var directly
    // (not codewhale_home()'s Ok/Err, which succeeds for the default home too).
    if let Some(home) = codewhale_paths::codewhale_home_override().ok().flatten() {
        return home.join("automations");
    }
    codewhale_paths::user_home()
        .map(|home| {
            let primary = home.join(".codewhale").join("automations");
            let legacy = home.join(".deepseek").join("automations");
            if primary.exists() || !legacy.exists() {
                return primary;
            }
            legacy
        })
        .unwrap_or_else(|| PathBuf::from(".codewhale").join("automations"))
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
            let interval = config.tick_interval_secs.max(5);
            loop {
                if cancel.is_cancelled() {
                    break;
                }

                // Lock scope lives inside the shared helpers: the manager
                // mutex is dropped across every task-manager await so API and
                // tool callers are never queued behind enqueue/status latency.
                let pending = match scheduler_tick_shared(&automations, &task_manager).await {
                    Ok(pending) => Some(pending),
                    Err(err) => {
                        tracing::warn!("automation scheduler tick failed: {err}");
                        None
                    }
                };
                let reconciled = match pending {
                    Some(pending) => {
                        reconcile_pending_runs_shared(&automations, &task_manager, pending).await
                    }
                    None => reconcile_run_statuses_shared(&automations, &task_manager).await,
                };
                if let Err(err) = reconciled {
                    tracing::warn!("automation reconcile failed: {err}");
                }
                if let Err(err) = fire_due_triggers_shared(&automations, &task_manager).await {
                    tracing::warn!("delayed trigger tick failed: {err}");
                }

                tokio::select! {
                    _ = cancel.cancelled() => break,
                    _ = sleep(std::time::Duration::from_secs(interval)) => {}
                }
            }
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use chrono::{FixedOffset, LocalResult, NaiveDate};
    use tokio::sync::mpsc;

    use crate::task_manager::{
        ExecutionTask, TaskExecutionEvent, TaskExecutionResult, TaskExecutor, TaskManager,
        TaskManagerConfig,
    };

    struct AutomationNoopExecutor;
    struct AutomationWatcherNoopExecutor;

    /// A deterministic America/New_York-compatible zone for the 2026 DST
    /// boundary tests. Keeping the transition table local avoids mutating the
    /// process-wide `TZ` setting while the test binary runs in parallel.
    #[derive(Debug, Clone, Copy)]
    struct Eastern2026;

    impl Eastern2026 {
        fn standard_offset() -> FixedOffset {
            FixedOffset::west_opt(5 * 60 * 60).expect("valid standard offset")
        }

        fn daylight_offset() -> FixedOffset {
            FixedOffset::west_opt(4 * 60 * 60).expect("valid daylight offset")
        }

        fn time(month: u32, day: u32, hour: u32) -> NaiveDateTime {
            NaiveDate::from_ymd_opt(2026, month, day)
                .expect("valid transition date")
                .and_hms_opt(hour, 0, 0)
                .expect("valid transition time")
        }
    }

    impl TimeZone for Eastern2026 {
        type Offset = FixedOffset;

        fn from_offset(_offset: &Self::Offset) -> Self {
            Self
        }

        fn offset_from_local_date(&self, local: &NaiveDate) -> LocalResult<Self::Offset> {
            self.offset_from_local_datetime(
                &local
                    .and_hms_opt(12, 0, 0)
                    .expect("valid local date midpoint"),
            )
        }

        fn offset_from_local_datetime(&self, local: &NaiveDateTime) -> LocalResult<Self::Offset> {
            let gap_start = Self::time(3, 8, 2);
            let gap_end = Self::time(3, 8, 3);
            let fold_start = Self::time(11, 1, 1);
            let fold_end = Self::time(11, 1, 2);

            if *local >= gap_start && *local < gap_end {
                LocalResult::None
            } else if *local >= fold_start && *local < fold_end {
                LocalResult::Ambiguous(Self::daylight_offset(), Self::standard_offset())
            } else if *local >= gap_end && *local < fold_start {
                LocalResult::Single(Self::daylight_offset())
            } else {
                LocalResult::Single(Self::standard_offset())
            }
        }

        fn offset_from_utc_date(&self, utc: &NaiveDate) -> Self::Offset {
            self.offset_from_utc_datetime(
                &utc.and_hms_opt(12, 0, 0).expect("valid UTC date midpoint"),
            )
        }

        fn offset_from_utc_datetime(&self, utc: &NaiveDateTime) -> Self::Offset {
            let daylight_start = Self::time(3, 8, 7);
            let daylight_end = Self::time(11, 1, 6);
            if *utc >= daylight_start && *utc < daylight_end {
                Self::daylight_offset()
            } else {
                Self::standard_offset()
            }
        }
    }

    #[async_trait]
    impl TaskExecutor for AutomationNoopExecutor {
        async fn execute(
            &self,
            _task: ExecutionTask,
            _events: mpsc::Sender<TaskExecutionEvent>,
            _cancel: CancellationToken,
        ) -> TaskExecutionResult {
            TaskExecutionResult {
                status: TaskStatus::Completed,
                result_text: Some("done".to_string()),
                error: None,
                terminal_reason: crate::task_manager::TaskTerminalReason::Completed,
            }
        }
    }

    #[async_trait]
    impl TaskExecutor for AutomationWatcherNoopExecutor {
        async fn execute(
            &self,
            _task: ExecutionTask,
            _events: mpsc::Sender<TaskExecutionEvent>,
            _cancel: CancellationToken,
        ) -> TaskExecutionResult {
            TaskExecutionResult {
                status: TaskStatus::Completed,
                result_text: Some(AUTOMATION_WATCHER_NO_REPORT_SENTINEL.to_string()),
                error: None,
                terminal_reason: crate::task_manager::TaskTerminalReason::Completed,
            }
        }
    }

    fn automation_task_config(root: PathBuf) -> TaskManagerConfig {
        let default_workspace = root.join("workspace");
        let _ = fs::create_dir_all(&default_workspace);
        TaskManagerConfig {
            data_dir: root,
            worker_count: 1,
            default_workspace,
            default_model: "deepseek-v4-flash".to_string(),
            default_mode: "plan".to_string(),
            allow_shell: true,
            trust_mode: true,
            execution_limits: crate::task_manager::TaskExecutionLimits::default(),
            human_waits_answerable: false,
        }
    }

    fn automation_record_with_settings(
        mode: Option<&str>,
        allow_shell: Option<bool>,
        trust_mode: Option<bool>,
        auto_approve: Option<bool>,
    ) -> AutomationRecord {
        let now = Utc::now();
        AutomationRecord {
            schema_version: CURRENT_AUTOMATION_SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            name: "Test automation".to_string(),
            prompt: "Run the automation".to_string(),
            rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
            cwds: Vec::new(),
            model: None,
            model_provider: None,
            model_provider_id: None,
            mode: mode.map(ToString::to_string),
            allow_shell,
            trust_mode,
            auto_approve,
            delivery_mode: None,
            status: AutomationStatus::Active,
            created_at: now,
            updated_at: now,
            next_run_at: None,
            last_run_at: None,
        }
    }

    fn queued_run_for(automation: &AutomationRecord) -> AutomationRunRecord {
        let now = Utc::now();
        AutomationRunRecord {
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
        }
    }

    fn eastern_datetime(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Utc> {
        Eastern2026
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("unambiguous Eastern wall time")
            .with_timezone(&Utc)
    }

    fn anchored_automation(
        created_at: DateTime<Utc>,
        status: AutomationStatus,
    ) -> AutomationRecord {
        let mut record = automation_record_with_settings(None, None, None, None);
        record.rrule = "FREQ=HOURLY;INTERVAL=7;BYMINUTE=17".to_string();
        record.status = status;
        record.created_at = created_at;
        record.updated_at = created_at;
        record.next_run_at = None;
        record
    }

    fn local_naive_to_utc(naive: NaiveDateTime) -> DateTime<Utc> {
        Local
            .from_local_datetime(&naive)
            .earliest()
            .expect("valid unambiguous local time")
            .with_timezone(&Utc)
    }

    #[test]
    fn parses_hourly_rrule() {
        let parsed =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=2;BYDAY=MO,TU").expect("parse");
        match parsed {
            AutomationSchedule::Hourly {
                interval_hours,
                byday,
                ..
            } => {
                assert_eq!(interval_hours, 2);
                assert_eq!(byday.expect("byday").len(), 2);
            }
            _ => panic!("expected hourly"),
        }
    }

    #[test]
    fn parses_once_rrule() {
        let parsed =
            AutomationSchedule::parse_rrule("FREQ=ONCE;AT=2026-08-03T14:30").expect("parse");
        match parsed {
            AutomationSchedule::Once { at } => {
                assert_eq!(
                    at,
                    local_naive_to_utc(
                        NaiveDateTime::parse_from_str("2026-08-03T14:30", "%Y-%m-%dT%H:%M")
                            .expect("naive")
                    )
                );
            }
            _ => panic!("expected once"),
        }
    }

    #[test]
    fn parses_hourly_clock_anchor() {
        let parsed =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=24;BYHOUR=8;BYMINUTE=30")
                .expect("parse anchored hourly schedule");

        assert!(matches!(
            parsed,
            AutomationSchedule::Hourly {
                anchor_hour: Some(8),
                anchor_minute: Some(30),
                ..
            }
        ));

        let minute_only = AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=1;BYMINUTE=15")
            .expect("parse minute-only anchor");
        assert!(matches!(
            minute_only,
            AutomationSchedule::Hourly {
                anchor_hour: None,
                anchor_minute: Some(15),
                ..
            }
        ));
    }

    #[test]
    fn anchored_hourly_schedule_keeps_wall_time_across_spring_forward() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=24;BYHOUR=8;BYMINUTE=30")
                .expect("parse");
        let created_at = eastern_datetime(2026, 3, 6, 7, 0);
        let after = eastern_datetime(2026, 3, 7, 9, 0);

        let next = schedule
            .next_after_in_timezone(after, created_at, &Eastern2026)
            .expect("next run");

        assert_eq!(next, eastern_datetime(2026, 3, 8, 8, 30));
    }

    #[test]
    fn anchored_hourly_schedule_keeps_wall_time_across_fall_back() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=24;BYHOUR=8;BYMINUTE=30")
                .expect("parse");
        let created_at = eastern_datetime(2026, 10, 30, 7, 0);
        let after = eastern_datetime(2026, 10, 31, 9, 0);

        let next = schedule
            .next_after_in_timezone(after, created_at, &Eastern2026)
            .expect("next run");

        assert_eq!(next, eastern_datetime(2026, 11, 1, 8, 30));
    }

    #[test]
    fn anchored_hourly_schedule_skips_nonexistent_wall_time() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=24;BYHOUR=2;BYMINUTE=30")
                .expect("parse");
        let created_at = eastern_datetime(2026, 3, 7, 1, 0);
        let after = eastern_datetime(2026, 3, 7, 3, 0);

        let next = schedule
            .next_after_in_timezone(after, created_at, &Eastern2026)
            .expect("next run after spring-forward gap");

        assert_eq!(next, eastern_datetime(2026, 3, 9, 2, 30));
    }

    #[test]
    fn anchored_hourly_schedule_uses_first_ambiguous_wall_time_once() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=HOURLY;INTERVAL=24;BYHOUR=1;BYMINUTE=30")
                .expect("parse");
        let created_at = eastern_datetime(2026, 10, 31, 0, 0);
        let after = eastern_datetime(2026, 10, 31, 2, 0);
        let first_fold_occurrence = Eastern2026
            .with_ymd_and_hms(2026, 11, 1, 1, 30, 0)
            .earliest()
            .expect("first fold occurrence")
            .with_timezone(&Utc);

        let next = schedule
            .next_after_in_timezone(after, created_at, &Eastern2026)
            .expect("next run at fall-back fold");
        assert_eq!(next, first_fold_occurrence);

        let during_second_fold = Eastern2026
            .with_ymd_and_hms(2026, 11, 1, 1, 15, 0)
            .latest()
            .expect("second fold occurrence")
            .with_timezone(&Utc);
        let after_fold = schedule
            .next_after_in_timezone(during_second_fold, created_at, &Eastern2026)
            .expect("next run after fold");
        assert_eq!(after_fold, eastern_datetime(2026, 11, 2, 1, 30));
    }

    #[test]
    fn anchored_hourly_schedule_reuses_persisted_anchor_after_restart_and_resume() {
        let rrule = "FREQ=HOURLY;INTERVAL=24;BYHOUR=8;BYMINUTE=30";
        let created_at = eastern_datetime(2026, 3, 6, 7, 0);
        let schedule = AutomationSchedule::parse_rrule(rrule).expect("parse");
        let before_restart = schedule
            .next_after_in_timezone(
                eastern_datetime(2026, 3, 7, 12, 0),
                created_at,
                &Eastern2026,
            )
            .expect("next before restart");
        assert_eq!(before_restart, eastern_datetime(2026, 3, 8, 8, 30));

        // Reparsing models a process restart; the persisted creation timestamp
        // remains the recurrence anchor when the record is loaded or resumed.
        let restarted = AutomationSchedule::parse_rrule(rrule).expect("reparse after restart");
        let after_restart = restarted
            .next_after_in_timezone(
                eastern_datetime(2026, 3, 8, 10, 0),
                created_at,
                &Eastern2026,
            )
            .expect("next after restart");
        assert_eq!(after_restart, eastern_datetime(2026, 3, 9, 8, 30));

        let after_resume = restarted
            .next_after_in_timezone(
                eastern_datetime(2026, 3, 10, 12, 0),
                created_at,
                &Eastern2026,
            )
            .expect("next after resume");
        assert_eq!(after_resume, eastern_datetime(2026, 3, 11, 8, 30));
    }

    #[test]
    fn scheduler_restart_uses_persisted_creation_anchor() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let now = Utc::now();
        let created_at = now - Duration::hours(51);
        let automation = anchored_automation(created_at, AutomationStatus::Active);
        let schedule = AutomationSchedule::parse_rrule(&automation.rrule).expect("parse");
        let expected = schedule
            .next_after_with_anchor(now, created_at)
            .expect("persisted-anchor schedule");
        let reset_anchor = schedule
            .next_after_with_anchor(now, now)
            .expect("reset-anchor schedule");
        assert_ne!(expected, reset_anchor, "fixture must detect anchor resets");

        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        manager.save_automation(&automation).expect("save");
        drop(manager);

        let restarted = AutomationManager::open(tempdir.path().to_path_buf()).expect("reopen");
        assert!(
            restarted
                .collect_due_runs(now)
                .expect("restart tick")
                .is_empty(),
            "an uninitialized future slot must not enqueue immediately"
        );
        let reloaded = restarted
            .get_automation(&automation.id)
            .expect("reloaded automation");
        assert_eq!(reloaded.next_run_at, Some(expected));
    }

    #[test]
    fn resume_uses_persisted_creation_anchor() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let before = Utc::now();
        let created_at = before - Duration::hours(51);
        let automation = anchored_automation(created_at, AutomationStatus::Paused);
        let schedule = AutomationSchedule::parse_rrule(&automation.rrule).expect("parse");
        manager.save_automation(&automation).expect("save");

        let expected_before = schedule
            .next_after_with_anchor(before, created_at)
            .expect("next before resume");
        let reset_anchor = schedule
            .next_after_with_anchor(before, before)
            .expect("reset-anchor schedule");
        assert_ne!(
            expected_before, reset_anchor,
            "fixture must detect anchor resets"
        );

        let resumed = manager
            .resume_automation(&automation.id)
            .expect("resume automation");
        let after = Utc::now();
        let expected_after = schedule
            .next_after_with_anchor(after, created_at)
            .expect("next after resume");
        let actual = resumed.next_run_at.expect("resumed next run");
        assert!(
            actual == expected_before || actual == expected_after,
            "resume must keep the persisted creation anchor"
        );
    }

    #[test]
    fn anchored_hourly_schedule_applies_byday_on_calendar_slots() {
        let schedule = AutomationSchedule::parse_rrule(
            "FREQ=HOURLY;INTERVAL=24;BYDAY=MO,TU,WE,TH,FR;BYHOUR=8;BYMINUTE=30",
        )
        .expect("parse");
        let created_at = eastern_datetime(2026, 3, 6, 7, 0);

        let next = schedule
            .next_after_in_timezone(eastern_datetime(2026, 3, 6, 9, 0), created_at, &Eastern2026)
            .expect("next weekday run");

        assert_eq!(next, eastern_datetime(2026, 3, 9, 8, 30));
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
    fn parses_cron_rrule_and_computes_next_minute_slot() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=CRON;EXPR=*/17 * * * *").expect("parse");
        let after = Utc
            .with_ymd_and_hms(2026, 8, 3, 9, 17, 1)
            .single()
            .expect("after");
        let next = schedule
            .next_after_in_timezone(after, after, &Utc)
            .expect("next cron run");
        assert_eq!(
            next,
            Utc.with_ymd_and_hms(2026, 8, 3, 9, 34, 0)
                .single()
                .expect("next")
        );
    }

    #[test]
    fn cron_weekday_schedule_uses_standard_five_field_local_time() {
        let schedule =
            AutomationSchedule::parse_rrule("FREQ=CRON;EXPR=3 9 * * MON-FRI").expect("parse");
        let after = Utc
            .with_ymd_and_hms(2026, 8, 7, 9, 4, 0)
            .single()
            .expect("after");
        let next = schedule
            .next_after_in_timezone(after, after, &Utc)
            .expect("next weekday cron run");
        assert_eq!(
            next,
            Utc.with_ymd_and_hms(2026, 8, 10, 9, 3, 0)
                .single()
                .expect("next")
        );
    }

    #[test]
    fn cron_rejects_impossible_date() {
        let err = AutomationSchedule::parse_rrule("FREQ=CRON;EXPR=0 9 31 2 *")
            .expect_err("impossible february date must fail");
        assert!(err.to_string().contains("can never occur"));
    }

    #[test]
    fn rejects_invalid_rrule_fields() {
        let err =
            AutomationSchedule::parse_rrule("FREQ=WEEKLY;BYSECOND=5").expect_err("should fail");
        assert!(err.to_string().contains("Unsupported RRULE field"));
    }

    #[test]
    fn automation_model_round_trips_through_create_and_update() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Pinned model".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: Some("  scheduled-model  ".to_string()),
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");
        assert_eq!(created.model.as_deref(), Some("scheduled-model"));
        assert_eq!(
            manager
                .get_automation(&created.id)
                .expect("reload")
                .model
                .as_deref(),
            Some("scheduled-model")
        );

        let updated = manager
            .update_automation(
                &created.id,
                UpdateAutomationRequest {
                    model: Some("replacement-model".to_string()),
                    ..UpdateAutomationRequest::default()
                },
            )
            .expect("update");
        assert_eq!(updated.model.as_deref(), Some("replacement-model"));
    }

    #[test]
    fn delete_archives_terminal_runs_and_drops_live_paths() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Delete me".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: None,
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");

        let base = Utc::now();
        // Created earliest of the fixture but ended latest, so the archived
        // order can only be explained by the `ended_at` recency key.
        let mut canceled = run_created_at(&created, base - Duration::minutes(3));
        canceled.status = AutomationRunStatus::Canceled;
        canceled.ended_at = Some(base);
        manager.save_run(&canceled).expect("save run");
        let mut completed = run_created_at(&created, base - Duration::minutes(2));
        completed.status = AutomationRunStatus::Completed;
        completed.ended_at = Some(base - Duration::minutes(1));
        manager.save_run(&completed).expect("save run");
        let mut failed = run_created_at(&created, base - Duration::minutes(1));
        failed.status = AutomationRunStatus::Failed;
        failed.error = Some("boom".to_string());
        failed.ended_at = Some(base - Duration::seconds(30));
        manager.save_run(&failed).expect("save run");
        // A legacy-named live file must normalize to the sortable name. Its
        // created_at is a fixed instant so the expected name below pins the
        // `run_file_stamp` format itself, not just the helper's own output.
        let legacy_created = DateTime::parse_from_rfc3339("2026-01-01T00:00:00Z")
            .expect("fixed instant")
            .with_timezone(&Utc);
        let mut legacy = run_created_at(&created, legacy_created);
        legacy.status = AutomationRunStatus::Completed;
        legacy.ended_at = Some(base - Duration::minutes(2));
        write_legacy_run_file(&manager, &legacy);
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
        assert!(
            manager
                .list_runs(&created.id, None)
                .expect("list runs")
                .is_empty()
        );

        let archived = manager
            .list_archived_runs(&created.id)
            .expect("archived runs");
        assert_eq!(
            archived.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![
                canceled.id.as_str(),
                failed.id.as_str(),
                completed.id.as_str(),
                legacy.id.as_str(),
            ],
            "archive keeps every terminal run, newest-ended first"
        );
        assert_eq!(archived[0].status, AutomationRunStatus::Canceled);
        assert_eq!(archived[1].status, AutomationRunStatus::Failed);
        assert_eq!(archived[1].error.as_deref(), Some("boom"));
        assert_eq!(archived[2].status, AutomationRunStatus::Completed);
        assert_eq!(archived[3].status, AutomationRunStatus::Completed);
        let archive_dir = tempdir.path().join("archive").join(&created.id);
        let archived_names: std::collections::BTreeSet<String> = fs::read_dir(&archive_dir)
            .expect("archive dir")
            .filter_map(Result::ok)
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        let expected_names: std::collections::BTreeSet<String> = [
            format!(
                "{}-{}.json",
                run_file_stamp(canceled.created_at),
                canceled.id
            ),
            format!("{}-{}.json", run_file_stamp(failed.created_at), failed.id),
            format!(
                "{}-{}.json",
                run_file_stamp(completed.created_at),
                completed.id
            ),
            // Hardcoded for the fixed-instant legacy fixture: this pins the
            // stamp format itself, not the helper's own output.
            format!("20260101T000000000Z-{}.json", legacy.id),
        ]
        .into_iter()
        .collect();
        assert_eq!(
            archived_names, expected_names,
            "one sortable archive file per terminal run, stamped by created_at (legacy names normalized)"
        );
    }

    #[test]
    #[cfg(unix)]
    fn failed_delete_keeps_archive_readable_and_retryable() {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Survive a failed delete".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: None,
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");
        let now = Utc::now();
        let mut completed = run_created_at(&created, now);
        completed.status = AutomationRunStatus::Completed;
        completed.ended_at = Some(now);
        manager.save_run(&completed).expect("save run");

        // Force the live-definition removal to fail after the archive write:
        // dropping the write bit on the automations dir makes remove_file
        // fail with EACCES while every earlier step of the delete flow (the
        // definition read, the run listing and the archive writes, which
        // live outside that dir) still succeeds. Removing a directory entry
        // needs write permission on the containing dir on unix, so this is
        // the exact failure window; forcing the same failure on Windows uses
        // a different mechanism (a read-only file), so the window itself is
        // only pinned here. The gate under test is platform-independent.
        let automations_dir = tempdir.path().join("automations");
        let mut perms = fs::metadata(&automations_dir)
            .expect("automations dir metadata")
            .permissions();
        perms.set_mode(0o555);
        fs::set_permissions(&automations_dir, perms.clone()).expect("drop write bit");

        let err = manager
            .delete_automation(&created.id)
            .expect_err("removal must fail while the automations dir is unwritable");
        assert!(
            err.to_string().contains("Failed to delete automation"),
            "unexpected error: {err}"
        );
        assert!(
            manager.get_automation(&created.id).is_ok(),
            "the definition must still be live after the failed delete"
        );
        assert_eq!(
            manager
                .list_archived_runs(&created.id)
                .expect("archived runs")
                .iter()
                .map(|run| run.id.as_str())
                .collect::<Vec<_>>(),
            vec![completed.id.as_str()],
            "once live runs are removed, the archive survives a failed definition removal"
        );

        // Dropping the search bit entirely (mode 0o600 keeps read+write but
        // no execute) makes the definition merely unstat-able rather than
        // confirmed-absent: path resolution needs search permission on the
        // parent, so metadata() now fails with a non-NotFound error and the
        // gate has to fail the read on that indeterminate state instead of
        // treating it as "the automation is gone" and serving the history.
        perms.set_mode(0o600);
        fs::set_permissions(&automations_dir, perms.clone()).expect("drop search bit");
        let err = manager
            .list_archived_runs(&created.id)
            .expect_err("an indeterminate definition check must fail the read");
        assert!(
            err.to_string().contains("Failed to check live definition"),
            "unexpected error: {err}"
        );

        perms.set_mode(0o755);
        fs::set_permissions(&automations_dir, perms).expect("restore write bit");
        manager
            .delete_automation(&created.id)
            .expect("retry after the failure is resolved");
        assert!(manager.get_automation(&created.id).is_err());
        let archived = manager
            .list_archived_runs(&created.id)
            .expect("archived runs");
        assert_eq!(
            archived.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![completed.id.as_str()],
            "the gate hides nothing once the live definition is actually gone"
        );

        // The archive lookup itself must not conflate an unreadable archive
        // with a confirmed-absent one: dropping the search bit on the
        // archive root makes the per-automation archive directory
        // unstat-able while the definition is confirmed gone, so the read
        // has to fail instead of reporting an empty history.
        let archive_root = tempdir.path().join("archive");
        let mut archive_perms = fs::metadata(&archive_root)
            .expect("archive root metadata")
            .permissions();
        archive_perms.set_mode(0o600);
        fs::set_permissions(&archive_root, archive_perms.clone()).expect("drop search bit");
        let err = manager
            .list_archived_runs(&created.id)
            .expect_err("an indeterminate archive check must fail the read");
        assert!(
            err.to_string().contains("Failed to check archive at"),
            "unexpected error: {err}"
        );
        archive_perms.set_mode(0o755);
        fs::set_permissions(&archive_root, archive_perms).expect("restore archive permissions");
        let archived = manager
            .list_archived_runs(&created.id)
            .expect("archived runs after restore");
        assert_eq!(
            archived.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![completed.id.as_str()],
            "the history is served again once the archive is readable"
        );
    }

    #[test]
    #[cfg(unix)]
    fn delete_fails_when_live_history_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;

        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");

        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Deletion needs its history".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: None,
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");
        let now = Utc::now();
        let mut completed = run_created_at(&created, now);
        completed.status = AutomationRunStatus::Completed;
        completed.ended_at = Some(now);
        manager.save_run(&completed).expect("save run");

        // Dropping the search bit on the shared runs root makes the
        // per-automation runs directory unstat-able while the definition
        // stays readable: deletion must refuse instead of reporting success
        // with nothing archived.
        let runs_root = tempdir.path().join("runs");
        let mut perms = fs::metadata(&runs_root)
            .expect("runs root metadata")
            .permissions();
        perms.set_mode(0o600);
        fs::set_permissions(&runs_root, perms.clone()).expect("drop search bit");

        let err = manager
            .delete_automation(&created.id)
            .expect_err("an unreadable live history must fail the delete");
        assert!(
            err.to_string().contains("Failed to check runs at"),
            "unexpected error: {err}"
        );
        assert!(
            manager.get_automation(&created.id).is_ok(),
            "the definition must survive the failed delete"
        );
        assert!(
            !tempdir.path().join("archive").join(&created.id).exists(),
            "the failed delete must not have archived anything"
        );

        perms.set_mode(0o755);
        fs::set_permissions(&runs_root, perms).expect("restore permissions");
        manager
            .delete_automation(&created.id)
            .expect("retry after the failure is resolved");
        assert!(manager.get_automation(&created.id).is_err());
        let archived = manager
            .list_archived_runs(&created.id)
            .expect("archived runs");
        assert_eq!(
            archived.iter().map(|r| r.id.as_str()).collect::<Vec<_>>(),
            vec![completed.id.as_str()],
            "the terminal run is archived on the successful retry"
        );
    }

    #[test]
    fn ordinary_live_automation_does_not_expose_archive_records() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");
        let mut live = run_created_at(&automation, Utc::now());
        live.status = AutomationRunStatus::Completed;
        live.ended_at = Some(live.created_at);
        manager.save_run(&live).expect("save live run");

        let mut archived = run_created_at(&automation, Utc::now() - Duration::hours(1));
        archived.status = AutomationRunStatus::Completed;
        archived.ended_at = Some(archived.created_at);
        write_json_atomic(
            &manager.archive_run_path(&archived).expect("archive path"),
            &archived,
        )
        .expect("seed archive");

        assert!(
            manager
                .list_archived_runs(&automation.id)
                .expect("archive read")
                .is_empty()
        );
    }

    #[test]
    fn delete_refuses_automation_with_active_run() {
        for status in [AutomationRunStatus::Queued, AutomationRunStatus::Running] {
            let tempdir = tempfile::tempdir().expect("tempdir");
            let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
            let automation = automation_record_with_settings(None, None, None, None);
            manager.save_automation(&automation).expect("save");
            let mut run = queued_run_for(&automation);
            run.status = status;
            manager.save_run(&run).expect("save active run");

            let err = manager
                .delete_automation(&automation.id)
                .expect_err("delete must refuse while a run is active");
            assert!(err.to_string().contains("Refusing to delete"));

            assert!(manager.get_automation(&automation.id).is_ok());
            assert!(
                manager
                    .list_runs(&automation.id, None)
                    .expect("live runs")
                    .iter()
                    .any(|candidate| candidate.id == run.id && candidate.status == status),
                "the refused delete must leave the active run untouched"
            );
            assert!(
                manager
                    .list_archived_runs(&automation.id)
                    .expect("archive")
                    .is_empty()
            );
        }
    }

    #[test]
    fn delete_caps_archived_terminal_runs_at_retention_limit() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");

        let base = Utc::now();
        let total = ARCHIVE_RETAINED_TERMINAL_RUNS + 5;
        let mut saved_ids = Vec::new();
        for i in 0..total {
            let mut run = run_created_at(&automation, base - Duration::minutes(i as i64));
            run.status = AutomationRunStatus::Completed;
            run.ended_at = Some(base - Duration::minutes(i as i64));
            manager.save_run(&run).expect("save run");
            saved_ids.push(run.id);
        }

        manager.delete_automation(&automation.id).expect("delete");

        let archived = manager
            .list_archived_runs(&automation.id)
            .expect("archived runs");
        assert_eq!(
            archived.len(),
            ARCHIVE_RETAINED_TERMINAL_RUNS,
            "archive keeps only the retention budget"
        );
        let retained: std::collections::BTreeSet<&str> =
            archived.iter().map(|r| r.id.as_str()).collect();
        // `saved_ids` is newest-first (i counts minutes into the past); the
        // `total - budget` oldest, at the tail, were dropped.
        for dropped in &saved_ids[ARCHIVE_RETAINED_TERMINAL_RUNS..] {
            assert!(!retained.contains(dropped.as_str()), "oldest run survived");
        }
        for kept in &saved_ids[..ARCHIVE_RETAINED_TERMINAL_RUNS] {
            assert!(retained.contains(kept.as_str()), "newer run was dropped");
        }
    }

    #[test]
    fn delete_bounds_archive_leftovers_beyond_the_retention_limit() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");

        // Leftovers of an interrupted earlier attempt: more than the budget
        // already in the archive, all older than anything about to be
        // archived from the live tree.
        let old = DateTime::parse_from_rfc3339("2025-01-01T00:00:00Z")
            .expect("fixed instant")
            .with_timezone(&Utc);
        let mut leftover_ids = Vec::new();
        for i in 0..ARCHIVE_RETAINED_TERMINAL_RUNS + 2 {
            let mut run = run_created_at(&automation, old + Duration::minutes(i as i64));
            run.status = AutomationRunStatus::Completed;
            run.ended_at = Some(run.created_at);
            write_json_atomic(&manager.archive_run_path(&run).expect("archive path"), &run)
                .expect("seed archive leftover");
            leftover_ids.push(run.id);
        }

        // A live history newer than every leftover: oldest first, so the
        // retained set is exactly the last `ARCHIVE_RETAINED_TERMINAL_RUNS`
        // created.
        let base = Utc::now();
        let total = ARCHIVE_RETAINED_TERMINAL_RUNS + 5;
        let mut saved_ids = Vec::new();
        for i in 0..total {
            let mut run = run_created_at(&automation, base - Duration::minutes((total - i) as i64));
            run.status = AutomationRunStatus::Completed;
            run.ended_at = Some(run.created_at);
            manager.save_run(&run).expect("save run");
            saved_ids.push(run.id);
        }

        manager.delete_automation(&automation.id).expect("delete");

        let archived = manager
            .list_archived_runs(&automation.id)
            .expect("archived runs");
        assert_eq!(
            archived.len(),
            ARCHIVE_RETAINED_TERMINAL_RUNS,
            "the sweep must bound the archive back to the budget"
        );
        let archive_dir = tempdir.path().join("archive").join(&automation.id);
        assert_eq!(
            fs::read_dir(&archive_dir)
                .expect("archive dir")
                .filter_map(Result::ok)
                .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
                .count(),
            ARCHIVE_RETAINED_TERMINAL_RUNS,
            "no leftover record may remain on disk either"
        );
        let retained: std::collections::BTreeSet<&str> =
            archived.iter().map(|r| r.id.as_str()).collect();
        for leftover in &leftover_ids {
            assert!(
                !retained.contains(leftover.as_str()),
                "an interrupted attempt's leftovers must be swept"
            );
        }
        let expected: std::collections::BTreeSet<&str> = saved_ids
            [total - ARCHIVE_RETAINED_TERMINAL_RUNS..]
            .iter()
            .map(String::as_str)
            .collect();
        assert_eq!(
            retained, expected,
            "exactly the newest live terminal runs survive the sweep"
        );
    }

    #[test]
    fn delete_fails_closed_on_unreadable_run_files() {
        // A corrupt live run file fails the delete and changes nothing.
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");
        let mut run = run_created_at(&automation, Utc::now());
        run.status = AutomationRunStatus::Completed;
        run.ended_at = Some(run.created_at);
        manager.save_run(&run).expect("save run");
        let runs_dir = manager.runs_dir_for(&automation.id).expect("runs dir");
        fs::write(runs_dir.join("broken.json"), "{not json").expect("write corrupt file");

        let err = manager
            .delete_automation(&automation.id)
            .expect_err("a corrupt live run file must fail the delete");
        assert!(
            err.to_string().contains("broken.json"),
            "the error must name the offending file: {err}"
        );
        assert!(manager.get_automation(&automation.id).is_ok());
        assert!(runs_dir.exists());
        assert!(runs_dir.join("broken.json").exists());

        // A newer-schema archive file fails the delete the same way: the
        // archive is read with the same fail-closed contract as live runs.
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");
        let mut run = run_created_at(&automation, Utc::now());
        run.status = AutomationRunStatus::Completed;
        run.ended_at = Some(run.created_at);
        manager.save_run(&run).expect("save run");
        let mut seeded = run_created_at(&automation, Utc::now() - Duration::hours(1));
        seeded.status = AutomationRunStatus::Completed;
        seeded.ended_at = Some(seeded.created_at);
        let seed_path = manager.archive_run_path(&seeded).expect("archive path");
        let mut value = serde_json::to_value(&seeded).expect("serialize seeded record");
        value["schema_version"] = serde_json::json!(CURRENT_RUN_SCHEMA_VERSION + 1);
        fs::create_dir_all(seed_path.parent().expect("archive parent")).expect("archive dir");
        fs::write(
            &seed_path,
            serde_json::to_string(&value).expect("serialize schema bump"),
        )
        .expect("write newer-schema archive file");

        let err = manager
            .delete_automation(&automation.id)
            .expect_err("a newer-schema archive file must fail the delete");
        assert!(
            err.to_string().contains("newer than supported"),
            "the error must name the schema conflict: {err}"
        );
        assert!(manager.get_automation(&automation.id).is_ok());
        assert!(
            manager
                .runs_dir_for(&automation.id)
                .expect("runs dir")
                .exists()
        );
        assert!(seed_path.exists());
    }

    #[test]
    fn scheduler_scan_ignores_archived_runs_after_delete() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let mut automation = automation_record_with_settings(None, None, None, None);
        // Due, but inside the recurring misfire grace so the slot is
        // deliverable rather than skipped.
        automation.next_run_at = Some(Utc::now() - Duration::seconds(10));
        manager.save_automation(&automation).expect("save");
        let mut run = run_created_at(&automation, Utc::now());
        run.status = AutomationRunStatus::Completed;
        run.ended_at = Some(Utc::now());
        manager.save_run(&run).expect("save run");

        // The due definition is collected before deletion and must not come
        // back from the archive afterwards.
        let due_before = manager
            .collect_due_runs(Utc::now())
            .expect("scheduler scan");
        assert!(
            due_before
                .iter()
                .any(|(record, _)| record.id == automation.id),
            "the fixture automation is due before deletion"
        );

        manager.delete_automation(&automation.id).expect("delete");
        assert!(tempdir.path().join("archive").join(&automation.id).exists());

        let due = manager
            .collect_due_runs(Utc::now())
            .expect("scheduler scan");
        assert!(
            due.iter().all(|(record, _)| record.id != automation.id),
            "the deleted automation must not come back due"
        );
        assert!(
            manager
                .list_runs(&automation.id, None)
                .expect("live runs")
                .is_empty(),
            "archived runs must not re-enter the live runs tree"
        );
        assert_eq!(
            manager
                .list_archived_runs(&automation.id)
                .expect("archived runs")
                .len(),
            1
        );
    }

    #[test]
    fn automation_storage_rejects_traversal_ids() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().join("root")).expect("manager");
        let escaped_file = tempdir.path().join("escape.json");
        let escaped_runs = tempdir.path().join("escape-runs");

        let err = manager
            .get_automation("../escape")
            .expect_err("traversal automation ids must be rejected");
        assert!(err.to_string().contains("single path component"));
        assert!(!escaped_file.exists());

        let err = manager
            .list_runs("../escape-runs", None)
            .expect_err("traversal run dirs must be rejected");
        assert!(err.to_string().contains("single path component"));
        assert!(!escaped_runs.exists());

        let run = AutomationRunRecord {
            schema_version: CURRENT_RUN_SCHEMA_VERSION,
            id: "../escape-run".to_string(),
            automation_id: Uuid::new_v4().to_string(),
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
        let err = manager
            .save_run(&run)
            .expect_err("traversal run ids must be rejected");
        assert!(err.to_string().contains("single path component"));
        assert!(!tempdir.path().join("escape-run.json").exists());
    }

    #[test]
    fn automation_task_settings_default_for_legacy_records() {
        let now = Utc::now().to_rfc3339();
        let record: AutomationRecord = serde_json::from_value(serde_json::json!({
            "schema_version": CURRENT_AUTOMATION_SCHEMA_VERSION,
            "id": Uuid::new_v4().to_string(),
            "name": "Legacy automation",
            "prompt": "Run legacy automation",
            "rrule": "FREQ=HOURLY;INTERVAL=1",
            "cwds": [],
            "status": "active",
            "created_at": now,
            "updated_at": now
        }))
        .expect("legacy automation record should deserialize");

        assert_eq!(record.mode, None);
        assert_eq!(record.task_mode(), "agent");
        assert!(!record.task_allow_shell());
        assert!(!record.task_trust_mode());
        assert!(!record.task_auto_approve());
        assert_eq!(record.delivery_mode(), AutomationDeliveryMode::Task);
    }

    #[tokio::test]
    async fn forkguard_automation_enqueue_preserves_settings_and_conversation_owner() -> Result<()>
    {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;

        let default_automation = automation_record_with_settings(None, None, None, None);
        let mut default_run = queued_run_for(&default_automation);
        default_run.task_id = Some(TaskManager::new_task_id());
        let preallocated_id = default_run.task_id.clone().expect("preallocated id");
        enqueue_run_task(&default_automation, &mut default_run, &task_manager).await;
        assert_eq!(
            default_run.task_id.as_deref(),
            Some(preallocated_id.as_str())
        );
        let default_task = task_manager
            .get_task(default_run.task_id.as_deref().expect("task id"))
            .await?;
        assert_eq!(default_task.id, preallocated_id);
        assert_eq!(default_task.model, "deepseek-v4-flash");
        assert_eq!(default_task.mode, "agent");
        assert!(!default_task.allow_shell);
        assert!(!default_task.trust_mode);
        assert!(!default_task.auto_approve);
        assert_eq!(
            default_task.conversation_key.as_deref(),
            Some(default_automation.id.as_str()),
            "all attempts for one automation must share its stable conversation owner"
        );

        let mut explicit_automation =
            automation_record_with_settings(Some("plan"), Some(true), Some(true), Some(true));
        explicit_automation.model = Some("scheduled-model".to_string());
        let mut explicit_run = queued_run_for(&explicit_automation);
        enqueue_run_task(&explicit_automation, &mut explicit_run, &task_manager).await;
        let explicit_task = task_manager
            .get_task(explicit_run.task_id.as_deref().expect("task id"))
            .await?;
        assert_eq!(explicit_task.model, "scheduled-model");
        assert_eq!(explicit_task.mode, "plan");
        assert!(explicit_task.allow_shell);
        assert!(explicit_task.trust_mode);
        assert!(explicit_task.auto_approve);
        assert_eq!(
            explicit_task.conversation_key.as_deref(),
            Some(explicit_automation.id.as_str())
        );

        task_manager.shutdown();
        Ok(())
    }

    #[test]
    fn forkguard_scheduler_skips_offline_backfill_and_overlapping_runs() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let now = Utc::now();

        let mut offline = automation_record_with_settings(None, None, None, None);
        offline.next_run_at = Some(now - Duration::minutes(2));
        manager.save_automation(&offline).expect("save offline");
        assert!(
            manager
                .collect_due_runs(now)
                .expect("skip offline slot")
                .is_empty(),
            "slots outside the grace window must not be backfilled"
        );
        assert!(
            manager
                .get_automation(&offline.id)
                .expect("reload offline")
                .next_run_at
                .is_some_and(|next| next > now),
            "offline skips must advance directly to a future slot"
        );

        let mut overlapping = automation_record_with_settings(None, None, None, None);
        overlapping.next_run_at = Some(now - Duration::seconds(10));
        manager
            .save_automation(&overlapping)
            .expect("save overlapping");
        let mut active = queued_run_for(&overlapping);
        active.status = AutomationRunStatus::Running;
        active.scheduled_for = now - Duration::minutes(30);
        manager.save_run(&active).expect("save active run");
        assert!(
            manager
                .collect_due_runs(now)
                .expect("skip overlap")
                .is_empty(),
            "a due slot must not overlap an active attempt"
        );
        assert!(
            manager
                .get_automation(&overlapping.id)
                .expect("reload overlapping")
                .next_run_at
                .is_some_and(|next| next > now)
        );
    }

    #[tokio::test]
    async fn reconcile_settles_all_orphaned_active_runs_and_preserves_recovered_tasks() -> Result<()>
    {
        let tempdir = tempfile::tempdir()?;
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation)?;
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));
        let base = Utc::now();

        let legacy = run_created_at(&automation, base - Duration::minutes(300));
        let mut preallocated = run_created_at(&automation, base - Duration::minutes(299));
        preallocated.status = AutomationRunStatus::Running;
        preallocated.task_id = Some(TaskManager::new_task_id());
        let recovered_task = task_manager
            .add_task(NewTaskRequest::from_prompt("recovered automation task"))
            .await?;
        let mut recovered = run_created_at(&automation, base - Duration::minutes(298));
        recovered.status = AutomationRunStatus::Running;
        recovered.task_id = Some(recovered_task.id.clone());
        {
            let manager = shared.lock().await;
            manager.save_run(&legacy)?;
            manager.save_run(&preallocated)?;
            manager.save_run(&recovered)?;
            for index in 0..101 {
                let mut terminal = run_created_at(
                    &automation,
                    base - Duration::minutes(200) + Duration::minutes(index),
                );
                terminal.status = AutomationRunStatus::Completed;
                terminal.ended_at = Some(terminal.created_at);
                manager.save_run(&terminal)?;
            }
        }

        for _ in 0..100 {
            if matches!(
                task_manager.get_task(&recovered_task.id).await?.status,
                TaskStatus::Completed | TaskStatus::Failed | TaskStatus::Canceled
            ) {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        reconcile_run_statuses_shared(&shared, &task_manager).await?;

        let manager = shared.lock().await;
        let runs = manager.list_runs(&automation.id, None)?;
        for orphan in [&legacy, &preallocated] {
            let settled = runs
                .iter()
                .find(|run| run.id == orphan.id)
                .expect("orphaned run remains in history");
            assert_eq!(settled.status, AutomationRunStatus::Failed);
            assert!(settled.ended_at.is_some());
            assert!(
                settled
                    .error
                    .as_deref()
                    .is_some_and(|error| !error.is_empty())
            );
        }
        let recovered = runs
            .iter()
            .find(|run| run.id == recovered.id)
            .expect("recovered run remains in history");
        assert_eq!(recovered.status, AutomationRunStatus::Completed);
        assert_eq!(
            recovered.task_id.as_deref(),
            Some(recovered_task.id.as_str())
        );
        manager.delete_automation(&automation.id)?;
        drop(manager);
        task_manager.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn reconcile_preserves_durable_task_not_loaded_by_this_process() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let task_root = tempdir.path().join("tasks");
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(task_root.clone()),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let other_process = TaskManager::start_with_executor(
            automation_task_config(task_root),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let external_task = other_process
            .add_task(NewTaskRequest::from_prompt("externally enqueued task"))
            .await?;
        assert!(task_manager.get_task(&external_task.id).await.is_err());
        assert!(task_manager.durable_task_exists(&external_task.id)?);

        let manager = AutomationManager::open(tempdir.path().join("automations"))?;
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation)?;
        let mut run = queued_run_for(&automation);
        run.status = AutomationRunStatus::Running;
        run.task_id = Some(external_task.id.clone());
        manager.save_run(&run)?;
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));

        reconcile_run_statuses_shared(&shared, &task_manager).await?;

        let manager = shared.lock().await;
        let runs = manager.list_runs(&automation.id, None)?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].status, AutomationRunStatus::Running);
        assert_eq!(runs[0].error, None);
        drop(manager);
        task_manager.shutdown();
        other_process.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn forkguard_terminal_automation_run_delete_refuses_active_and_is_idempotent()
    -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation)?;
        let mut run = queued_run_for(&automation);
        run.status = AutomationRunStatus::Running;
        run.started_at = Some(Utc::now());
        manager.save_run(&run)?;

        let error = manager
            .delete_terminal_run(&run, &task_manager)
            .await
            .expect_err("active automation runs must never be deleted");
        assert!(
            error
                .to_string()
                .contains("Refusing to delete active automation run")
        );
        assert_eq!(manager.list_runs(&automation.id, None)?.len(), 1);

        run.status = AutomationRunStatus::Completed;
        run.ended_at = Some(Utc::now());
        manager.save_run(&run)?;
        assert!(manager.delete_terminal_run(&run, &task_manager).await?);
        assert!(manager.list_runs(&automation.id, None)?.is_empty());
        assert!(!manager.delete_terminal_run(&run, &task_manager).await?);
        task_manager.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn automation_provider_pin_survives_active_route_change_and_legacy_inherits() -> Result<()>
    {
        let _env = crate::test_support::lock_test_env();
        let root = tempfile::tempdir()?;
        let mut config: crate::config::Config = toml::from_str(
            r#"
provider = "first"
[providers.first]
kind = "openai-compatible"
base_url = "http://127.0.0.1:9/first/v1"
api_key = "fixture-first"
model = "private-model"
[providers.second]
kind = "openai-compatible"
base_url = "http://127.0.0.1:9/second/v1"
api_key = "fixture-second"
model = "private-model"
"#,
        )?;
        let automations = AutomationManager::open(root.path().join("schedules"))?;
        let mut record = automation_record_with_settings(None, None, None, None);
        record.schema_version = 1;
        record.model = Some("private-model".to_string());
        record.model_provider = Some("custom".to_string());
        record.model_provider_id = Some("first".to_string());
        automations.save_automation(&record)?;
        let record = automations.get_automation(&record.id)?;
        assert_eq!(
            record.schema_version, 2,
            "a pin cannot be ignored by an older reader"
        );

        let runtime = crate::runtime_threads::RuntimeThreadManager::open(
            config.clone(),
            root.path().to_path_buf(),
            crate::runtime_threads::RuntimeThreadManagerConfig::from_task_data_dir(
                root.path().join("runtime"),
            ),
        )?;
        config.provider = Some("second".to_string());
        runtime.reload_config(config).await?;
        let tasks = TaskManager::start_with_executor(
            automation_task_config(root.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let mut run = queued_run_for(&record);
        enqueue_run_task(&record, &mut run, &tasks).await;
        let task = tasks
            .get_task(run.task_id.as_deref().expect("task id"))
            .await?;
        let task: crate::task_manager::TaskRecord =
            serde_json::from_slice(&serde_json::to_vec(&task)?)?;
        assert_eq!(task.schema_version, 3);
        let thread = runtime
            .create_thread(ExecutionTask::from(&task).thread_request())
            .await?;
        assert_eq!(thread.model, "private-model");
        assert_eq!(thread.model_provider.as_deref(), Some("custom"));
        assert_eq!(thread.model_provider_id.as_deref(), Some("first"));

        let mut legacy = serde_json::to_value(&record)?;
        let object = legacy.as_object_mut().unwrap();
        object.remove("model_provider");
        object.remove("model_provider_id");
        object.insert("schema_version".to_string(), serde_json::json!(1));
        let legacy: AutomationRecord = serde_json::from_value(legacy)?;
        assert_eq!(legacy.model_provider, None);
        let mut run = queued_run_for(&legacy);
        enqueue_run_task(&legacy, &mut run, &tasks).await;
        let task = tasks
            .get_task(run.task_id.as_deref().expect("legacy task id"))
            .await?;
        let mut value = serde_json::to_value(&task)?;
        value.as_object_mut().unwrap().remove("model_provider");
        value.as_object_mut().unwrap().remove("model_provider_id");
        value["schema_version"] = serde_json::json!(2);
        let task: crate::task_manager::TaskRecord = serde_json::from_value(value)?;
        let thread = runtime
            .create_thread(ExecutionTask::from(&task).thread_request())
            .await?;
        assert_eq!(thread.model_provider_id.as_deref(), Some("second"));
        assert_eq!(thread.model, "private-model");
        tasks.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn delayed_trigger_fires_task_with_same_owner_and_skips_legacy_ownerless() -> Result<()> {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;

        let mut owned = manager.create_trigger(CreateDelayedTriggerRequest {
            fire_at: Utc::now() + Duration::hours(1),
            message: "owned delayed continuation".to_string(),
            workspace: None,
            owner_session_id: Some("session-a".to_string()),
            parent_trigger_id: None,
        })?;
        owned.fire_at = Utc::now() - Duration::minutes(1);
        manager.save_trigger(&owned)?;

        let mut legacy = manager.create_trigger(CreateDelayedTriggerRequest {
            fire_at: Utc::now() + Duration::hours(1),
            message: "legacy delayed continuation".to_string(),
            workspace: None,
            owner_session_id: None,
            parent_trigger_id: None,
        })?;
        legacy.fire_at = Utc::now() - Duration::minutes(1);
        manager.save_trigger(&legacy)?;

        let shared = Arc::new(Mutex::new(manager));
        fire_due_triggers_shared(&shared, &task_manager).await?;

        let manager = shared.lock().await;
        let fired = manager.get_trigger(&owned.trigger_id)?;
        assert_eq!(fired.status, DelayedTriggerStatus::Fired);
        let task = task_manager
            .get_task(fired.task_id.as_deref().expect("fired task id"))
            .await?;
        assert_eq!(task.owner_session_id.as_deref(), Some("session-a"));

        let legacy_after = manager.get_trigger(&legacy.trigger_id)?;
        assert_eq!(legacy_after.status, DelayedTriggerStatus::Pending);
        assert!(legacy_after.task_id.is_none());
        drop(manager);
        task_manager.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn enqueue_run_task_refuses_persisted_relative_workspace() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tasks = TaskManager::start_with_executor(
            automation_task_config(dir.path().join("tasks")),
            Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let mut record = automation_record_with_settings(None, None, None, None);
        record.cwds = vec![PathBuf::from("relative/ws")];
        let mut run = queued_run_for(&record);
        enqueue_run_task(&record, &mut run, &tasks).await;
        assert_eq!(run.status, AutomationRunStatus::Failed);
        assert!(run.ended_at.is_some());
        let error = run.error.as_deref().unwrap_or("");
        assert!(
            error.contains("absolute path"),
            "relative persisted workspace must fail closed: {error}"
        );
        assert!(
            tasks.list_tasks(None).await.is_empty(),
            "no task may be enqueued from a relative persisted workspace"
        );
        tasks.shutdown();
        Ok(())
    }

    #[tokio::test]
    async fn delayed_trigger_refuses_persisted_relative_workspace() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let tasks = TaskManager::start_with_executor(
            automation_task_config(dir.path().join("tasks")),
            Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(dir.path().join("automations"))?;
        let mut trigger = manager.create_trigger(CreateDelayedTriggerRequest {
            fire_at: Utc::now() + Duration::hours(1),
            message: "relative workspace continuation".to_string(),
            workspace: Some(PathBuf::from("relative/ws")),
            owner_session_id: Some("session-a".to_string()),
            parent_trigger_id: None,
        })?;
        trigger.fire_at = Utc::now() - Duration::minutes(1);
        manager.save_trigger(&trigger)?;
        let shared = Arc::new(Mutex::new(manager));

        fire_due_triggers_shared(&shared, &tasks).await?;

        let manager = shared.lock().await;
        let fired = manager.get_trigger(&trigger.trigger_id)?;
        assert_eq!(fired.status, DelayedTriggerStatus::Failed);
        assert!(fired.task_id.is_none());
        let error = fired.error.as_deref().unwrap_or("");
        assert!(
            error.contains("absolute path"),
            "relative persisted workspace must fail closed: {error}"
        );
        drop(manager);
        assert!(tasks.list_tasks(None).await.is_empty());
        tasks.shutdown();
        Ok(())
    }

    #[test]
    fn legacy_delayed_trigger_deserializes_without_owner() -> Result<()> {
        let now = Utc::now();
        let record: DelayedTriggerRecord = serde_json::from_value(serde_json::json!({
            "schema_version": CURRENT_TRIGGER_SCHEMA_VERSION,
            "trigger_id": "trig_legacy",
            "fire_at": (now + Duration::hours(1)).to_rfc3339(),
            "message": "legacy trigger",
            "status": "pending",
            "created_at": now.to_rfc3339(),
            "fired_at": null,
            "task_id": null,
            "thread_id": null,
            "error": null,
            "parent_trigger_id": null
        }))?;
        assert_eq!(record.owner_session_id, None);
        Ok(())
    }

    fn write_legacy_run_file(manager: &AutomationManager, run: &AutomationRunRecord) {
        let dir = manager.runs_dir_for(&run.automation_id).expect("runs dir");
        fs::create_dir_all(&dir).expect("create runs dir");
        fs::write(
            dir.join(format!("{}.json", run.id)),
            serde_json::to_string_pretty(run).expect("serialize run"),
        )
        .expect("write legacy run");
    }

    fn run_created_at(
        automation: &AutomationRecord,
        created_at: DateTime<Utc>,
    ) -> AutomationRunRecord {
        let mut run = queued_run_for(automation);
        run.created_at = created_at;
        run.scheduled_for = created_at;
        run
    }

    #[test]
    fn save_run_uses_sortable_names_and_migrates_legacy_files() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        let run = queued_run_for(&automation);

        write_legacy_run_file(&manager, &run);
        manager.save_run(&run).expect("save run");

        let dir = manager.runs_dir_for(&automation.id).expect("runs dir");
        let names: Vec<String> = fs::read_dir(&dir)
            .expect("read dir")
            .map(|entry| {
                entry
                    .expect("entry")
                    .file_name()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        let expected = format!("{}-{}.json", run_file_stamp(run.created_at), run.id);
        assert_eq!(names, vec![expected.clone()]);
        assert!(has_sortable_run_stem(expected.trim_end_matches(".json")));
        // Legacy uuid stems are not mistaken for sortable names.
        assert!(!has_sortable_run_stem(&run.id));
    }

    #[test]
    fn finish_scheduled_run_does_not_recreate_history_after_delete() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");
        let run = queued_run_for(&automation);

        // A completion from an earlier enqueue must not recreate live history
        // after deletion removed the definition.
        manager.delete_automation(&automation.id).expect("delete");
        manager
            .finish_scheduled_run(&run, Utc::now())
            .expect("finish");

        let runs = manager.list_runs(&automation.id, None).expect("list runs");
        assert!(
            runs.is_empty(),
            "final persistence must not resurrect deleted live history"
        );
        assert!(
            manager.get_automation(&automation.id).is_err(),
            "the deleted automation must not be resurrected"
        );
    }

    #[tokio::test]
    async fn forkguard_once_schedule_missed_while_offline_enqueues_exactly_one_run() -> Result<()> {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;
        // A one-shot missed while the process was offline has no future slot.
        // It must still produce its one durable task/run instead of being
        // silently advanced to `None` and paused.
        let due_at =
            Utc::now() - Duration::seconds(AUTOMATION_MISFIRE_GRACE_SECS.saturating_add(30));
        let automation = AutomationRecord {
            rrule: due_at
                .format("FREQ=ONCE;AT=%Y-%m-%dT%H:%M:%S+00:00")
                .to_string(),
            next_run_at: Some(due_at),
            created_at: due_at - Duration::minutes(5),
            updated_at: due_at - Duration::minutes(5),
            ..automation_record_with_settings(None, None, None, None)
        };
        manager
            .save_automation(&automation)
            .expect("save automation");
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));

        let _ = scheduler_tick_shared(&shared, &task_manager).await?;

        let task_id = {
            let manager = shared.lock().await;
            let runs = manager.list_runs(&automation.id, None)?;
            assert_eq!(runs.len(), 1, "the expired one-shot must form one run");
            assert_eq!(runs[0].scheduled_for, due_at);
            let task_id = runs[0]
                .task_id
                .clone()
                .expect("the run must reference its enqueued task");
            let updated = manager.get_automation(&automation.id)?;
            assert_eq!(updated.status, AutomationStatus::Paused);
            assert_eq!(updated.next_run_at, None);
            task_id
        };
        assert_eq!(task_manager.get_task(&task_id).await?.id, task_id);

        let _ = scheduler_tick_shared(&shared, &task_manager).await?;
        assert_eq!(
            shared.lock().await.list_runs(&automation.id, None)?.len(),
            1,
            "a completed one-shot slot must not enqueue twice"
        );

        task_manager.shutdown();
        Ok(())
    }

    #[test]
    fn scheduled_slot_revalidation_rejects_duplicate_stale_snapshot() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let now = Utc::now();
        let mut automation = automation_record_with_settings(None, None, None, None);
        automation.next_run_at = Some(now - Duration::seconds(10));
        manager.save_automation(&automation).expect("save");
        let first = manager
            .collect_due_runs(now)
            .expect("first snapshot")
            .into_iter()
            .next()
            .expect("first due run");
        let second = manager
            .collect_due_runs(now)
            .expect("second stale snapshot")
            .into_iter()
            .next()
            .expect("second due run");
        let mut lock = manager.mutation_lock().expect("mutation lock");
        let _guard = manager.acquire_mutation_lock(&mut lock).expect("lock");

        assert!(
            manager
                .prepare_scheduled_run_locked(&first.0, &first.1, now, None)
                .expect("first preparation")
                .is_some()
        );
        assert!(
            manager
                .prepare_scheduled_run_locked(&second.0, &second.1, now, None)
                .expect("second preparation")
                .is_none(),
            "the second snapshot must observe the first queued run before enqueue"
        );
        assert_eq!(
            manager.list_runs(&automation.id, None).expect("runs").len(),
            1
        );
    }

    #[test]
    fn get_runs_by_ids_finds_live_runs_past_the_newest_window() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        let base = Utc::now();

        // The OLDEST run is the long-running task; 25 newer runs stack on
        // top of it while it is still Running.
        let long_running = run_created_at(&automation, base - Duration::minutes(60));
        let mut long_running = long_running;
        long_running.status = AutomationRunStatus::Running;
        long_running.started_at = Some(base - Duration::minutes(60));
        manager.save_run(&long_running).expect("save live run");
        for i in 0..25 {
            let mut newer = run_created_at(&automation, base - Duration::minutes(30 - i as i64));
            newer.status = AutomationRunStatus::Completed;
            newer.ended_at = Some(base - Duration::minutes(29 - i as i64));
            manager.save_run(&newer).expect("save newer settled run");
        }

        let window = manager
            .list_runs(&automation.id, Some(25))
            .expect("windowed list");
        assert!(
            window.iter().all(|run| run.id != long_running.id),
            "the live run sits past the newest-25 window"
        );

        let wanted: std::collections::BTreeSet<String> =
            [long_running.id.clone()].into_iter().collect();
        let found = manager
            .get_runs_by_ids(&automation.id, &wanted)
            .expect("re-read live run");
        assert_eq!(found.len(), 1, "the run is found wherever it sits");
        assert_eq!(found[0].id, long_running.id);
        assert_eq!(found[0].status, AutomationRunStatus::Running);
    }

    #[test]
    fn get_runs_by_ids_ignores_non_json_noise() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        let run = queued_run_for(&automation);
        manager.save_run(&run).expect("save json run");

        let dir = manager.runs_dir_for(&automation.id).expect("runs dir");
        let json = dir
            .read_dir()
            .expect("list")
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .find(|path| path.extension().and_then(|ext| ext.to_str()) == Some("json"))
            .expect("json run file");
        let stem = json
            .file_stem()
            .and_then(|stem| stem.to_str())
            .expect("stem");
        fs::write(dir.join(format!("{stem}.tmp")), "not-json").expect("write tmp noise");
        fs::write(dir.join(format!("{stem}.json.bak")), "not-json").expect("write bak noise");

        let wanted: std::collections::BTreeSet<String> = [run.id.clone()].into_iter().collect();
        let found = manager
            .get_runs_by_ids(&automation.id, &wanted)
            .expect("noise must not poison the re-read");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, run.id);
    }

    #[test]
    fn list_runs_merges_legacy_and_sortable_files_newest_first() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        let base = Utc::now();

        // Legacy files sit at both ends of the timeline to prove the merge is
        // by created_at, not by file-name era.
        let legacy_oldest = run_created_at(&automation, base - Duration::minutes(30));
        let legacy_newest = run_created_at(&automation, base + Duration::minutes(30));
        write_legacy_run_file(&manager, &legacy_oldest);
        write_legacy_run_file(&manager, &legacy_newest);

        let sortable_old = run_created_at(&automation, base - Duration::minutes(20));
        let sortable_new = run_created_at(&automation, base + Duration::minutes(20));
        manager.save_run(&sortable_old).expect("save old");
        manager.save_run(&sortable_new).expect("save new");

        let all = manager.list_runs(&automation.id, None).expect("list all");
        let ids: Vec<&str> = all.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                legacy_newest.id.as_str(),
                sortable_new.id.as_str(),
                sortable_old.id.as_str(),
                legacy_oldest.id.as_str(),
            ]
        );

        let top_two = manager.list_runs(&automation.id, Some(2)).expect("list 2");
        let top_ids: Vec<&str> = top_two.iter().map(|run| run.id.as_str()).collect();
        assert_eq!(
            top_ids,
            vec![legacy_newest.id.as_str(), sortable_new.id.as_str()]
        );
    }

    #[test]
    fn list_runs_with_limit_skips_older_sortable_files_entirely() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        let base = Utc::now();

        let newest = run_created_at(&automation, base);
        manager.save_run(&newest).expect("save newest");

        // A corrupt sortable-named file older than the newest run: bounded
        // listing must never open it, while an unbounded listing fails.
        let dir = manager.runs_dir_for(&automation.id).expect("runs dir");
        let stale_stamp = run_file_stamp(base - Duration::minutes(5));
        fs::write(
            dir.join(format!("{stale_stamp}-{}.json", Uuid::new_v4())),
            "{ not json",
        )
        .expect("write corrupt run");

        let bounded = manager
            .list_runs(&automation.id, Some(1))
            .expect("bounded list must not read files beyond the limit");
        assert_eq!(bounded.len(), 1);
        assert_eq!(bounded[0].id, newest.id);

        assert!(manager.list_runs(&automation.id, None).is_err());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn enqueue_waits_for_shared_mutation_lock_and_uses_preallocated_task_id() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let root = tempdir.path().join("automations");
        let manager = AutomationManager::open(root.clone()).expect("manager");
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation).expect("save");
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));
        let other_process = AutomationManager::open(root).expect("second manager");
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            other_process
                .with_mutation_lock(|| {
                    held_tx.send(()).expect("report held lock");
                    release_rx.recv().expect("release lock");
                    Ok(())
                })
                .expect("hold mutation lock");
        });
        held_rx.recv().expect("lock held");

        let (entered_tx, mut entered_rx) = tokio::sync::oneshot::channel::<String>();
        let run_task = tokio::spawn({
            let shared = Arc::clone(&shared);
            let automation_id = automation.id.clone();
            async move {
                run_now_with(&shared, &automation_id, move |_, mut run| async move {
                    entered_tx
                        .send(run.task_id.clone().expect("preallocated task id"))
                        .expect("report queued task id");
                    run.status = AutomationRunStatus::Failed;
                    run.ended_at = Some(Utc::now());
                    run.error = Some("stubbed enqueue".to_string());
                    run
                })
                .await
            }
        });

        let entered_early =
            tokio::time::timeout(std::time::Duration::from_millis(100), &mut entered_rx)
                .await
                .is_ok();
        release_tx.send(()).expect("release mutation lock");
        holder.join().expect("lock holder");
        let queued_task_id = entered_rx.await.expect("enqueue entered");
        assert!(
            !entered_early,
            "definition-check and queued-save must wait for the shared mutation lock"
        );
        let run = run_task.await.expect("join").expect("run now");
        assert_eq!(run.task_id.as_deref(), Some(queued_task_id.as_str()));
        let persisted = shared
            .lock()
            .await
            .list_runs(&automation.id, None)
            .expect("runs");
        assert_eq!(persisted.len(), 1);
        assert_eq!(
            persisted[0].task_id.as_deref(),
            Some(queued_task_id.as_str())
        );
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reconcile_cannot_false_fail_fresh_enqueue_before_task_promotion() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;
        let automation = automation_record_with_settings(None, None, None, None);
        manager.save_automation(&automation)?;
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<String>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let run_task = tokio::spawn({
            let shared = Arc::clone(&shared);
            let task_manager = Arc::clone(&task_manager);
            let automation_id = automation.id.clone();
            async move {
                run_now_with(
                    &shared,
                    &automation_id,
                    move |automation, mut run| async move {
                        entered_tx
                            .send(run.task_id.clone().expect("preallocated task id"))
                            .expect("report queued run");
                        let _ = release_rx.await;
                        enqueue_run_task(&automation, &mut run, &task_manager).await;
                        run
                    },
                )
                .await
            }
        });
        let task_id = entered_rx.await.expect("queued run entered");
        let reconcile_task = tokio::spawn({
            let shared = Arc::clone(&shared);
            let task_manager = Arc::clone(&task_manager);
            async move { reconcile_run_statuses_shared(&shared, &task_manager).await }
        });

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let status = shared
            .lock()
            .await
            .list_runs(&automation.id, None)?
            .into_iter()
            .next()
            .expect("fresh run")
            .status;
        assert_eq!(
            status,
            AutomationRunStatus::Queued,
            "reconciliation must wait for the complete enqueue transaction"
        );

        release_tx.send(()).expect("release enqueue");
        let run = run_task.await.expect("join run")?;
        reconcile_task.await.expect("join reconcile")?;
        assert_eq!(run.task_id.as_deref(), Some(task_id.as_str()));
        assert_ne!(run.status, AutomationRunStatus::Failed);
        assert!(task_manager.get_task(&task_id).await.is_ok());
        let persisted = shared
            .lock()
            .await
            .list_runs(&automation.id, None)?
            .into_iter()
            .next()
            .expect("persisted run");
        assert_ne!(persisted.status, AutomationRunStatus::Failed);
        assert_eq!(persisted.error, None);
        task_manager.shutdown();
        Ok(())
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn slow_enqueue_stays_listable_and_delete_waits_then_refuses_active() -> Result<()> {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Slow enqueue".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: None,
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

        let run_task = tokio::spawn({
            let shared = Arc::clone(&shared);
            let automation_id = created.id.clone();
            async move {
                run_now_with(&shared, &automation_id, move |_, mut run| async move {
                    // Delayed task-manager stub: stall the enqueue await until
                    // the test has proven the manager mutex is free.
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                    run.status = AutomationRunStatus::Running;
                    run.started_at = Some(Utc::now());
                    run
                })
                .await
            }
        });

        entered_rx.await.expect("enqueue phase entered");

        let listed = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            shared.lock().await.list_automations()
        })
        .await
        .expect("list_automations must not block behind a slow enqueue")
        .expect("list automations");
        assert_eq!(listed.len(), 1);

        let (delete_tx, delete_rx) = std::sync::mpsc::channel();
        let delete_manager = AutomationManager::open(tempdir.path().to_path_buf())?;
        let delete_id = created.id.clone();
        let delete_task = std::thread::spawn(move || {
            delete_tx
                .send(delete_manager.delete_automation(&delete_id))
                .expect("delete result");
        });
        assert!(
            delete_rx
                .recv_timeout(std::time::Duration::from_millis(100))
                .is_err(),
            "delete serializes behind the complete enqueue transaction"
        );

        release_tx.send(()).expect("release stub");
        let run = run_task.await.expect("join").expect("run now");
        assert!(matches!(run.status, AutomationRunStatus::Running));
        let delete_error = delete_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("delete completed")
            .expect_err("a running run must refuse deletion after the transaction");
        assert!(delete_error.to_string().contains("Refusing to delete"));
        delete_task.join().expect("delete thread");

        let manager = shared.lock().await;
        let runs = manager.list_runs(&created.id, None).expect("list runs");
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].id, run.id);
        assert!(matches!(runs[0].status, AutomationRunStatus::Running));
        let automation = manager.get_automation(&created.id).expect("automation");
        assert_eq!(automation.last_run_at, None);
        Ok(())
    }

    #[tokio::test]
    async fn watcher_noop_completion_removes_run_row() -> Result<()> {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationWatcherNoopExecutor),
        )
        .await?;
        let mut automation = automation_record_with_settings(None, None, None, None);
        automation.delivery_mode = Some(AutomationDeliveryMode::Watcher);
        automation.next_run_at = Some(Utc::now() - Duration::seconds(1));
        let manager = AutomationManager::open(tempdir.path().join("automations")).expect("manager");
        manager
            .save_automation(&automation)
            .expect("save automation");
        let shared: SharedAutomationManager = Arc::new(Mutex::new(manager));

        let _ = scheduler_tick_shared(&shared, &task_manager).await?;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        reconcile_run_statuses_shared(&shared, &task_manager).await?;

        let manager = shared.lock().await;
        assert!(
            manager.list_runs(&automation.id, None)?.is_empty(),
            "watcher no-op must not leave a phantom run row"
        );
        let updated = manager.get_automation(&automation.id)?;
        assert!(
            updated.next_run_at.is_some(),
            "watcher should keep scheduling"
        );
        assert_eq!(
            updated.last_run_at, None,
            "no-op checks are not reportable runs"
        );
        drop(manager);
        task_manager.shutdown();
        Ok(())
    }

    #[test]
    fn default_automations_dir_honors_codewhale_home_as_hard_override() {
        let _lock = crate::test_support::lock_test_env();
        let tmp = tempfile::TempDir::new().unwrap();
        // SAFETY: serialised by lock_test_env.
        unsafe {
            std::env::remove_var("DEEPSEEK_AUTOMATIONS_DIR");
            std::env::set_var("CODEWHALE_HOME", tmp.path());
        }
        // $CODEWHALE_HOME IS the home dir (no ".codewhale" appended); the
        // legacy ~/.deepseek fallback is bypassed entirely.
        assert_eq!(default_automations_dir(), tmp.path().join("automations"));
        // SAFETY: cleanup under the same lock.
        unsafe {
            std::env::remove_var("CODEWHALE_HOME");
        }
    }

    #[test]
    fn default_automations_dir_prefers_deepseek_automations_dir_over_codewhale_home() {
        let _lock = crate::test_support::lock_test_env();
        let tmp = tempfile::TempDir::new().unwrap();
        // SAFETY: serialised by lock_test_env.
        unsafe {
            std::env::set_var("DEEPSEEK_AUTOMATIONS_DIR", tmp.path());
            std::env::set_var("CODEWHALE_HOME", "/should/not/be/used");
        }
        // The most-specific override wins over the base-data-dir override.
        assert_eq!(default_automations_dir(), tmp.path());
        // SAFETY: cleanup under the same lock.
        unsafe {
            std::env::remove_var("DEEPSEEK_AUTOMATIONS_DIR");
            std::env::remove_var("CODEWHALE_HOME");
        }
    }

    /// The crash window between `save_run` (reservation persisted) and
    /// `enqueue_run_task` (task promoted) must not consume the slot (review
    /// 6255017535, P2-1): startup reconciliation fails the unpromoted
    /// reservation's task as durably absent, and counting that run as
    /// dispatch proof let the first tick advance a one-shot past its only
    /// slot. The tick must retry the SAME reservation (same run id, same
    /// preallocated task id) while the task is absent; once the task is
    /// durably promoted the legacy semantics hold — the run proves dispatch
    /// and the slot advances (a one-shot pauses, having run).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unpromoted_reservation_retries_its_slot_a_promoted_one_advances() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(tempdir.path().join("tasks")),
            std::sync::Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;

        let now = Utc::now();
        let due = now - chrono::Duration::seconds(30);
        let mut automation = automation_record_with_settings(None, None, None, None);
        automation.rrule = format!("FREQ=ONCE;AT={}", due.to_rfc3339());
        automation.next_run_at = Some(due);
        manager.save_automation(&automation)?;

        // The crash-window shape: the reservation is persisted, the task
        // was never promoted.
        let reservation = new_run_record(&automation.id, due, now);
        let task_id = reservation.task_id.clone().expect("preallocated id");
        manager.save_run(&reservation)?;
        assert!(
            !task_manager.durable_task_exists(&task_id)?,
            "fixture precondition: the preallocated task is not durably present"
        );

        let (mut due_runs, _) = manager.collect_due_runs_and_pending(now, Some(&task_manager))?;
        assert_eq!(
            due_runs.len(),
            1,
            "the slot must stay deliverable despite the persisted reservation"
        );
        assert_eq!(
            due_runs[0].1.id, reservation.id,
            "the SAME reservation is retried, not a fresh run"
        );
        assert_eq!(due_runs[0].1.task_id, Some(task_id.clone()));
        let reloaded = manager.get_automation(&automation.id)?;
        assert_eq!(
            reloaded.next_run_at,
            Some(due),
            "the slot is preserved, not advanced past the one-shot's only run"
        );

        // Contrast: once the task is durably promoted (crash after
        // promotion, before the finishing save), the run proves dispatch and
        // the slot advances — for a one-shot that means paused-with-run.
        let (automation_snapshot, mut promoted) = due_runs.remove(0);
        enqueue_run_task(&automation_snapshot, &mut promoted, &task_manager).await;
        assert_eq!(promoted.status, AutomationRunStatus::Running);
        assert!(task_manager.durable_task_exists(&task_id)?);
        manager.save_run(&promoted)?;

        let (due_runs, _) = manager.collect_due_runs_and_pending(now, Some(&task_manager))?;
        assert!(
            due_runs.is_empty(),
            "a promoted run proves dispatch; the slot advances"
        );
        let reloaded = manager.get_automation(&automation.id)?;
        assert_eq!(reloaded.next_run_at, None);
        assert_eq!(reloaded.status, AutomationStatus::Paused);
        task_manager.shutdown();
        Ok(())
    }

    /// `update_automation` (pause/resume/edit) must serialize on the same
    /// file transaction every other definition writer uses (review
    /// 6255017535, P2-2): run-now's completion holds the transaction across
    /// its enqueue await and then rewrites the whole record, so a pause
    /// serializing only on the shared manager mutex could land inside the
    /// read-to-write window and be silently overwritten back to Active.
    /// Pinned with an externally held transaction: the pause must block
    /// until it releases, then land.
    #[test]
    fn update_automation_serializes_on_the_file_transaction() {
        let tempdir = tempfile::tempdir().expect("tempdir");
        let manager = AutomationManager::open(tempdir.path().to_path_buf()).expect("manager");
        let created = manager
            .create_automation(CreateAutomationRequest {
                name: "Pause serialization".to_string(),
                prompt: "prompt".to_string(),
                rrule: "FREQ=HOURLY;INTERVAL=1".to_string(),
                cwds: Vec::new(),
                model: None,
                model_provider: None,
                model_provider_id: None,
                mode: None,
                allow_shell: None,
                trust_mode: None,
                auto_approve: None,
                delivery_mode: None,
                status: Some(AutomationStatus::Active),
            })
            .expect("create");

        let mut lock = manager.mutation_lock().expect("mutation lock");
        let guard = manager
            .acquire_mutation_lock(&mut lock)
            .expect("hold the transaction");

        let other = AutomationManager::open(tempdir.path().to_path_buf()).expect("second handle");
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let id = created.id.clone();
        let handle = std::thread::spawn(move || {
            let _ = done_tx.send(other.pause_automation(&id));
        });
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(
            done_rx.try_recv().is_err(),
            "pause must block while the file transaction is externally held — \
             without that it lands inside run-now's completion window and is \
             overwritten back to Active"
        );
        drop(guard);
        let paused = done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("pause completes once the transaction releases")
            .expect("pause succeeds");
        assert_eq!(paused.status, AutomationStatus::Paused);
        handle.join().expect("pause thread joins");
        let reloaded = manager.get_automation(&created.id).expect("reload");
        assert_eq!(
            reloaded.status, paused.status,
            "the acknowledged pause is the final state"
        );
    }

    /// An automation whose run history is unreadable or newer-schema must
    /// neither abort the tick ahead of healthy due schedules nor look like
    /// "no active runs" — its slot stays untouched (fail closed for THAT
    /// automation) while healthy automations enqueue (review 6255017535,
    /// P2-3).
    #[test]
    fn unreadable_history_skips_that_automation_and_keeps_healthy_ticks() -> Result<()> {
        let tempdir = tempfile::tempdir()?;
        let manager = AutomationManager::open(tempdir.path().join("automations"))?;

        let now = Utc::now();
        let due = now - chrono::Duration::seconds(30);
        let mut healthy = automation_record_with_settings(None, None, None, None);
        healthy.next_run_at = Some(due);
        manager.save_automation(&healthy)?;
        let mut poisoned = automation_record_with_settings(None, None, None, None);
        poisoned.next_run_at = Some(due);
        manager.save_automation(&poisoned)?;

        let runs_dir = manager.runs_dir_for(&poisoned.id)?;
        fs::create_dir_all(&runs_dir)?;
        fs::write(runs_dir.join("corrupt.json"), "not json at all")?;

        let (due_runs, _pending) = manager.collect_due_runs_and_pending(now, None)?;
        assert_eq!(
            due_runs.len(),
            1,
            "the healthy automation still enqueues past a poisoned sibling"
        );
        assert_eq!(due_runs[0].0.id, healthy.id);
        let reloaded = manager.get_automation(&poisoned.id)?;
        assert_eq!(
            reloaded.next_run_at,
            Some(due),
            "the poisoned automation's slot is neither advanced nor duplicated — \
             retried on the next tick"
        );
        Ok(())
    }
    #[tokio::test]
    async fn forkguard_completed_immediate_run_does_not_skip_a_due_appointment() -> Result<()> {
        let root = tempfile::tempdir()?;
        let manager = AutomationManager::open(root.path().join("automations"))?;
        let task_manager = TaskManager::start_with_executor(
            automation_task_config(root.path().join("tasks")),
            Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let due_at = Utc::now() - Duration::seconds(1);
        let mut appointment = automation_record_with_settings(None, None, None, None);
        appointment.rrule = format!("FREQ=ONCE;AT={}", due_at.to_rfc3339());
        appointment.next_run_at = Some(due_at);
        manager.save_automation(&appointment)?;
        let shared = Arc::new(Mutex::new(manager));
        let manual = run_now_shared(&shared, &appointment.id, &task_manager).await?;
        let manual_task_id = manual.task_id.as_deref().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if task_manager.get_task(manual_task_id).await?.status == TaskStatus::Completed {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await??;
        assert_eq!(
            shared.lock().await.list_runs(&appointment.id, None)?[0].status,
            AutomationRunStatus::Running
        );
        scheduler_tick_shared(&shared, &task_manager).await?;
        {
            let manager = shared.lock().await;
            let runs = manager.list_runs(&appointment.id, None)?;
            assert_eq!(runs.len(), 2);
            assert!(runs.iter().any(|run| {
                run.scheduled_for == due_at && run.task_id.as_deref() != Some(manual_task_id)
            }));
            assert_eq!(manager.get_automation(&appointment.id)?.next_run_at, None);
        }
        task_manager.shutdown();
        Ok(())
    }

    #[test]
    fn forkguard_old_scheduled_run_keeps_the_new_schedule_and_its_own_receipt() -> Result<()> {
        let now = Utc.with_ymd_and_hms(2025, 1, 10, 12, 0, 2).unwrap();
        let due = now - Duration::seconds(32);
        for change in ["new-rule", "new-slot", "paused"] {
            let tempdir = tempfile::tempdir()?;
            let manager = AutomationManager::open(tempdir.path().to_path_buf())?;
            let mut automation = automation_record_with_settings(None, None, None, None);
            automation.rrule = format!("FREQ=ONCE;AT={}", due.to_rfc3339());
            automation.next_run_at = Some(due);
            manager.save_automation(&automation)?;
            let (_, mut run) = manager.collect_due_runs(now)?.pop().unwrap();
            run.task_id = Some("owned-enqueue-fixture".to_owned());

            let edited_at = now + Duration::milliseconds(500);
            automation.updated_at = edited_at;
            match change {
                "new-rule" => {
                    let local = now.with_timezone(&Local);
                    automation.rrule = format!(
                        "FREQ=WEEKLY;BYDAY=MO,TU,WE,TH,FR,SA,SU;BYHOUR={};BYMINUTE={}",
                        local.hour(),
                        local.minute(),
                    );
                    automation.next_run_at = Some(
                        AutomationSchedule::parse_rrule(&automation.rrule)?
                            .next_after_with_anchor(edited_at, automation.created_at)?,
                    );
                    automation.prompt = "replace the old appointment".into();
                }
                "new-slot" => automation.next_run_at = Some(now + Duration::hours(1)),
                "paused" => {
                    automation.status = AutomationStatus::Paused;
                    automation.next_run_at = None;
                }
                _ => unreachable!(),
            }
            manager.save_automation(&automation)?;
            run.status = AutomationRunStatus::Running;
            manager.finish_scheduled_run(&run, now + Duration::seconds(1))?;

            let saved = manager.get_automation(&automation.id)?;
            assert_eq!(saved.status, automation.status);
            assert_eq!(saved.next_run_at, automation.next_run_at);
            assert_eq!(saved.updated_at, edited_at);
            assert_eq!(saved.prompt, automation.prompt);
            let runs = manager.list_runs(&automation.id, None)?;
            assert_eq!(runs.len(), 1);
            assert_eq!(runs[0].id, run.id);
            assert_eq!(runs[0].task_id, run.task_id);
        }
        Ok(())
    }

    #[test]
    fn forkguard_scheduled_enqueue_rechecks_pause_after_collecting_a_due_slot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let manager = AutomationManager::open(dir.path().into())?;
        let mut record = automation_record_with_settings(None, None, None, None);
        let now = Utc::now();
        record.next_run_at = Some(now);
        manager.save_automation(&record)?;
        let (snapshot, run) = manager.collect_due_runs(now)?.pop().unwrap();
        manager.pause_automation(&snapshot.id)?;
        assert!(
            manager
                .with_mutation_lock(
                    || manager.prepare_scheduled_run_locked(&snapshot, &run, now, None)
                )?
                .is_none()
        );
        assert!(manager.list_runs(&snapshot.id, None)?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn forkguard_scheduled_enqueue_recovers_the_committed_task_after_receipt_write_failure()
    -> Result<()> {
        assert_receipt_recovery(false, false).await
    }

    #[tokio::test]
    async fn forkguard_recovered_terminal_receipt_does_not_skip_a_due_reappointment() -> Result<()>
    {
        assert_receipt_recovery(true, false).await
    }

    #[tokio::test]
    async fn forkguard_host_startup_recovers_published_receipts_without_dispatching_new_tasks()
    -> Result<()> {
        assert_receipt_recovery(true, true).await
    }

    async fn assert_receipt_recovery(replace: bool, startup: bool) -> Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("automations");
        let manager = AutomationManager::open(root.clone())?;
        let tasks = TaskManager::start_with_executor(
            automation_task_config(dir.path().join("tasks")),
            Arc::new(AutomationNoopExecutor),
        )
        .await?;
        let now = Utc::now();
        let due = now - Duration::minutes(2);
        let mut record = automation_record_with_settings(None, None, None, None);
        record.rrule = format!("FREQ=ONCE;AT={}", due.to_rfc3339());
        record.next_run_at = Some(due);
        manager.save_automation(&record)?;
        let mut run = new_run_record(&record.id, due, now);
        manager.save_run(&run)?;
        enqueue_run_task(&record, &mut run, &tasks).await;
        let id = run.task_id.as_deref().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            while tasks.get_task(id).await?.status != TaskStatus::Completed {
                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            }
            anyhow::Ok(())
        })
        .await??;
        // Reopen after promotion, without the post-enqueue receipt write.
        if replace {
            let next = now - Duration::seconds(5);
            record.next_run_at = Some(next);
            record.rrule = format!("FREQ=ONCE;AT={}", next.to_rfc3339());
            manager.save_automation(&record)?;
        }
        let shared = Arc::new(Mutex::new(AutomationManager::open(root)?));
        recover_scheduled_enqueue_receipts(&shared, &tasks).await?;
        let runs = manager.list_runs(&record.id, None)?;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].task_id, run.task_id);
        assert_eq!(runs[0].status, AutomationRunStatus::Completed);
        assert_eq!(tasks.list_tasks(None).await.len(), 1);
        if !startup {
            scheduler_tick_shared(&shared, &tasks).await?;
            assert_eq!(
                tasks.list_tasks(None).await.len(),
                if replace { 2 } else { 1 }
            );
        }
        tasks.shutdown();
        Ok(())
    }
}
