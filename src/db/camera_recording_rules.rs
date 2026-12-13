use anyhow::{anyhow, Result};
use chrono::{DateTime, Datelike, Local, Timelike, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionLogic {
    All,
    Any,
}

impl ConditionLogic {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Any => "any",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value {
            "all" => Self::All,
            _ => Self::Any,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ConditionOperator {
    ChangedTo,
    ChangedFromTo,
    Is,
    IsNot,
    Contains,
    Above,
    Below,
}

impl ConditionOperator {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ChangedTo => "changed_to",
            Self::ChangedFromTo => "changed_from_to",
            Self::Is => "is",
            Self::IsNot => "is_not",
            Self::Contains => "contains",
            Self::Above => "above",
            Self::Below => "below",
        }
    }

    pub fn from_str(value: &str) -> Self {
        match value {
            "changed_from_to" => Self::ChangedFromTo,
            "is" => Self::Is,
            "is_not" => Self::IsNot,
            "contains" => Self::Contains,
            "above" => Self::Above,
            "below" => Self::Below,
            _ => Self::ChangedTo,
        }
    }

    pub fn is_event_operator(self) -> bool {
        matches!(self, Self::ChangedTo | Self::ChangedFromTo)
    }
}

pub const ACTIVE_TIME_ALL_DAYS_MASK: i64 = 0b111_1111;
pub const DEFAULT_PRE_ROLL_SECONDS: i64 = 15;
pub const MAX_PRE_ROLL_SECONDS: i64 = 60;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordingRuleActiveTime {
    pub enabled: bool,
    pub from_minute: i64,
    pub to_minute: i64,
    pub days_mask: i64,
}

impl RecordingRuleActiveTime {
    pub fn always() -> Self {
        Self {
            enabled: false,
            from_minute: 0,
            to_minute: 0,
            days_mask: ACTIVE_TIME_ALL_DAYS_MASK,
        }
    }

    pub fn window(from_minute: i64, to_minute: i64, days_mask: i64) -> Result<Self> {
        validate_active_time_window(from_minute, to_minute, days_mask)?;
        Ok(Self {
            enabled: true,
            from_minute,
            to_minute,
            days_mask,
        })
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct RecordingRule {
    pub id: i64,
    pub name: String,
    pub camera_id: i64,
    pub condition_logic: String,
    pub tail_seconds: i64,
    pub max_segment_seconds: i64,
    pub cooldown_s: i64,
    pub retention_days: i64,
    pub enabled: i64,
    pub notify_enabled: i64,
    pub noise_enabled: i64,
    pub active_time_enabled: i64,
    pub active_from_minute: Option<i64>,
    pub active_to_minute: Option<i64>,
    pub active_days_mask: i64,
    pub pre_roll_enabled: i64,
    pub pre_roll_seconds: i64,
    pub noise_summary_sent_at: Option<DateTime<Utc>>,
    pub last_completed_at: Option<DateTime<Utc>>,
    pub deleted_at: Option<DateTime<Utc>>,
}

impl RecordingRule {
    pub fn logic(&self) -> ConditionLogic {
        ConditionLogic::from_str(&self.condition_logic)
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled != 0 && self.deleted_at.is_none()
    }

    pub fn notifications_enabled(&self) -> bool {
        self.notify_enabled != 0
    }

    pub fn noise_enabled(&self) -> bool {
        self.noise_enabled != 0
    }

    pub fn pre_roll_enabled(&self) -> bool {
        self.pre_roll_enabled != 0 && self.normalized_pre_roll_seconds() > 0
    }

    pub fn normalized_pre_roll_seconds(&self) -> i64 {
        self.pre_roll_seconds.clamp(0, MAX_PRE_ROLL_SECONDS)
    }

    pub fn active_time(&self) -> RecordingRuleActiveTime {
        if self.active_time_enabled == 0 {
            return RecordingRuleActiveTime::always();
        }

        RecordingRuleActiveTime {
            enabled: true,
            from_minute: self.active_from_minute.unwrap_or(-1),
            to_minute: self.active_to_minute.unwrap_or(-1),
            days_mask: self.active_days_mask,
        }
    }
}

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct RecordingRuleCondition {
    pub id: i64,
    pub rule_id: i64,
    pub entity_id: String,
    pub operator: String,
    pub from_state: Option<String>,
    pub to_state: Option<String>,
    pub value: Option<String>,
}

impl RecordingRuleCondition {
    pub fn operator(&self) -> ConditionOperator {
        ConditionOperator::from_str(&self.operator)
    }
}

pub struct NewRecordingRule<'a> {
    pub name: &'a str,
    pub camera_id: i64,
    pub condition_logic: ConditionLogic,
    pub tail_seconds: i64,
    pub max_segment_seconds: i64,
    pub cooldown_s: i64,
    pub retention_days: i64,
    pub pre_roll_enabled: bool,
    pub pre_roll_seconds: i64,
}

pub struct NewRecordingCondition<'a> {
    pub rule_id: i64,
    pub entity_id: &'a str,
    pub operator: ConditionOperator,
    pub from_state: Option<&'a str>,
    pub to_state: Option<&'a str>,
    pub value: Option<&'a str>,
}

pub struct NewRecordingConditionDraft<'a> {
    pub entity_id: &'a str,
    pub operator: ConditionOperator,
    pub from_state: Option<&'a str>,
    pub to_state: Option<&'a str>,
    pub value: Option<&'a str>,
}

