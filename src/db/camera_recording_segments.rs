use anyhow::Result;
use chrono::{DateTime, Utc};
use sqlx::SqlitePool;

#[derive(Debug, Clone, sqlx::FromRow)]
#[allow(dead_code)]
pub struct RecordingSegment {
    pub id: i64,
    pub session_id: i64,
    pub camera_id: i64,
    pub segment_index: i64,
    pub file_path: Option<String>,
    pub duration_s: i64,
    pub size_bytes: Option<i64>,
    pub status: String,
    pub error: Option<String>,
    pub started_at: Option<DateTime<Utc>>,
    pub completed_at: Option<DateTime<Utc>>,
    pub expires_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
}

#[cfg(test)]
pub async fn create_segment(
    session_id: i64,
    camera_id: i64,
    segment_index: i64,
    duration_s: i64,
    pool: &SqlitePool,
) -> Result<i64> {
    create_segment_inner(
        session_id,
        camera_id,
        segment_index,
        duration_s,
        None,
        false,
        pool,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("Recording session is no longer active"))
}

/// A live capture is admitted at this insert. A stop that wins the write
/// boundary prevents a new part without revoking an already admitted writer.
pub(crate) async fn create_live_segment(
    session_id: i64,
    camera_id: i64,
    segment_index: i64,
    duration_s: i64,
    pool: &SqlitePool,
) -> Result<Option<i64>> {
    create_segment_inner(
        session_id,
        camera_id,
        segment_index,
        duration_s,
        None,
        true,
        pool,
    )
    .await
}

pub(crate) async fn create_manual_segment(
    session_id: i64,
    camera_id: i64,
    duration_s: i64,
    expected_size: i64,
    pool: &SqlitePool,
) -> Result<i64> {
    create_segment_inner(
        session_id,
        camera_id,
        1,
        duration_s,
        Some(expected_size),
        false,
        pool,
    )
    .await?
    .ok_or_else(|| anyhow::anyhow!("Recording session is no longer active"))
}

async fn create_segment_inner(
    session_id: i64,
    camera_id: i64,
    segment_index: i64,
    duration_s: i64,
    expected_size: Option<i64>,
    live: bool,
    pool: &SqlitePool,
) -> Result<Option<i64>> {
    // A merge may extend retention while a writer waits for the pool. Read the
    // canonical deadline in the INSERT instead of trusting its earlier snapshot.
    let query = sqlx::query(
        r#"
        INSERT INTO camera_recording_segments (
            session_id, camera_id, segment_index, duration_s, size_bytes, status, started_at, expires_at
        )
        SELECT id, ?, ?, ?, ?, 'recording', ?, expires_at
        FROM camera_recording_sessions
        WHERE id=? AND deleted_at IS NULL AND status IN ('queued','recording')
          AND (? = 0 OR (status = 'recording' AND stop_requested = 0
                         AND julianday(stop_after_at) > julianday('now')))
        "#,
    )
    .bind(camera_id)
    .bind(segment_index)
    .bind(duration_s)
    .bind(expected_size)
    .bind(Utc::now())
    .bind(session_id)
    .bind(live);
    let result = crate::db::log_slow_operation(
        "camera_recording_segments.create_segment",
        query.execute(pool),
    )
    .await?;

    Ok((result.rows_affected() == 1).then(|| result.last_insert_rowid()))
}

#[derive(sqlx::FromRow)]
pub(crate) struct InterruptedRecordingSegment {
    pub(crate) session_id: i64,
    pub(crate) segment_id: i64,
    pub(crate) manual: bool,
    pub(crate) registered_path: Option<String>,
    pub(crate) status: String,
    pub(crate) file_path: Option<String>,
    pub(crate) expected_size: Option<i64>,
}

