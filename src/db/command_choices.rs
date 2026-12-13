use anyhow::Result;
use sqlx::SqlitePool;

#[derive(sqlx::FromRow)]
pub struct Choice {
    pub context_json: String,
    pub expires_at: i64,
    pub status: String,
}

#[cfg(test)]
pub async fn create(user: u64, context: &str, pool: &SqlitePool) -> Result<i64> {
    let generation = super::user::admission_generation(user, pool)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Access revoked / Доступ отозван"))?;
    create_for_admission(user, &generation, context, pool).await
}

pub(crate) async fn create_for_admission(
    user: u64,
    generation: &str,
    context: &str,
    pool: &SqlitePool,
) -> Result<i64> {
    create_until(
        user,
        generation,
        context,
        chrono::Utc::now().timestamp() + 120,
        pool,
    )
    .await
}

pub(crate) async fn create_until(
    user: u64,
    generation: &str,
    context: &str,
    expires_at: i64,
    pool: &SqlitePool,
) -> Result<i64> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM users WHERE id=? AND admission_generation=?)",
    )
    .bind(user as i64)
    .bind(generation)
    .fetch_one(&mut *tx)
    .await?;
    anyhow::ensure!(current, "Access revoked / Доступ отозван");
    sqlx::query(
        "UPDATE command_choices SET status = 'cancelled' WHERE user_id = ? AND status = 'pending'",
    )
    .bind(user as i64)
    .execute(&mut *tx)
    .await?;
    let result = sqlx::query(
        "INSERT INTO command_choices(user_id, context_json, expires_at) VALUES (?, ?, ?)",
    )
    .bind(user as i64)
    .bind(context)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(result.last_insert_rowid())
}
pub async fn get(id: i64, user: u64, pool: &SqlitePool) -> Result<Option<Choice>> {
    Ok(sqlx::query_as(
        "SELECT context_json, expires_at, status FROM command_choices WHERE id = ? AND user_id = ?",
    )
    .bind(id)
    .bind(user as i64)
    .fetch_optional(pool)
    .await?)
}
pub(crate) async fn claim(id: i64, user: u64, generation: &str, pool: &SqlitePool) -> Result<bool> {
    Ok(sqlx::query("UPDATE command_choices SET status = 'selected' WHERE id = ?1 AND user_id = ?2 AND status = 'pending' AND expires_at > CAST(strftime('%s', 'now') AS INTEGER)
        AND EXISTS(SELECT 1 FROM users WHERE id=?2 AND admission_generation=?3)")
        .bind(id).bind(user as i64).bind(generation).execute(pool).await?.rows_affected() == 1)
}
pub async fn cancel(id: i64, user: u64, pool: &SqlitePool) -> Result<()> {
    sqlx::query("UPDATE command_choices SET status = 'cancelled' WHERE id = ? AND user_id = ? AND status = 'pending'")
        .bind(id).bind(user as i64).execute(pool).await?;
    Ok(())
}

pub(crate) async fn cancel_for_admission(
    id: i64,
    user: u64,
    generation: &str,
    pool: &SqlitePool,
) -> Result<bool> {
    Ok(sqlx::query(
        "UPDATE command_choices SET status='cancelled'
         WHERE id=?1 AND user_id=?2 AND status='pending'
           AND expires_at > CAST(strftime('%s', 'now') AS INTEGER)
           AND EXISTS (SELECT 1 FROM users WHERE id=?2 AND admission_generation=?3)",
    )
    .bind(id)
    .bind(user as i64)
    .bind(generation)
    .execute(pool)
    .await?
    .rows_affected()
        == 1)
}

pub(crate) async fn cancel_all(user: u64, generation: &str, pool: &SqlitePool) -> Result<()> {
    sqlx::query(
        "UPDATE command_choices SET status = 'cancelled' WHERE user_id = ?1 AND status = 'pending'
         AND EXISTS(SELECT 1 FROM users WHERE id=?1 AND admission_generation=?2)",
    )
    .bind(user as i64)
    .bind(generation)
    .execute(pool)
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn choice_claim_is_single_use_owner_bound_and_expires() -> Result<()> {
        let pool = SqlitePool::connect("sqlite::memory:").await?;
        sqlx::raw_sql("CREATE TABLE users(id INTEGER PRIMARY KEY, admission_generation TEXT NOT NULL); INSERT INTO users VALUES(1,'one'),(2,'two'); CREATE TABLE command_choices(id INTEGER PRIMARY KEY, user_id INTEGER, context_json TEXT, expires_at INTEGER, status TEXT DEFAULT 'pending');").execute(&pool).await?;
        let id = create(1, "{}", &pool).await?;
        assert!(!claim(id, 2, "two", &pool).await?);
        assert!(!claim(id, 1, "stale", &pool).await?);
        let (a, b) = tokio::join!(claim(id, 1, "one", &pool), claim(id, 1, "one", &pool));
        assert_ne!(a?, b?);
        let old = create(1, "{}", &pool).await?;
        let current = create(1, "{}", &pool).await?;
        assert!(!claim(old, 1, "one", &pool).await?);
        sqlx::query("UPDATE command_choices SET expires_at = 0 WHERE id = ?")
            .bind(current)
            .execute(&pool)
            .await?;
        assert!(!claim(current, 1, "one", &pool).await?);
        Ok(())
    }
}