pub async fn create_rule(rule: NewRecordingRule<'_>, pool: &SqlitePool) -> Result<i64> {
    let result = sqlx::query(
        r#"
        INSERT INTO camera_recording_rules (
            name, camera_id, condition_logic, tail_seconds, max_segment_seconds,
            cooldown_s, retention_days, pre_roll_enabled, pre_roll_seconds, enabled, updated_at
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, CURRENT_TIMESTAMP)
        "#,
    )
    .bind(rule.name.trim())
    .bind(rule.camera_id)
    .bind(rule.condition_logic.as_str())
    .bind(rule.tail_seconds)
    .bind(rule.max_segment_seconds)
    .bind(rule.cooldown_s)
    .bind(rule.retention_days)
    .bind(if rule.pre_roll_enabled { 1 } else { 0 })
    .bind(rule.pre_roll_seconds.clamp(0, MAX_PRE_ROLL_SECONDS))
    .execute(pool)
    .await?;

    Ok(result.last_insert_rowid())
}

#[allow(dead_code)]
pub async fn create_rule_with_conditions_and_group(
    rule: NewRecordingRule<'_>,
    conditions: &[NewRecordingConditionDraft<'_>],
    group_id: Option<i64>,
    pool: &SqlitePool,
) -> Result<i64> {
    let group_ids = group_id.into_iter().collect::<Vec<_>>();
    create_rule_with_conditions_and_groups(rule, conditions, &group_ids, pool).await
}

pub async fn create_rule_with_conditions_and_groups(
    rule: NewRecordingRule<'_>,
    conditions: &[NewRecordingConditionDraft<'_>],
    group_ids: &[i64],
    pool: &SqlitePool,
) -> Result<i64> {
    let mut tx = pool.begin().await?;
    let id = insert_rule_bundle(rule, conditions, group_ids, &mut tx).await?;
    tx.commit().await?;
    Ok(id)
}

async fn insert_rule_bundle(
    rule: NewRecordingRule<'_>,
    conditions: &[NewRecordingConditionDraft<'_>],
    group_ids: &[i64],
    connection: &mut sqlx::SqliteConnection,
) -> Result<i64> {
    if conditions.is_empty() {
        return Err(anyhow!("Recording rule must have at least one condition"));
    }

    let result = sqlx::query(
        r#"
        INSERT INTO camera_recording_rules (
            name, camera_id, condition_logic, tail_seconds, max_segment_seconds,
            cooldown_s, retention_days, pre_roll_enabled, pre_roll_seconds, enabled, updated_at
        )
        VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, 1, CURRENT_TIMESTAMP)
        "#,
    )
    .bind(rule.name.trim())
    .bind(rule.camera_id)
    .bind(rule.condition_logic.as_str())
    .bind(rule.tail_seconds)
    .bind(rule.max_segment_seconds)
    .bind(rule.cooldown_s)
    .bind(rule.retention_days)
    .bind(if rule.pre_roll_enabled { 1 } else { 0 })
    .bind(rule.pre_roll_seconds.clamp(0, MAX_PRE_ROLL_SECONDS))
    .execute(&mut *connection)
    .await?;
    let rule_id = result.last_insert_rowid();

    for condition in conditions {
        sqlx::query(
            r#"
            INSERT INTO camera_recording_rule_conditions (
                rule_id, entity_id, operator, from_state, to_state, value
            )
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(rule_id)
        .bind(condition.entity_id.trim())
        .bind(condition.operator.as_str())
        .bind(condition.from_state.map(str::trim))
        .bind(condition.to_state.map(str::trim))
        .bind(condition.value.map(str::trim))
        .execute(&mut *connection)
        .await?;
    }

    for group_id in group_ids {
        let result = sqlx::query(
            r#"
            INSERT INTO camera_recording_rule_group_items (rule_id, group_id)
            SELECT ?, ?
            WHERE EXISTS (
                SELECT 1 FROM camera_recording_rule_groups WHERE id = ?
            )
            "#,
        )
        .bind(rule_id)
        .bind(group_id)
        .bind(group_id)
        .execute(&mut *connection)
        .await?;

        if result.rows_affected() == 0 {
            return Err(anyhow!("Recording rule group not found"));
        }
    }

    Ok(rule_id)
}

/// Claim the draft and save every part of a rule in the same SQLite transaction.
/// Retrying a successfully committed draft returns its original rule ID.
#[allow(clippy::too_many_arguments)]
pub async fn commit_rule_draft(
    draft_id: i64,
    owner: u64,
    revision: i64,
    room_id: i64,
    rule: NewRecordingRule<'_>,
    conditions: &[NewRecordingConditionDraft<'_>],
    group_ids: &[i64],
    active_time: RecordingRuleActiveTime,
    pool: &SqlitePool,
) -> Result<i64> {
    if !active_time_is_valid(active_time) {
        return Err(anyhow!("Invalid active time"));
    }
    let mut tx = pool.begin().await?;
    let now = Utc::now().timestamp();
    // Take the SQLite write lock before reading the idempotency result.
    sqlx::query("UPDATE ui_drafts SET revision=revision WHERE id=? AND owner_id=?")
        .bind(draft_id)
        .bind(owner as i64)
        .execute(&mut *tx)
        .await?;
    let saved: Option<(String, i64, Option<i64>)> = sqlx::query_as(
        "SELECT status,revision,committed_target_id FROM ui_drafts WHERE id=? AND owner_id=? AND kind='recording_rule' AND expires_at>CAST(strftime('%s','now') AS INTEGER)"
    ).bind(draft_id).bind(owner as i64).fetch_optional(&mut *tx).await?;
    let Some((status, current_revision, target)) = saved else {
        return Err(anyhow!("Draft expired"));
    };
    if status == "saved" {
        return target.ok_or_else(|| anyhow!("Saved draft has no result"));
    }
    if !matches!(status.as_str(), "editing" | "review") || current_revision != revision {
        return Err(anyhow!("Draft changed; reopen its current version"));
    }
    let camera_valid: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM cameras WHERE id=? AND room_id=? AND enabled!=0)",
    )
    .bind(rule.camera_id)
    .bind(room_id)
    .fetch_one(&mut *tx)
    .await?;
    if !camera_valid {
        return Err(anyhow!("Camera is unavailable in the selected room"));
    }
    for condition in conditions {
        let exists: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM devices WHERE entity_id=? AND archived=0)",
        )
        .bind(condition.entity_id)
        .fetch_one(&mut *tx)
        .await?;
        if !exists {
            return Err(anyhow!(
                "Condition source is unavailable: {}",
                condition.entity_id
            ));
        }
        if matches!(
            condition.operator,
            ConditionOperator::Above | ConditionOperator::Below
        ) && !condition
            .value
            .and_then(|v| v.parse::<f64>().ok())
            .is_some_and(f64::is_finite)
        {
            return Err(anyhow!("Condition requires a finite numeric threshold"));
        }
    }
    let rule_id = insert_rule_bundle(rule, conditions, group_ids, &mut tx).await?;
    sqlx::query("UPDATE camera_recording_rules SET active_time_enabled=?,active_from_minute=?,active_to_minute=?,active_days_mask=? WHERE id=?")
        .bind(active_time.enabled).bind(active_time.from_minute).bind(active_time.to_minute).bind(active_time.days_mask).bind(rule_id)
        .execute(&mut *tx).await?;
    sqlx::query("UPDATE ui_drafts SET status='saved',committed_target_id=?,revision=revision+1,updated_at=? WHERE id=?")
        .bind(rule_id).bind(now).bind(draft_id).execute(&mut *tx).await?;
    sqlx::query("INSERT INTO activity_log(user_id,kind,entity_type,entity_id,action,status) VALUES(?,'ui_draft','draft',?,'draft.commit','ok')")
        .bind(owner as i64).bind(draft_id.to_string()).execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(rule_id)
}