pub(crate) async fn interrupted_recording_segments(
    session_id: i64,
    after_segment: i64,
    pool: &SqlitePool,
) -> Result<Vec<InterruptedRecordingSegment>> {
    Ok(sqlx::query_as(
        r#"
        SELECT r.id AS session_id, s.id AS segment_id, r.rule_id IS NULL AS manual,
               s.status, s.file_path,
               s.size_bytes AS expected_size,
               (SELECT MIN(f.path) FROM recording_files f
                WHERE f.session_id=r.id AND f.segment_id=s.id AND f.delete_pending=0
                  AND f.path GLOB (
                    '[0-9][0-9][0-9][0-9]/[0-9][0-9]/[0-9][0-9]/camera_' ||
                    r.camera_id || '_session_' || r.id || '_segment_' || s.segment_index || '.mp4'
                  )
                HAVING COUNT(*)=1) AS registered_path
        FROM camera_recording_sessions r
        JOIN camera_recording_segments s ON s.session_id=r.id AND s.camera_id=r.camera_id
        WHERE r.id=? AND s.id>? AND s.deleted_at IS NULL AND r.deleted_at IS NULL AND r.status='recovering'
          AND (
              (r.rule_id IS NULL AND r.event_group_id GLOB 'manual:*'
               AND s.segment_index=1 AND s.status IN ('recording','ready')) OR
              (r.rule_id IS NOT NULL AND s.segment_index>0
               AND s.status='recording' AND s.file_path IS NULL)
          )
        ORDER BY s.id LIMIT 64
        "#,
    )
    .bind(session_id)
    .bind(after_segment)
    .fetch_all(pool)
    .await?)
}

pub(crate) async fn discard_interrupted_segment(
    session_id: i64,
    segment_id: i64,
    pool: &SqlitePool,
) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let discarded = sqlx::query(
        r#"
        UPDATE camera_recording_segments AS s
        SET status='failed', completed_at=COALESCE(completed_at, ?),
            error='Incomplete or invalid recording file at startup'
        WHERE s.id=? AND s.session_id=? AND s.deleted_at IS NULL
          AND EXISTS(
              SELECT 1 FROM camera_recording_sessions r
              WHERE r.id=s.session_id AND r.camera_id=s.camera_id AND r.deleted_at IS NULL
                AND r.status='recovering'
                AND (s.status='recording' OR (r.rule_id IS NULL AND s.status='ready'))
          )
        "#,
    )
    .bind(Utc::now())
    .bind(segment_id)
    .bind(session_id)
    .execute(&mut *tx)
    .await?;
    if discarded.rows_affected() != 0 {
        sqlx::query("UPDATE recording_files SET delete_pending=1 WHERE session_id=? AND segment_id=? AND delete_pending=0")
            .bind(session_id)
            .bind(segment_id)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

#[derive(Debug)]
pub(crate) struct PublicationRejected;

impl std::fmt::Display for PublicationRejected {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(
            "Recording publication rejected: owner removed, cancelled, or path unregistered",
        )
    }
}

impl std::error::Error for PublicationRejected {}

pub async fn mark_ready(
    segment_id: i64,
    file_path: &str,
    size_bytes: i64,
    completed_at: DateTime<Utc>,
    pool: &SqlitePool,
) -> Result<()> {
    mark_ready_in_state(
        segment_id,
        file_path,
        size_bytes,
        completed_at,
        "recording",
        pool,
    )
    .await
}

pub(crate) async fn restore_ready_segment(
    segment_id: i64,
    file_path: &str,
    size_bytes: i64,
    completed_at: DateTime<Utc>,
    pool: &SqlitePool,
) -> Result<()> {
    mark_ready_in_state(
        segment_id,
        file_path,
        size_bytes,
        completed_at,
        "recovering",
        pool,
    )
    .await
}

