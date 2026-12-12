use crate::db::models::AggregatedAlert;

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

pub struct EventLogger;

impl EventLogger {
    pub async fn record_event(
        eid: &str,
        state: &str,
        received_at: DateTime<Utc>,
        pool: &SqlitePool,
    ) -> Result<()> {
        let mut connection =
            crate::db::log_slow_operation("device_event_log.record_event.acquire", pool.acquire())
                .await?;
        let query = sqlx::query(
            "INSERT INTO device_event_log (entity_id, state, created_at) VALUES (?, ?, ?)",
        )
        .bind(eid)
        .bind(state)
        .bind(received_at);
        crate::db::log_slow_operation(
            "device_event_log.record_event.insert_and_commit",
            query.execute(&mut *connection),
        )
        .await?;
        Ok(())
    }

    pub async fn fetch_active_alerts(
        user_id: u64,
        window_mins: u64,
        pool: &SqlitePool,
    ) -> Result<Vec<AggregatedAlert>> {
        let now = Utc::now();
        let limit = now - chrono::Duration::minutes(window_mins as i64);

        let rows = sqlx::query_as::<sqlx::Sqlite, AggregatedAlert>(
            r#"
        WITH recent AS (
            SELECT log.entity_id, COUNT(*) AS event_count,
                   MAX(JULIANDAY(log.created_at)) AS event_time
            FROM device_event_log AS log
            JOIN subscriptions AS sub ON log.entity_id = sub.entity_id
            WHERE sub.user_id = ?1
              AND DATETIME(log.created_at) >= DATETIME(?2)
            GROUP BY log.entity_id
        )
        SELECT recent.entity_id, latest.state AS last_state,
               recent.event_count, latest.created_at AS last_updated
        FROM recent
        JOIN device_event_log AS latest ON latest.id = (
            SELECT candidate.id
            FROM device_event_log AS candidate
            WHERE candidate.entity_id = recent.entity_id
              AND JULIANDAY(candidate.created_at) = recent.event_time
              AND DATETIME(candidate.created_at) >= DATETIME(?2)
            ORDER BY candidate.id DESC
            LIMIT 1
        )
        ORDER BY recent.event_time DESC, latest.id DESC
        "#,
        )
        .bind(user_id as i64)
        .bind(limit)
        .fetch_all(pool)
        .await?;

        let mut visible = Vec::new();
        for row in rows {
            if crate::db::access::can_notify_entity(user_id, &row.entity_id, pool).await? {
                visible.push(row);
            }
        }
        Ok(visible)
    }

    pub async fn purge_old_events(minutes: u64, pool: &SqlitePool) -> Result<u64> {
        let horizon = Utc::now() - chrono::Duration::minutes(minutes as i64);
        // Even an empty DELETE waits for SQLite's writer. Leave idle cleanup
        // read-only and keep the same timestamp comparison for legacy rows.
        let expired: bool = crate::db::log_slow_operation(
            "device_event_log.purge.check",
            sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM device_event_log WHERE DATETIME(created_at) < DATETIME(?))",
            )
            .bind(horizon)
            .fetch_one(pool),
        )
        .await?;
        if !expired {
            return Ok(0);
        }

        let mut connection =
            crate::db::log_slow_operation("device_event_log.purge.acquire", pool.acquire()).await?;
        let result = crate::db::log_slow_operation(
            "device_event_log.purge.delete_and_commit",
            sqlx::query("DELETE FROM device_event_log WHERE DATETIME(created_at) < DATETIME(?)")
                .bind(horizon)
                .execute(&mut *connection),
        )
        .await?;

        Ok(result.rows_affected())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};
    use std::time::Duration;

    #[tokio::test]
    async fn alert_uses_latest_instant_across_timestamp_formats() -> Result<()> {
        let config = crate::test_support::config().await;
        let pool = &config.db;
        crate::db::add_user(42, pool).await?;
        crate::db::rooms::sync_rooms_from_ha("hall", "Hall", pool).await?;
        crate::db::devices::sync_device("light.hall", "hall", "Light", "light", pool).await?;
        crate::db::subscriptions::toggle_subscription(42, "light.hall", pool).await?;

        let latest = Utc::now() - chrono::Duration::minutes(1);
        let oldest = latest - chrono::Duration::minutes(2);
        EventLogger::record_event("light.hall", "off", oldest, pool).await?;
        sqlx::query(
            "INSERT INTO device_event_log (entity_id, state, created_at) VALUES
                ('light.hall', 'off', ?), ('light.hall', 'on', ?)",
        )
        .bind(
            latest
                .with_timezone(&chrono::FixedOffset::east_opt(3600).unwrap())
                .to_rfc3339(),
        )
        .bind(latest.format("%Y-%m-%d %H:%M:%S%.f").to_string())
        .execute(pool)
        .await?;

        let alerts = EventLogger::fetch_active_alerts(42, 5, pool).await?;
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].last_state, "on");
        assert_eq!(alerts[0].event_count, 3);
        assert_eq!(alerts[0].last_updated, latest);
        Ok(())
    }

    #[tokio::test]
    async fn event_purge_handles_mixed_timestamps_and_skips_idle_writer_lock() -> Result<()> {
        let path = std::env::temp_dir().join(format!(
            "ha-event-purge-{}-{}.db",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(&path)
                    .create_if_missing(true)
                    .journal_mode(SqliteJournalMode::Wal)
                    .busy_timeout(Duration::from_secs(5)),
            )
            .await?;
        sqlx::migrate!("./migrations").run(&pool).await?;
        sqlx::query(
            "INSERT INTO device_event_log (entity_id, state, created_at) VALUES
                ('legacy-old', 'on', DATETIME('now', '-2 hours')),
                ('legacy-fresh', 'on', DATETIME('now')),
                ('sqlx-old', 'on', ?)",
        )
        .bind(Utc::now() - chrono::Duration::hours(2))
        .execute(&pool)
        .await?;
        EventLogger::record_event("sqlx-fresh", "on", Utc::now(), &pool).await?;

        assert_eq!(EventLogger::purge_old_events(60, &pool).await?, 2);
        let remaining: Vec<String> =
            sqlx::query_scalar("SELECT entity_id FROM device_event_log ORDER BY entity_id")
                .fetch_all(&pool)
                .await?;
        assert_eq!(remaining, ["legacy-fresh", "sqlx-fresh"]);

        let writer = pool.begin_with("BEGIN IMMEDIATE").await?;
        let idle = tokio::time::timeout(
            Duration::from_secs(2),
            EventLogger::purge_old_events(60, &pool),
        )
        .await;
        writer.rollback().await?;
        assert_eq!(idle??, 0);

        pool.close().await;
        std::fs::remove_file(path)?;
        Ok(())
    }
}
