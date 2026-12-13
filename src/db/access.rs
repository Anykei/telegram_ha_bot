use crate::options::VoiceCommandEngine;
use anyhow::Result;
use sqlx::{Executor, Sqlite, SqliteConnection, SqlitePool};

use super::user::request_admission_generation;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AccessRule {
    pub can_view: bool,
    pub can_control: bool,
}

impl AccessRule {
    fn from_row(can_view: i64, can_control: i64) -> Self {
        Self {
            can_view: can_view != 0,
            can_control: can_control != 0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AccessSummary {
    pub rooms_full: i64,
    pub rooms_view: i64,
    pub rooms_hidden: i64,
    pub devices_full: i64,
    pub devices_view: i64,
    pub devices_hidden: i64,
    pub notifications_disabled: i64,
}

pub async fn get_user_role<'e>(
    user_id: u64,
    executor: impl Executor<'e, Database = Sqlite>,
) -> Result<String> {
    let role = sqlx::query_scalar::<_, String>(
        "SELECT CASE WHEN p.user_id IS NULL THEN 'user' ELSE p.role END FROM users u
         LEFT JOIN user_profiles p ON p.user_id=u.id WHERE u.id=?",
    )
    .bind(user_id as i64)
    .fetch_optional(executor)
    .await?;
    let Some(role) = role else {
        return Ok("revoked".into());
    };

    warn_unknown_role(user_id, &role);
    Ok(role)
}

fn warn_unknown_role(user_id: u64, role: &str) {
    if !matches!(role, "user" | "admin" | "child" | "guest") {
        log::warn!(
            "Unknown access role for user {}; default access denied",
            user_id
        );
    }
}

// Keep the SQL fallback in rooms/devices/subscriptions consistent with this policy.
async fn default_access(user_id: u64, pool: &SqlitePool) -> Result<AccessRule> {
    let allowed = matches!(
        get_user_role(user_id, pool).await?.as_str(),
        "user" | "admin"
    );
    Ok(AccessRule {
        can_view: allowed,
        can_control: allowed,
    })
}

pub async fn can_use_voice(user_id: u64, is_admin: bool, pool: &SqlitePool) -> Result<bool> {
    if is_admin {
        return Ok(true);
    }

    if !crate::db::user_exists(user_id, pool).await {
        return Ok(false);
    }
    let value: Option<i64> =
        sqlx::query_scalar("SELECT can_use_voice FROM user_profiles WHERE user_id = ?")
            .bind(user_id as i64)
            .fetch_optional(pool)
            .await?;

    Ok(value.unwrap_or(1) != 0)
}

pub(crate) async fn can_receive_voice_result(
    user_id: u64,
    is_admin: bool,
    admission: &str,
    pool: &SqlitePool,
) -> Result<bool> {
    if !super::user::request_admission_matches(user_id, admission) {
        return Ok(false);
    }
    Ok(sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id
         WHERE u.id = ?1 AND u.admission_generation = ?2 AND (?3 OR COALESCE(p.can_use_voice, 1) != 0))",
    )
    .bind(user_id as i64)
    .bind(admission)
    .bind(is_admin)
    .fetch_one(pool)
    .await?)
}

pub async fn toggle_user_voice_access(user_id: u64, pool: &SqlitePool) -> Result<bool> {
    sqlx::query(
        r#"
        INSERT INTO user_profiles (user_id, can_use_voice)
        VALUES (?, 0)
        ON CONFLICT(user_id) DO UPDATE SET
            can_use_voice = CASE WHEN COALESCE(can_use_voice, 1) = 0 THEN 1 ELSE 0 END
        "#,
    )
    .bind(user_id as i64)
    .execute(pool)
    .await?;

    let value: i64 = sqlx::query_scalar(
        "SELECT COALESCE(can_use_voice, 1) FROM user_profiles WHERE user_id = ?",
    )
    .bind(user_id as i64)
    .fetch_one(pool)
    .await?;

    Ok(value != 0)
}

pub async fn get_user_voice_command_engine(
    user_id: u64,
    default_engine: VoiceCommandEngine,
    pool: &SqlitePool,
) -> Result<VoiceCommandEngine> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT voice_command_engine FROM user_profiles WHERE user_id = ?")
            .bind(user_id as i64)
            .fetch_optional(pool)
            .await?;

    Ok(value
        .as_deref()
        .map(VoiceCommandEngine::from_db)
        .unwrap_or(default_engine))
}

pub(crate) async fn can_delegate_voice_conversation(
    user_id: u64,
    is_admin: bool,
    admission: &str,
    default_engine: VoiceCommandEngine,
    pool: &SqlitePool,
) -> Result<bool> {
    let profile: Option<(i64, Option<String>)> = sqlx::query_as(
        "SELECT COALESCE(p.can_use_voice, 1), p.voice_command_engine
         FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id
         WHERE u.id = ? AND u.admission_generation = ?",
    )
    .bind(user_id as i64)
    .bind(admission)
    .fetch_optional(pool)
    .await?;
    Ok(profile.is_some_and(|(voice, engine)| {
        let engine = engine
            .as_deref()
            .map(VoiceCommandEngine::from_db)
            .unwrap_or(default_engine);
        (is_admin || voice != 0) && engine == VoiceCommandEngine::HaConversationFull
    }))
}