async fn mark_ready_in_state(
    segment_id: i64,
    file_path: &str,
    size_bytes: i64,
    completed_at: DateTime<Utc>,
    session_status: &str,
    pool: &SqlitePool,
) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let updated = sqlx::query("UPDATE camera_recording_segments SET status='ready',file_path=?,size_bytes=?,completed_at=?,error=NULL WHERE id=? AND deleted_at IS NULL AND status='recording' AND EXISTS(SELECT 1 FROM camera_recording_sessions r WHERE r.id=camera_recording_segments.session_id AND r.deleted_at IS NULL AND r.status=?) AND EXISTS(SELECT 1 FROM recording_files f WHERE f.path=? AND f.segment_id=camera_recording_segments.id AND f.session_id=camera_recording_segments.session_id AND f.delete_pending=0)")
        .bind(file_path).bind(size_bytes).bind(completed_at).bind(segment_id).bind(session_status).bind(file_path).execute(&mut *tx).await?.rows_affected();
    let already_published = if updated == 1 {
        sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=? AND segment_id=?")
            .bind(size_bytes)
            .bind(file_path)
            .bind(segment_id)
            .execute(&mut *tx)
            .await?;
        false
    } else {
        let already_published: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM camera_recording_segments s \
             JOIN camera_recording_sessions r ON r.id=s.session_id \
             JOIN recording_files f ON f.segment_id=s.id AND f.session_id=s.session_id AND f.path=s.file_path \
             WHERE s.id=? AND s.file_path=? AND s.status='ready' AND s.deleted_at IS NULL \
               AND r.deleted_at IS NULL AND f.delete_pending=0 AND s.size_bytes=? AND f.size_bytes=?)",
        )
            .bind(segment_id)
            .bind(file_path)
            .bind(size_bytes)
            .bind(size_bytes)
            .fetch_one(&mut *tx)
            .await?;
        if !already_published && session_status == "recording" {
            // A retry or stale publication must never put a ready segment (or
            // any of its owned derivatives) on the deletion queue.
            sqlx::query(
                "UPDATE recording_files SET delete_pending=1 WHERE segment_id=? \
                 AND EXISTS(SELECT 1 FROM camera_recording_segments s WHERE s.id=? AND s.status<>'ready')",
            )
            .bind(segment_id)
            .bind(segment_id)
            .execute(&mut *tx)
            .await?;
        }
        already_published
    };
    tx.commit().await?;
    anyhow::ensure!(updated == 1 || already_published, PublicationRejected);
    Ok(())
}

/// Reuse the head's stable index while each attempt writes a different owned
/// path. A ready head stays readable until a better candidate is published.
pub async fn prepare_pre_roll_segment(session_id: i64, pool: &SqlitePool) -> Result<i64> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let active: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM camera_recording_sessions WHERE id=? AND deleted_at IS NULL AND status='recording')")
        .bind(session_id).fetch_one(&mut *tx).await?;
    anyhow::ensure!(active, "Pre-roll session is no longer active");
    sqlx::query("INSERT OR IGNORE INTO camera_recording_segments(session_id,camera_id,segment_index,duration_s,status,started_at,expires_at) SELECT id,camera_id,0,0,'recording',?,expires_at FROM camera_recording_sessions WHERE id=?")
        .bind(Utc::now()).bind(session_id).execute(&mut *tx).await?;
    let id: i64 = sqlx::query_scalar("UPDATE camera_recording_segments SET status=CASE WHEN status='failed' THEN 'recording' ELSE status END WHERE session_id=? AND segment_index=0 AND deleted_at IS NULL AND status IN ('recording','ready','failed') RETURNING id")
        .bind(session_id).fetch_one(&mut *tx).await?;
    tx.commit().await?;
    Ok(id)
}

pub struct PreRollPublication<'a> {
    pub path: &'a str,
    pub paths: &'a [String],
    pub size_bytes: i64,
    pub duration_s: i64,
    pub from: DateTime<Utc>,
    pub requested_seconds: i64,
    pub actual_seconds: i64,
    pub partial: bool,
    pub warning: Option<&'a str>,
}