pub async fn add_condition(condition: NewRecordingCondition<'_>, pool: &SqlitePool) -> Result<i64> {
    let result = sqlx::query(
        r#"
        INSERT INTO camera_recording_rule_conditions (
            rule_id, entity_id, operator, from_state, to_state, value
        )
        VALUES (?, ?, ?, ?, ?, ?)
        "#,
    )
    .bind(condition.rule_id)
    .bind(condition.entity_id.trim())
    .bind(condition.operator.as_str())
    .bind(condition.from_state.map(str::trim))
    .bind(condition.to_state.map(str::trim))
    .bind(condition.value.map(str::trim))
    .execute(pool)
    .await?;

    Ok(result.last_insert_rowid())
}

pub async fn list_rules(pool: &SqlitePool) -> Result<Vec<RecordingRule>> {
    Ok(sqlx::query_as::<_, RecordingRule>(
        r#"
        SELECT id, name, camera_id, condition_logic, tail_seconds, max_segment_seconds,
               cooldown_s, retention_days, enabled, notify_enabled, noise_enabled,
               active_time_enabled, active_from_minute, active_to_minute, active_days_mask,
               pre_roll_enabled, pre_roll_seconds,
               noise_summary_sent_at, last_completed_at, deleted_at
        FROM camera_recording_rules
        WHERE deleted_at IS NULL
        ORDER BY name
        "#,
    )
    .fetch_all(pool)
    .await?)
}

