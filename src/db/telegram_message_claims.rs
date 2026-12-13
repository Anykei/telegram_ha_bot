use anyhow::Result;
use sqlx::SqlitePool;

/// Record durable receipt of a verified private message before routing it.
/// A claim alone says nothing about the outcome. Keep it even if dispatch
/// is interrupted, since an external action may have already happened.
pub(crate) async fn claim(
    chat_id: i64,
    message_id: i32,
    generation: &str,
    pool: &SqlitePool,
) -> Result<bool> {
    let duplicate: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM telegram_message_claims WHERE chat_id = ?1 AND message_id = ?2)",
    )
    .bind(chat_id)
    .bind(message_id)
    .fetch_one(pool)
    .await?;
    if duplicate {
        return Ok(false);
    }

    let result = sqlx::query(
        "INSERT INTO telegram_message_claims (chat_id, message_id, claimed_at)
         SELECT id, ?2, unixepoch() FROM users WHERE id = ?1 AND admission_generation = ?3
         ON CONFLICT (chat_id, message_id) DO NOTHING",
    )
    .bind(chat_id)
    .bind(message_id)
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(result.rows_affected() == 1)
}

pub(crate) async fn purge_old(pool: &SqlitePool) -> Result<u64> {
    // Telegram keeps undelivered updates for at most 24 hours.
    let cutoff = (chrono::Utc::now() - chrono::Duration::hours(48)).timestamp();
    let expired: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM telegram_message_claims WHERE claimed_at <= ?)",
    )
    .bind(cutoff)
    .fetch_one(pool)
    .await?;
    if !expired {
        return Ok(0);
    }
    Ok(
        sqlx::query("DELETE FROM telegram_message_claims WHERE claimed_at <= ?")
            .bind(cutoff)
            .execute(pool)
            .await?
            .rows_affected(),
    )
}