pub async fn cycle_user_voice_command_engine(
    user_id: u64,
    default_engine: VoiceCommandEngine,
    pool: &SqlitePool,
) -> Result<VoiceCommandEngine> {
    let current = get_user_voice_command_engine(user_id, default_engine, pool).await?;
    let next = current.next_for_profile();

    sqlx::query(
        r#"
        INSERT INTO user_profiles (user_id, voice_command_engine)
        VALUES (?, ?)
        ON CONFLICT(user_id) DO UPDATE SET
            voice_command_engine = excluded.voice_command_engine
        "#,
    )
    .bind(user_id as i64)
    .bind(next.as_str())
    .execute(pool)
    .await?;

    Ok(next)
}

pub async fn set_user_role<'e>(
    user_id: u64,
    role: &str,
    executor: impl Executor<'e, Database = Sqlite>,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO user_profiles (user_id, role)
        VALUES (?, ?)
        ON CONFLICT(user_id) DO UPDATE SET role = excluded.role
        "#,
    )
    .bind(user_id as i64)
    .bind(role)
    .execute(executor)
    .await?;

    Ok(())
}

pub async fn cycle_user_role(user_id: u64, pool: &SqlitePool) -> Result<String> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current = get_user_role(user_id, &mut *tx).await?;
    let next = match current.as_str() {
        "user" => "child",
        "child" => "guest",
        _ => "user",
    };

    set_user_role(user_id, next, &mut *tx).await?;

    if matches!(next, "child" | "guest") {
        deny_all_rooms(user_id, &mut tx).await?;
    } else {
        clear_user_access_overrides(user_id, &mut tx).await?;
    }

    tx.commit().await?;
    Ok(next.to_string())
}

async fn deny_all_rooms(user_id: u64, connection: &mut SqliteConnection) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO user_room_access (user_id, room_id, can_view, can_control)
        SELECT ?, id, 0, 0 FROM rooms
        WHERE true
        ON CONFLICT(user_id, room_id) DO UPDATE SET
            can_view = excluded.can_view,
            can_control = excluded.can_control
        "#,
    )
    .bind(user_id as i64)
    .execute(connection)
    .await?;

    Ok(())
}

async fn clear_user_access_overrides(
    user_id: u64,
    connection: &mut SqliteConnection,
) -> Result<()> {
    sqlx::query("DELETE FROM user_device_access WHERE user_id = ?")
        .bind(user_id as i64)
        .execute(&mut *connection)
        .await?;

    sqlx::query("DELETE FROM user_room_access WHERE user_id = ?")
        .bind(user_id as i64)
        .execute(connection)
        .await?;

    Ok(())
}

pub async fn reset_user_access(user_id: u64, pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    set_user_role(user_id, "user", &mut *tx).await?;
    clear_user_access_overrides(user_id, &mut tx).await?;
    tx.commit().await?;
    Ok(())
}