pub async fn get_rule(rule_id: i64, pool: &SqlitePool) -> Result<Option<RecordingRule>> {
    Ok(sqlx::query_as::<_, RecordingRule>(
        r#"
        SELECT id, name, camera_id, condition_logic, tail_seconds, max_segment_seconds,
               cooldown_s, retention_days, enabled, notify_enabled, noise_enabled,
               active_time_enabled, active_from_minute, active_to_minute, active_days_mask,
               pre_roll_enabled, pre_roll_seconds,
               noise_summary_sent_at, last_completed_at, deleted_at
        FROM camera_recording_rules
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?)
}

pub async fn get_rule_for_room(
    rule_id: i64,
    room_id: i64,
    pool: &SqlitePool,
) -> Result<Option<RecordingRule>> {
    Ok(sqlx::query_as::<_, RecordingRule>(
        r#"
        SELECT r.id, r.name, r.camera_id, r.condition_logic, r.tail_seconds, r.max_segment_seconds,
               r.cooldown_s, r.retention_days, r.enabled, r.notify_enabled, r.noise_enabled,
               r.active_time_enabled, r.active_from_minute, r.active_to_minute, r.active_days_mask,
               r.pre_roll_enabled, r.pre_roll_seconds,
               r.noise_summary_sent_at, r.last_completed_at, r.deleted_at
        FROM camera_recording_rules r
        JOIN cameras c ON c.id = r.camera_id
        WHERE r.id = ?
          AND r.deleted_at IS NULL
          AND c.room_id = ?
          AND c.enabled != 0
        "#,
    )
    .bind(rule_id)
    .bind(room_id)
    .fetch_optional(pool)
    .await?)
}

pub async fn list_conditions(
    rule_id: i64,
    pool: &SqlitePool,
) -> Result<Vec<RecordingRuleCondition>> {
    Ok(sqlx::query_as::<_, RecordingRuleCondition>(
        r#"
        SELECT id, rule_id, entity_id, operator, from_state, to_state, value
        FROM camera_recording_rule_conditions
        WHERE rule_id = ?
        ORDER BY id
        "#,
    )
    .bind(rule_id)
    .fetch_all(pool)
    .await?)
}

pub async fn delete_condition(rule_id: i64, condition_id: i64, pool: &SqlitePool) -> Result<()> {
    let condition_count: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM camera_recording_rule_conditions WHERE rule_id = ?",
    )
    .bind(rule_id)
    .fetch_one(pool)
    .await?;

    if condition_count <= 1 {
        return Err(anyhow!("Recording rule must keep at least one condition"));
    }

    let result =
        sqlx::query("DELETE FROM camera_recording_rule_conditions WHERE id = ? AND rule_id = ?")
            .bind(condition_id)
            .bind(rule_id)
            .execute(pool)
            .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule condition not found"));
    }

    Ok(())
}

pub async fn find_candidate_rules_by_entity(
    entity_id: &str,
    pool: &SqlitePool,
) -> Result<Vec<(RecordingRule, Vec<RecordingRuleCondition>)>> {
    let rules = sqlx::query_as::<_, RecordingRule>(
        r#"
        SELECT DISTINCT r.id, r.name, r.camera_id, r.condition_logic, r.tail_seconds,
               r.max_segment_seconds, r.cooldown_s, r.retention_days, r.enabled, r.notify_enabled,
               r.noise_enabled, r.active_time_enabled, r.active_from_minute, r.active_to_minute,
               r.active_days_mask, r.pre_roll_enabled, r.pre_roll_seconds,
               r.noise_summary_sent_at, r.last_completed_at, r.deleted_at
        FROM camera_recording_rules r
        JOIN camera_recording_rule_conditions c ON c.rule_id = r.id
        JOIN cameras camera ON camera.id = r.camera_id AND camera.enabled != 0
        WHERE r.enabled != 0
          AND r.deleted_at IS NULL
          AND c.entity_id = ?
        ORDER BY r.id
        "#,
    )
    .bind(entity_id)
    .fetch_all(pool)
    .await?;

    let mut result = Vec::new();
    for rule in rules {
        let conditions = list_conditions(rule.id, pool).await?;
        result.push((rule, conditions));
    }

    Ok(result)
}