pub async fn publish_pre_roll(
    segment_id: i64,
    publication: PreRollPublication<'_>,
    pool: &SqlitePool,
) -> Result<bool> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    type PublishedHead = (i64, Option<String>, Option<DateTime<Utc>>, i64);
    let current: Option<PublishedHead> = sqlx::query_as(
        "SELECT r.id,s.file_path,r.pre_roll_from,r.pre_roll_actual_seconds FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id WHERE s.id=? AND s.deleted_at IS NULL AND s.status IN ('recording','ready') AND r.deleted_at IS NULL AND r.status='recording' AND EXISTS(SELECT 1 FROM recording_files f WHERE f.path=? AND f.segment_id=s.id AND f.delete_pending=1) AND EXISTS(SELECT 1 FROM recording_writers w WHERE w.segment_id=s.id AND w.kind='pre_roll')",
    ).bind(segment_id).bind(publication.path).fetch_optional(&mut *tx).await?;
    let (session_id, old_path, old_from, old_actual) = current.ok_or_else(|| {
        anyhow::anyhow!("Pre-roll publication rejected: owner inactive or path unregistered")
    })?;
    let replace = old_path.is_none()
        || publication.actual_seconds > old_actual
        || (publication.actual_seconds == old_actual
            && old_from.is_none_or(|from| publication.from < from));
    if replace {
        sqlx::query("UPDATE camera_recording_segments SET status='ready',file_path=?,size_bytes=?,duration_s=?,completed_at=?,error=NULL WHERE id=?")
            .bind(publication.path).bind(publication.size_bytes).bind(publication.duration_s).bind(Utc::now()).bind(segment_id).execute(&mut *tx).await?;
        sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=? AND segment_id=?")
            .bind(publication.size_bytes)
            .bind(publication.path)
            .bind(segment_id)
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE camera_recording_sessions SET pre_roll_from=?,pre_roll_actual_seconds=?,pre_roll_attempted_seconds=MAX(pre_roll_attempted_seconds,?),pre_roll_partial=?,pre_roll_warning=? WHERE id=?")
            .bind(publication.from).bind(publication.actual_seconds).bind(publication.requested_seconds).bind(publication.partial).bind(publication.warning.map(crate::db::sanitize_error)).bind(session_id).execute(&mut *tx).await?;
        for path in publication.paths {
            sqlx::query(
                "UPDATE recording_files SET delete_pending=0 WHERE segment_id=? AND path=?",
            )
            .bind(segment_id)
            .bind(path)
            .execute(&mut *tx)
            .await?;
        }
    } else {
        sqlx::query("UPDATE camera_recording_sessions SET pre_roll_attempted_seconds=MAX(pre_roll_attempted_seconds,?),pre_roll_partial=pre_roll_actual_seconds<pre_roll_seconds,pre_roll_warning=CASE WHEN pre_roll_actual_seconds<pre_roll_seconds THEN ? ELSE NULL END WHERE id=?")
            .bind(publication.requested_seconds).bind(publication.warning.unwrap_or("Requested pre-roll history is no longer available; previous head retained")).bind(session_id).execute(&mut *tx).await?;
    }
    // Old preview writers retain their leases. Maintenance unlinks these paths
    // only after every writer for the session has really stopped.
    let mut delete = sqlx::QueryBuilder::<sqlx::Sqlite>::new(
        "UPDATE recording_files SET delete_pending=1 WHERE segment_id=",
    );
    delete.push_bind(segment_id).push(if replace {
        " AND path NOT IN ("
    } else {
        " AND path IN ("
    });
    let mut paths = delete.separated(",");
    for path in publication.paths {
        paths.push_bind(path);
    }
    paths.push_unseparated(")");
    delete.build().execute(&mut *tx).await?;
    tx.commit().await?;
    Ok(replace)
}

pub async fn discard_pre_roll_candidate(
    segment_id: i64,
    error: &str,
    pool: &SqlitePool,
) -> Result<()> {
    // Candidate paths were already registered pending. Never re-mark paths
    // here: COMMIT may have succeeded even if its caller lost the receipt.
    sqlx::query("UPDATE camera_recording_segments SET status='failed',error=? WHERE id=? AND status='recording' AND file_path IS NULL")
        .bind(crate::db::sanitize_error(error)).bind(segment_id).execute(pool).await?;
    Ok(())
}

