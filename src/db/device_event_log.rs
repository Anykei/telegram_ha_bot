use crate::db::models::AggregatedAlert;

use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

// Keep the expression aligned with idx_global_log_expiration. The final DATETIME
// comparison evaluates values such as 'now' at query time and ignores invalid values.
macro_rules! expiration_predicate {
    () => {
        "CASE WHEN CAST(created_at AS TEXT) GLOB '[-+0-9]*' THEN DATETIME(created_at) \
         WHEN created_at IS NOT NULL THEN '' END < DATETIME(?1) \
         AND DATETIME(created_at) < DATETIME(?1)"
    };
}

const HAS_EXPIRED_EVENTS: &str = concat!(
    "SELECT EXISTS(SELECT 1 FROM device_event_log WHERE ",
    expiration_predicate!(),
    ")"
);
const DELETE_EXPIRED_EVENTS: &str = concat!(
    "DELETE FROM device_event_log WHERE ",
    expiration_predicate!()
);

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

        // The subscriptions index already orders this user's rows by entity_id.
        let rows = sqlx::query_as::<sqlx::Sqlite, AggregatedAlert>(
            r#"
        WITH recent AS (
            SELECT sub.entity_id, COUNT(*) AS event_count,
                   MAX(JULIANDAY(log.created_at)) AS event_time
            FROM device_event_log AS log
            JOIN subscriptions AS sub ON log.entity_id = sub.entity_id
            WHERE sub.user_id = ?1
              AND DATETIME(log.created_at) >= DATETIME(?2)
            GROUP BY sub.entity_id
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
            sqlx::query_scalar(HAS_EXPIRED_EVENTS)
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
            sqlx::query(DELETE_EXPIRED_EVENTS)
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
    async fn upgrade_indexes_expiration_without_changing_the_cutoff() -> Result<()> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await?;
        let migrator = sqlx::migrate!("./migrations");
        migrator.run_to(20261212130000, &pool).await?;
        sqlx::query(
            "INSERT INTO device_event_log (entity_id, state, created_at) VALUES
                ('legacy', 'on', '2025-11-02 03:04:04.991'),
                ('east', 'on', '2025-11-02T08:34:04.991+05:30'),
                ('west', 'on', '2025-11-01T20:04:04.991-07:00'),
                ('julian', 'on', JULIANDAY('2025-11-02 03:04:00')),
                ('boundary', 'on', '2025-11-02T03:04:05.001Z'),
                ('same-second', 'on', '2025-11-02T03:04:05.999+00:00'),
                ('now', 'on', 'NoW'),
                ('subsec', 'on', X'73756273656300747261696C'),
                ('subsecond', 'on', 'SubSecond'),
                ('invalid', 'on', 'not-a-date'),
                ('missing', 'on', NULL)",
        )
        .execute(&pool)
        .await?;
        migrator.run(&pool).await?;

        let cutoff = "2025-11-02T03:04:05.001+00:00";
        for statement in [HAS_EXPIRED_EVENTS, DELETE_EXPIRED_EVENTS] {
            let plan: Vec<(i64, i64, i64, String)> = sqlx::query_as(sqlx::AssertSqlSafe(format!(
                "EXPLAIN QUERY PLAN {statement}"
            )))
            .bind(cutoff)
            .fetch_all(&pool)
            .await?;
            assert!(
                plan.iter().any(|(_, _, _, detail)| {
                    detail.contains("SEARCH")
                        && detail.contains("idx_global_log_expiration")
                        && detail.contains("<expr><?")
                }),
                "{plan:?}"
            );
        }

        // A future cutoff distinguishes dynamic values from NULL or invalid
        // values, even though neither expires at the normal retention cutoff.
        for cutoff in [cutoff, "9999-01-01 00:00:00"] {
            let mut tx = pool.begin().await?;
            let expected: Vec<String> = sqlx::query_scalar(
                "SELECT entity_id FROM device_event_log
                 WHERE DATETIME(created_at) < DATETIME(?1)
                 ORDER BY entity_id",
            )
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await?;
            assert!(
                sqlx::query_scalar::<_, bool>(HAS_EXPIRED_EVENTS)
                    .bind(cutoff)
                    .fetch_one(&mut *tx)
                    .await?
            );
            let mut deleted: Vec<String> = sqlx::query_scalar(sqlx::AssertSqlSafe(format!(
                "{DELETE_EXPIRED_EVENTS} RETURNING entity_id"
            )))
            .bind(cutoff)
            .fetch_all(&mut *tx)
            .await?;
            deleted.sort_unstable();
            assert_eq!(deleted, expected);
            tx.rollback().await?;
        }
        Ok(())
    }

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