pub async fn toggle_rule_enabled(rule_id: i64, pool: &SqlitePool) -> Result<bool> {
    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET enabled = CASE WHEN enabled = 0 THEN 1 ELSE 0 END,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(rule_id)
    .execute(pool)
    .await?;

    let enabled: Option<i64> = sqlx::query_scalar(
        "SELECT enabled FROM camera_recording_rules WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?;

    enabled
        .map(|value| value != 0)
        .ok_or_else(|| anyhow!("Recording rule not found"))
}

pub async fn toggle_rule_notifications(rule_id: i64, pool: &SqlitePool) -> Result<bool> {
    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET notify_enabled = CASE WHEN notify_enabled = 0 THEN 1 ELSE 0 END,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(rule_id)
    .execute(pool)
    .await?;

    let enabled: Option<i64> = sqlx::query_scalar(
        "SELECT notify_enabled FROM camera_recording_rules WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?;

    enabled
        .map(|value| value != 0)
        .ok_or_else(|| anyhow!("Recording rule not found"))
}

pub async fn toggle_rule_noise(rule_id: i64, pool: &SqlitePool) -> Result<bool> {
    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET noise_enabled = CASE WHEN noise_enabled = 0 THEN 1 ELSE 0 END,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(rule_id)
    .execute(pool)
    .await?;

    let enabled: Option<i64> = sqlx::query_scalar(
        "SELECT noise_enabled FROM camera_recording_rules WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?;

    enabled
        .map(|value| value != 0)
        .ok_or_else(|| anyhow!("Recording rule not found"))
}

pub async fn toggle_rule_pre_roll(rule_id: i64, pool: &SqlitePool) -> Result<bool> {
    let was_enabled: Option<i64> = sqlx::query_scalar(
        "SELECT pre_roll_enabled FROM camera_recording_rules WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?;
    let was_enabled = was_enabled.ok_or_else(|| anyhow!("Recording rule not found"))? != 0;

    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET pre_roll_enabled = CASE WHEN pre_roll_enabled = 0 THEN 1 ELSE 0 END,
            pre_roll_seconds = CASE
                WHEN pre_roll_enabled = 0 AND pre_roll_seconds <= 0 THEN ?
                ELSE pre_roll_seconds
            END,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(DEFAULT_PRE_ROLL_SECONDS)
    .bind(rule_id)
    .execute(pool)
    .await?;

    let enabled: Option<i64> = sqlx::query_scalar(
        "SELECT pre_roll_enabled FROM camera_recording_rules WHERE id = ? AND deleted_at IS NULL",
    )
    .bind(rule_id)
    .fetch_optional(pool)
    .await?;

    let enabled = enabled
        .map(|value| value != 0)
        .ok_or_else(|| anyhow!("Recording rule not found"))?;

    if enabled && !was_enabled {
        crate::db::settings::set_i64(crate::db::settings::CAMERA_PRE_ROLL_ENABLED, 1, pool).await?;
    }

    Ok(enabled)
}

pub async fn update_rule_logic(
    rule_id: i64,
    logic: ConditionLogic,
    pool: &SqlitePool,
) -> Result<()> {
    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET condition_logic = ?, updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(logic.as_str())
    .bind(rule_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule not found"));
    }

    Ok(())
}

pub async fn update_rule_recording_options(
    rule_id: i64,
    tail_seconds: Option<i64>,
    max_segment_seconds: Option<i64>,
    cooldown_s: Option<i64>,
    retention_days: Option<i64>,
    pool: &SqlitePool,
) -> Result<()> {
    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET tail_seconds = COALESCE(?, tail_seconds),
            max_segment_seconds = COALESCE(?, max_segment_seconds),
            cooldown_s = COALESCE(?, cooldown_s),
            retention_days = COALESCE(?, retention_days),
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(tail_seconds)
    .bind(max_segment_seconds)
    .bind(cooldown_s)
    .bind(retention_days)
    .bind(rule_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule not found"));
    }

    Ok(())
}

pub async fn update_rule_active_time(
    rule_id: i64,
    active_time: RecordingRuleActiveTime,
    pool: &SqlitePool,
) -> Result<()> {
    if !active_time.enabled {
        return reset_rule_active_time(rule_id, pool).await;
    }
    validate_active_time_window(
        active_time.from_minute,
        active_time.to_minute,
        active_time.days_mask,
    )?;

    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET active_time_enabled = 1,
            active_from_minute = ?,
            active_to_minute = ?,
            active_days_mask = ?,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(active_time.from_minute)
    .bind(active_time.to_minute)
    .bind(active_time.days_mask)
    .bind(rule_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule not found"));
    }

    Ok(())
}

pub async fn reset_rule_active_time(rule_id: i64, pool: &SqlitePool) -> Result<()> {
    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET active_time_enabled = 0,
            active_from_minute = NULL,
            active_to_minute = NULL,
            active_days_mask = ?,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(ACTIVE_TIME_ALL_DAYS_MASK)
    .bind(rule_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule not found"));
    }

    Ok(())
}

pub async fn update_rule_active_days_mask(
    rule_id: i64,
    days_mask: i64,
    pool: &SqlitePool,
) -> Result<()> {
    validate_days_mask(days_mask)?;
    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET active_days_mask = ?,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL AND active_time_enabled != 0
        "#,
    )
    .bind(days_mask)
    .bind(rule_id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule active time is not enabled"));
    }

    Ok(())
}

pub async fn mark_noise_summary_sent(
    rule_id: i64,
    at: DateTime<Utc>,
    pool: &SqlitePool,
) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET noise_summary_sent_at = ?, updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(at)
    .bind(rule_id)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn update_rule_replace_conditions(
    rule_id: i64,
    rule: NewRecordingRule<'_>,
    conditions: &[NewRecordingCondition<'_>],
    pool: &SqlitePool,
) -> Result<()> {
    let mut tx = pool.begin().await?;

    let result = sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET name = ?,
            camera_id = ?,
            condition_logic = ?,
            tail_seconds = ?,
            max_segment_seconds = ?,
            cooldown_s = ?,
            retention_days = ?,
            pre_roll_enabled = ?,
            pre_roll_seconds = ?,
            updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(rule.name.trim())
    .bind(rule.camera_id)
    .bind(rule.condition_logic.as_str())
    .bind(rule.tail_seconds)
    .bind(rule.max_segment_seconds)
    .bind(rule.cooldown_s)
    .bind(rule.retention_days)
    .bind(if rule.pre_roll_enabled { 1 } else { 0 })
    .bind(rule.pre_roll_seconds.clamp(0, MAX_PRE_ROLL_SECONDS))
    .bind(rule_id)
    .execute(&mut *tx)
    .await?;

    if result.rows_affected() == 0 {
        return Err(anyhow!("Recording rule not found"));
    }

    sqlx::query("DELETE FROM camera_recording_rule_conditions WHERE rule_id = ?")
        .bind(rule_id)
        .execute(&mut *tx)
        .await?;

    for condition in conditions {
        sqlx::query(
            r#"
            INSERT INTO camera_recording_rule_conditions (
                rule_id, entity_id, operator, from_state, to_state, value
            )
            VALUES (?, ?, ?, ?, ?, ?)
            "#,
        )
        .bind(rule_id)
        .bind(condition.entity_id.trim())
        .bind(condition.operator.as_str())
        .bind(condition.from_state.map(str::trim))
        .bind(condition.to_state.map(str::trim))
        .bind(condition.value.map(str::trim))
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    Ok(())
}

pub async fn duplicate_rule(rule_id: i64, pool: &SqlitePool) -> Result<i64> {
    let rule = get_rule(rule_id, pool)
        .await?
        .ok_or_else(|| anyhow!("Recording rule not found"))?;
    let conditions = list_conditions(rule_id, pool).await?;
    let new_name = format!("{} copy", rule.name);

    let new_rule_id = create_rule(
        NewRecordingRule {
            name: &new_name,
            camera_id: rule.camera_id,
            condition_logic: rule.logic(),
            tail_seconds: rule.tail_seconds,
            max_segment_seconds: rule.max_segment_seconds,
            cooldown_s: rule.cooldown_s,
            retention_days: rule.retention_days,
            pre_roll_enabled: rule.pre_roll_enabled(),
            pre_roll_seconds: rule.normalized_pre_roll_seconds(),
        },
        pool,
    )
    .await?;

    if !rule.notifications_enabled() {
        toggle_rule_notifications(new_rule_id, pool).await?;
    }
    if rule.active_time().enabled {
        update_rule_active_time(new_rule_id, rule.active_time(), pool).await?;
    }

    for condition in conditions {
        add_condition(
            NewRecordingCondition {
                rule_id: new_rule_id,
                entity_id: &condition.entity_id,
                operator: condition.operator(),
                from_state: condition.from_state.as_deref(),
                to_state: condition.to_state.as_deref(),
                value: condition.value.as_deref(),
            },
            pool,
        )
        .await?;
    }

    Ok(new_rule_id)
}

pub async fn soft_delete_rule(rule_id: i64, pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        r#"
        UPDATE camera_recording_rules
        SET deleted_at = ?, enabled = 0, updated_at = CURRENT_TIMESTAMP
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(Utc::now())
    .bind(rule_id)
    .execute(pool)
    .await?;

    Ok(())
}

pub fn parse_active_time_window(raw: &str) -> std::result::Result<RecordingRuleActiveTime, String> {
    let (from, to) = raw
        .trim()
        .split_once('-')
        .ok_or_else(|| "Введите время в формате HH:MM-HH:MM.".to_string())?;
    let from_minute = parse_hhmm(from)?;
    let to_minute = parse_hhmm(to)?;
    RecordingRuleActiveTime::window(from_minute, to_minute, ACTIVE_TIME_ALL_DAYS_MASK)
        .map_err(active_time_error_text)
}

pub fn active_time_matches_now(rule: &RecordingRule) -> bool {
    active_time_matches_at(rule.active_time(), Local::now())
}

pub fn active_time_matches_at(active_time: RecordingRuleActiveTime, now: DateTime<Local>) -> bool {
    if !active_time.enabled {
        return true;
    }
    if validate_active_time_window(
        active_time.from_minute,
        active_time.to_minute,
        active_time.days_mask,
    )
    .is_err()
    {
        return false;
    }

    let minute = i64::from(now.hour() * 60 + now.minute());
    let today = now.weekday().num_days_from_monday();
    let from = active_time.from_minute;
    let to = active_time.to_minute;

    if from < to {
        return day_enabled(active_time.days_mask, today) && minute >= from && minute < to;
    }

    if minute >= from {
        return day_enabled(active_time.days_mask, today);
    }
    if minute < to {
        let previous_day = (today + 6) % 7;
        return day_enabled(active_time.days_mask, previous_day);
    }
    false
}

pub fn active_time_is_valid(active_time: RecordingRuleActiveTime) -> bool {
    !active_time.enabled
        || validate_active_time_window(
            active_time.from_minute,
            active_time.to_minute,
            active_time.days_mask,
        )
        .is_ok()
}

pub fn format_minute(minute: i64) -> String {
    let minute = minute.clamp(0, 1439);
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

pub fn active_time_error_text(error: anyhow::Error) -> String {
    let text = error.to_string();
    if text.contains("invalid time") {
        "Время должно быть в диапазоне 00:00-23:59.".to_string()
    } else if text.contains("same time") {
        "Начало и конец не должны совпадать. Для круглосуточного режима выберите «Всегда»."
            .to_string()
    } else if text.contains("days mask") {
        "Нужно выбрать хотя бы один день недели.".to_string()
    } else {
        text
    }
}

fn validate_active_time_window(from_minute: i64, to_minute: i64, days_mask: i64) -> Result<()> {
    if !(0..=1439).contains(&from_minute) || !(0..=1439).contains(&to_minute) {
        return Err(anyhow!("invalid time minute"));
    }
    if from_minute == to_minute {
        return Err(anyhow!("same time"));
    }
    validate_days_mask(days_mask)?;
    Ok(())
}

fn validate_days_mask(days_mask: i64) -> Result<()> {
    if !(1..=ACTIVE_TIME_ALL_DAYS_MASK).contains(&days_mask) {
        return Err(anyhow!("invalid days mask"));
    }
    Ok(())
}

fn parse_hhmm(value: &str) -> std::result::Result<i64, String> {
    let (hour, minute) = value
        .trim()
        .split_once(':')
        .ok_or_else(|| "Введите время в формате HH:MM-HH:MM.".to_string())?;
    let hour = hour
        .parse::<i64>()
        .map_err(|_| "Часы должны быть числом от 00 до 23.".to_string())?;
    let minute = minute
        .parse::<i64>()
        .map_err(|_| "Минуты должны быть числом от 00 до 59.".to_string())?;
    if !(0..=23).contains(&hour) || !(0..=59).contains(&minute) {
        return Err("Время должно быть в диапазоне 00:00-23:59.".to_string());
    }
    Ok(hour * 60 + minute)
}

fn day_enabled(days_mask: i64, day_index: u32) -> bool {
    let bit = 1_i64 << day_index;
    days_mask & bit != 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn local_at(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> DateTime<Local> {
        Local
            .with_ymd_and_hms(year, month, day, hour, minute, 0)
            .single()
            .expect("valid local datetime")
    }

    fn recording_rule_with_active_time(
        active_from_minute: Option<i64>,
        active_to_minute: Option<i64>,
        active_days_mask: i64,
    ) -> RecordingRule {
        RecordingRule {
            id: 1,
            name: "Test".to_string(),
            camera_id: 1,
            condition_logic: ConditionLogic::Any.as_str().to_string(),
            tail_seconds: 60,
            max_segment_seconds: 60,
            cooldown_s: 0,
            retention_days: 30,
            enabled: 1,
            notify_enabled: 0,
            noise_enabled: 0,
            active_time_enabled: 1,
            active_from_minute,
            active_to_minute,
            active_days_mask,
            pre_roll_enabled: 1,
            pre_roll_seconds: DEFAULT_PRE_ROLL_SECONDS,
            noise_summary_sent_at: None,
            last_completed_at: None,
            deleted_at: None,
        }
    }

    #[test]
    fn active_time_regular_window_matches_inside_only() {
        let active = RecordingRuleActiveTime::window(8 * 60, 20 * 60, ACTIVE_TIME_ALL_DAYS_MASK)
            .expect("active time");

        assert!(active_time_matches_at(active, local_at(2026, 6, 1, 12, 0)));
        assert!(!active_time_matches_at(active, local_at(2026, 6, 1, 21, 0)));
    }

    #[test]
    fn active_time_midnight_window_uses_previous_day_for_after_midnight() {
        let friday_mask = 1_i64 << 4;
        let active =
            RecordingRuleActiveTime::window(22 * 60, 7 * 60, friday_mask).expect("active time");

        assert!(active_time_matches_at(active, local_at(2026, 6, 5, 23, 0)));
        assert!(active_time_matches_at(active, local_at(2026, 6, 6, 6, 30)));
        assert!(!active_time_matches_at(active, local_at(2026, 6, 6, 23, 0)));
    }

    #[test]
    fn active_time_days_mask_uses_monday_bit_zero() {
        let monday_mask = 1_i64;
        let active =
            RecordingRuleActiveTime::window(8 * 60, 20 * 60, monday_mask).expect("active time");

        assert!(active_time_matches_at(active, local_at(2026, 6, 1, 12, 0)));
        assert!(!active_time_matches_at(active, local_at(2026, 6, 2, 12, 0)));
    }

    #[test]
    fn invalid_enabled_active_time_does_not_match() {
        let rule = recording_rule_with_active_time(None, Some(20 * 60), ACTIVE_TIME_ALL_DAYS_MASK);
        let active = rule.active_time();

        assert!(!active_time_is_valid(active));
        assert!(!active_time_matches_at(active, local_at(2026, 6, 1, 12, 0)));
    }
}

#[cfg(test)]
mod draft_transaction_tests {
    use super::*;

    async fn fixture() -> Result<(SqlitePool, i64)> {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        sqlx::query("INSERT INTO rooms(id,area) VALUES(1,'entry')")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO devices(room_id,entity_id) VALUES(1,'binary_sensor.door')")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO cameras(id,key,name,room_id,stream_url) VALUES(1,'entry','Entry',1,'rtsp://example.invalid')").execute(&pool).await?;
        sqlx::query("INSERT INTO camera_recording_rule_groups(id,name) VALUES(1,'Security')")
            .execute(&pool)
            .await?;
        let draft = crate::db::ui_drafts::create(7, "recording_rule", "{}", 24, &pool).await?;
        Ok((pool, draft.id))
    }

    fn rule() -> NewRecordingRule<'static> {
        NewRecordingRule {
            name: "Door",
            camera_id: 1,
            condition_logic: ConditionLogic::Any,
            tail_seconds: 120,
            max_segment_seconds: 300,
            cooldown_s: 90,
            retention_days: 45,
            pre_roll_enabled: true,
            pre_roll_seconds: 15,
        }
    }
    fn conditions() -> [NewRecordingConditionDraft<'static>; 1] {
        [NewRecordingConditionDraft {
            entity_id: "binary_sensor.door",
            operator: ConditionOperator::ChangedTo,
            from_state: None,
            to_state: Some("on"),
            value: None,
        }]
    }

    #[tokio::test]
    async fn repeated_submit_commits_one_complete_rule() -> Result<()> {
        let (pool, id) = fixture().await?;
        let active = RecordingRuleActiveTime::window(1320, 420, 31)?;
        let first =
            commit_rule_draft(id, 7, 0, 1, rule(), &conditions(), &[1], active, &pool).await?;
        let second =
            commit_rule_draft(id, 7, 0, 1, rule(), &conditions(), &[1], active, &pool).await?;
        assert_eq!(first, second);
        assert_eq!(list_rules(&pool).await?.len(), 1);
        let rule = get_rule(first, &pool).await?.unwrap();
        assert_eq!(rule.active_time(), active);
        assert_eq!(rule.cooldown_s, 90);
        assert_eq!(list_conditions(first, &pool).await?.len(), 1);
        assert_eq!(
            crate::db::camera_recording_rule_groups::list_rule_group_ids(first, &pool).await?,
            vec![1]
        );
        assert!(
            commit_rule_draft(id, 8, 0, 1, self::rule(), &conditions(), &[], active, &pool)
                .await
                .is_err()
        );
        Ok(())
    }

    #[tokio::test]
    async fn failure_after_rule_insert_rolls_back_everything_and_allows_retry() -> Result<()> {
        let (pool, id) = fixture().await?;
        sqlx::query("CREATE TRIGGER fail_window BEFORE UPDATE OF active_time_enabled ON camera_recording_rules BEGIN SELECT RAISE(ABORT,'injected failure'); END").execute(&pool).await?;
        let active = RecordingRuleActiveTime::window(1320, 420, 31)?;
        assert!(
            commit_rule_draft(id, 7, 0, 1, rule(), &conditions(), &[1], active, &pool)
                .await
                .is_err()
        );
        assert!(list_rules(&pool).await?.is_empty());
        let count: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM camera_recording_rule_conditions")
                .fetch_one(&pool)
                .await?;
        assert_eq!(count, 0);
        let draft = crate::db::ui_drafts::load(id, 7, "recording_rule", &pool)
            .await?
            .unwrap();
        assert_eq!(draft.status, "editing");
        assert_eq!(draft.revision, 0);
        sqlx::query("DROP TRIGGER fail_window")
            .execute(&pool)
            .await?;
        commit_rule_draft(id, 7, 0, 1, rule(), &conditions(), &[1], active, &pool).await?;
        Ok(())
    }
}