pub async fn list_session_segments(
    session_id: i64,
    pool: &SqlitePool,
) -> Result<Vec<RecordingSegment>> {
    Ok(sqlx::query_as::<_, RecordingSegment>(
        r#"
        SELECT id, session_id, camera_id, segment_index, file_path, duration_s, size_bytes,
               status, error, started_at, completed_at, expires_at, deleted_at, created_at
        FROM camera_recording_segments
        WHERE session_id = ?
          AND deleted_at IS NULL
        ORDER BY segment_index
        "#,
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?)
}

pub async fn list_ready_segments(
    session_id: i64,
    pool: &SqlitePool,
) -> Result<Vec<RecordingSegment>> {
    Ok(sqlx::query_as::<_, RecordingSegment>(
        r#"
        SELECT id, session_id, camera_id, segment_index, file_path, duration_s, size_bytes,
               status, error, started_at, completed_at, expires_at, deleted_at, created_at
        FROM camera_recording_segments
        WHERE session_id = ?
          AND status = 'ready'
          AND deleted_at IS NULL
          AND file_path IS NOT NULL
        ORDER BY segment_index
        "#,
    )
    .bind(session_id)
    .fetch_all(pool)
    .await?)
}

pub async fn get_segment(segment_id: i64, pool: &SqlitePool) -> Result<Option<RecordingSegment>> {
    Ok(sqlx::query_as::<_, RecordingSegment>(
        r#"
        SELECT id, session_id, camera_id, segment_index, file_path, duration_s, size_bytes,
               status, error, started_at, completed_at, expires_at, deleted_at, created_at
        FROM camera_recording_segments
        WHERE id = ? AND deleted_at IS NULL
        "#,
    )
    .bind(segment_id)
    .fetch_optional(pool)
    .await?)
}

pub async fn sum_ready_size_bytes(pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COALESCE(SUM(size_bytes), 0) FROM recording_files
        "#,
    )
    .fetch_one(pool)
    .await?)
}

pub async fn sum_pinned_ready_size_bytes(pool: &SqlitePool) -> Result<i64> {
    Ok(sqlx::query_scalar::<_, i64>(
        r#"
        SELECT COALESCE(SUM(s.size_bytes), 0)
        FROM camera_recording_segments s
        JOIN camera_recording_sessions rs ON rs.id = s.session_id
        WHERE s.status = 'ready'
          AND s.deleted_at IS NULL
          AND rs.pinned_at IS NOT NULL
        "#,
    )
    .fetch_one(pool)
    .await?)
}

pub async fn oldest_quota_candidate(pool: &SqlitePool) -> Result<Option<i64>> {
    Ok(sqlx::query_scalar(
        r#"
        SELECT id FROM camera_recording_sessions
        WHERE deleted_at IS NULL
          AND status IN ('ready', 'failed')
          AND pinned_at IS NULL
        ORDER BY created_at ASC, id ASC
        LIMIT 1
        "#,
    )
    .fetch_optional(pool)
    .await?)
}

/// Registers every possible output before any writer opens a file.
pub async fn register_paths(segment_id: i64, paths: &[String], pool: &SqlitePool) -> Result<()> {
    register_paths_inner(segment_id, paths, false, pool).await
}

/// Pending from registration until publication: cancellation or a crash cannot
/// strand a candidate beside a still-ready older head. The writer lease stops
/// cleanup from unlinking it while native work can still write.
pub async fn register_pre_roll_candidate(
    segment_id: i64,
    paths: &[String],
    pool: &SqlitePool,
) -> Result<()> {
    register_paths_inner(segment_id, paths, true, pool).await
}