pub async fn get_access_summary(
    user_id: u64,
    is_admin: bool,
    pool: &SqlitePool,
) -> Result<AccessSummary> {
    if is_admin {
        let rooms_full = sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM rooms WHERE hide = 0")
            .fetch_one(pool)
            .await?;
        let devices_full = sqlx::query_scalar::<_, i64>(
            r#"
            SELECT COUNT(*)
            FROM devices d
            JOIN rooms r ON r.id = d.room_id
            WHERE d.archived = 0 AND r.hide = 0
            "#,
        )
        .fetch_one(pool)
        .await?;

        return Ok(AccessSummary {
            rooms_full,
            devices_full,
            ..Default::default()
        });
    }

    let (rooms_full, rooms_view, rooms_hidden) = sqlx::query_as::<_, (i64, i64, i64)>(
        r#"
        SELECT
            COALESCE(SUM(CASE WHEN COALESCE(ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0
                AND COALESCE(ura.can_control, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN COALESCE(ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0
                AND COALESCE(ura.can_control, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) = 0 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN COALESCE(ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) = 0 THEN 1 ELSE 0 END), 0)
        FROM rooms r
        LEFT JOIN user_room_access ura ON ura.room_id = r.id AND ura.user_id = ?1
        LEFT JOIN user_profiles up ON up.user_id = ?1
        WHERE r.hide = 0
        "#,
    )
    .bind(user_id as i64)
    .fetch_one(pool)
    .await?;

    let (devices_full, devices_view, devices_hidden) = sqlx::query_as::<_, (i64, i64, i64)>(
        r#"
        SELECT
            COALESCE(SUM(CASE WHEN COALESCE(uda.can_view, ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0
                AND COALESCE(uda.can_control, ura.can_control, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN COALESCE(uda.can_view, ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0
                AND COALESCE(uda.can_control, ura.can_control, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) = 0 THEN 1 ELSE 0 END), 0),
            COALESCE(SUM(CASE WHEN COALESCE(uda.can_view, ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) = 0 THEN 1 ELSE 0 END), 0)
        FROM devices d
        JOIN rooms r ON r.id = d.room_id
        LEFT JOIN user_room_access ura ON ura.room_id = d.room_id AND ura.user_id = ?1
        LEFT JOIN user_device_access uda ON uda.entity_id = d.entity_id AND uda.user_id = ?2
        LEFT JOIN user_profiles up ON up.user_id = ?1
        WHERE d.archived = 0 AND r.hide = 0
        "#,
    )
    .bind(user_id as i64)
    .bind(user_id as i64)
    .fetch_one(pool)
    .await?;

    let notifications_disabled = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COUNT(*)
        FROM devices d
        JOIN rooms r ON r.id = d.room_id
        LEFT JOIN user_room_access ura ON ura.room_id = d.room_id AND ura.user_id = ?1
        LEFT JOIN user_device_access uda ON uda.entity_id = d.entity_id AND uda.user_id = ?2
        LEFT JOIN user_notification_access una ON una.entity_id = d.entity_id AND una.user_id = ?1
        LEFT JOIN user_profiles up ON up.user_id = ?1
        WHERE d.archived = 0
            AND r.hide = 0
            AND COALESCE(uda.can_view, ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user', 'admin') THEN 1 ELSE 0 END) != 0
            AND COALESCE(una.can_notify, 1) = 0
        "#,
    )
    .bind(user_id as i64)
    .bind(user_id as i64)
    .fetch_one(pool)
    .await?;

    Ok(AccessSummary {
        rooms_full,
        rooms_view,
        rooms_hidden,
        devices_full,
        devices_view,
        devices_hidden,
        notifications_disabled,
    })
}

#[allow(dead_code)]
pub async fn set_room_access(
    user_id: u64,
    room_id: i64,
    can_view: bool,
    can_control: bool,
    pool: &SqlitePool,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO user_room_access (user_id, room_id, can_view, can_control)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(user_id, room_id) DO UPDATE SET
            can_view = excluded.can_view,
            can_control = excluded.can_control
        "#,
    )
    .bind(user_id as i64)
    .bind(room_id)
    .bind(can_view as i64)
    .bind(can_control as i64)
    .execute(pool)
    .await?;

    Ok(())
}

pub async fn get_room_access(user_id: u64, room_id: i64, pool: &SqlitePool) -> Result<AccessRule> {
    let fallback = default_access(user_id, pool).await?;
    let row = sqlx::query_as::<_, (i64, i64)>(
        r#"
        SELECT COALESCE(can_view, 1), COALESCE(can_control, 1)
        FROM user_room_access
        WHERE user_id = ? AND room_id = ?
        "#,
    )
    .bind(user_id as i64)
    .bind(room_id)
    .fetch_optional(pool)
    .await?;

    Ok(row
        .map(|(can_view, can_control)| AccessRule::from_row(can_view, can_control))
        .unwrap_or(fallback))
}

pub async fn toggle_room_view_access(
    user_id: u64,
    room_id: i64,
    pool: &SqlitePool,
) -> Result<AccessRule> {
    let current = get_room_access(user_id, room_id, pool).await?;
    let next = match (current.can_view, current.can_control) {
        (true, true) => AccessRule {
            can_view: true,
            can_control: false,
        },
        (true, false) => AccessRule {
            can_view: false,
            can_control: false,
        },
        (false, _) => AccessRule {
            can_view: true,
            can_control: true,
        },
    };

    set_room_access(user_id, room_id, next.can_view, next.can_control, pool).await?;

    Ok(next)
}

#[allow(dead_code)]
pub async fn set_device_access(
    user_id: u64,
    entity_id: &str,
    can_view: bool,
    can_control: bool,
    pool: &SqlitePool,
) -> Result<()> {
    sqlx::query(
        r#"
        INSERT INTO user_device_access (user_id, entity_id, can_view, can_control)
        VALUES (?, ?, ?, ?)
        ON CONFLICT(user_id, entity_id) DO UPDATE SET
            can_view = excluded.can_view,
            can_control = excluded.can_control
        "#,
    )
    .bind(user_id as i64)
    .bind(entity_id)
    .bind(can_view as i64)
    .bind(can_control as i64)
    .execute(pool)
    .await?;

    Ok(())
}

#[cfg(test)]
pub async fn get_device_access(
    user_id: u64,
    entity_id: &str,
    pool: &SqlitePool,
) -> Result<AccessRule> {
    let id = sqlx::query_scalar::<_, i64>("SELECT id FROM devices WHERE entity_id = ?")
        .bind(entity_id)
        .fetch_optional(pool)
        .await?;
    match id {
        Some(id) => get_effective_device_rule(user_id, false, id, pool).await,
        None => Ok(AccessRule {
            can_view: false,
            can_control: false,
        }),
    }
}

pub async fn get_device_notify_access(
    user_id: u64,
    entity_id: &str,
    pool: &SqlitePool,
) -> Result<bool> {
    let can_notify = sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COALESCE(can_notify, 1)
        FROM user_notification_access
        WHERE user_id = ? AND entity_id = ?
        "#,
    )
    .bind(user_id as i64)
    .bind(entity_id)
    .fetch_optional(pool)
    .await?;

    Ok(can_notify != Some(0))
}

pub async fn toggle_device_access_mode(
    user_id: u64,
    entity_id: &str,
    pool: &SqlitePool,
) -> Result<AccessRule> {
    let (view, control) = sqlx::query_as::<_, (i64,i64)>(
        r#"INSERT INTO user_device_access (user_id, entity_id, can_view, can_control)
        SELECT ?1, d.entity_id,
          CASE WHEN COALESCE(ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user','admin') THEN 1 ELSE 0 END) = 0 THEN 1
               WHEN COALESCE(ura.can_control, CASE WHEN COALESCE(up.role, 'user') IN ('user','admin') THEN 1 ELSE 0 END) = 0 THEN 0 ELSE 1 END,
          CASE WHEN COALESCE(ura.can_view, CASE WHEN COALESCE(up.role, 'user') IN ('user','admin') THEN 1 ELSE 0 END) = 0 THEN 1 ELSE 0 END
        FROM devices d
        LEFT JOIN user_room_access ura ON ura.user_id = ?1 AND ura.room_id = d.room_id
        LEFT JOIN user_profiles up ON up.user_id = ?1
        WHERE d.entity_id = ?2 AND d.archived = 0
        ON CONFLICT(user_id, entity_id) DO UPDATE SET
            can_view = CASE WHEN can_view = 0 THEN 1 WHEN can_control = 0 THEN 0 ELSE 1 END,
            can_control = CASE WHEN can_view = 0 THEN 1 ELSE 0 END
        RETURNING can_view, can_control"#,
    ).bind(user_id as i64).bind(entity_id).fetch_one(pool).await?;
    Ok(AccessRule::from_row(view, control))
}

pub async fn toggle_device_notify_access(
    user_id: u64,
    entity_id: &str,
    pool: &SqlitePool,
) -> Result<bool> {
    let next: i64 = sqlx::query_scalar(
        "INSERT INTO user_notification_access (user_id, entity_id, can_notify) VALUES (?, ?, 0) ON CONFLICT(user_id, entity_id) DO UPDATE SET can_notify = 1 - can_notify RETURNING can_notify",
    ).bind(user_id as i64).bind(entity_id).fetch_one(pool).await?;
    Ok(next != 0)
}

pub async fn inherit_device_access(user_id: u64, entity_id: &str, pool: &SqlitePool) -> Result<()> {
    let mut tx = pool.begin().await?;
    sqlx::query("DELETE FROM user_device_access WHERE user_id = ? AND entity_id = ?")
        .bind(user_id as i64)
        .bind(entity_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM legacy_device_acl_review WHERE user_id = ? AND entity_id = ?")
        .bind(user_id as i64)
        .bind(entity_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

// Keep the admission and role in the same SQLite snapshot as the effective ACL.
macro_rules! user_acl_cte {
    () => {
        r#"WITH user_acl AS (
            SELECT COALESCE(p.role, 'user') AS role
            FROM users u LEFT JOIN user_profiles p ON p.user_id = u.id
            WHERE u.id = ?1 AND (?3 IS NULL OR u.admission_generation = ?3)
        )"#
    };
}

macro_rules! device_acl_cte {
    ($columns:literal, $filter:literal) => {
        concat!(
            user_acl_cte!(),
            ", device_acl AS (SELECT d.id, r.hide AS room_hidden, ",
            $columns,
            r#"COALESCE(uda.can_view, ura.can_view, u.role IN ('user', 'admin')) AS can_view,
                   COALESCE(uda.can_control, ura.can_control, u.role IN ('user', 'admin')) AS can_control
            FROM user_acl u
            JOIN devices d
            JOIN rooms r ON r.id = d.room_id
            LEFT JOIN user_room_access ura ON ura.room_id = d.room_id AND ura.user_id = ?1
            LEFT JOIN user_device_access uda ON uda.entity_id = d.entity_id AND uda.user_id = ?1
            WHERE d.archived = 0 "#,
            $filter,
            ") ",
        )
    };
}

pub async fn can_view_room(
    user_id: u64,
    is_admin: bool,
    room_id: i64,
    pool: &SqlitePool,
) -> Result<bool> {
    if is_admin {
        return Ok(true);
    }
    let access = sqlx::query_as::<_, (String, bool)>(concat!(
        user_acl_cte!(),
        r#"
        SELECT u.role, r.id IS NOT NULL AND COALESCE(ura.can_view, u.role IN ('user', 'admin')) != 0
        FROM user_acl u
        LEFT JOIN rooms r ON r.id = ?2 AND r.hide = 0
        LEFT JOIN user_room_access ura ON ura.room_id = r.id AND ura.user_id = ?1
        "#,
    ))
    .bind(user_id as i64)
    .bind(room_id)
    .bind(request_admission_generation(user_id))
    .fetch_optional(pool)
    .await?;

    Ok(access.is_some_and(|(role, can_view)| {
        warn_unknown_role(user_id, &role);
        can_view
    }))
}

pub async fn can_view_device(
    user_id: u64,
    is_admin: bool,
    device_id: i64,
    pool: &SqlitePool,
) -> Result<bool> {
    let rule = get_effective_device_rule(user_id, is_admin, device_id, pool).await?;
    Ok(rule.can_view)
}

pub async fn get_effective_device_access(
    user_id: u64,
    is_admin: bool,
    device_id: i64,
    pool: &SqlitePool,
) -> Result<AccessRule> {
    get_effective_device_rule(user_id, is_admin, device_id, pool).await
}

pub async fn can_control_device(
    user_id: u64,
    is_admin: bool,
    device_id: i64,
    pool: &SqlitePool,
) -> Result<bool> {
    let rule = get_effective_device_rule(user_id, is_admin, device_id, pool).await?;
    Ok(rule.can_view && rule.can_control)
}

pub async fn can_notify_entity(user_id: u64, entity_id: &str, pool: &SqlitePool) -> Result<bool> {
    let access = sqlx::query_as::<_, (String, bool)>(concat!(
        device_acl_cte!("d.entity_id, ", "AND d.entity_id = ?2 AND r.hide = 0"),
        r#"
        SELECT u.role, COALESCE(d.can_view, 0) != 0 AND COALESCE(una.can_notify, 1) != 0
        FROM user_acl u
        LEFT JOIN device_acl d ON TRUE
        LEFT JOIN user_notification_access una ON una.entity_id = d.entity_id AND una.user_id = ?1
        "#,
    ))
    .bind(user_id as i64)
    .bind(entity_id)
    .bind(request_admission_generation(user_id))
    .fetch_optional(pool)
    .await?;

    Ok(access.is_some_and(|(role, can_notify)| {
        warn_unknown_role(user_id, &role);
        can_notify
    }))
}

pub async fn can_notify_entity_for_device_id(
    user_id: u64,
    is_admin: bool,
    device_id: i64,
    pool: &SqlitePool,
) -> Result<bool> {
    if is_admin {
        return Ok(true);
    }

    let entity_id = sqlx::query_scalar::<_, String>(
        "SELECT entity_id FROM devices WHERE id = ? AND archived = 0",
    )
    .bind(device_id)
    .fetch_optional(pool)
    .await?;

    if let Some(entity_id) = entity_id {
        can_notify_entity(user_id, &entity_id, pool).await
    } else {
        Ok(false)
    }
}

#[derive(sqlx::FromRow, serde::Serialize)]
pub(crate) struct CommandReviewDevice {
    pub id: i64,
    pub entity_id: String,
    pub alias: Option<String>,
    pub room_id: i64,
    pub critical: bool,
}

pub(crate) async fn command_review_devices(
    user: u64,
    admin: bool,
    admission: &str,
    ids: &[i64],
    pool: &SqlitePool,
) -> Result<Vec<CommandReviewDevice>> {
    Ok(sqlx::query_as(concat!(
        device_acl_cte!(
            "d.entity_id, d.alias, d.room_id, COALESCE(d.critical, 0) AS critical, ",
            ""
        ),
        "SELECT d.id, d.entity_id, d.alias, d.room_id, d.critical
         FROM json_each(?4) AS requested
         JOIN device_acl d ON d.id = requested.value
         WHERE ?2 OR (d.room_hidden = 0 AND d.can_view != 0 AND d.can_control != 0)
         ORDER BY requested.key"
    ))
    .bind(user as i64)
    .bind(admin)
    .bind(admission)
    .bind(serde_json::to_string(ids)?)
    .fetch_all(pool)
    .await?)
}

async fn get_effective_device_rule(
    user_id: u64,
    is_admin: bool,
    device_id: i64,
    pool: &SqlitePool,
) -> Result<AccessRule> {
    if is_admin {
        return Ok(AccessRule {
            can_view: true,
            can_control: true,
        });
    }
    let row = sqlx::query_as::<_, (String, i64, i64)>(concat!(
        device_acl_cte!("", "AND d.id = ?2 AND r.hide = 0"),
        "SELECT u.role, COALESCE(d.can_view, 0), COALESCE(d.can_control, 0)
         FROM user_acl u
         LEFT JOIN device_acl d ON TRUE"
    ))
    .bind(user_id as i64)
    .bind(device_id)
    .bind(request_admission_generation(user_id))
    .fetch_optional(pool)
    .await?;

    Ok(row
        .map(|(role, can_view, can_control)| {
            warn_unknown_role(user_id, &role);
            AccessRule::from_row(can_view, can_control)
        })
        .unwrap_or(AccessRule {
            can_view: false,
            can_control: false,
        }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn notification_permission_does_not_materialize_or_reset_acl() -> Result<()> {
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        crate::db::add_user(42, &pool).await?;
        crate::db::rooms::sync_rooms_from_ha("room", "Room", &pool).await?;
        crate::db::devices::sync_device("light.test", "room", "Light", "light", &pool).await?;
        assert!(!toggle_device_notify_access(42, "light.test", &pool).await?);
        let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_device_access")
            .fetch_one(&pool)
            .await?;
        assert_eq!(count, 0);
        set_room_access(42, 1, false, false, &pool).await?;
        assert!(!can_view_device(42, false, 1, &pool).await?);
        set_device_access(42, "light.test", true, true, &pool).await?;
        assert!(can_control_device(42, false, 1, &pool).await?);
        assert!(!can_notify_entity(42, "light.test", &pool).await?);
        inherit_device_access(42, "light.test", &pool).await?;
        assert!(!can_view_device(42, false, 1, &pool).await?);
        set_user_role(42, "guest", &pool).await?;
        set_room_access(42, 1, true, true, &pool).await?;
        assert!(can_control_device(42, false, 1, &pool).await?);
        crate::db::subscriptions::toggle_subscription(42, "light.test", &pool).await?;
        assert!(
            crate::db::subscriptions::get_subscribers("light.test", &pool)
                .await?
                .is_empty()
        );
        let (a, b) = tokio::join!(
            toggle_device_notify_access(42, "light.test", &pool),
            toggle_device_notify_access(42, "light.test", &pool)
        );
        a?;
        b?;
        assert!(!get_device_notify_access(42, "light.test", &pool).await?);
        Ok(())
    }

    #[tokio::test]
    async fn new_rooms_obey_roles_and_explicit_grants_on_migrated_database() -> Result<()> {
        use crate::db::{devices, rooms, subscriptions};
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        for (id, role) in [
            (10, "guest"),
            (11, "child"),
            (12, "user"),
            (13, "admin"),
            (14, "invalid"),
        ] {
            sqlx::query("INSERT INTO users (id) VALUES (?)")
                .bind(id)
                .execute(&pool)
                .await?;
            set_user_role(id as u64, role, &pool).await?;
        }
        sqlx::query("INSERT INTO users (id) VALUES (15)")
            .execute(&pool)
            .await?;
        rooms::sync_rooms_from_ha("new_room", "New room", &pool).await?;
        sqlx::query("INSERT INTO devices (id, room_id, entity_id) VALUES (1, 1, 'light.new')")
            .execute(&pool)
            .await?;
        for id in 10..=15_u64 {
            subscriptions::toggle_subscription(id as i64, "light.new", &pool).await?;
            let allowed = matches!(id, 12 | 13 | 15);
            assert_eq!(can_view_room(id, false, 1, &pool).await?, allowed);
            assert_eq!(can_control_device(id, false, 1, &pool).await?, allowed);
            assert_eq!(
                !rooms::get_rooms_for_user(id, false, &pool)
                    .await?
                    .is_empty(),
                allowed
            );
            assert_eq!(
                !devices::get_devices_by_room_for_user(id, false, 1, &pool)
                    .await?
                    .is_empty(),
                allowed
            );
            assert_eq!(can_notify_entity(id, "light.new", &pool).await?, allowed);
            assert_eq!(
                get_access_summary(id, false, &pool).await?.devices_full,
                i64::from(allowed)
            );
        }
        assert_eq!(
            subscriptions::get_subscribers("light.new", &pool).await?,
            vec![12, 13, 15]
        );
        assert!(can_control_device(10, true, 1, &pool).await?);
        toggle_device_notify_access(10, "light.new", &pool).await?;
        toggle_device_notify_access(10, "light.new", &pool).await?;
        assert!(!can_view_device(10, false, 1, &pool).await?);
        set_room_access(11, 1, true, false, &pool).await?;
        assert!(can_view_device(11, false, 1, &pool).await?);
        assert!(!can_control_device(11, false, 1, &pool).await?);
        set_device_access(11, "light.new", true, true, &pool).await?;
        assert!(can_control_device(11, false, 1, &pool).await?);
        sqlx::query("UPDATE rooms SET hide = 1")
            .execute(&pool)
            .await?;
        assert!(!can_view_device(11, false, 1, &pool).await?);
        assert!(subscriptions::get_subscribers("light.new", &pool)
            .await?
            .is_empty());
        assert!(!can_notify_entity(11, "missing", &pool).await?);
        Ok(())
    }

    async fn test_pool() -> Result<SqlitePool> {
        let pool = SqlitePool::connect("sqlite::memory:").await?;

        sqlx::query(
            "CREATE TABLE users (id INTEGER PRIMARY KEY, admission_generation TEXT NOT NULL DEFAULT '')",
        )
            .execute(&pool)
            .await?;
        sqlx::query("CREATE TABLE rooms (id INTEGER PRIMARY KEY, hide INTEGER NOT NULL DEFAULT 0)")
            .execute(&pool)
            .await?;
        sqlx::query(
            r#"
            CREATE TABLE devices (
                id INTEGER PRIMARY KEY,
                room_id INTEGER NOT NULL,
                entity_id TEXT NOT NULL,
                archived INTEGER NOT NULL DEFAULT 0
            )
            "#,
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            r#"
            CREATE TABLE user_profiles (
                user_id INTEGER PRIMARY KEY,
                role TEXT NOT NULL DEFAULT 'user',
                can_use_voice INTEGER NOT NULL DEFAULT 1,
                voice_command_engine TEXT NOT NULL DEFAULT 'local_parser'
            )
            "#,
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "CREATE TABLE user_room_access (user_id INTEGER, room_id INTEGER, can_view INTEGER, can_control INTEGER, PRIMARY KEY (user_id, room_id))",
        )
        .execute(&pool)
        .await?;
        sqlx::query(
            "CREATE TABLE user_device_access (user_id INTEGER, entity_id TEXT, can_view INTEGER, can_control INTEGER, can_notify INTEGER, PRIMARY KEY (user_id, entity_id))",
        )
        .execute(&pool)
        .await?;

        sqlx::query("CREATE TABLE user_notification_access (user_id INTEGER, entity_id TEXT, can_notify INTEGER, PRIMARY KEY(user_id, entity_id))").execute(&pool).await?;
        sqlx::query("INSERT INTO users (id) VALUES (10)")
            .execute(&pool)
            .await?;
        sqlx::query("INSERT INTO rooms (id, hide) VALUES (1, 0)")
            .execute(&pool)
            .await?;
        sqlx::query(
            "INSERT INTO devices (id, room_id, entity_id, archived) VALUES (1, 1, 'switch.test', 0)",
        )
        .execute(&pool)
        .await?;

        Ok(pool)
    }

    #[tokio::test]
    async fn missing_rules_allow_view_and_control_by_default() -> Result<()> {
        let pool = test_pool().await?;

        assert!(can_view_room(10, false, 1, &pool).await?);
        assert!(can_view_device(10, false, 1, &pool).await?);
        assert!(can_control_device(10, false, 1, &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn acl_reads_require_the_original_admission_after_readmission() -> Result<()> {
        use crate::db::{self, user};

        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        db::rooms::sync_rooms_from_ha("room", "Room", &pool).await?;
        db::devices::sync_device("light.test", "room", "Light", "light", &pool).await?;
        assert!(!can_view_room(42, false, 1, &pool).await?);
        assert!(!can_control_device(42, false, 1, &pool).await?);
        assert!(!can_notify_entity(42, "light.test", &pool).await?);

        db::add_user(42, &pool).await?;
        set_room_access(42, 1, false, false, &pool).await?;
        set_device_access(42, "light.test", true, true, &pool).await?;
        let generation = user::admission_generation(42, &pool).await?.unwrap();
        user::with_admission(
            user::Admission {
                user_id: 42,
                generation,
            },
            async {
                assert!(!can_view_room(42, false, 1, &pool).await?);
                assert!(can_control_device(42, false, 1, &pool).await?);
                assert!(can_notify_entity(42, "light.test", &pool).await?);
                db::delete_user(42, &pool).await?;
                db::add_user(42, &pool).await?;
                assert!(!can_view_room(42, false, 1, &pool).await?);
                assert!(!can_control_device(42, false, 1, &pool).await?);
                assert!(!can_notify_entity(42, "light.test", &pool).await?);
                Ok::<_, anyhow::Error>(())
            },
        )
        .await?;
        assert!(can_view_room(42, false, 1, &pool).await?);
        assert!(can_control_device(42, false, 1, &pool).await?);
        assert!(can_notify_entity(42, "light.test", &pool).await?);
        Ok(())
    }

    #[tokio::test]
    async fn role_and_access_changes_roll_back_together_on_room_acl_failure() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "ha-access-profile-{}-{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let pool = crate::db::init(&path, std::path::Path::new("migrations")).await?;
        let user = 42;
        crate::db::add_user(user, &pool).await?;
        crate::db::rooms::sync_rooms_from_ha("acl-test", "ACL", &pool).await?;
        let entity = "light.test";
        crate::db::devices::sync_device(entity, "acl-test", "Test", "light", &pool).await?;
        let (device, room): (i64, i64) =
            sqlx::query_as("SELECT id, room_id FROM devices WHERE entity_id=?")
                .bind(entity)
                .fetch_one(&pool)
                .await?;
        set_room_access(user, room, true, true, &pool).await?;
        set_device_access(user, entity, true, true, &pool).await?;
        assert!(!toggle_user_voice_access(user, &pool).await?);
        toggle_device_notify_access(user, entity, &pool).await?;

        sqlx::query(
            "CREATE TRIGGER reject_room_update BEFORE UPDATE ON user_room_access
             BEGIN SELECT RAISE(ABORT, 'fixture rejected room update'); END",
        )
        .execute(&pool)
        .await?;
        assert!(cycle_user_role(user, &pool).await.is_err());
        assert_eq!(get_user_role(user, &pool).await?, "user");
        assert!(can_view_room(user, false, room, &pool).await?);
        sqlx::query("DROP TRIGGER reject_room_update")
            .execute(&pool)
            .await?;
        assert_eq!(cycle_user_role(user, &pool).await?, "child");
        assert!(!can_view_room(user, false, room, &pool).await?);
        assert!(can_control_device(user, false, device, &pool).await?);

        sqlx::query(
            "CREATE TRIGGER reject_room_delete BEFORE DELETE ON user_room_access
             BEGIN SELECT RAISE(ABORT, 'fixture rejected room delete'); END",
        )
        .execute(&pool)
        .await?;
        assert!(reset_user_access(user, &pool).await.is_err());
        assert_eq!(get_user_role(user, &pool).await?, "child");
        assert!(can_control_device(user, false, device, &pool).await?);
        sqlx::query("DROP TRIGGER reject_room_delete")
            .execute(&pool)
            .await?;
        reset_user_access(user, &pool).await?;
        assert_eq!(get_user_role(user, &pool).await?, "user");
        assert!(!can_use_voice(user, false, &pool).await?);
        assert!(!can_notify_entity(user, entity, &pool).await?);
        let overrides: i64 = sqlx::query_scalar(
            "SELECT (SELECT COUNT(*) FROM user_device_access WHERE user_id=?1)
             + (SELECT COUNT(*) FROM user_room_access WHERE user_id=?1)",
        )
        .bind(user as i64)
        .fetch_one(&pool)
        .await?;
        assert_eq!(overrides, 0);
        pool.close().await;
        std::fs::remove_file(path)?;
        Ok(())
    }

    #[tokio::test]
    async fn device_rule_can_deny_control_without_hiding_device() -> Result<()> {
        let pool = test_pool().await?;
        set_device_access(10, "switch.test", true, false, &pool).await?;

        assert!(can_view_device(10, false, 1, &pool).await?);
        assert!(!can_control_device(10, false, 1, &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn room_rule_hides_devices_by_default() -> Result<()> {
        let pool = test_pool().await?;
        set_room_access(10, 1, false, false, &pool).await?;

        assert!(!can_view_room(10, false, 1, &pool).await?);
        assert!(!can_view_device(10, false, 1, &pool).await?);
        assert!(!can_notify_entity(10, "switch.test", &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn room_access_toggle_cycles_full_view_deny() -> Result<()> {
        let pool = test_pool().await?;

        let view_only = toggle_room_view_access(10, 1, &pool).await?;
        assert_eq!(
            view_only,
            AccessRule {
                can_view: true,
                can_control: false
            }
        );

        let denied = toggle_room_view_access(10, 1, &pool).await?;
        assert_eq!(
            denied,
            AccessRule {
                can_view: false,
                can_control: false
            }
        );

        let full = toggle_room_view_access(10, 1, &pool).await?;
        assert_eq!(
            full,
            AccessRule {
                can_view: true,
                can_control: true
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn device_access_toggle_cycles_full_view_deny() -> Result<()> {
        let pool = test_pool().await?;

        let view_only = toggle_device_access_mode(10, "switch.test", &pool).await?;
        assert_eq!(
            view_only,
            AccessRule {
                can_view: true,
                can_control: false
            }
        );

        let denied = toggle_device_access_mode(10, "switch.test", &pool).await?;
        assert_eq!(
            denied,
            AccessRule {
                can_view: false,
                can_control: false
            }
        );

        let full = toggle_device_access_mode(10, "switch.test", &pool).await?;
        assert_eq!(
            full,
            AccessRule {
                can_view: true,
                can_control: true
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn device_notify_toggle_preserves_view_and_control_access() -> Result<()> {
        let pool = test_pool().await?;
        set_device_access(10, "switch.test", true, false, &pool).await?;

        let notify_enabled = toggle_device_notify_access(10, "switch.test", &pool).await?;
        let access = get_device_access(10, "switch.test", &pool).await?;

        assert!(!notify_enabled);
        assert_eq!(
            access,
            AccessRule {
                can_view: true,
                can_control: false
            }
        );
        assert!(!can_notify_entity(10, "switch.test", &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn notify_toggle_does_not_make_room_denied_device_visible() -> Result<()> {
        let pool = test_pool().await?;
        set_room_access(10, 1, false, false, &pool).await?;

        let notify_enabled = toggle_device_notify_access(10, "switch.test", &pool).await?;
        let effective = get_effective_device_access(10, false, 1, &pool).await?;

        assert!(!notify_enabled);
        assert_eq!(
            effective,
            AccessRule {
                can_view: false,
                can_control: false
            }
        );

        Ok(())
    }

    #[tokio::test]
    async fn role_cycle_applies_safe_defaults_and_clears_overrides() -> Result<()> {
        let pool = test_pool().await?;

        let child = cycle_user_role(10, &pool).await?;
        assert_eq!(child, "child");
        assert!(!can_view_room(10, false, 1, &pool).await?);

        let guest = cycle_user_role(10, &pool).await?;
        assert_eq!(guest, "guest");
        assert!(!can_view_room(10, false, 1, &pool).await?);

        let user = cycle_user_role(10, &pool).await?;
        assert_eq!(user, "user");
        assert!(can_view_room(10, false, 1, &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn access_summary_counts_effective_modes() -> Result<()> {
        let pool = test_pool().await?;
        set_room_access(10, 1, true, false, &pool).await?;
        set_device_access(10, "switch.test", true, false, &pool).await?;
        toggle_device_notify_access(10, "switch.test", &pool).await?;

        let summary = get_access_summary(10, false, &pool).await?;

        assert_eq!(summary.rooms_full, 0);
        assert_eq!(summary.rooms_view, 1);
        assert_eq!(summary.rooms_hidden, 0);
        assert_eq!(summary.devices_full, 0);
        assert_eq!(summary.devices_view, 1);
        assert_eq!(summary.devices_hidden, 0);
        assert_eq!(summary.notifications_disabled, 1);

        Ok(())
    }

    #[tokio::test]
    async fn reset_user_access_restores_default_profile() -> Result<()> {
        let pool = test_pool().await?;
        set_user_role(10, "guest", &pool).await?;
        set_room_access(10, 1, false, false, &pool).await?;
        set_device_access(10, "switch.test", false, false, &pool).await?;

        reset_user_access(10, &pool).await?;

        assert_eq!(get_user_role(10, &pool).await?, "user");
        assert!(can_view_room(10, false, 1, &pool).await?);
        assert!(can_control_device(10, false, 1, &pool).await?);
        assert!(can_notify_entity(10, "switch.test", &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn voice_access_defaults_to_enabled_and_can_toggle() -> Result<()> {
        let pool = test_pool().await?;

        assert!(can_use_voice(10, false, &pool).await?);

        let disabled = toggle_user_voice_access(10, &pool).await?;
        assert!(!disabled);
        assert!(!can_use_voice(10, false, &pool).await?);

        let enabled = toggle_user_voice_access(10, &pool).await?;
        assert!(enabled);
        assert!(can_use_voice(10, false, &pool).await?);

        assert!(can_use_voice(10, true, &pool).await?);

        Ok(())
    }

    #[tokio::test]
    async fn user_voice_engine_can_cycle_per_profile() -> Result<()> {
        let pool = test_pool().await?;

        assert_eq!(
            get_user_voice_command_engine(10, VoiceCommandEngine::LocalParser, &pool).await?,
            VoiceCommandEngine::LocalParser
        );

        assert_eq!(
            cycle_user_voice_command_engine(10, VoiceCommandEngine::LocalParser, &pool).await?,
            VoiceCommandEngine::HaConversationReadonly
        );
        assert_eq!(
            cycle_user_voice_command_engine(10, VoiceCommandEngine::LocalParser, &pool).await?,
            VoiceCommandEngine::HaConversationFull
        );
        assert_eq!(
            cycle_user_voice_command_engine(10, VoiceCommandEngine::LocalParser, &pool).await?,
            VoiceCommandEngine::LocalParser
        );

        Ok(())
    }
}