async fn register_paths_inner(
    segment_id: i64,
    paths: &[String],
    pending: bool,
    pool: &SqlitePool,
) -> Result<()> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let owner: Option<i64> = sqlx::query_scalar("SELECT s.session_id FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id WHERE s.id=? AND s.deleted_at IS NULL AND r.deleted_at IS NULL AND s.status IN ('recording','ready','failed') AND r.status IN ('queued','recording','recovering','ready','failed')")
        .bind(segment_id).fetch_optional(&mut *tx).await?;
    let session_id =
        owner.ok_or_else(|| anyhow::anyhow!("Recording owner no longer permits writing"))?;
    if pending {
        let writing: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM recording_writers WHERE segment_id=? AND kind='pre_roll')",
        )
        .bind(segment_id)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(writing, "Pre-roll registration requires a live writer");
    }
    for path in paths {
        anyhow::ensure!(safe_relative_path(path), "Unsafe recording path");
        sqlx::query(
            "INSERT OR IGNORE INTO recording_files(path, session_id, segment_id, delete_pending) VALUES(?,?,?,?)",
        )
        .bind(path)
        .bind(session_id)
        .bind(segment_id)
        .bind(pending)
        .execute(&mut *tx)
        .await?;
        let owner: (i64, i64, bool) = sqlx::query_as(
            "SELECT session_id,segment_id,delete_pending FROM recording_files WHERE path=?",
        )
        .bind(path)
        .fetch_one(&mut *tx)
        .await?;
        anyhow::ensure!(
            (owner.0, owner.1) == (session_id, segment_id),
            "Recording path already belongs to another owner"
        );
        anyhow::ensure!(
            !pending || owner.2,
            "Pre-roll candidate must not reuse a published path"
        );
    }
    tx.commit().await?;
    Ok(())
}

pub fn safe_relative_path(path: &str) -> bool {
    !path.is_empty()
        && std::path::Path::new(path)
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
}

pub async fn begin_writer(segment_id: i64, kind: &str, pool: &SqlitePool) -> Result<i64> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = sqlx::query_scalar::<_, i64>("INSERT INTO recording_writers(session_id,segment_id,kind) SELECT s.session_id,s.id,? FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id WHERE s.id=? AND s.deleted_at IS NULL AND r.deleted_at IS NULL AND s.status IN ('recording','ready') RETURNING id")
        .bind(kind).bind(segment_id).fetch_optional(&mut *tx).await?;
    tx.commit().await?;
    id.ok_or_else(|| anyhow::anyhow!("Recording owner no longer permits writing"))
}

#[derive(Debug)]
pub(crate) struct DerivativeWriterBusy;

impl std::fmt::Display for DerivativeWriterBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Recording derivative is already being generated")
    }
}

impl std::error::Error for DerivativeWriterBusy {}

/// Authorize the exact published source and register outputs at the same write
/// boundary as the lease. A head swap cannot turn an old path into a new writer.
pub async fn begin_derivative_writer(
    source_path: &str,
    kind: &str,
    paths: &[String],
    pool: &SqlitePool,
) -> Result<i64> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let owner: Option<(i64, i64)> = sqlx::query_as(
        "SELECT s.id,s.session_id FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id JOIN recording_files f ON f.path=s.file_path AND f.segment_id=s.id AND f.session_id=s.session_id WHERE s.file_path=? AND s.status='ready' AND s.deleted_at IS NULL AND r.deleted_at IS NULL AND r.status IN ('recording','recovering','ready','failed') AND f.delete_pending=0",
    ).bind(source_path).fetch_optional(&mut *tx).await?;
    let (segment_id, session_id) = owner
        .ok_or_else(|| anyhow::anyhow!("Recording derivative source changed or was removed"))?;
    for path in paths {
        anyhow::ensure!(safe_relative_path(path), "Unsafe recording derivative path");
        sqlx::query(
            "INSERT OR IGNORE INTO recording_files(path,session_id,segment_id) VALUES(?,?,?)",
        )
        .bind(path)
        .bind(session_id)
        .bind(segment_id)
        .execute(&mut *tx)
        .await?;
        let valid: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM recording_files WHERE path=? AND session_id=? AND segment_id=? AND delete_pending=0)")
            .bind(path).bind(session_id).bind(segment_id).fetch_one(&mut *tx).await?;
        anyhow::ensure!(
            valid,
            "Recording derivative path belongs to a removed or different owner"
        );
    }
    let writer: Option<i64> = sqlx::query_scalar(
        "INSERT INTO recording_writers(session_id,segment_id,kind) VALUES(?,?,?) ON CONFLICT(segment_id,kind) DO NOTHING RETURNING id",
    )
    .bind(session_id)
    .bind(segment_id)
    .bind(kind)
    .fetch_optional(&mut *tx)
    .await?;
    let writer = writer.ok_or(DerivativeWriterBusy)?;
    tx.commit().await?;
    Ok(writer)
}

pub async fn begin_reader(
    camera_id: i64,
    session_id: i64,
    segment_id: i64,
    source_path: &str,
    pool: &SqlitePool,
) -> Result<Option<i64>> {
    anyhow::ensure!(
        safe_relative_path(source_path),
        "Unsafe recording source path"
    );
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    let id = sqlx::query_scalar(
        "INSERT INTO recording_readers(path) \
         SELECT f.path FROM camera_recording_segments s \
         JOIN camera_recording_sessions r ON r.id=s.session_id AND r.camera_id=s.camera_id \
         JOIN recording_files f ON f.path=s.file_path AND f.segment_id=s.id AND f.session_id=r.id \
         WHERE s.id=? AND s.session_id=? AND s.camera_id=? AND f.path=? AND f.delete_pending=0 \
           AND s.status='ready' AND s.deleted_at IS NULL AND r.deleted_at IS NULL \
         RETURNING id",
    )
    .bind(segment_id)
    .bind(session_id)
    .bind(camera_id)
    .bind(source_path)
    .fetch_optional(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(id)
}

pub async fn finish_reader(id: i64, pool: &SqlitePool) -> Result<()> {
    sqlx::query("DELETE FROM recording_readers WHERE id=?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

#[derive(sqlx::FromRow)]
pub(crate) struct ArchiveBatchPart {
    pub(crate) segment_id: i64,
    pub(crate) segment_index: i64,
    pub(crate) path: Option<String>,
}

pub(crate) async fn begin_session_reader(
    camera_id: i64,
    session_id: i64,
    pool: &SqlitePool,
) -> Result<Option<(i64, Vec<ArchiveBatchPart>)>> {
    let mut tx = pool.begin_with("BEGIN IMMEDIATE").await?;
    // The catalog paths and lease must agree at the same write boundary.
    // Missing ownership still counts as a missing part in the batch result.
    let parts: Vec<ArchiveBatchPart> = sqlx::query_as(
        "SELECT s.id AS segment_id, s.segment_index, f.path
         FROM camera_recording_sessions r
         JOIN camera_recording_segments s ON s.session_id=r.id AND s.camera_id=r.camera_id
         LEFT JOIN recording_files f ON f.path=s.file_path AND f.segment_id=s.id
              AND f.session_id=r.id AND f.delete_pending=0
         WHERE r.id=? AND r.camera_id=? AND r.deleted_at IS NULL
           AND s.status='ready' AND s.deleted_at IS NULL AND s.file_path IS NOT NULL
         ORDER BY s.segment_index",
    )
    .bind(session_id)
    .bind(camera_id)
    .fetch_all(&mut *tx)
    .await?;
    if parts.iter().all(|part| part.path.is_none()) {
        tx.rollback().await?;
        return Ok(None);
    }
    let id = sqlx::query_scalar(
        "INSERT INTO recording_session_readers(session_id) VALUES (?) RETURNING id",
    )
    .bind(session_id)
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(Some((id, parts)))
}

pub(crate) async fn finish_session_reader(id: i64, pool: &SqlitePool) -> Result<()> {
    sqlx::query("DELETE FROM recording_session_readers WHERE id=?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn finish_writer(id: i64, pool: &SqlitePool) -> Result<()> {
    sqlx::query("DELETE FROM recording_writers WHERE id=?")
        .bind(id)
        .execute(pool)
        .await?;
    Ok(())
}

pub async fn pending_file_count(pool: &SqlitePool) -> Result<i64> {
    Ok(
        sqlx::query_scalar("SELECT COUNT(*) FROM recording_files WHERE delete_pending=1")
            .fetch_one(pool)
            .await?,
    )
}
