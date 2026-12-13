use crate::bot::utils::md;
use crate::db;
use crate::db::camera_recording_segments::ArchiveBatchPart;
use crate::models::{AppConfig, NotificationData};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, Utc};
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, ImageFormat, ImageReader, Limits};
use log::{debug, error, info, warn};
use std::collections::{HashMap, HashSet};
use std::io::{Cursor, ErrorKind};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration as StdDuration;
use teloxide::Bot;
use tokio::sync::{mpsc, Semaphore};
use tokio::task::{JoinError, JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

tokio::task_local! {
    static FILE_WRITER: WriterLease;
}

#[derive(Clone)]
pub(crate) struct WriterLease(Arc<FileLeaseInner>);

#[derive(Clone)]
pub(crate) struct ArchiveReadLease {
    _lease: Arc<FileLeaseInner>,
}

pub(crate) struct ArchiveReadBatch {
    session_id: i64,
    parts: Vec<ArchiveBatchPart>,
    lease: ArchiveReadLease,
}

#[derive(Clone, Copy)]
enum FileLeaseId {
    Writer(i64),
    Reader(i64),
    SessionReader(i64),
}

impl FileLeaseId {
    fn value(self) -> i64 {
        match self {
            Self::Writer(id) | Self::Reader(id) | Self::SessionReader(id) => id,
        }
    }

    async fn release(self, pool: &sqlx::SqlitePool) -> Result<()> {
        match self {
            Self::Writer(id) => db::camera_recording_segments::finish_writer(id, pool).await,
            Self::Reader(id) => db::camera_recording_segments::finish_reader(id, pool).await,
            Self::SessionReader(id) => {
                db::camera_recording_segments::finish_session_reader(id, pool).await
            }
        }
    }
}

struct FileLeaseInner {
    id: FileLeaseId,
    pool: sqlx::SqlitePool,
    runtime: tokio::runtime::Handle,
    released: std::sync::atomic::AtomicBool,
    _permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

static ACTIVE_FILE_LEASES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

pub(crate) fn active_file_leases() -> usize {
    ACTIVE_FILE_LEASES.load(std::sync::atomic::Ordering::Acquire)
}

static WRITER_CAPACITY: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
static READER_CAPACITY: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
const MAX_MANUAL_ARCHIVES: usize = 8;

enum FileLeaseAuthorization {
    Segment {
        segment: i64,
        kind: String,
    },
    Derivative {
        source_path: String,
        kind: String,
        paths: Vec<String>,
    },
    ArchiveRead {
        camera: i64,
        session: i64,
        segment: i64,
        source_path: String,
    },
    ArchiveBatch {
        camera: i64,
        session: i64,
    },
}

impl WriterLease {
    async fn begin(segment: i64, kind: &str, pool: &sqlx::SqlitePool) -> Result<Self> {
        Self::begin_authorized(
            FileLeaseAuthorization::Segment {
                segment,
                kind: kind.to_owned(),
            },
            pool,
        )
        .await
    }

    async fn begin_derivative(
        source_path: &str,
        kind: &str,
        pool: &sqlx::SqlitePool,
    ) -> Result<Self> {
        Self::begin_authorized(
            FileLeaseAuthorization::Derivative {
                source_path: source_path.to_owned(),
                kind: kind.to_owned(),
                paths: owned_recording_paths(source_path),
            },
            pool,
        )
        .await
    }

    async fn begin_authorized(
        owner: FileLeaseAuthorization,
        pool: &sqlx::SqlitePool,
    ) -> Result<Self> {
        let (lease, _) = FileLeaseInner::begin_authorized(owner, pool)
            .await?
            .context("Recording owner no longer permits writing")?;
        Ok(Self(lease))
    }

    async fn finish(&self) -> Result<()> {
        self.0.id.release(&self.0.pool).await?;
        self.0
            .released
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }
}

impl ArchiveReadLease {
    pub(crate) async fn begin(
        pool: &sqlx::SqlitePool,
        camera: i64,
        session: i64,
        segment: i64,
        source_path: &str,
    ) -> Result<Option<Self>> {
        let lease = FileLeaseInner::begin_authorized(
            FileLeaseAuthorization::ArchiveRead {
                camera,
                session,
                segment,
                source_path: source_path.to_owned(),
            },
            pool,
        )
        .await?;
        Ok(lease.map(|(lease, _)| Self { _lease: lease }))
    }
}

impl ArchiveReadBatch {
    pub(crate) async fn begin(
        pool: &sqlx::SqlitePool,
        camera_id: i64,
        session_id: i64,
    ) -> Result<Option<Self>> {
        let batch = FileLeaseInner::begin_authorized(
            FileLeaseAuthorization::ArchiveBatch {
                camera: camera_id,
                session: session_id,
            },
            pool,
        )
        .await?;
        Ok(batch.map(|(lease, parts)| Self {
            session_id,
            parts,
            lease: ArchiveReadLease { _lease: lease },
        }))
    }

    pub(crate) fn parts(&self) -> &[ArchiveBatchPart] {
        &self.parts
    }

    pub(crate) async fn open_part(
        &self,
        config: &AppConfig,
        index: usize,
    ) -> Option<(crate::core::cameras::VideoSource, &str)> {
        let part = self.parts.get(index)?;
        let relative = part.path.as_deref()?;
        match recording_file_info(config, relative).await {
            Ok((path, _)) => Some((
                crate::core::cameras::VideoSource::Archive {
                    path,
                    _lease: self.lease.clone(),
                },
                relative,
            )),
            Err(error) => {
                warn!("Archive part unavailable during batch: session={}, segment={}, path={}, error={error:#}",
                    self.session_id, part.segment_id, relative);
                None
            }
        }
    }
}

impl FileLeaseInner {
    async fn begin_authorized(
        owner: FileLeaseAuthorization,
        pool: &sqlx::SqlitePool,
    ) -> Result<Option<(Arc<Self>, Vec<ArchiveBatchPart>)>> {
        let capacity = match &owner {
            FileLeaseAuthorization::ArchiveRead { .. }
            | FileLeaseAuthorization::ArchiveBatch { .. } => &READER_CAPACITY,
            _ => &WRITER_CAPACITY,
        };
        let permit = capacity
            .get_or_init(|| Arc::new(Semaphore::new(64)))
            .clone()
            .try_acquire_owned()
            .context("Recording file lease capacity exhausted")?;
        let pool = pool.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Cancellation during SQLite INSERT must not lose the generated lease ID.
        crate::core::cameras::spawn_media_task(async move {
            let outcome = async {
                let (id, parts) = match owner {
                    FileLeaseAuthorization::Segment { segment, kind } => (
                        FileLeaseId::Writer(
                            db::camera_recording_segments::begin_writer(segment, &kind, &pool)
                                .await?,
                        ),
                        Vec::new(),
                    ),
                    FileLeaseAuthorization::Derivative {
                        source_path,
                        kind,
                        paths,
                    } => (
                        FileLeaseId::Writer(
                            db::camera_recording_segments::begin_derivative_writer(
                                &source_path,
                                &kind,
                                &paths,
                                &pool,
                            )
                            .await?,
                        ),
                        Vec::new(),
                    ),
                    FileLeaseAuthorization::ArchiveRead {
                        camera,
                        session,
                        segment,
                        source_path,
                    } => {
                        let Some(id) = db::camera_recording_segments::begin_reader(
                            camera,
                            session,
                            segment,
                            &source_path,
                            &pool,
                        )
                        .await?
                        else {
                            return Ok(None);
                        };
                        (FileLeaseId::Reader(id), Vec::new())
                    }
                    FileLeaseAuthorization::ArchiveBatch { camera, session } => {
                        let Some((id, parts)) =
                            db::camera_recording_segments::begin_session_reader(
                                camera, session, &pool,
                            )
                            .await?
                        else {
                            return Ok(None);
                        };
                        (FileLeaseId::SessionReader(id), parts)
                    }
                };
                ACTIVE_FILE_LEASES.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
                Ok(Some((
                    Arc::new(Self {
                        id,
                        pool,
                        runtime: tokio::runtime::Handle::current(),
                        released: std::sync::atomic::AtomicBool::new(false),
                        _permit: Some(permit),
                    }),
                    parts,
                )))
            }
            .await;
            let _ = tx.send(outcome);
        })?;
        rx.await
            .context("Recording file lease registration interrupted")?
    }
}

impl Drop for FileLeaseInner {
    fn drop(&mut self) {
        struct DecrementLease;
        impl Drop for DecrementLease {
            fn drop(&mut self) {
                ACTIVE_FILE_LEASES.fetch_sub(1, std::sync::atomic::Ordering::AcqRel);
            }
        }
        let _decrement = DecrementLease;
        if self.released.load(std::sync::atomic::Ordering::Acquire) {
            return;
        }
        let pool = self.pool.clone();
        let id = self.id;
        let permit = self._permit.take();
        // The last lease can be dropped by the native thread. The runtime stays
        // alive until this tracked database release completes at shutdown.
        crate::core::cameras::track_media_task(self.runtime.spawn(async move {
            let _permit = permit;
            let release = async {
                let mut reported = false;
                loop {
                    match retry_recording_write("release file lease", id.value(), || {
                        id.release(&pool)
                    })
                    .await
                    {
                        Err(error) if is_recording_storage_error(&error) => {
                            if !reported {
                                warn!(
                                    "Recording file lease {} awaits database recovery: {error}",
                                    id.value()
                                );
                                reported = true;
                            }
                            tokio::time::sleep(StdDuration::from_secs(2)).await;
                        }
                        result => return result,
                    }
                }
            };
            let result = tokio::select! {
                result = release => result,
                _ = crate::core::cameras::native_shutdown_token().cancelled() => {
                    tokio::time::timeout(StdDuration::from_secs(1), id.release(&pool))
                        .await
                        .context("Shutdown interrupted recording file lease release")
                        .and_then(|result| result)
                }
            };
            if let Err(error) = result {
                error!(
                    "Recording file lease release failed; recovery will retry: {}",
                    error
                );
            }
        }));
    }
}

pub(crate) fn current_writer_lease() -> Option<WriterLease> {
    FILE_WRITER.try_with(Clone::clone).ok()
}

fn is_transient_recording_db_error(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::PoolTimedOut) => true,
        Some(sqlx::Error::Database(error)) => error
            .code()
            .and_then(|code| code.parse::<u32>().ok())
            // SQLite extended result codes carry the BUSY/LOCKED primary code.
            .is_some_and(|code| matches!(code & 0xff, 5 | 6)),
        Some(sqlx::Error::Io(error)) => matches!(
            error.kind(),
            ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut
        ),
        _ => false,
    }
}

fn is_recording_storage_error(error: &anyhow::Error) -> bool {
    match error.downcast_ref::<sqlx::Error>() {
        Some(sqlx::Error::Database(error)) => error
            .code()
            .and_then(|code| code.parse::<u32>().ok())
            // SQLITE_IOERR and SQLITE_FULL can clear after storage recovers.
            .is_some_and(|code| matches!(code & 0xff, 10 | 13)),
        _ => false,
    }
}

/// Retry solely the database step for an existing owner. Worker permits and
/// writer leases bound the number of retries in flight; the service's shutdown
/// deadline bounds how long they can keep the process alive.
async fn retry_recording_write<T, F>(
    operation: &str,
    id: i64,
    mut write: impl FnMut() -> F,
) -> Result<T>
where
    F: std::future::Future<Output = Result<T>>,
{
    let mut delay = StdDuration::from_millis(100);
    loop {
        match write().await {
            Err(error) if is_transient_recording_db_error(&error) => {
                if delay == StdDuration::from_millis(100) {
                    warn!("Recording database temporarily unavailable: operation={operation}, id={id}, error={error}; retrying");
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(StdDuration::from_secs(2));
            }
            result => return result,
        }
    }
}

const RECORDING_SHUTDOWN_TIMEOUT: StdDuration = StdDuration::from_secs(20);
const TELEGRAM_THUMBNAIL_MAX_BYTES: usize = 200_000;
const TELEGRAM_THUMBNAIL_MAX_SIDE: u32 = 320;
const RECORDING_DERIVATIVE_FAILURE_BACKOFF_S: i64 = 300;
const RECORDING_DERIVATIVE_FAILURE_RETENTION_S: i64 = 3600;
const TMP_RECORDING_MAX_AGE: StdDuration = StdDuration::from_secs(30 * 60);

static RECORDING_DERIVATIVE_JOBS: std::sync::OnceLock<std::sync::Mutex<HashSet<String>>> =
    std::sync::OnceLock::new();
static RECORDING_DERIVATIVE_FAILURES: std::sync::OnceLock<
    std::sync::Mutex<HashMap<String, chrono::DateTime<Utc>>>,
> = std::sync::OnceLock::new();

#[derive(Debug, Clone)]
pub struct RecordingJob {
    pub session_id: i64,
    pub camera_id: i64,
}

#[derive(Default)]
pub(crate) struct RecordingRecovery {
    pending: dashmap::DashMap<RecordingRepairKey, Arc<tokio::sync::Mutex<PendingSessionRepair>>>,
    startup_cursor: tokio::sync::Mutex<i64>,
    manual_capacity: std::sync::OnceLock<Arc<Semaphore>>,
    #[cfg(test)]
    faults: RecoveryFaults,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RecordingRepairKey {
    automatic_camera: Option<i64>,
    session_id: i64,
}

struct PendingSessionRepair {
    message: String,
    publication: Option<CapturePublication>,
    manual: Option<ManualArchiveRepair>,
}

struct ManualArchiveRepair {
    segment_to_finish: Option<(i64, String, i64)>,
    _permit: tokio::sync::OwnedSemaphorePermit,
}

#[cfg(test)]
#[derive(Default)]
struct RecoveryFaults {
    publish: InjectedStorageFault,
    publish_reply: InjectedStorageFault,
    repair: InjectedStorageFault,
    manual_finish_reply: InjectedStorageFault,
    release: InjectedStorageFault,
    capture_fixture: std::sync::Mutex<Option<PathBuf>>,
    skip_derivative_prebuild: bool,
}

#[cfg(test)]
#[derive(Default)]
struct InjectedStorageFault(std::sync::atomic::AtomicU32);

#[cfg(test)]
impl InjectedStorageFault {
    fn check(&self) -> Result<()> {
        let code = self.0.load(std::sync::atomic::Ordering::SeqCst);
        if code != 0 {
            return Err(sqlx::Error::Database(Box::new(InjectedStorageError(code))).into());
        }
        Ok(())
    }

    fn set(&self, code: u32) {
        self.0.store(code, std::sync::atomic::Ordering::SeqCst);
    }
}

#[cfg(test)]
#[derive(Debug)]
struct InjectedStorageError(u32);

#[cfg(test)]
impl std::fmt::Display for InjectedStorageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "Injected SQLite storage error {}", self.0)
    }
}

#[cfg(test)]
impl std::error::Error for InjectedStorageError {}

#[cfg(test)]
impl sqlx::error::DatabaseError for InjectedStorageError {
    fn message(&self) -> &str {
        "Injected SQLite storage error"
    }

    fn code(&self) -> Option<std::borrow::Cow<'_, str>> {
        Some(self.0.to_string().into())
    }

    fn as_error(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn as_error_mut(&mut self) -> &mut (dyn std::error::Error + Send + Sync + 'static) {
        self
    }

    fn into_error(self: Box<Self>) -> Box<dyn std::error::Error + Send + Sync + 'static> {
        self
    }

    fn kind(&self) -> sqlx::error::ErrorKind {
        sqlx::error::ErrorKind::Other
    }
}

impl RecordingRecovery {
    fn defer(
        &self,
        job: RecordingJob,
        error: &anyhow::Error,
        publication: Option<CapturePublication>,
    ) {
        self.register_repair(
            RecordingRepairKey {
                automatic_camera: Some(job.camera_id),
                session_id: job.session_id,
            },
            error,
            publication,
            None,
        );
    }

    fn defer_manual(
        &self,
        session_id: i64,
        error: &anyhow::Error,
        publication: Option<CapturePublication>,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) -> bool {
        let manual = ManualArchiveRepair {
            segment_to_finish: publication.as_ref().map(|publication| {
                (
                    publication.segment_id,
                    publication.path.clone(),
                    publication.size,
                )
            }),
            _permit: permit,
        };
        self.register_repair(
            RecordingRepairKey {
                automatic_camera: None,
                session_id,
            },
            error,
            publication,
            Some(manual),
        )
    }

    fn register_repair(
        &self,
        key: RecordingRepairKey,
        error: &anyhow::Error,
        publication: Option<CapturePublication>,
        manual: Option<ManualArchiveRepair>,
    ) -> bool {
        self.pending
            .entry(key)
            .or_try_insert_with(|| {
                if crate::core::cameras::native_shutdown_token().is_cancelled() {
                    return Err(());
                }
                let message = crate::core::cameras::sanitize_camera_error(error);
                warn!(
                    "Camera recording session {} interrupted: {message}; recovery queued",
                    key.session_id
                );
                Ok(Arc::new(tokio::sync::Mutex::new(PendingSessionRepair {
                    message,
                    publication,
                    manual,
                })))
            })
            .is_ok()
    }

    pub(crate) fn clear_on_shutdown(&self) {
        // The native shutdown gate is closed before this runs. Drop each
        // recovery's memory-only lease and leave its catalog for startup repair.
        self.pending.clear();
    }

    pub(crate) async fn repair_before_trigger(
        &self,
        config: &AppConfig,
        camera_id: i64,
    ) -> Result<()> {
        let repairs: Vec<_> = self
            .pending
            .iter()
            .filter(|entry| entry.key().automatic_camera == Some(camera_id))
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();
        for (key, pending) in repairs {
            ensure!(
                self.try_repair(config, key, pending).await?,
                "Camera recording session {} is still waiting for its file writer",
                key.session_id
            );
        }
        Ok(())
    }

    pub(crate) async fn retry_pending(&self, config: &AppConfig) {
        let repairs: Vec<_> = self
            .pending
            .iter()
            .map(|entry| (*entry.key(), entry.value().clone()))
            .collect();
        for (key, pending) in repairs {
            if let Err(error) = self.try_repair(config, key, pending).await {
                warn!(
                    "Camera recording session {} recovery deferred: {error}",
                    key.session_id
                );
            }
        }
    }

    pub(crate) async fn retry_startup_recovery(&self, config: &AppConfig) -> Result<()> {
        let mut cursor = self.startup_cursor.lock().await;
        let next = match recover_interrupted_archive_batch(config, *cursor).await? {
            None if *cursor != 0 => recover_interrupted_archive_batch(config, 0).await?,
            next => next,
        };
        *cursor = next.unwrap_or_default();
        Ok(())
    }

    async fn try_repair(
        &self,
        config: &AppConfig,
        key: RecordingRepairKey,
        pending: Arc<tokio::sync::Mutex<PendingSessionRepair>>,
    ) -> Result<bool> {
        let mut guard = pending.lock().await;
        let repair = &mut *guard;
        if !self
            .pending
            .get(&key)
            .is_some_and(|entry| Arc::ptr_eq(entry.value(), &pending))
        {
            return Ok(true);
        }
        if let Some(publication) = &mut repair.publication {
            if !publication.settled {
                match publication.publish(config).await {
                    Ok(()) => {}
                    Err(error)
                        if error.is::<db::camera_recording_segments::PublicationRejected>() =>
                    {
                        // The file catalog has already decided whether the
                        // stale publication can be removed or is already ready.
                        warn!(
                            "Recording publication for session {} rejected: {error}",
                            key.session_id
                        );
                        if let Some(manual) = &mut repair.manual {
                            manual.segment_to_finish = None;
                        }
                    }
                    Err(error) => return Err(error),
                }
                publication.settled = true;
            }
            publication.release(config).await?;
            repair.publication = None;
        }
        if let Some(manual) = &mut repair.manual {
            if let Some((segment_id, path, size)) = &manual.segment_to_finish {
                if finish_manual_publication(config, key.session_id, *segment_id, path, *size)
                    .await?
                {
                    self.pending.remove(&key);
                    return Ok(true);
                }
                warn!(
                    "Manual recording session {} could not be finalized",
                    key.session_id
                );
                manual.segment_to_finish = None;
            }
        }
        if fail_abandoned_recording(config, key.session_id, &repair.message).await? {
            self.pending.remove(&key);
            return Ok(true);
        }
        Ok(false)
    }
}

pub fn spawn_recording_worker(
    mut rx: mpsc::Receiver<RecordingJob>,
    bot: Bot,
    config: Arc<AppConfig>,
    cancel_token: CancellationToken,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        crate::core::cameras::configure_recording_pool(config.camera_recording_max_parallel_jobs);
        let semaphore = Arc::new(Semaphore::new(config.camera_recording_max_parallel_jobs));
        let mut active_jobs = JoinSet::new();
        info!(
            "Core: Camera recording worker started, parallel jobs={}",
            config.camera_recording_max_parallel_jobs
        );

        let mut accepting_jobs = true;
        loop {
            tokio::select! {
                job = rx.recv(), if accepting_jobs => {
                    match job {
                        Some(job) => {
                            let semaphore = semaphore.clone();
                            let config = config.clone();
                            let bot = bot.clone();
                            let permit = tokio::select! {
                                permit = semaphore.acquire_owned() => {
                                    match permit {
                                        Ok(permit) => permit,
                                        Err(error) => {
                                            error!("Camera recording semaphore closed: {}", error);
                                            continue;
                                        }
                                    }
                                }
                                _ = cancel_token.cancelled() => {
                                    info!("Core: Camera recording worker stopping");
                                    break;
                                }
                            };

                            active_jobs.spawn(async move {
                                let _permit = permit;
                                if let Err(error) = process_recording_job(bot, config, job).await {
                                    error!("Camera recording job failed: {}", error);
                                }
                            });
                        }
                        None => accepting_jobs = false,
                    }
                }
                result = active_jobs.join_next(), if !active_jobs.is_empty() => {
                    if let Some(result) = result {
                        log_recording_task_result(result);
                    }
                }
                _ = cancel_token.cancelled() => {
                    info!("Core: Camera recording worker stopping");
                    break;
                }
                else => {
                    if !accepting_jobs && active_jobs.is_empty() {
                        break;
                    }
                }
            }
        }

        wait_for_recording_jobs(&mut active_jobs).await;
        info!("Core: Camera recording worker stopped");
    })
}

pub(crate) async fn initialize_recording_storage(config: &Arc<AppConfig>) -> Result<()> {
    prepare_recording_storage(Path::new(&config.camera_recording_storage_root)).await?;
    recover_stale_recordings(config).await
}

async fn reconcile_recording_catalog(config: &AppConfig) -> Result<()> {
    let legacy: Vec<(i64, String)> = sqlx::query_as("SELECT s.id,s.file_path FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id WHERE s.file_path IS NOT NULL AND s.deleted_at IS NULL AND r.deleted_at IS NULL AND r.status<>'recovering'")
        .fetch_all(&config.db).await?;
    for (segment, path) in legacy {
        if let Err(error) = register_recording_paths(segment, &path, &config.db).await {
            warn!("Cannot reconcile recording segment {segment} ownership: {error:#}");
        }
    }
    // The migration cannot stat legacy previews and compressed sidecars. Reconcile
    // their sizes before quota sees the catalog, in finite database batches.
    let mut cursor = String::new();
    loop {
        let paths: Vec<String> = sqlx::query_scalar(
            "SELECT path FROM recording_files WHERE path>? ORDER BY path LIMIT 256",
        )
        .bind(&cursor)
        .fetch_all(&config.db)
        .await?;
        if paths.is_empty() {
            break;
        }
        for path in paths {
            if db::camera_recording_segments::safe_relative_path(&path) {
                let size = match tokio::fs::symlink_metadata(
                    Path::new(&config.camera_recording_storage_root).join(&path),
                )
                .await
                {
                    Ok(metadata) => Some(i64::try_from(metadata.len()).unwrap_or(i64::MAX)),
                    Err(error) if error.kind() == ErrorKind::NotFound => Some(0),
                    Err(error) => {
                        warn!("Cannot account recording file {}: {}", path, error);
                        None
                    }
                };
                if let Some(size) = size {
                    if let Err(error) =
                        sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=?")
                            .bind(size)
                            .bind(&path)
                            .execute(&config.db)
                            .await
                    {
                        warn!("Cannot update recording size for {path}: {error}");
                    }
                }
            }
            cursor = path;
        }
    }
    Ok(())
}

async fn prepare_recording_storage(root: &Path) -> Result<PathBuf> {
    use tokio::io::AsyncWriteExt;
    let absolute = if root.is_absolute() {
        root.to_owned()
    } else {
        std::env::current_dir()?.join(root)
    };
    info!(
        "Camera recording storage resolved to {}",
        absolute.display()
    );
    tokio::fs::create_dir_all(&absolute)
        .await
        .with_context(|| format!("Cannot create recording archive {}", absolute.display()))?;
    let probe = absolute.join(format!(
        ".storage-probe-{}-{}",
        std::process::id(),
        Utc::now().timestamp_nanos_opt().unwrap_or_default()
    ));
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .await
        .with_context(|| format!("Recording archive is not writable: {}", absolute.display()))?;
    let result = async {
        file.write_all(b"storage probe").await?;
        file.sync_all().await
    }
    .await;
    drop(file);
    let cleanup = tokio::fs::remove_file(&probe).await;
    result.context("Recording archive write check failed")?;
    cleanup.context("Recording archive delete check failed")?;
    Ok(absolute)
}

async fn wait_for_recording_jobs(active_jobs: &mut JoinSet<()>) {
    if active_jobs.is_empty() {
        return;
    }

    let timeout = tokio::time::sleep(RECORDING_SHUTDOWN_TIMEOUT);
    tokio::pin!(timeout);

    loop {
        tokio::select! {
            result = active_jobs.join_next(), if !active_jobs.is_empty() => {
                if let Some(result) = result {
                    log_recording_task_result(result);
                }

                if active_jobs.is_empty() {
                    return;
                }
            }
            _ = &mut timeout => {
                warn!(
                    "Camera recording worker still has {} active job(s) after {:?}; aborting them before database shutdown",
                    active_jobs.len(),
                    RECORDING_SHUTDOWN_TIMEOUT
                );
                active_jobs.abort_all();

                while let Some(result) = active_jobs.join_next().await {
                    log_recording_task_result(result);
                }
                return;
            }
        }
    }
}

fn log_recording_task_result(result: Result<(), JoinError>) {
    if let Err(error) = result {
        if error.is_cancelled() {
            warn!("Camera recording job was aborted during shutdown");
        } else {
            error!("Camera recording task join failed: {}", error);
        }
    }
}

async fn process_recording_job(bot: Bot, config: Arc<AppConfig>, job: RecordingJob) -> Result<()> {
    let mut pre_roll_task = None;
    let result = run_recording_job(bot, config.clone(), job.session_id, &mut pre_roll_task).await;
    result
        .and(finish_pre_roll_task(pre_roll_task).await)
        .inspect_err(|error| config.camera_recording_recovery.defer(job, error, None))
}

#[cfg(test)]
async fn repair_recording_session(
    session_id: i64,
    message: &str,
    pool: &sqlx::SqlitePool,
) -> Result<()> {
    loop {
        let terminal = retry_recording_write("recover session", session_id, || {
            db::camera_recording_sessions::fail_abandoned_session(session_id, message, pool)
        })
        .await?;
        if terminal {
            return Ok(());
        }
        // The last pre-roll/native file owner may still be releasing its lease.
        tokio::time::sleep(StdDuration::from_millis(100)).await;
    }
}

async fn run_recording_job(
    bot: Bot,
    config: Arc<AppConfig>,
    session_id: i64,
    pre_roll_task: &mut Option<PreRollTask>,
) -> Result<()> {
    let Some(session) = db::camera_recording_sessions::get_session(session_id, &config.db).await?
    else {
        return Ok(());
    };

    if session.status != "queued" && session.status != "recording" {
        return Ok(());
    }

    if !db::camera_recording_sessions::mark_recording(session.id, &config.db).await? {
        db::camera_recording_sessions::mark_ready_if_due(session.id, Utc::now(), &config.db)
            .await?;
        return Ok(());
    }

    let rule_id = session.rule_id.context("recording rule not found")?;
    let rule = db::camera_recording_rules::get_rule(rule_id, &config.db)
        .await?
        .context("recording rule not found")?;
    let camera = db::cameras::get_camera(session.camera_id, &config.db)
        .await?
        .context("camera not found")?;

    info!(
        "Camera recording session {} started: camera={} {}, rule={}, trigger={}",
        session.id, camera.id, camera.name, rule.id, session.trigger_summary
    );
    *pre_roll_task = Some(spawn_pre_roll_attachment(
        config.clone(),
        camera.clone(),
        session.id,
    )?);
    // Part zero is reserved for a head requested by any participating rule,
    // including one that joins after live recording has already begun.
    let mut segment_index = next_segment_index(session.id, &config).await?;

    loop {
        let Some(current) =
            db::camera_recording_sessions::get_session(session.id, &config.db).await?
        else {
            finish_pre_roll_task(pre_roll_task.take()).await?;
            return Ok(());
        };

        if current.status != "recording" {
            finish_pre_roll_task(pre_roll_task.take()).await?;
            return Ok(());
        }

        if pre_roll_task.as_ref().is_some_and(PreRollTask::is_finished) {
            finish_pre_roll_task(pre_roll_task.take()).await?;
        }

        let now = Utc::now();
        if current.stop_requested || current.stop_after_at <= now {
            // The transaction also checks that the newest pre-roll request
            // has completed an attempt and no native writer remains active.
            if db::camera_recording_sessions::mark_ready_if_due(session.id, Utc::now(), &config.db)
                .await?
            {
                break;
            }
            tokio::time::sleep(StdDuration::from_millis(100)).await;
            continue;
        }

        let segment_duration = current
            .stop_after_at
            .signed_duration_since(now)
            .num_seconds()
            .min(rule.max_segment_seconds)
            .max(1)
            .try_into()
            .unwrap_or(u32::MAX);
        let Some(segment_id) = db::camera_recording_segments::create_live_segment(
            session.id,
            session.camera_id,
            segment_index,
            i64::from(segment_duration),
            &config.db,
        )
        .await?
        else {
            continue;
        };

        info!(
            "Camera recording segment {} started: session={}, camera={} {}, index={}, duration={}s",
            segment_id, session.id, camera.id, camera.name, segment_index, segment_duration
        );
        match capture_and_store_segment(
            &config,
            &camera,
            segment_id,
            session.id,
            segment_index,
            segment_duration,
        )
        .await
        {
            Ok((relative_path, size_bytes)) => {
                spawn_recording_derivatives(config.clone(), relative_path.clone());
                let _ =
                    db::camera_health::mark_recording_ok(session.camera_id, size_bytes, &config.db)
                        .await;
                info!(
                    "Camera recording segment {} ready: session={}, camera={} {}, size={} bytes",
                    segment_id, session.id, camera.id, camera.name, size_bytes
                );
            }
            Err(error) => {
                let message = crate::core::cameras::sanitize_camera_error(&error);
                error!(
                    "Camera recording segment {} failed: session={}, camera={} {}, duration={}s, error={}",
                    segment_id,
                    session.id,
                    camera.id,
                    camera.name,
                    segment_duration,
                    message
                );
                let _ = db::camera_health::mark_error_kind(
                    session.camera_id,
                    db::camera_health::CameraHealthOperation::Recording,
                    &message,
                    &config.db,
                )
                .await;
                return Err(error);
            }
        }

        segment_index += 1;
    }

    finish_pre_roll_task(pre_roll_task.take()).await?;
    if let Err(error) = send_ready_notification(bot, config, session.id).await {
        warn!(
            "Completed recording {} notification unavailable: {error:#}",
            session.id
        );
    }

    Ok(())
}

struct PreRollTask {
    done: Arc<std::sync::atomic::AtomicBool>,
    completion: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    cancel: CancellationToken,
}
impl PreRollTask {
    fn is_finished(&self) -> bool {
        self.done.load(std::sync::atomic::Ordering::Acquire)
    }
}
impl Drop for PreRollTask {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

fn spawn_pre_roll_attachment(
    config: Arc<AppConfig>,
    camera: db::cameras::Camera,
    session_id: i64,
) -> Result<PreRollTask> {
    let recording_start_at = Utc::now();
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let task_done = done.clone();
    let cancel = CancellationToken::new();
    let task_cancel = cancel.clone();
    let (tx, completion) = tokio::sync::oneshot::channel();
    crate::core::cameras::spawn_media_task(async move {
        let work = async {
            loop {
                let Some(session) =
                    db::camera_recording_sessions::get_session(session_id, &config.db).await?
                else {
                    return Ok(());
                };
                if session.status != "recording" {
                    return Ok(());
                }
                if requested_pre_roll_seconds(&session) > session.pre_roll_attempted_seconds {
                    if let Err(error) =
                        attach_pre_roll_segment(&config, &camera, &session, recording_start_at)
                            .await
                    {
                        let message = crate::core::cameras::sanitize_camera_error(&error);
                        warn!(
                            "Pre-roll attempt failed: session={}, requested={}s, error={}",
                            session_id, session.pre_roll_seconds, message
                        );
                        db::camera_recording_sessions::mark_pre_roll_failure(
                            session_id,
                            requested_pre_roll_seconds(&session),
                            &message,
                            &config.db,
                        )
                        .await?;
                    }
                    // Re-read immediately once an attempt finishes: a merge may
                    // have increased the request while its native mux was busy.
                    continue;
                }
                // Keep watching during the live capture. A missing historical
                // interval is attempted once per larger request, never retried
                // on every poll.
                tokio::time::sleep(StdDuration::from_millis(100)).await;
            }
        };
        let result = tokio::select! {
            biased;
            _ = task_cancel.cancelled() => Ok(()),
            result = work => result,
        };
        task_done.store(true, std::sync::atomic::Ordering::Release);
        let _ = tx.send(result);
    })?;
    Ok(PreRollTask {
        done,
        completion: Some(completion),
        cancel,
    })
}

async fn finish_pre_roll_task(task: Option<PreRollTask>) -> Result<()> {
    if let Some(mut task) = task {
        task.cancel.cancel();
        task.completion
            .take()
            .unwrap()
            .await
            .context("Pre-roll coordinator stopped before completion")??;
    }
    Ok(())
}

async fn capture_and_store_segment(
    config: &Arc<AppConfig>,
    camera: &db::cameras::Camera,
    segment_id: i64,
    session_id: i64,
    segment_index: i64,
    segment_duration: u32,
) -> Result<(String, i64)> {
    let relative_path = segment_relative_path(camera.id, session_id, segment_index);
    register_recording_paths(segment_id, &relative_path, &config.db).await?;
    let writer = WriterLease::begin(segment_id, "capture", &config.db).await?;
    let captured_size_bytes = FILE_WRITER
        .scope(writer.clone(), async {
            let final_path = Path::new(&config.camera_recording_storage_root).join(&relative_path);
            let tmp_path = tmp_segment_path(&final_path);

            if let Some(parent) = final_path.parent() {
                tokio::fs::create_dir_all(parent).await.with_context(|| {
                    format!("failed to create recording directory {}", parent.display())
                })?;
            }

            #[cfg(test)]
            {
                let fixture = config
                    .camera_recording_recovery
                    .faults
                    .capture_fixture
                    .lock()
                    .unwrap()
                    .clone();
                if let Some(fixture) = fixture {
                    return crate::core::cameras::run_recording_io_job(move || {
                        Ok(std::fs::copy(fixture, tmp_path)?)
                    })
                    .await;
                }
            }

            match crate::core::cameras::capture_clip_to_file(
                camera,
                segment_duration,
                tmp_path.clone(),
            )
            .await
            {
                Ok(size_bytes) => Ok(size_bytes),
                Err(error) => {
                    let _ = tokio::fs::remove_file(&tmp_path).await;
                    Err(error)
                }
            }
        })
        .await?;

    queue_capture_publication(
        config.clone(),
        camera.clone(),
        CapturedSegment {
            segment_id,
            session_id,
            relative_path,
            captured_size_bytes,
        },
        writer,
    )?
    .await
    .context("Recording publication task stopped")?
}

struct CapturedSegment {
    segment_id: i64,
    session_id: i64,
    relative_path: String,
    captured_size_bytes: u64,
}

struct CapturePublication {
    segment_id: i64,
    path: String,
    size: i64,
    completed_at: DateTime<Utc>,
    writer: WriterLease,
    settled: bool,
}

impl CapturePublication {
    async fn publish(&self, config: &AppConfig) -> Result<()> {
        #[cfg(test)]
        config.camera_recording_recovery.faults.publish.check()?;
        db::camera_recording_segments::mark_ready(
            self.segment_id,
            &self.path,
            self.size,
            self.completed_at,
            &config.db,
        )
        .await?;
        #[cfg(test)]
        config
            .camera_recording_recovery
            .faults
            .publish_reply
            .check()?;
        Ok(())
    }

    async fn release(&self, config: &AppConfig) -> Result<()> {
        #[cfg(test)]
        config.camera_recording_recovery.faults.release.check()?;
        #[cfg(not(test))]
        let _ = config;
        self.writer.finish().await
    }
}

fn queue_capture_publication(
    config: Arc<AppConfig>,
    camera: db::cameras::Camera,
    segment: CapturedSegment,
    writer: WriterLease,
) -> Result<tokio::sync::oneshot::Receiver<Result<(String, i64)>>> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    // Finish the file/SQLite handoff even if the recording worker drops its
    // receiver. Its writer remains registered until all native I/O ends.
    crate::core::cameras::spawn_media_task(async move {
        let renamed = FILE_WRITER
            .scope(writer.clone(), async {
                let final_path =
                    Path::new(&config.camera_recording_storage_root).join(&segment.relative_path);
                let tmp_path = tmp_segment_path(&final_path);
                publish_segment_file(
                    &camera,
                    segment.session_id,
                    segment.relative_path,
                    tmp_path,
                    final_path,
                    Some(segment.captured_size_bytes),
                    false,
                )
                .await
            })
            .await;
        let (path, size) = match renamed {
            Ok(file) => file,
            Err(error) => {
                let _ = tx.send(Err(error));
                return;
            }
        };
        let mut publication = CapturePublication {
            segment_id: segment.segment_id,
            path,
            size,
            completed_at: Utc::now(),
            writer,
            settled: false,
        };
        let result = async {
            retry_recording_write("publish segment", segment.segment_id, || {
                publication.publish(&config)
            })
            .await?;
            publication.settled = true;
            retry_recording_write("release writer", publication.writer.0.id.value(), || {
                publication.release(&config)
            })
            .await
        }
        .await;
        let outcome = match result {
            Ok(()) => Ok((publication.path, publication.size)),
            Err(error) if is_recording_storage_error(&error) => {
                // Record the handoff before sending the error. The receiver
                // may be dropped after send succeeds but before it is read.
                config.camera_recording_recovery.defer(
                    RecordingJob {
                        session_id: segment.session_id,
                        camera_id: camera.id,
                    },
                    &error,
                    Some(publication),
                );
                Err(error)
            }
            Err(error) => Err(error),
        };
        let _ = tx.send(outcome);
    })?;
    Ok(rx)
}

async fn attach_pre_roll_segment(
    config: &Arc<AppConfig>,
    camera: &db::cameras::Camera,
    session: &db::camera_recording_sessions::RecordingSession,
    recording_start_at: DateTime<Utc>,
) -> Result<()> {
    let requested_seconds = requested_pre_roll_seconds(session);
    if requested_seconds <= session.pre_roll_attempted_seconds {
        return Ok(());
    }
    let segment_id =
        db::camera_recording_segments::prepare_pre_roll_segment(session.id, &config.db).await?;
    // Never overwrite a published head or its derivatives. The row keeps index
    // zero; each larger request owns separate files until its atomic swap.
    let relative_path = segment_relative_path(camera.id, session.id, 0)
        .replace(".mp4", &format!(".pre_roll_{requested_seconds}.mp4"));
    let paths = owned_recording_paths(&relative_path);
    let writer = WriterLease::begin(segment_id, "pre_roll", &config.db).await?;
    db::camera_recording_segments::register_pre_roll_candidate(segment_id, &paths, &config.db)
        .await?;
    let outcome = FILE_WRITER
        .scope(writer.clone(), async {
            let final_path = Path::new(&config.camera_recording_storage_root).join(&relative_path);
            let tmp_path = tmp_segment_path(&final_path);
            if let Some(parent) = final_path.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            let result = config
                .camera_pre_roll_registry
                .write_archive_to_file(
                    camera.id,
                    requested_seconds as u32,
                    session.first_event_at,
                    recording_start_at,
                    tmp_path.clone(),
                )
                .await?;
            let (published_path, size_bytes) = publish_segment_file(
                camera,
                session.id,
                relative_path.clone(),
                tmp_path,
                final_path,
                None,
                true,
            )
            .await?;
            let actual_seconds = (session.first_event_at - result.from)
                .num_seconds()
                .max(0)
                .min(result.duration_s);
            let partial = result.partial || actual_seconds < requested_seconds;
            let warning = result.warning.as_deref().or(if partial {
                Some("Requested pre-roll history is only partially available")
            } else {
                None
            });
            let replaced = db::camera_recording_segments::publish_pre_roll(
                segment_id,
                db::camera_recording_segments::PreRollPublication {
                    path: &published_path,
                    paths: &paths,
                    size_bytes,
                    duration_s: result.duration_s,
                    from: result.from,
                    requested_seconds,
                    actual_seconds,
                    partial,
                    warning,
                },
                &config.db,
            )
            .await?;
            if replaced {
                spawn_recording_derivatives(config.clone(), published_path);
            }
            Ok(())
        })
        .await;
    if let Err(error) = &outcome {
        let message = crate::core::cameras::sanitize_camera_error(error);
        db::camera_recording_segments::discard_pre_roll_candidate(segment_id, &message, &config.db)
            .await?;
    }
    writer.finish().await?;
    outcome
}

fn requested_pre_roll_seconds(session: &db::camera_recording_sessions::RecordingSession) -> i64 {
    session
        .pre_roll_seconds
        .clamp(0, db::camera_recording_rules::MAX_PRE_ROLL_SECONDS)
}

async fn publish_segment_file(
    camera: &db::cameras::Camera,
    session_id: i64,
    relative_path: String,
    tmp_path: PathBuf,
    final_path: PathBuf,
    captured_size_bytes: Option<u64>,
    archive_pre_roll: bool,
) -> Result<(String, i64)> {
    let native_final_path = final_path.clone();
    let published_size = Arc::new(std::sync::OnceLock::new());
    let published_by_job = published_size.clone();
    let publish = move || {
        crate::core::cameras::check_native_cancelled()?;
        let metadata = std::fs::metadata(&tmp_path)?;
        ensure!(
            metadata.is_file() && metadata.len() > 0,
            "Recording output is empty or not a regular file"
        );
        std::fs::rename(&tmp_path, &native_final_path).with_context(|| {
            format!(
                "failed to publish recording {}",
                native_final_path.display()
            )
        })?;
        // The native wrapper can detect cancellation after the rename has
        // happened. Preserve its receipt, independently of that result.
        let _ = published_by_job.set(metadata.len());
        Ok(metadata.len())
    };
    let publish_result = if archive_pre_roll {
        crate::core::cameras::run_archive_pre_roll_job(publish).await
    } else {
        crate::core::cameras::run_recording_io_job(publish).await
    };
    let stored_size_bytes = match published_size.get() {
        Some(size) => *size,
        None => publish_result?,
    };
    if captured_size_bytes.is_some_and(|size_bytes| size_bytes != stored_size_bytes) {
        warn!(
            "Published recording size differs from captured file: session={}, camera={} {}, path={}, captured={} bytes, stored={} bytes",
            session_id,
            camera.id,
            camera.name,
            final_path.display(),
            captured_size_bytes.unwrap_or_default(),
            stored_size_bytes
        );
    }
    info!(
        "Published recording file: session={}, camera={} {}, path={}, size={} bytes",
        session_id,
        camera.id,
        camera.name,
        final_path.display(),
        stored_size_bytes
    );

    Ok((
        relative_path,
        i64::try_from(stored_size_bytes).unwrap_or(i64::MAX),
    ))
}

fn segment_relative_path(camera_id: i64, session_id: i64, segment_index: i64) -> String {
    let date = Utc::now().format("%Y/%m/%d");
    format!(
        "{}/camera_{}_session_{}_segment_{}.mp4",
        date, camera_id, session_id, segment_index
    )
}

pub(crate) enum ManualArchiveOutcome {
    Disabled,
    Busy,
    Saved,
    Pending,
}

/// Save the captured source once, before Telegram compression. The tracked task
/// owns its temporary input and completes even if the requesting widget closes.
pub(crate) async fn archive_manual_clip(
    config: Arc<AppConfig>,
    camera_id: i64,
    user_id: u64,
    seconds: u32,
    source: crate::core::cameras::TemporaryMedia,
) -> Result<ManualArchiveOutcome> {
    if !db::cameras::archives_manual_clips(camera_id, &config.db).await? {
        return Ok(ManualArchiveOutcome::Disabled);
    }
    // Reserve capacity before creating a session. Pending imports hold the
    // same slot and cannot consume all writers used by automatic recording.
    let Ok(permit) = config
        .camera_recording_recovery
        .manual_capacity
        .get_or_init(|| Arc::new(Semaphore::new(MAX_MANUAL_ARCHIVES)))
        .clone()
        .try_acquire_owned()
    else {
        return Ok(ManualArchiveOutcome::Busy);
    };
    let (tx, rx) = tokio::sync::oneshot::channel();
    crate::core::cameras::spawn_media_task(async move {
        let result = store_manual_clip(&config, camera_id, user_id, seconds, source, permit).await;
        let _ = tx.send(result);
    })?;
    rx.await.context("Manual archive task stopped")?
}

async fn store_manual_clip(
    config: &Arc<AppConfig>,
    camera_id: i64,
    user_id: u64,
    seconds: u32,
    source: crate::core::cameras::TemporaryMedia,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> Result<ManualArchiveOutcome> {
    let retention = db::settings::get_u32_or(
        db::settings::CAMERA_RECORDING_DEFAULT_RETENTION_DAYS,
        30,
        &config.db,
    )
    .await;
    let Some(session) = db::camera_recording_sessions::create_manual_session(
        camera_id, user_id, seconds, retention, &config.db,
    )
    .await?
    else {
        return Ok(ManualArchiveOutcome::Disabled);
    };

    let mut publication =
        match copy_manual_recording(config, camera_id, session, seconds, source).await {
            Ok(publication) => publication,
            Err(error) => {
                abandon_manual_recording(config, session, &error, permit).await;
                return Err(error);
            }
        };
    let result = async {
        publication.publish(config).await?;
        publication.settled = true;
        publication.release(config).await?;
        ensure!(
            finish_manual_publication(
                config,
                session,
                publication.segment_id,
                &publication.path,
                publication.size
            )
            .await?,
            db::camera_recording_segments::PublicationRejected,
        );
        Ok(ManualArchiveOutcome::Saved)
    }
    .await;
    match result {
        Err(error)
            if is_recording_storage_error(&error) || is_transient_recording_db_error(&error) =>
        {
            if config.camera_recording_recovery.defer_manual(
                session,
                &error,
                Some(publication),
                permit,
            ) {
                Ok(ManualArchiveOutcome::Pending)
            } else {
                Err(error)
            }
        }
        Err(error) => {
            drop(publication);
            abandon_manual_recording(config, session, &error, permit).await;
            Err(error)
        }
        result => result,
    }
}

async fn copy_manual_recording(
    config: &AppConfig,
    camera_id: i64,
    session: i64,
    seconds: u32,
    source: crate::core::cameras::TemporaryMedia,
) -> Result<CapturePublication> {
    let source_metadata = tokio::fs::metadata(source.path()).await?;
    let expected_size = i64::try_from(source_metadata.len())?;
    ensure!(
        source_metadata.is_file() && expected_size > 0,
        "Manual recording is empty or not a file"
    );
    let segment_id = db::camera_recording_segments::create_manual_segment(
        session,
        camera_id,
        i64::from(seconds),
        expected_size,
        &config.db,
    )
    .await?;
    let path = segment_relative_path(camera_id, session, 1);
    let archive_root = PathBuf::from(&config.camera_recording_storage_root);
    let final_path = archive_root.join(&path);
    match tokio::fs::symlink_metadata(&final_path).await {
        Ok(_) => anyhow::bail!("Manual archive destination already exists"),
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    register_recording_paths(segment_id, &path, &config.db).await?;
    let writer = WriterLease::begin(segment_id, "manual_import", &config.db).await?;
    let tmp_path = tmp_segment_path(&final_path);
    let receipt = Arc::new(std::sync::OnceLock::new());
    let native_receipt = receipt.clone();
    let copied = FILE_WRITER
        .scope(
            writer.clone(),
            crate::core::cameras::run_recording_io_job(move || {
                crate::core::cameras::check_native_cancelled()?;
                let parent = final_path.parent().context("Archive directory missing")?;
                std::fs::create_dir_all(parent)?;
                let size = i64::try_from(std::fs::copy(source.path(), &tmp_path)?)?;
                ensure!(
                    size == expected_size,
                    "Manual recording size changed during copy"
                );
                std::fs::File::open(&tmp_path)?.sync_all()?;
                crate::core::cameras::check_native_cancelled()?;
                std::fs::rename(&tmp_path, &final_path)?;
                #[cfg(unix)]
                for directory in parent
                    .ancestors()
                    .take_while(|dir| dir.starts_with(&archive_root))
                {
                    std::fs::File::open(directory)?.sync_all()?;
                }
                // The native wrapper may observe cancellation after rename.
                let _ = native_receipt.set(size);
                Ok(size)
            }),
        )
        .await;
    let size = match (receipt.get(), copied) {
        (Some(size), _) => *size,
        (None, Ok(size)) => size,
        (None, Err(error)) => {
            // Release before failure cleanup when the native copy has exited.
            // A surviving native owner will release its lease on drop.
            if Arc::strong_count(&writer.0) == 1 {
                let _ = writer.finish().await;
            }
            return Err(error);
        }
    };
    Ok(CapturePublication {
        segment_id,
        path,
        size,
        completed_at: Utc::now(),
        writer,
        settled: false,
    })
}

async fn finish_manual_publication(
    config: &AppConfig,
    session: i64,
    segment: i64,
    path: &str,
    size: i64,
) -> Result<bool> {
    let finished = db::camera_recording_sessions::finish_manual_session(
        session, segment, path, size, &config.db,
    )
    .await?;
    #[cfg(test)]
    config
        .camera_recording_recovery
        .faults
        .manual_finish_reply
        .check()?;
    Ok(finished)
}

async fn abandon_manual_recording(
    config: &AppConfig,
    session: i64,
    error: &anyhow::Error,
    permit: tokio::sync::OwnedSemaphorePermit,
) {
    let message = crate::core::cameras::sanitize_camera_error(error);
    if !matches!(
        fail_abandoned_recording(config, session, &message).await,
        Ok(true)
    ) {
        config
            .camera_recording_recovery
            .defer_manual(session, error, None, permit);
    }
}

async fn fail_abandoned_recording(config: &AppConfig, session: i64, message: &str) -> Result<bool> {
    #[cfg(test)]
    config.camera_recording_recovery.faults.repair.check()?;
    db::camera_recording_sessions::fail_abandoned_session(session, message, &config.db).await
}

fn tmp_segment_path(final_path: &Path) -> PathBuf {
    let file_name = final_path
        .file_name()
        .map(|name| name.to_string_lossy())
        .unwrap_or_default();
    let stem = final_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or(file_name);
    let extension = final_path
        .extension()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();

    if extension.is_empty() {
        final_path.with_file_name(format!(".{}.tmp", stem))
    } else {
        final_path.with_file_name(format!(".{}.tmp.{}", stem, extension))
    }
}

#[cfg(test)]
fn recording_file_path(config: &AppConfig, file_path: &str) -> PathBuf {
    Path::new(&config.camera_recording_storage_root).join(file_path)
}

pub(crate) async fn recording_file_info(
    config: &AppConfig,
    file_path: &str,
) -> Result<(PathBuf, u64)> {
    let full_path = resolve_recording_path(config, Path::new(file_path)).await?;
    let metadata = tokio::fs::symlink_metadata(&full_path)
        .await
        .with_context(|| format!("recording file is missing: {}", full_path.display()))?;
    ensure!(
        metadata.is_file(),
        "recording path is not a file: {}",
        full_path.display()
    );
    let size_bytes = metadata.len();
    ensure!(
        size_bytes > 0,
        "recording file is empty: {}",
        full_path.display()
    );

    Ok((full_path, size_bytes))
}

async fn resolve_recording_path(config: &AppConfig, relative: &Path) -> Result<PathBuf> {
    ensure!(
        relative
            .to_str()
            .is_some_and(db::camera_recording_segments::safe_relative_path),
        "Unsafe recording path"
    );
    let root = tokio::fs::canonicalize(&config.camera_recording_storage_root).await?;
    let path = root.join(relative);
    let parent =
        tokio::fs::canonicalize(path.parent().context("Recording path has no parent")?).await?;
    ensure!(
        parent.starts_with(&root),
        "Recording parent escapes storage root"
    );
    Ok(parent.join(path.file_name().context("Recording path has no filename")?))
}

async fn read_recording_derivative(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let metadata = tokio::fs::symlink_metadata(path).await?;
    ensure!(
        metadata.is_file(),
        "Recording derivative is not a regular file"
    );
    let file = tokio::fs::File::open(path).await?;
    let mut bytes = Vec::new();
    file.take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .await?;
    Ok(bytes)
}

pub(crate) async fn recording_preview(config: &AppConfig, file_path: &str) -> Result<Vec<u8>> {
    let relative = preview_path_for_video(Path::new(file_path));
    let preview_path = resolve_recording_path(config, &relative).await?;
    let writer = match get_derivative_or_writer(config, file_path, "preview", || async {
        Ok(read_recording_derivative(
            &preview_path,
            crate::core::cameras::TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES,
        )
        .await
        .ok()
        .filter(|bytes| crate::core::cameras::check_telegram_photo(bytes).is_ok()))
    })
    .await?
    {
        CachedDerivative::Bytes(bytes) => return Ok(bytes),
        CachedDerivative::Writer(writer) => writer,
    };
    let result = FILE_WRITER
        .scope(writer.clone(), async {
            let (video_path, _) = recording_file_info(config, file_path).await?;
            let bytes = crate::core::cameras::extract_video_preview(video_path.clone())
                .await
                .with_context(|| {
                    format!("failed to create preview for {}", video_path.display())
                })?;
            publish_derivative_file(preview_path.clone(), bytes.clone()).await?;

            sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=?")
                .bind(bytes.len() as i64)
                .bind(relative.to_string_lossy().as_ref())
                .execute(&config.db)
                .await?;
            Ok(bytes)
        })
        .await;
    writer.finish().await?;
    result
}

enum CachedDerivative {
    Bytes(Vec<u8>),
    Writer(WriterLease),
}

async fn get_derivative_or_writer<ReadFuture>(
    config: &AppConfig,
    file_path: &str,
    kind: &str,
    read_cache: impl Fn() -> ReadFuture + Send + Sync,
) -> Result<CachedDerivative>
where
    ReadFuture: std::future::Future<Output = Result<Option<Vec<u8>>>> + Send,
{
    if let Some(bytes) = read_cache().await? {
        return Ok(CachedDerivative::Bytes(bytes));
    }

    match WriterLease::begin_derivative(file_path, kind, &config.db).await {
        Ok(writer) => {
            // A previous writer may have published and released between our
            // cache miss and the database granting this lease.
            if let Some(bytes) = read_cache().await? {
                writer.finish().await?;
                return Ok(CachedDerivative::Bytes(bytes));
            }
            Ok(CachedDerivative::Writer(writer))
        }
        Err(error) if error.is::<db::camera_recording_segments::DerivativeWriterBusy>() => {
            // Publication renames a complete file atomically. An active
            // producer can satisfy this request without another writer.
            tokio::time::timeout(StdDuration::from_secs(2), async {
                loop {
                    if let Some(bytes) = read_cache().await? {
                        return Ok(CachedDerivative::Bytes(bytes));
                    }
                    tokio::time::sleep(StdDuration::from_millis(50)).await;
                }
            })
            .await
            .map_err(|_| error)?
        }
        Err(error) => Err(error),
    }
}

async fn publish_derivative_file(path: PathBuf, bytes: Vec<u8>) -> Result<()> {
    use std::io::Write;

    crate::core::cameras::run_local_media_job(move || {
        crate::core::cameras::check_native_cancelled()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = tmp_preview_path(&path);
        match std::fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&tmp)?
            .write_all(&bytes)?;
        crate::core::cameras::check_native_cancelled()?;
        std::fs::rename(tmp, path)?;
        Ok(())
    })
    .await
}

pub(crate) async fn cached_recording_preview(
    config: &AppConfig,
    file_path: &str,
) -> Result<Option<Vec<u8>>> {
    let relative = preview_path_for_video(Path::new(file_path));
    let read = async {
        let preview_path = resolve_recording_path(config, &relative).await?;
        read_recording_derivative(
            &preview_path,
            crate::core::cameras::TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES,
        )
        .await
    };
    match read.await {
        Ok(bytes) if crate::core::cameras::check_telegram_photo(&bytes).is_ok() => Ok(Some(bytes)),
        Ok(_) => Ok(None),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|error| error.kind() == ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => {
            Err(error).with_context(|| format!("failed to read preview {}", relative.display()))
        }
    }
}

pub(crate) async fn recording_thumbnail(config: &AppConfig, file_path: &str) -> Result<Vec<u8>> {
    let relative = thumbnail_path_for_video(Path::new(file_path));
    let thumbnail_path = resolve_recording_path(config, &relative).await?;
    let read_cache = || read_cached_recording_thumbnail(&thumbnail_path);
    if let Some(bytes) = read_cache().await? {
        return Ok(bytes);
    }

    let preview = recording_preview(config, file_path).await?;
    let writer = match get_derivative_or_writer(config, file_path, "thumbnail", read_cache).await? {
        CachedDerivative::Bytes(bytes) => return Ok(bytes),
        CachedDerivative::Writer(writer) => writer,
    };
    let result = FILE_WRITER
        .scope(writer.clone(), async {
            let thumbnail = crate::core::cameras::run_local_media_job(move || {
                encode_telegram_thumbnail(&preview)
            })
            .await
            .context("thumbnail encoder task failed")?;

            publish_derivative_file(thumbnail_path.clone(), thumbnail.clone()).await?;

            sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=?")
                .bind(thumbnail.len() as i64)
                .bind(relative.to_string_lossy().as_ref())
                .execute(&config.db)
                .await?;
            Ok(thumbnail)
        })
        .await;
    writer.finish().await?;
    result
}

async fn read_cached_recording_thumbnail(path: &Path) -> Result<Option<Vec<u8>>> {
    let Ok(bytes) = read_recording_derivative(path, TELEGRAM_THUMBNAIL_MAX_BYTES).await else {
        return Ok(None);
    };
    if !is_telegram_thumbnail_size(&bytes)
        || !bytes.starts_with(&[0xff, 0xd8])
        || !bytes.ends_with(&[0xff, 0xd9])
    {
        return Ok(None);
    }
    crate::core::cameras::run_local_media_job(move || {
        let mut limits = Limits::default();
        limits.max_image_width = Some(TELEGRAM_THUMBNAIL_MAX_SIDE);
        limits.max_image_height = Some(TELEGRAM_THUMBNAIL_MAX_SIDE);
        limits.max_alloc = Some(2 * 1024 * 1024);
        let mut reader = ImageReader::with_format(Cursor::new(&bytes), ImageFormat::Jpeg);
        reader.limits(limits);
        let valid = reader.decode().is_ok();
        Ok(valid.then_some(bytes))
    })
    .await
}

pub(crate) async fn first_cached_recording_preview(
    config: Arc<AppConfig>,
    segments: &[db::camera_recording_segments::RecordingSegment],
) -> Option<Vec<u8>> {
    match first_cached_recording_preview_lookup(&config, segments).await {
        CachedRecordingPreview::Ready(bytes) => Some(bytes),
        CachedRecordingPreview::Missing(file_path) => {
            spawn_recording_derivatives(config, file_path);
            None
        }
        CachedRecordingPreview::None => None,
    }
}

pub(crate) enum CachedRecordingPreview {
    Ready(Vec<u8>),
    Missing(String),
    None,
}

pub(crate) async fn first_cached_recording_preview_lookup(
    config: &AppConfig,
    segments: &[db::camera_recording_segments::RecordingSegment],
) -> CachedRecordingPreview {
    let mut first_missing_path = None;

    for segment in segments {
        if segment.status != "ready" {
            continue;
        }

        let Some(file_path) = segment.file_path.as_deref() else {
            continue;
        };

        match cached_recording_preview(config, file_path).await {
            Ok(Some(bytes)) => return CachedRecordingPreview::Ready(bytes),
            Ok(None) => {
                if first_missing_path.is_none() {
                    first_missing_path = Some(file_path.to_string());
                }
            }
            Err(error) => {
                debug!(
                    "Recording preview unavailable: session={}, segment={}, path={}, error={:#}",
                    segment.session_id, segment.id, file_path, error
                );
            }
        }
    }

    if let Some(file_path) = first_missing_path {
        return CachedRecordingPreview::Missing(file_path);
    }

    CachedRecordingPreview::None
}

pub(crate) fn spawn_recording_derivatives(config: Arc<AppConfig>, file_path: String) {
    #[cfg(test)]
    if config
        .camera_recording_recovery
        .faults
        .skip_derivative_prebuild
    {
        return;
    }

    if !mark_derivative_job_started(&file_path) {
        debug!(
            "Recording derivative prebuild skipped by dedupe/backoff: path={}",
            file_path
        );
        return;
    }

    let cleanup_path = file_path.clone();
    let result = crate::core::cameras::spawn_media_task(async move {
        let job_path = file_path.clone();
        match recording_preview(&config, &file_path).await {
            Ok(_) => {
                if recording_file_info(&config, &file_path).await.is_err() {
                    let _ = retry_pending_recording_deletes(&config).await;
                    clear_recording_derivative_failure(&job_path);
                    clear_recording_derivative_job(&job_path);
                    return;
                }

                if let Err(error) = recording_thumbnail(&config, &file_path).await {
                    debug!(
                        "Recording thumbnail prebuild unavailable: path={}, error={:#}",
                        file_path, error
                    );
                }
                if recording_file_info(&config, &file_path).await.is_err() {
                    let _ = retry_pending_recording_deletes(&config).await;
                }
                clear_recording_derivative_failure(&job_path);
            }
            Err(error) => {
                debug!(
                    "Recording preview prebuild unavailable: path={}, error={:#}",
                    file_path, error
                );
                mark_recording_derivative_failure(&job_path);
            }
        }
        clear_recording_derivative_job(&job_path);
    });
    if result.is_err() {
        clear_recording_derivative_job(&cleanup_path);
    }
}

fn mark_derivative_job_started(file_path: &str) -> bool {
    if recording_derivative_failure_backoff_active(file_path) {
        return false;
    }

    let jobs = RECORDING_DERIVATIVE_JOBS.get_or_init(|| std::sync::Mutex::new(HashSet::new()));
    let Ok(mut jobs) = jobs.lock() else {
        return false;
    };
    jobs.len() < 16 && jobs.insert(file_path.to_string())
}

fn clear_recording_derivative_job(file_path: &str) {
    if let Some(jobs) = RECORDING_DERIVATIVE_JOBS.get() {
        if let Ok(mut jobs) = jobs.lock() {
            jobs.remove(file_path);
        }
    }
}

fn recording_derivative_failure_backoff_active(file_path: &str) -> bool {
    let failures =
        RECORDING_DERIVATIVE_FAILURES.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let Ok(mut failures) = failures.lock() else {
        return false;
    };

    prune_recording_derivative_failures(&mut failures);
    failures.get(file_path).is_some_and(|failed_at| {
        Utc::now().signed_duration_since(*failed_at)
            < Duration::seconds(RECORDING_DERIVATIVE_FAILURE_BACKOFF_S)
    })
}

fn mark_recording_derivative_failure(file_path: &str) {
    let failures =
        RECORDING_DERIVATIVE_FAILURES.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    if let Ok(mut failures) = failures.lock() {
        prune_recording_derivative_failures(&mut failures);
        failures.insert(file_path.to_string(), Utc::now());
    }
}

fn clear_recording_derivative_failure(file_path: &str) {
    if let Some(failures) = RECORDING_DERIVATIVE_FAILURES.get() {
        if let Ok(mut failures) = failures.lock() {
            failures.remove(file_path);
        }
    }
}

fn prune_recording_derivative_failures(failures: &mut HashMap<String, chrono::DateTime<Utc>>) {
    let now = Utc::now();
    failures.retain(|_, failed_at| {
        now.signed_duration_since(*failed_at)
            < Duration::seconds(RECORDING_DERIVATIVE_FAILURE_RETENTION_S)
    });
}

#[cfg(test)]
fn recording_preview_path(config: &AppConfig, file_path: &str) -> PathBuf {
    preview_path_for_video(&recording_file_path(config, file_path))
}

fn preview_path_for_video(video_path: &Path) -> PathBuf {
    let stem = video_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    video_path.with_file_name(format!("{}.preview.jpg", stem))
}

fn thumbnail_path_for_video(video_path: &Path) -> PathBuf {
    let stem = video_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    video_path.with_file_name(format!("{}.thumb.jpg", stem))
}

fn tmp_preview_path(preview_path: &Path) -> PathBuf {
    let stem = preview_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    preview_path.with_file_name(format!(".{}.tmp.jpg", stem))
}

fn encode_telegram_thumbnail(preview: &[u8]) -> Result<Vec<u8>> {
    let image = image::load_from_memory(preview).context("failed to decode preview image")?;
    let thumbnail = image
        .thumbnail(TELEGRAM_THUMBNAIL_MAX_SIDE, TELEGRAM_THUMBNAIL_MAX_SIDE)
        .to_rgb8();
    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut bytes, 75);
    encoder
        .encode(
            &thumbnail,
            thumbnail.width(),
            thumbnail.height(),
            ColorType::Rgb8.into(),
        )
        .context("failed to encode Telegram thumbnail")?;
    ensure!(
        is_telegram_thumbnail_size(&bytes),
        "Telegram thumbnail is too large: {} bytes",
        bytes.len()
    );
    Ok(bytes)
}

fn is_telegram_thumbnail_size(bytes: &[u8]) -> bool {
    !bytes.is_empty() && bytes.len() <= TELEGRAM_THUMBNAIL_MAX_BYTES
}

async fn next_segment_index(session_id: i64, config: &Arc<AppConfig>) -> Result<i64> {
    let segments =
        db::camera_recording_segments::list_session_segments(session_id, &config.db).await?;
    Ok(segments
        .iter()
        .map(|segment| segment.segment_index)
        .max()
        .unwrap_or(0)
        + 1)
}

async fn send_ready_notification(bot: Bot, config: Arc<AppConfig>, session_id: i64) -> Result<()> {
    let Some(session) = db::camera_recording_sessions::get_session(session_id, &config.db).await?
    else {
        return Ok(());
    };

    if session.notification_sent_at.is_some() {
        return Ok(());
    }

    let Some(rule_id) = session.rule_id else {
        return Ok(());
    };
    let Some(rule) = db::camera_recording_rules::get_rule(rule_id, &config.db).await? else {
        return Ok(());
    };
    if !rule.notifications_enabled() {
        db::camera_recording_sessions::mark_notification_sent(session.id, &config.db).await?;
        return Ok(());
    }

    let segments =
        db::camera_recording_segments::list_ready_segments(session_id, &config.db).await?;
    if segments.is_empty() {
        return Ok(());
    }

    let Some(camera) = db::cameras::get_camera(session.camera_id, &config.db).await? else {
        return Ok(());
    };

    let mut recipients = std::collections::HashSet::new();
    recipients.insert(config.root_user as i64);

    let trigger_entities = trigger_entities(&session.trigger_summary);
    for entity_id in &trigger_entities {
        for user_id in db::subscriptions::get_subscribers(entity_id, &config.db)
            .await
            .unwrap_or_default()
        {
            recipients.insert(user_id);
        }
    }

    if recipients.is_empty() {
        return Ok(());
    }

    let critical = recording_notification_critical(&trigger_entities, &config.db).await;
    if !critical
        && should_suppress_recording_notification(&rule, config.clone(), &recipients, bot.clone())
            .await?
    {
        db::camera_recording_sessions::mark_notification_sent(session_id, &config.db).await?;
        return Ok(());
    }

    let total_duration: i64 = segments.iter().map(|segment| segment.duration_s).sum();
    let completion = if session.error.is_some() {
        "доступна частично"
    } else {
        "готова"
    };
    let text = format!(
        "🎞 Запись с камеры {} {} · {} · {}",
        md::bold(&camera.name),
        completion,
        format_recording_duration(total_duration),
        format_parts(segments.len())
    );

    crate::bot::notification::send_notification(
        bot,
        config.clone(),
        NotificationData {
            scope: crate::models::NotificationScope::Camera(camera.id),
            human_state: text,
            recipients: recipients.into_iter().collect(),
            critical,
        },
    )
    .await?;
    db::camera_recording_sessions::mark_notification_sent(session_id, &config.db).await?;

    Ok(())
}

async fn should_suppress_recording_notification(
    rule: &db::camera_recording_rules::RecordingRule,
    config: Arc<AppConfig>,
    recipients: &std::collections::HashSet<i64>,
    bot: Bot,
) -> Result<bool> {
    if !rule.noise_enabled() {
        return Ok(false);
    }

    let window_s = db::settings::get_i64(db::settings::NOTIFICATION_NOISE_WINDOW_S, &config.db)
        .await?
        .unwrap_or(300);
    let threshold = db::settings::get_i64(db::settings::NOTIFICATION_NOISE_THRESHOLD, &config.db)
        .await?
        .unwrap_or(10);
    let cooldown_s =
        db::settings::get_i64(db::settings::NOTIFICATION_SUMMARY_COOLDOWN_S, &config.db)
            .await?
            .unwrap_or(300);

    if threshold <= 0 || window_s <= 0 {
        return Ok(false);
    }

    let now = Utc::now();
    let since = now - Duration::seconds(window_s);
    let count =
        db::activity_log::count_recording_rule_events_since(rule.id, since, &config.db).await?;
    if count < threshold {
        return Ok(false);
    }

    let cooldown_allows_summary = rule
        .noise_summary_sent_at
        .map(|sent_at| sent_at + Duration::seconds(cooldown_s) <= now)
        .unwrap_or(true);
    if cooldown_allows_summary {
        let text = format!(
            "🔕 Правило {} сработало {} раз за {}. Уведомления временно свернуты.",
            md::bold(&rule.name),
            count,
            format_recording_duration(window_s)
        );
        crate::bot::notification::send_notification(
            bot,
            config.clone(),
            NotificationData {
                scope: crate::models::NotificationScope::Camera(rule.camera_id),
                human_state: text,
                recipients: recipients.iter().copied().collect(),
                critical: false,
            },
        )
        .await?;
        db::camera_recording_rules::mark_noise_summary_sent(rule.id, now, &config.db).await?;
    }

    Ok(true)
}

fn trigger_entities(trigger_summary: &str) -> Vec<String> {
    trigger_summary
        .split(';')
        .filter_map(|part| part.split_whitespace().next())
        .filter(|value| value.contains('.'))
        .map(str::to_string)
        .collect()
}

async fn recording_notification_critical(entity_ids: &[String], pool: &sqlx::SqlitePool) -> bool {
    for entity_id in entity_ids {
        if db::devices::is_device_critical(entity_id, pool)
            .await
            .unwrap_or(false)
        {
            return true;
        }
    }
    false
}

pub(crate) fn format_recording_duration(seconds: i64) -> String {
    if seconds >= 60 {
        format!("{}м {}с", seconds / 60, seconds % 60)
    } else {
        format!("{}с", seconds)
    }
}

fn format_parts(count: usize) -> String {
    match count {
        1 => "1 файл".to_string(),
        n => format!("{} файла", n),
    }
}

async fn recover_stale_recordings(config: &Arc<AppConfig>) -> Result<()> {
    db::camera_recording_sessions::begin_startup_recovery(&config.db).await?;
    reconcile_recording_catalog(config).await?;
    let mut cursor = 0;
    while let Some(next) = recover_interrupted_archive_batch(config, cursor).await? {
        cursor = next;
    }
    if let Err(error) = retry_pending_recording_deletes(config).await {
        warn!("Startup recording cleanup deferred to maintenance: {error:#}");
    }
    cleanup_recording_tmp_files(config).await;
    Ok(())
}

async fn recover_interrupted_archive_batch(config: &AppConfig, after: i64) -> Result<Option<i64>> {
    let ids = db::camera_recording_sessions::interrupted_session_ids(after, &config.db).await?;
    let Some(last) = ids.last().copied() else {
        return Ok(None);
    };
    let root = tokio::fs::canonicalize(&config.camera_recording_storage_root).await?;
    for session in ids {
        if let Err(error) = recover_interrupted_archive(config, &root, session).await {
            warn!("Recording session {session} recovery deferred: {error:#}");
        }
    }
    Ok(Some(last))
}

async fn recover_interrupted_archive(config: &AppConfig, root: &Path, session: i64) -> Result<()> {
    let mut cursor = 0;
    let mut deferred = false;
    loop {
        let candidates = db::camera_recording_segments::interrupted_recording_segments(
            session, cursor, &config.db,
        )
        .await?;
        if candidates.is_empty() {
            break;
        }
        for candidate in candidates {
            cursor = candidate.segment_id;
            if let Err(error) = restore_interrupted_segment(config, root, &candidate).await {
                deferred = true;
                warn!(
                    "Recording segment {cursor} of session {session} recovery deferred: {error:#}"
                );
            }
        }
    }
    if !deferred {
        db::camera_recording_sessions::finish_interrupted_session(session, &config.db).await?;
    }
    Ok(())
}

async fn restore_interrupted_segment(
    config: &AppConfig,
    root: &Path,
    candidate: &db::camera_recording_segments::InterruptedRecordingSegment,
) -> Result<()> {
    use db::{camera_recording_segments as segments, camera_recording_sessions as sessions};

    if let Some((path, size, completed_at)) =
        validate_interrupted_recording_file(root, candidate).await?
    {
        if candidate.status == "recording" {
            segments::restore_ready_segment(
                candidate.segment_id,
                path,
                size,
                completed_at,
                &config.db,
            )
            .await?;
        }
        if !candidate.manual
            || sessions::finish_manual_session(
                candidate.session_id,
                candidate.segment_id,
                path,
                size,
                &config.db,
            )
            .await?
        {
            info!(
                "Restored recording segment {} of session {}",
                candidate.segment_id, candidate.session_id
            );
            return Ok(());
        }
    }
    segments::discard_interrupted_segment(candidate.session_id, candidate.segment_id, &config.db)
        .await
}

async fn validate_interrupted_recording_file<'a>(
    root: &Path,
    candidate: &'a db::camera_recording_segments::InterruptedRecordingSegment,
) -> Result<Option<(&'a str, i64, DateTime<Utc>)>> {
    let Some(relative) = candidate.registered_path.as_deref() else {
        return Ok(None);
    };
    if !db::camera_recording_segments::safe_relative_path(relative)
        || (candidate.status == "ready" && candidate.file_path.as_deref() != Some(relative))
    {
        return Ok(None);
    }
    let path = root.join(relative);
    let parent = path.parent().context("Recording path has no parent")?;
    let parent = match tokio::fs::canonicalize(parent).await {
        Ok(parent) if parent.starts_with(root) => parent,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            ensure!(
                tokio::fs::metadata(root).await?.is_dir(),
                "Recording storage is unavailable"
            );
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let path = parent.join(path.file_name().context("Recording path has no filename")?);
    let metadata = match tokio::fs::symlink_metadata(&path).await {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => metadata,
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            ensure!(
                tokio::fs::metadata(root).await?.is_dir(),
                "Recording storage is unavailable"
            );
            return Ok(None);
        }
        Err(error) => return Err(error.into()),
    };
    let size = i64::try_from(metadata.len())?;
    let expected_size = candidate.expected_size.filter(|&size| size > 0);
    if expected_size.is_some_and(|expected| size != expected)
        || !crate::core::cameras::inspect_archived_mp4(path, expected_size.is_none()).await?
    {
        return Ok(None);
    }
    Ok(Some((relative, size, metadata.modified()?.into())))
}

pub(crate) async fn cleanup_recording_tmp_files(config: &Arc<AppConfig>) {
    crate::core::cameras::cleanup_abandoned_media();
    cleanup_tmp_files(
        Path::new(&config.camera_recording_storage_root),
        TMP_RECORDING_MAX_AGE,
        &config.db,
    )
    .await;
}

fn owned_recording_paths(file_path: &str) -> Vec<String> {
    let video = Path::new(file_path);
    let preview = preview_path_for_video(video);
    let thumbnail = thumbnail_path_for_video(video);
    let tmp = tmp_segment_path(video);
    let native_tmp = crate::core::cameras::tmp_output_path(&tmp);
    let mut paths = vec![
        video.to_path_buf(),
        preview.clone(),
        thumbnail.clone(),
        tmp,
        native_tmp,
        tmp_preview_path(&preview),
        tmp_preview_path(&thumbnail),
    ];
    let stem = video.file_stem().unwrap_or_default().to_string_lossy();
    paths.push(video.with_file_name(format!("{}.telegram.mp4", stem)));
    for version in 1..=4 {
        paths.push(video.with_file_name(format!("{}.telegram.v{}.mp4", stem, version)));
    }
    paths
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

async fn register_recording_paths(
    segment_id: i64,
    file_path: &str,
    pool: &sqlx::SqlitePool,
) -> Result<()> {
    db::camera_recording_segments::register_paths(
        segment_id,
        &owned_recording_paths(file_path),
        pool,
    )
    .await
}

/// Returns true only after all owned paths have physically disappeared.
pub(crate) async fn delete_recording_session_files(
    config: &Arc<AppConfig>,
    session_id: i64,
) -> Result<bool> {
    delete_recording_session_files_inner(config, session_id, false).await
}

/// Cleanup may continue if deletion completed or the candidate became pinned;
/// false indicates physical deletion is still pending and cleanup must stop.
pub(crate) async fn delete_recording_session_files_if_unpinned(
    config: &Arc<AppConfig>,
    session_id: i64,
) -> Result<bool> {
    delete_recording_session_files_inner(config, session_id, true).await
}

async fn delete_recording_session_files_inner(
    config: &Arc<AppConfig>,
    session_id: i64,
    only_unpinned: bool,
) -> Result<bool> {
    // Legacy files are registered before hiding. Concurrent writers register first
    // and cannot start after the transaction marks the owner deleted.
    let segments =
        db::camera_recording_segments::list_session_segments(session_id, &config.db).await?;
    for segment in segments {
        if let Some(path) = segment.file_path {
            register_recording_paths(segment.id, &path, &config.db).await?;
        }
    }
    if only_unpinned {
        if !db::camera_recording_sessions::soft_delete_session_if_unpinned(session_id, &config.db)
            .await?
        {
            return Ok(true);
        }
    } else {
        db::camera_recording_sessions::soft_delete_session(session_id, &config.db).await?;
    }
    retry_pending_recording_deletes(config).await?;
    let pending: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM recording_files WHERE session_id=?")
            .bind(session_id)
            .fetch_one(&config.db)
            .await?;
    Ok(pending == 0)
}

pub(crate) async fn retry_pending_recording_deletes(config: &AppConfig) -> Result<bool> {
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT path,attempts FROM recording_files f WHERE delete_pending=1 AND (retry_at IS NULL OR julianday(retry_at)<=julianday('now')) AND NOT EXISTS(SELECT 1 FROM recording_writers w WHERE w.session_id=f.session_id) AND NOT EXISTS(SELECT 1 FROM recording_readers r WHERE r.path=f.path) AND NOT EXISTS(SELECT 1 FROM recording_session_readers r WHERE r.session_id=f.session_id) LIMIT 128")
        .fetch_all(&config.db).await?;
    let root = tokio::fs::canonicalize(&config.camera_recording_storage_root).await?;
    for (path, attempts) in rows {
        if db::camera_recording_segments::safe_relative_path(&path) {
            if let Ok(metadata) = tokio::fs::symlink_metadata(root.join(&path)).await {
                sqlx::query("UPDATE recording_files SET size_bytes=? WHERE path=?")
                    .bind(i64::try_from(metadata.len()).unwrap_or(i64::MAX))
                    .bind(&path)
                    .execute(&config.db)
                    .await?;
            }
        }
        let outcome = remove_owned_recording_file(&root, &path).await;
        match outcome {
            Ok(()) => {
                sqlx::query("DELETE FROM recording_files WHERE path=? AND delete_pending=1")
                    .bind(&path)
                    .execute(&config.db)
                    .await?;
            }
            Err(error) => {
                let delay = (1_i64 << attempts.min(8)).min(300);
                sqlx::query("UPDATE recording_files SET attempts=attempts+1,retry_at=?,last_error=? WHERE path=?")
                    .bind(Utc::now()+Duration::seconds(delay)).bind(db::sanitize_error(&error.to_string())).bind(&path).execute(&config.db).await?;
                warn!("Recording unlink pending: path={}, error={}", path, error);
            }
        }
    }
    Ok(db::camera_recording_segments::pending_file_count(&config.db).await? == 0)
}

async fn remove_owned_recording_file(root: &Path, relative: &str) -> Result<()> {
    ensure!(
        db::camera_recording_segments::safe_relative_path(relative),
        "Refusing recording deletion outside storage root"
    );
    let path = root.join(relative);
    // Resolve the parent, not the file: unlinking a file symlink is safe, but
    // following a directory symlink outside storage is not.
    let parent = path.parent().context("Recording path has no parent")?;
    match tokio::fs::canonicalize(parent).await {
        Ok(parent) => ensure!(
            parent.starts_with(root),
            "Recording parent escapes storage root"
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    }
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn cleanup_tmp_files(root: &Path, max_age: StdDuration, pool: &sqlx::SqlitePool) {
    let mut stack = vec![root.to_path_buf()];

    while let Some(path) = stack.pop() {
        let Ok(mut dir) = tokio::fs::read_dir(&path).await else {
            continue;
        };

        while let Ok(Some(entry)) = dir.next_entry().await {
            let entry_path = entry.path();
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };

            if file_type.is_dir() {
                stack.push(entry_path);
            } else if is_tmp_recording_file(&entry_path)
                && is_stale_tmp_recording_file(&entry_path, max_age).await
            {
                let relative = entry_path
                    .strip_prefix(root)
                    .unwrap_or(&entry_path)
                    .to_string_lossy();
                let known: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM recording_files WHERE path=?")
                        .bind(relative.as_ref())
                        .fetch_one(pool)
                        .await
                        .unwrap_or(1);
                if known > 0 {
                    continue;
                }
                debug!(
                    "Unowned stale recording temporary file requires audit: {}",
                    entry_path.display()
                );
            }
        }
    }
}

async fn is_stale_tmp_recording_file(path: &Path, max_age: StdDuration) -> bool {
    let Ok(metadata) = tokio::fs::metadata(path).await else {
        return false;
    };
    let Ok(modified_at) = metadata.modified() else {
        return false;
    };
    modified_at
        .elapsed()
        .map(|age| age >= max_age)
        .unwrap_or(false)
}

fn is_tmp_recording_file(path: &Path) -> bool {
    path.file_name()
        .map(|name| {
            let name = name.to_string_lossy();
            name.ends_with(".tmp") || name.contains(".tmp.")
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn archive_storage_probe_creates_directory_and_detects_unusable_path() -> Result<()> {
        let root = std::env::temp_dir().join(format!(
            "ha-archive-test-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap()
        ));
        let resolved = prepare_recording_storage(&root).await?;
        assert!(resolved.is_absolute());
        assert!(tokio::fs::read_dir(&root)
            .await?
            .next_entry()
            .await?
            .is_none());
        let file = root.join("file");
        tokio::fs::write(&file, b"not a directory").await?;
        assert!(prepare_recording_storage(&file.join("archive"))
            .await
            .is_err());
        tokio::fs::remove_dir_all(root).await?;
        Ok(())
    }

    #[test]
    fn tmp_recording_files_include_tmp_mp4_outputs() {
        assert!(is_tmp_recording_file(Path::new(
            ".camera_1_segment_1.telegram.tmp.mp4"
        )));
        assert!(is_tmp_recording_file(Path::new(
            ".camera_1_segment_1.preview.123.tmp.jpg"
        )));
        assert!(is_tmp_recording_file(Path::new("recording.tmp")));
        assert!(!is_tmp_recording_file(Path::new(
            "camera_1_segment_1.telegram.v4.mp4"
        )));
    }

    #[test]
    fn recording_derivative_paths_live_next_to_video() {
        let video = Path::new("/recordings/2026/06/29/camera_1_session_2_segment_3.mp4");

        assert_eq!(
            preview_path_for_video(video),
            PathBuf::from("/recordings/2026/06/29/camera_1_session_2_segment_3.preview.jpg")
        );
        assert_eq!(
            thumbnail_path_for_video(video),
            PathBuf::from("/recordings/2026/06/29/camera_1_session_2_segment_3.thumb.jpg")
        );
    }

    #[test]
    fn tmp_segment_path_keeps_mp4_extension_for_ffmpeg() {
        let video = Path::new("/recordings/2026/06/29/camera_1_session_2_segment_3.mp4");

        assert_eq!(
            tmp_segment_path(video),
            PathBuf::from("/recordings/2026/06/29/.camera_1_session_2_segment_3.tmp.mp4")
        );
    }

    #[test]
    fn recording_derivative_failure_backoff_blocks_until_cleared() {
        let file_path = format!(
            "tests/camera_1_session_2_segment_{}.mp4",
            Utc::now().timestamp_millis()
        );

        clear_recording_derivative_failure(&file_path);
        assert!(!recording_derivative_failure_backoff_active(&file_path));

        mark_recording_derivative_failure(&file_path);
        assert!(recording_derivative_failure_backoff_active(&file_path));

        clear_recording_derivative_failure(&file_path);
        assert!(!recording_derivative_failure_backoff_active(&file_path));
    }

    #[test]
    fn telegram_thumbnail_size_limits_are_enforced() {
        assert!(!is_telegram_thumbnail_size(&[]));
        assert!(is_telegram_thumbnail_size(&vec![
            1;
            TELEGRAM_THUMBNAIL_MAX_BYTES
        ]));
        assert!(!is_telegram_thumbnail_size(&vec![
            1;
            TELEGRAM_THUMBNAIL_MAX_BYTES
                + 1
        ]));
    }
}

#[cfg(test)]
mod ownership_tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode, SqlitePoolOptions};

    async fn wait_for_pre_roll(
        config: &AppConfig,
        session_id: i64,
        requested: i64,
    ) -> Result<db::camera_recording_sessions::RecordingSession> {
        tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                let session = db::camera_recording_sessions::get_session(session_id, &config.db)
                    .await?
                    .unwrap();
                let writers: i64 = sqlx::query_scalar(
                    "SELECT COUNT(*) FROM recording_writers WHERE session_id=? AND kind='pre_roll'",
                )
                .bind(session_id)
                .fetch_one(&config.db)
                .await?;
                if session.pre_roll_attempted_seconds >= requested && writers == 0 {
                    return Ok(session);
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?
    }

    async fn extend_pre_roll(config: &AppConfig, session_id: i64, seconds: i64) -> Result<()> {
        let session = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let rule_id = db::camera_recording_rules::create_rule(
            db::camera_recording_rules::NewRecordingRule {
                name: "joined head",
                camera_id: session.camera_id,
                condition_logic: db::camera_recording_rules::ConditionLogic::Any,
                tail_seconds: 5,
                max_segment_seconds: 60,
                cooldown_s: 0,
                retention_days: 30,
                pre_roll_enabled: true,
                pre_roll_seconds: seconds,
            },
            &config.db,
        )
        .await?;
        let rule = db::camera_recording_rules::get_rule(rule_id, &config.db)
            .await?
            .unwrap();
        assert_eq!(
            db::camera_recording_sessions::start_or_extend_session(
                &rule,
                "joined",
                "larger head",
                session.first_event_at,
                &config.db,
            )
            .await?,
            db::camera_recording_sessions::SessionAction::Extended(session_id)
        );
        Ok(())
    }

    async fn pre_roll_fixture(
        history_seconds: i64,
    ) -> Result<(Arc<AppConfig>, crate::core::cameras::TemporaryMedia, i64)> {
        let (mut config, owner, session, main) = fixture(false).await?;
        sqlx::query("UPDATE camera_recording_segments SET segment_index=1 WHERE id=?")
            .bind(main)
            .execute(&config.db)
            .await?;
        db::camera_recording_segments::mark_ready(
            main,
            "segment.mp4",
            4096,
            Utc::now(),
            &config.db,
        )
        .await?;
        sqlx::query("UPDATE camera_recording_rules SET notify_enabled=0 WHERE id=1")
            .execute(&config.db)
            .await?;
        let trigger = db::camera_recording_sessions::get_session(session, &config.db)
            .await?
            .unwrap()
            .first_event_at;
        Arc::get_mut(&mut config).unwrap().camera_pre_roll_registry = Arc::new(
            crate::core::camera_pre_roll::prepared_history_for_test(trigger, history_seconds)?,
        );
        extend_pre_roll(&config, session, 1).await?;
        Ok((config, owner, session))
    }

    #[tokio::test]
    async fn joined_long_head_replaces_inflight_short_mp4_before_finalization() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, session_id) = pre_roll_fixture(15).await?;
        // Even publication must use archival capacity: live captures may occupy
        // every recording slot for minutes while this head is being extended.
        let recording_capacity =
            crate::core::cameras::reserve_recording_capacity_for_test().await?;
        let origin = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap()
            .first_event_at;
        let capacity = crate::core::cameras::reserve_archive_pre_roll_capacity_for_test().await?;
        let job = tokio::spawn(process_recording_job(
            Bot::with_client(
                "123:test",
                teloxide::net::default_reqwest_settings()
                    .no_proxy()
                    .build()?,
            ),
            config.clone(),
            RecordingJob {
                session_id,
                camera_id: 1,
            },
        ));
        // This counter is advanced synchronously with packet selection, before
        // the future waits on the two held native mux permits.
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while config.camera_pre_roll_registry.archive_attempts_for_test() == 0 {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        extend_pre_roll(&config, session_id, 15).await?;
        let merged = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        assert_eq!(merged.pre_roll_seconds, 15);
        assert_eq!(merged.pre_roll_attempted_seconds, 0);
        assert!(
            !db::camera_recording_sessions::mark_ready_if_due(session_id, Utc::now(), &config.db)
                .await?
        );
        drop(capacity);
        tokio::time::timeout(StdDuration::from_secs(5), job).await???;
        drop(recording_capacity);
        let completed = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        assert_eq!(completed.status, "ready");
        assert_eq!(completed.pre_roll_seconds, 15);
        assert_eq!(completed.pre_roll_attempted_seconds, 15);
        assert_eq!(completed.pre_roll_actual_seconds, 15);
        assert_eq!(
            completed.pre_roll_from,
            Some(origin - Duration::seconds(15))
        );
        assert_eq!(completed.pre_roll_partial, 0);
        assert!(completed.pre_roll_warning.is_none());
        assert_eq!(
            config.camera_pre_roll_registry.archive_attempts_for_test(),
            2
        );
        let segments =
            db::camera_recording_segments::list_ready_segments(session_id, &config.db).await?;
        assert_eq!(segments.len(), 2);
        let head = segments
            .iter()
            .find(|part| part.segment_index == 0)
            .unwrap();
        let path = head.file_path.as_deref().unwrap();
        assert!(path.ends_with(".pre_roll_15.mp4"));
        let root = Path::new(&config.camera_recording_storage_root);
        let mut input = crate::core::cameras::open_camera_input(root.join(path).to_str().unwrap())?;
        let mut packets = 0;
        while crate::core::cameras::read_packet(&mut input)?.is_some() {
            packets += 1;
        }
        assert_eq!(
            packets, 16,
            "all historical seconds must be present in the real MP4"
        );
        drop(input);
        let short_path = path.replace(".pre_roll_15.mp4", ".pre_roll_1.mp4");
        wait_for_derivatives(&short_path).await?;
        wait_for_derivatives(path).await?;
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(!root.join(short_path).exists());
        assert!(root.join(path).exists());
        Ok(())
    }

    #[tokio::test]
    async fn partial_or_unavailable_larger_history_keeps_old_head_and_attempts_each_size_once(
    ) -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, session_id) = pre_roll_fixture(1).await?;
        let initial = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let camera = db::cameras::get_camera(initial.camera_id, &config.db)
            .await?
            .unwrap();
        attach_pre_roll_segment(&config, &camera, &initial, Utc::now()).await?;
        let old = db::camera_recording_segments::list_ready_segments(session_id, &config.db)
            .await?
            .into_iter()
            .find(|part| part.segment_index == 0)
            .unwrap();
        let first = wait_for_pre_roll(&config, session_id, 1).await?;
        assert_eq!(first.pre_roll_actual_seconds, 1);
        wait_for_derivatives(old.file_path.as_deref().unwrap()).await?;
        let coordinator = spawn_pre_roll_attachment(config.clone(), camera, session_id)?;
        // A due check based on the previous short request must not finalize a
        // request merged before the actual transaction acquires its write lock.
        let mut connection = config.db.acquire().await?;
        let finish =
            db::camera_recording_sessions::mark_ready_if_due(session_id, Utc::now(), &config.db);
        tokio::pin!(finish);
        assert!(futures_util::poll!(finish.as_mut()).is_pending());
        sqlx::query("UPDATE camera_recording_sessions SET pre_roll_seconds=15 WHERE id=?")
            .bind(session_id)
            .execute(&mut *connection)
            .await?;
        drop(connection);
        assert!(!finish.await?);
        let failed = wait_for_pre_roll(&config, session_id, 15).await?;
        assert_eq!(failed.pre_roll_seconds, 15);
        assert_eq!(failed.pre_roll_actual_seconds, 1);
        assert_eq!(failed.pre_roll_from, first.pre_roll_from);
        assert_eq!(failed.pre_roll_partial, 1);
        assert!(failed.pre_roll_warning.is_some());
        tokio::time::sleep(StdDuration::from_millis(250)).await;
        assert_eq!(
            config.camera_pre_roll_registry.archive_attempts_for_test(),
            2
        );
        config.camera_pre_roll_registry.clear_history_for_test();
        extend_pre_roll(&config, session_id, 30).await?;
        let failed_again = wait_for_pre_roll(&config, session_id, 30).await?;
        assert_eq!(failed_again.pre_roll_seconds, 30);
        assert_eq!(failed_again.pre_roll_actual_seconds, 1);
        tokio::time::sleep(StdDuration::from_millis(250)).await;
        assert_eq!(
            config.camera_pre_roll_registry.archive_attempts_for_test(),
            3
        );
        assert!(
            db::camera_recording_sessions::mark_ready_if_due(session_id, Utc::now(), &config.db)
                .await?
        );
        finish_pre_roll_task(Some(coordinator)).await?;
        let head = db::camera_recording_segments::get_segment(old.id, &config.db)
            .await?
            .unwrap();
        assert_eq!(head.status, "ready");
        assert_eq!(head.file_path, old.file_path);
        wait_for_derivatives(head.file_path.as_deref().unwrap()).await?;
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(Path::new(&config.camera_recording_storage_root)
            .join(head.file_path.unwrap())
            .exists());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_ready_head_extension_keeps_candidate_pending_through_recovery() -> Result<()>
    {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, session_id) = pre_roll_fixture(15).await?;
        let short = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let camera = db::cameras::get_camera(short.camera_id, &config.db)
            .await?
            .unwrap();
        attach_pre_roll_segment(&config, &camera, &short, Utc::now()).await?;
        let head = db::camera_recording_segments::list_ready_segments(session_id, &config.db)
            .await?
            .into_iter()
            .find(|part| part.segment_index == 0)
            .unwrap();
        let old_path = head.file_path.as_deref().unwrap();
        wait_for_derivatives(old_path).await?;
        extend_pre_roll(&config, session_id, 15).await?;
        let large = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let capacity = crate::core::cameras::reserve_archive_pre_roll_capacity_for_test().await?;
        let pending = {
            let config = config.clone();
            tokio::spawn(async move {
                attach_pre_roll_segment(&config, &camera, &large, Utc::now()).await
            })
        };
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while config.camera_pre_roll_registry.archive_attempts_for_test() < 2 {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        let candidate: String = sqlx::query_scalar("SELECT path FROM recording_files WHERE segment_id=? AND path LIKE '%.pre_roll_15.mp4' AND delete_pending=1")
            .bind(head.id).fetch_one(&config.db).await?;
        // Permit real mux + rename, but block the publication transaction after
        // the MP4 exists. Cancellation must need no compensating cleanup future.
        let connection = config.db.acquire().await?;
        drop(capacity);
        let root = Path::new(&config.camera_recording_storage_root);
        let candidate_path = root.join(&candidate);
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while !candidate_path.exists() {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        assert!(tokio::fs::metadata(&candidate_path).await?.len() > 0);
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        drop(connection);
        tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                let writers: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM recording_writers WHERE session_id=?")
                        .bind(session_id)
                        .fetch_one(&config.db)
                        .await?;
                if writers == 0 {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await??;
        assert_eq!(
            db::camera_recording_segments::get_segment(head.id, &config.db)
                .await?
                .unwrap()
                .file_path
                .as_deref(),
            Some(old_path)
        );
        let is_pending: bool =
            sqlx::query_scalar("SELECT delete_pending FROM recording_files WHERE path=?")
                .bind(&candidate)
                .fetch_one(&config.db)
                .await?;
        assert!(is_pending);
        recover_stale_recordings(&config).await?;
        assert!(!candidate_path.exists());
        assert!(root.join(old_path).exists());
        assert_eq!(
            db::camera_recording_segments::get_segment(head.id, &config.db)
                .await?
                .unwrap()
                .status,
            "ready"
        );
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&config.db).await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn delayed_derivative_cannot_resurrect_cleaned_up_pre_roll_paths() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, session_id) = pre_roll_fixture(15).await?;
        let short = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let camera = db::cameras::get_camera(short.camera_id, &config.db)
            .await?
            .unwrap();
        attach_pre_roll_segment(&config, &camera, &short, Utc::now()).await?;
        let old = db::camera_recording_segments::list_ready_segments(session_id, &config.db)
            .await?
            .into_iter()
            .find(|part| part.segment_index == 0)
            .unwrap();
        let old_path = old.file_path.unwrap();
        wait_for_derivatives(&old_path).await?;
        let preview = recording_preview(&config, &old_path).await?;
        assert!(image::load_from_memory(&preview).is_ok());
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        let delayed = {
            let config = config.clone();
            let source = old_path.clone();
            tokio::spawn(async move {
                // The job kept its old segment and image bytes while another
                // head was published and physical cleanup completed.
                resume_rx.await?;
                let lease = WriterLease::begin_derivative(&source, "preview", &config.db).await?;
                let result = FILE_WRITER
                    .scope(
                        lease.clone(),
                        publish_derivative_file(recording_preview_path(&config, &source), preview),
                    )
                    .await;
                lease.finish().await?;
                result
            })
        };
        extend_pre_roll(&config, session_id, 15).await?;
        let long = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        attach_pre_roll_segment(&config, &camera, &long, Utc::now()).await?;
        let current = db::camera_recording_segments::get_segment(old.id, &config.db)
            .await?
            .unwrap();
        let current_path = current.file_path.as_deref().unwrap();
        wait_for_derivatives(current_path).await?;
        assert_ne!(old_path, current_path);
        assert!(retry_pending_recording_deletes(&config).await?);
        let root = Path::new(&config.camera_recording_storage_root);
        for path in owned_recording_paths(&old_path) {
            assert!(!root.join(path).exists());
        }
        resume_tx.send(()).unwrap();
        assert!(
            delayed.await?.is_err(),
            "stale derivative must not acquire a writer by the reused segment id"
        );
        let restored: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recording_files WHERE path=?")
            .bind(
                recording_preview_path(&config, &old_path)
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .as_ref(),
            )
            .fetch_one(&config.db)
            .await?;
        assert_eq!(restored, 0);
        for path in owned_recording_paths(&old_path) {
            assert!(!root.join(path).exists());
        }
        assert!(root.join(current_path).exists());
        assert!(!recording_thumbnail(&config, current_path).await?.is_empty());
        Ok(())
    }

    async fn wait_for_derivatives(file_path: &str) -> Result<()> {
        // Keep this test's storage alive until its optional native preview and
        // writer lease have completed.
        tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                let pending = RECORDING_DERIVATIVE_JOBS
                    .get()
                    .is_some_and(|jobs| jobs.lock().unwrap().contains(file_path));
                if !pending {
                    break;
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    type RecordingFixture = (
        Arc<AppConfig>,
        crate::core::cameras::TemporaryMedia,
        i64,
        i64,
    );

    async fn fixture(terminal: bool) -> Result<RecordingFixture> {
        fixture_with_pool(terminal, None).await
    }

    async fn fixture_with_pool(
        terminal: bool,
        file_pool: Option<SqlitePoolOptions>,
    ) -> Result<RecordingFixture> {
        let owner = crate::core::cameras::TemporaryMedia::new()?;
        let mut config = crate::test_support::config().await;
        let inner = Arc::get_mut(&mut config).unwrap();
        inner.camera_recording_storage_root = owner
            .path()
            .parent()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        if let Some(options) = file_pool {
            let pool = options
                .connect_with(
                    SqliteConnectOptions::new()
                        .filename(owner.path().with_file_name("recordings.sqlite"))
                        .create_if_missing(true)
                        .journal_mode(SqliteJournalMode::Wal)
                        .busy_timeout(StdDuration::from_millis(30)),
                )
                .await?;
            sqlx::migrate!("./migrations").run(&pool).await?;
            inner.db = pool;
        }
        db::rooms::sync_rooms_from_ha("media_test", "Media", &config.db).await?;
        let camera = db::cameras::add_manual_camera(
            db::cameras::NewCamera {
                name: "camera",
                room_id: 1,
                stream_url: "rtsp://unused",
                snapshot_url: None,
                clip_seconds: 5,
            },
            &config.db,
        )
        .await?;
        let rule_id = db::camera_recording_rules::create_rule(
            db::camera_recording_rules::NewRecordingRule {
                name: "rule",
                camera_id: camera,
                condition_logic: db::camera_recording_rules::ConditionLogic::Any,
                tail_seconds: 5,
                max_segment_seconds: 60,
                cooldown_s: 0,
                retention_days: 1,
                pre_roll_enabled: false,
                pre_roll_seconds: 0,
            },
            &config.db,
        )
        .await?;
        let rule = db::camera_recording_rules::get_rule(rule_id, &config.db)
            .await?
            .unwrap();
        let db::camera_recording_sessions::SessionAction::Created(session) =
            db::camera_recording_sessions::start_or_extend_session(
                &rule,
                "test",
                "test",
                Utc::now() - Duration::seconds(10),
                &config.db,
            )
            .await?
        else {
            panic!("new session expected")
        };
        db::camera_recording_sessions::mark_recording(session, &config.db).await?;
        let segment =
            db::camera_recording_segments::create_segment(session, camera, 0, 5, &config.db)
                .await?;
        register_recording_paths(segment, "segment.mp4", &config.db).await?;
        tokio::fs::write(
            Path::new(&config.camera_recording_storage_root).join("segment.mp4"),
            vec![0u8; 4096],
        )
        .await?;
        if terminal {
            db::camera_recording_segments::mark_ready(
                segment,
                "segment.mp4",
                4096,
                Utc::now(),
                &config.db,
            )
            .await?;
            assert!(
                db::camera_recording_sessions::mark_ready_if_due(session, Utc::now(), &config.db)
                    .await?
            );
        }
        Ok((config, owner, session, segment))
    }

    #[tokio::test]
    async fn pool_timeout_defers_writer_release_and_session_recovery() -> Result<()> {
        let options = SqlitePoolOptions::new()
            .max_connections(1)
            .acquire_timeout(StdDuration::from_millis(80));
        let (config, _owner, session, segment) = fixture_with_pool(false, Some(options)).await?;
        let pool = &config.db;
        let lease = WriterLease::begin(segment, "capture", pool).await?;
        let mut connection = pool.acquire().await?;
        let error = tokio::time::timeout(StdDuration::from_secs(2), lease.finish())
            .await?
            .unwrap_err();
        assert!(matches!(
            error.downcast_ref::<sqlx::Error>(),
            Some(sqlx::Error::PoolTimedOut)
        ));
        assert!(is_transient_recording_db_error(&error));
        assert!(!is_transient_recording_db_error(
            &sqlx::Error::PoolClosed.into()
        ));
        assert!(!is_transient_recording_db_error(
            &sqlx::Error::Io(ErrorKind::PermissionDenied.into()).into()
        ));

        drop(lease);
        let repair = repair_recording_session(session, "interrupted", pool);
        tokio::pin!(repair);
        assert!(
            tokio::time::timeout(StdDuration::from_millis(280), &mut repair)
                .await
                .is_err()
        );
        let writers: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM recording_writers WHERE segment_id=?")
                .bind(segment)
                .fetch_one(&mut *connection)
                .await?;
        assert_eq!(writers, 1);
        drop(connection);

        tokio::time::timeout(StdDuration::from_secs(3), repair).await??;
        let repaired = db::camera_recording_sessions::get_session(session, pool)
            .await?
            .unwrap();
        assert_eq!(repaired.status, "failed");
        let remaining: i64 =
            sqlx::query_scalar("SELECT COUNT(*) FROM recording_writers WHERE segment_id=?")
                .bind(segment)
                .fetch_one(pool)
                .await?;
        assert_eq!(remaining, 0);
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn storage_faults_recover_publication_and_allow_the_next_recording_trigger() -> Result<()>
    {
        use crate::db::camera_recording_rules::{self as rules, ConditionOperator};
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let options = SqlitePoolOptions::new().max_connections(4);
        let (mut config, owner, session_id, first) =
            fixture_with_pool(false, Some(options)).await?;
        let (recording_tx, mut jobs) = mpsc::channel(1);
        let inner = Arc::get_mut(&mut config).unwrap();
        inner.camera_recording_tx = recording_tx;
        // Preview and thumbnail writers have their own tests. In this fixture
        // their background work would compete with recording finalization.
        inner
            .camera_recording_recovery
            .faults
            .skip_derivative_prebuild = true;
        let source = owner.path().with_file_name("local-source.mp4");
        let now = Utc::now();
        crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
            .write_archive_to_file(1, 5, now, now, source.clone())
            .await?;
        let source_bytes = tokio::fs::read(&source).await?;
        assert!(!source_bytes.is_empty());
        let recovery = &config.camera_recording_recovery;
        *recovery.faults.capture_fixture.lock().unwrap() = Some(source);
        sqlx::query(
            "UPDATE camera_recording_rules SET notify_enabled=0, tail_seconds=30 WHERE id=1",
        )
        .execute(&config.db)
        .await?;
        sqlx::query("UPDATE camera_recording_sessions SET stop_after_at=? WHERE id=?")
            .bind(now + Duration::seconds(30))
            .bind(session_id)
            .execute(&config.db)
            .await?;
        segments::mark_ready(first, "segment.mp4", 4096, now, &config.db).await?;
        rules::add_condition(
            rules::NewRecordingCondition {
                rule_id: 1,
                entity_id: "binary_sensor.door",
                operator: ConditionOperator::ChangedTo,
                from_state: None,
                to_state: Some("on"),
                value: None,
            },
            &config.db,
        )
        .await?;

        let bot = Bot::new("123:test");
        recovery.faults.publish.set(10);
        let error = tokio::time::timeout(
            StdDuration::from_secs(5),
            process_recording_job(
                bot.clone(),
                config.clone(),
                RecordingJob {
                    session_id,
                    camera_id: 1,
                },
            ),
        )
        .await
        .context("Recording worker did not report the injected publication fault")?
        .unwrap_err();
        assert!(is_recording_storage_error(&error), "{error:#}");
        let pending = recovery
            .pending
            .get(&RecordingRepairKey {
                automatic_camera: Some(1),
                session_id,
            })
            .unwrap()
            .value()
            .clone();
        let path = pending
            .lock()
            .await
            .publication
            .as_ref()
            .unwrap()
            .path
            .clone();
        let file = recording_file_path(&config, &path);
        let captured = tokio::fs::read(&file).await?;
        assert_eq!(captured, source_bytes);
        assert_eq!(
            segments::list_ready_segments(session_id, &config.db)
                .await?
                .len(),
            1
        );

        recovery.faults.publish.set(0);
        recovery.faults.publish_reply.set(13);
        assert!(recovery.repair_before_trigger(&config, 1).await.is_err());
        assert_eq!(
            segments::list_ready_segments(session_id, &config.db)
                .await?
                .len(),
            2
        );
        recovery.faults.publish_reply.set(0);
        recovery.faults.release.set(10 | (3 << 8));
        assert!(recovery.repair_before_trigger(&config, 1).await.is_err());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM recording_writers WHERE session_id=? AND kind='capture'"
            )
            .bind(session_id)
            .fetch_one(&config.db)
            .await?,
            1
        );
        recovery.faults.release.set(0);
        recovery.faults.repair.set(13);
        recovery.retry_pending(&config).await;
        assert_eq!(
            sessions::get_session(session_id, &config.db)
                .await?
                .unwrap()
                .status,
            "recording"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM recording_writers WHERE session_id=? AND kind='capture'"
            )
            .bind(session_id)
            .fetch_one(&config.db)
            .await?,
            0
        );

        let event = crate::ha::NotifyEvent {
            entity_id: "binary_sensor.door".into(),
            old_state: "off".into(),
            new_state: "on".into(),
            friendly_name: "Door".into(),
            device_class: None,
            received_at: Utc::now(),
        };
        crate::core::camera_recording_matcher::process_event(config.clone(), &event).await?;
        assert!(jobs.try_recv().is_err());
        assert_eq!(config.runtime_status.read().await.ha_rule_failures, 1);

        recovery.faults.repair.set(0);
        let resumed_event = crate::ha::NotifyEvent {
            received_at: Utc::now(),
            ..event
        };
        crate::core::camera_recording_matcher::process_event(config.clone(), &resumed_event)
            .await?;
        let next = jobs.try_recv()?;
        assert_ne!(next.session_id, session_id);
        assert_eq!(
            sessions::get_session(session_id, &config.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        assert!(recovery.pending.is_empty());
        // Stop the fixture on the first resumed publication. The stop takes
        // effect in that transaction, before the worker can admit another part.
        // SQLite triggers cannot bind parameters. The catalog ID is an i64.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            r#"
            CREATE TRIGGER stop_resumed_recording AFTER UPDATE OF status ON camera_recording_segments
            WHEN NEW.session_id = {} AND NEW.segment_index > 0
              AND OLD.status = 'recording' AND NEW.status = 'ready'
            BEGIN
                UPDATE camera_recording_sessions SET stop_requested = 1 WHERE id = NEW.session_id;
            END
            "#,
            next.session_id
        )))
        .execute(&config.db)
        .await?;
        let next_id = next.session_id;
        tokio::time::timeout(
            StdDuration::from_secs(5),
            process_recording_job(bot, config.clone(), next),
        )
        .await
        .context("Recording worker did not finish the resumed capture")??;

        let resumed = sessions::get_session(next_id, &config.db).await?.unwrap();
        assert!(resumed.stop_requested);
        assert_eq!(resumed.status, "ready");
        let next_parts = segments::list_ready_segments(next_id, &config.db).await?;
        assert_eq!(next_parts.len(), 1);
        let next_path = next_parts[0].file_path.as_deref().unwrap();
        assert_ne!(next_path, path);
        assert_eq!(
            next_parts[0].size_bytes,
            Some(i64::try_from(source_bytes.len())?)
        );
        assert!(retry_pending_recording_deletes(&config).await?);
        assert_eq!(
            tokio::fs::read(recording_file_path(&config, next_path)).await?,
            source_bytes
        );
        assert_eq!(tokio::fs::read(&file).await?, captured);
        assert_eq!(
            tokio::fs::read(owner.path().with_file_name("segment.mp4")).await?,
            vec![0; 4096]
        );
        Ok(())
    }

    #[tokio::test]
    async fn manual_archives_resume_from_the_catalog_after_reopening_storage() -> Result<()> {
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let options = SqlitePoolOptions::new().max_connections(2);
        let (config, owner, automatic, _) = fixture_with_pool(true, Some(options)).await?;
        sqlx::query("UPDATE cameras SET archive_manual_clips=1 WHERE id=1")
            .execute(&config.db)
            .await?;
        let source = crate::core::cameras::TemporaryMedia::new()?;
        let now = Utc::now();
        crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
            .write_archive_to_file(1, 5, now, now, source.path().to_path_buf())
            .await?;
        let original = tokio::fs::read(source.path()).await?;
        let size = i64::try_from(original.len())?;

        let faults = &config.camera_recording_recovery.faults;
        faults.publish.set(13);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source.clone()).await?,
            ManualArchiveOutcome::Pending
        ));
        faults.publish.set(0);
        faults.publish_reply.set(10);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source.clone()).await?,
            ManualArchiveOutcome::Pending
        ));
        faults.publish_reply.set(0);
        faults.manual_finish_reply.set(13);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source).await?,
            ManualArchiveOutcome::Pending
        ));
        let ids: Vec<i64> = sqlx::query_scalar(
            "SELECT id FROM camera_recording_sessions WHERE rule_id IS NULL ORDER BY id",
        )
        .fetch_all(&config.db)
        .await?;
        assert_eq!(ids.len(), 3);
        config.camera_recording_recovery.clear_on_shutdown();
        config.db.close().await;
        drop(config);

        let mut restarted = crate::test_support::config().await;
        let config = Arc::get_mut(&mut restarted).unwrap();
        config.camera_recording_storage_root =
            owner.path().parent().unwrap().to_string_lossy().into();
        config.db = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(owner.path().with_file_name("recordings.sqlite")),
            )
            .await?;

        // A temporary startup failure after discovering a valid file cannot
        // send any unprocessed import through generic stale deletion.
        sqlx::query(
            "CREATE TRIGGER pause_manual_recovery BEFORE UPDATE OF status ON camera_recording_sessions
             WHEN NEW.id=(SELECT MIN(id) FROM camera_recording_sessions WHERE rule_id IS NULL)
               AND NEW.status='ready' BEGIN SELECT RAISE(ABORT,'temporary fault'); END",
        )
        .execute(&restarted.db)
        .await?;
        initialize_recording_storage(&restarted).await?;
        assert_eq!(
            sessions::get_session(ids[0], &restarted.db)
                .await?
                .unwrap()
                .status,
            "recovering"
        );
        assert_eq!(
            sessions::get_session(ids[1], &restarted.db)
                .await?
                .unwrap()
                .status,
            "ready"
        );
        sqlx::query("DROP TRIGGER pause_manual_recovery")
            .execute(&restarted.db)
            .await?;
        crate::core::maintenance::cleanup_camera_recordings(&restarted).await;
        assert_eq!(
            sessions::get_session(ids[0], &restarted.db)
                .await?
                .unwrap()
                .status,
            "ready"
        );

        for _ in 0..2 {
            initialize_recording_storage(&restarted).await?;
            for id in &ids {
                assert_eq!(
                    sessions::get_session(*id, &restarted.db)
                        .await?
                        .unwrap()
                        .status,
                    "ready"
                );
                let ready = segments::list_ready_segments(*id, &restarted.db).await?;
                assert_eq!(ready.len(), 1);
                let path = ready[0].file_path.as_deref().unwrap();
                assert_eq!(ready[0].size_bytes, Some(size));
                assert_eq!(
                    tokio::fs::read(recording_file_path(&restarted, path)).await?,
                    original
                );
            }
            assert_eq!(
                sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM recording_writers")
                    .fetch_one(&restarted.db)
                    .await?,
                0
            );
            assert_eq!(
                segments::sum_ready_size_bytes(&restarted.db).await?,
                4096 + 3 * size
            );
            assert_eq!(
                sessions::get_session(automatic, &restarted.db)
                    .await?
                    .unwrap()
                    .status,
                "ready"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn startup_rejects_an_invalid_manual_original_and_keeps_a_complete_legacy_clip(
    ) -> Result<()> {
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, _, _) = fixture(true).await?;
        sqlx::query("UPDATE cameras SET archive_manual_clips=1 WHERE id=1")
            .execute(&config.db)
            .await?;
        let source = crate::core::cameras::TemporaryMedia::new()?;
        let now = Utc::now();
        crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
            .write_archive_to_file(1, 5, now, now, source.path().to_path_buf())
            .await?;
        let original = tokio::fs::read(source.path()).await?;
        let mut cases = Vec::new();
        for kind in [
            "legacy",
            "truncated",
            "partial",
            "corrupt",
            "pending",
            "missing-ready",
            "symlink",
        ] {
            let session_id = sessions::create_manual_session(1, 42, 5, 1, &config.db)
                .await?
                .unwrap();
            let segment = segments::create_segment(session_id, 1, 1, 5, &config.db).await?;
            let relative = format!("2025/08/01/camera_1_session_{session_id}_segment_1.mp4");
            let path = recording_file_path(&config, &relative);
            tokio::fs::create_dir_all(path.parent().unwrap()).await?;
            register_recording_paths(segment, &relative, &config.db).await?;
            match kind {
                "legacy" => tokio::fs::write(&path, &original).await?,
                "truncated" => tokio::fs::write(&path, &original[..original.len() - 1]).await?,
                "partial" => tokio::fs::write(tmp_segment_path(&path), &original).await?,
                "corrupt" => tokio::fs::write(&path, b"not an mp4").await?,
                "pending" => {
                    tokio::fs::write(&path, &original).await?;
                    sqlx::query("UPDATE recording_files SET delete_pending=1 WHERE path=?")
                        .bind(&relative)
                        .execute(&config.db)
                        .await?;
                }
                "missing-ready" => {
                    segments::mark_ready(
                        segment,
                        &relative,
                        i64::try_from(original.len())?,
                        now,
                        &config.db,
                    )
                    .await?
                }
                "symlink" => {
                    #[cfg(unix)]
                    std::os::unix::fs::symlink(source.path(), &path)?;
                }
                _ => unreachable!(),
            }
            cases.push((kind, session_id, path));
        }
        initialize_recording_storage(&config).await?;
        for (kind, id, path) in cases {
            let actual = sessions::get_session(id, &config.db).await?.unwrap();
            if kind == "legacy" {
                assert_eq!(actual.status, "ready");
                assert_eq!(tokio::fs::read(&path).await?, original);
            } else {
                assert_eq!(actual.status, "failed", "{kind}");
                assert!(
                    segments::list_ready_segments(id, &config.db)
                        .await?
                        .is_empty(),
                    "{kind}"
                );
                assert!(!path.exists(), "{kind}");
                assert!(!tmp_segment_path(&path).exists(), "{kind}");
            }
        }
        assert_eq!(tokio::fs::read(source.path()).await?, original);
        Ok(())
    }

    #[tokio::test]
    async fn manual_archives_recover_published_file_and_finalize_exact_sessions() -> Result<()> {
        use crate::db::camera_recording_rules::{self as rules, ConditionOperator};
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let options = SqlitePoolOptions::new().max_connections(4);
        let (mut config, _owner, _, _) = fixture_with_pool(true, Some(options)).await?;
        let (recording_tx, mut jobs) = mpsc::channel(1);
        Arc::get_mut(&mut config).unwrap().camera_recording_tx = recording_tx;
        sqlx::query("UPDATE cameras SET archive_manual_clips=1 WHERE id=1")
            .execute(&config.db)
            .await?;
        rules::add_condition(
            rules::NewRecordingCondition {
                rule_id: 1,
                entity_id: "binary_sensor.door",
                operator: ConditionOperator::ChangedTo,
                from_state: None,
                to_state: Some("on"),
                value: None,
            },
            &config.db,
        )
        .await?;
        let source = crate::core::cameras::TemporaryMedia::new()?;
        let now = Utc::now();
        crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
            .write_archive_to_file(1, 5, now, now, source.path().to_path_buf())
            .await?;
        let original = tokio::fs::read(source.path()).await?;
        let size = i64::try_from(original.len())?;
        let recovery = &config.camera_recording_recovery;

        recovery.faults.publish.set(13);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source.clone()).await?,
            ManualArchiveOutcome::Pending
        ));
        let (key, pending) = {
            let entry = recovery.pending.iter().next().unwrap();
            (*entry.key(), entry.value().clone())
        };
        assert_eq!(key.automatic_camera, None);
        let (segment, path) = {
            let pending = pending.lock().await;
            let publication = pending.publication.as_ref().unwrap();
            (publication.segment_id, publication.path.clone())
        };
        assert_eq!(
            tokio::fs::read(recording_file_path(&config, &path)).await?,
            original
        );
        assert!(
            !sessions::fail_abandoned_session(key.session_id, "interrupted", &config.db).await?
        );
        assert!(segments::list_ready_segments(key.session_id, &config.db)
            .await?
            .is_empty());

        // A manual pending import must not delay admission of automatic jobs.
        crate::core::camera_recording_matcher::process_event(
            config.clone(),
            &crate::ha::NotifyEvent {
                entity_id: "binary_sensor.door".into(),
                old_state: "off".into(),
                new_state: "on".into(),
                friendly_name: "Door".into(),
                device_class: None,
                received_at: now,
            },
        )
        .await?;
        assert_ne!(jobs.try_recv()?.session_id, key.session_id);
        recovery.faults.publish.set(0);
        recovery.faults.publish_reply.set(10);
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        let part = segments::get_segment(segment, &config.db).await?.unwrap();
        assert_eq!(part.status, "ready");
        assert_eq!(part.file_path.as_deref(), Some(path.as_str()));
        assert_eq!(part.size_bytes, Some(size));
        assert!(
            !sessions::finish_manual_session(key.session_id, segment, &path, size, &config.db)
                .await?
        );
        recovery.faults.publish_reply.set(0);
        recovery.faults.release.set(10);
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert!(recovery.pending.contains_key(&key));

        // The native import has stopped. A derivative and a backwards clock
        // must not prevent finalizing this already complete file.
        let derivative = WriterLease::begin_derivative(&path, "preview", &config.db).await?;
        sqlx::query("UPDATE camera_recording_sessions SET stop_after_at=? WHERE id=?")
            .bind(now + Duration::days(1))
            .bind(key.session_id)
            .execute(&config.db)
            .await?;
        recovery.faults.release.set(0);
        recovery.faults.manual_finish_reply.set(13);
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert_eq!(
            sessions::get_session(key.session_id, &config.db)
                .await?
                .unwrap()
                .status,
            "ready"
        );
        assert!(recovery.pending.contains_key(&key));

        recovery.faults.manual_finish_reply.set(0);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source.clone()).await?,
            ManualArchiveOutcome::Saved
        ));
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert!(recovery.pending.is_empty());
        let ready = segments::list_ready_segments(key.session_id, &config.db).await?;
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].file_path.as_deref(), Some(path.as_str()));
        assert_eq!(
            tokio::fs::read(recording_file_path(&config, &path)).await?,
            original
        );
        assert!(
            !sessions::finish_manual_session(
                key.session_id,
                segment,
                "changed.mp4",
                size,
                &config.db
            )
            .await?
        );
        assert!(
            !sessions::finish_manual_session(key.session_id, segment, &path, size + 1, &config.db)
                .await?
        );
        let accounted: Vec<i64> = sqlx::query_scalar(
            "SELECT f.size_bytes FROM recording_files f JOIN camera_recording_sessions r ON r.id=f.session_id WHERE r.rule_id IS NULL AND f.size_bytes>0 ORDER BY r.id",
        ).fetch_all(&config.db).await?;
        assert_eq!(accounted, vec![size, size]);
        derivative.finish().await?;

        recovery.faults.manual_finish_reply.set(13);
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, source).await?,
            ManualArchiveOutcome::Pending
        ));
        let deleted_key = *recovery.pending.iter().next().unwrap().key();
        let ready = segments::list_ready_segments(deleted_key.session_id, &config.db).await?;
        let deleted_path = ready[0].file_path.as_deref().unwrap();
        // Deletion wins after the finalization commit, even if its reply was lost.
        assert!(delete_recording_session_files(&config, deleted_key.session_id).await?);
        recovery.faults.manual_finish_reply.set(0);
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert!(recovery.pending.is_empty());
        assert!(sessions::get_session(deleted_key.session_id, &config.db)
            .await?
            .is_none());
        assert!(!recording_file_path(&config, deleted_path).exists());
        assert!(recording_file_path(&config, &path).exists());
        Ok(())
    }

    #[tokio::test]
    async fn manual_archives_bound_pending_failures_without_a_publishable_file() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, _, _) = fixture(true).await?;
        sqlx::query("UPDATE cameras SET archive_manual_clips=1 WHERE id=1")
            .execute(&config.db)
            .await?;
        let recovery = &config.camera_recording_recovery;
        recovery.faults.repair.set(13);
        let missing_source = crate::core::cameras::TemporaryMedia::new()?;
        assert!(
            archive_manual_clip(config.clone(), 1, 42, 5, missing_source.clone())
                .await
                .is_err()
        );
        let key = {
            let entry = recovery.pending.iter().next().unwrap();
            *entry.key()
        };
        let capacity = recovery.manual_capacity.get().unwrap().clone();
        assert_eq!(capacity.available_permits(), MAX_MANUAL_ARCHIVES - 1);
        let remaining = capacity
            .clone()
            .try_acquire_many_owned(u32::try_from(MAX_MANUAL_ARCHIVES - 1)?)?;
        assert!(matches!(
            archive_manual_clip(config.clone(), 1, 42, 5, missing_source).await?,
            ManualArchiveOutcome::Busy
        ));
        let manual_sessions: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM camera_recording_sessions WHERE rule_id IS NULL",
        )
        .fetch_one(&config.db)
        .await?;
        assert_eq!(manual_sessions, 1);
        drop(remaining);

        recovery.faults.repair.set(0);
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while !recovery.pending.is_empty() {
                crate::core::maintenance::cleanup_camera_recordings(&config).await;
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        assert_eq!(capacity.available_permits(), MAX_MANUAL_ARCHIVES);
        assert_eq!(
            db::camera_recording_sessions::get_session(key.session_id, &config.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&config.db).await?,
            0
        );
        Ok(())
    }

    #[tokio::test]
    async fn dropping_an_unread_publication_reply_keeps_its_recovery() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, owner, session_id, segment_id) = fixture(false).await?;
        let camera = db::cameras::get_camera(1, &config.db).await?.unwrap();
        let path = owner.path().with_file_name("segment.mp4");
        let bytes = b"completed native output";
        tokio::fs::write(tmp_segment_path(&path), bytes).await?;
        let writer = WriterLease::begin(segment_id, "capture", &config.db).await?;
        let recovery = &config.camera_recording_recovery;
        recovery.faults.publish.set(13);
        let publication = queue_capture_publication(
            config.clone(),
            camera,
            CapturedSegment {
                segment_id,
                session_id,
                relative_path: "segment.mp4".into(),
                captured_size_bytes: bytes.len() as u64,
            },
            writer,
        )?;
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while publication.is_empty() {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        drop(publication);
        recovery.faults.publish.set(0);
        recovery.repair_before_trigger(&config, 1).await?;
        assert!(recovery.pending.is_empty());
        assert_eq!(
            db::camera_recording_segments::list_ready_segments(session_id, &config.db)
                .await?
                .len(),
            1
        );
        assert_eq!(tokio::fs::read(path).await?, bytes);
        Ok(())
    }

    #[tokio::test]
    async fn renamed_segment_survives_busy_database_and_cancelled_worker() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let options = SqlitePoolOptions::new().max_connections(4);
        let (config, owner, session, first) = fixture_with_pool(false, Some(options)).await?;
        let pool = config.db.clone();
        db::camera_recording_segments::mark_ready(first, "segment.mp4", 4096, Utc::now(), &pool)
            .await?;
        let current = db::camera_recording_sessions::get_session(session, &pool)
            .await?
            .unwrap();
        let camera = db::cameras::get_camera(current.camera_id, &pool)
            .await?
            .unwrap();
        let segment_id =
            db::camera_recording_segments::create_segment(session, camera.id, 1, 5, &pool).await?;
        let path = "captured.mp4";
        register_recording_paths(segment_id, path, &pool).await?;
        let file = owner.path().with_file_name(path);
        tokio::fs::write(tmp_segment_path(&file), b"already captured").await?;
        let writer = WriterLease::begin(segment_id, "capture", &pool).await?;
        let locked = pool.begin_with("BEGIN IMMEDIATE").await?;
        let publication = queue_capture_publication(
            config.clone(),
            camera.clone(),
            CapturedSegment {
                segment_id,
                session_id: session,
                relative_path: path.into(),
                captured_size_bytes: 16,
            },
            writer,
        )?;
        tokio::time::timeout(StdDuration::from_secs(3), async {
            while tokio::fs::metadata(&file).await.is_err() {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        let busy =
            db::camera_recording_segments::mark_ready(segment_id, path, 16, Utc::now(), &pool)
                .await
                .unwrap_err();
        assert!(is_transient_recording_db_error(&busy));
        assert_eq!(
            db::camera_recording_segments::get_segment(segment_id, &pool)
                .await?
                .unwrap()
                .status,
            "recording"
        );
        drop(publication);
        locked.rollback().await?;
        tokio::time::timeout(StdDuration::from_secs(3), async {
            loop {
                let ready = db::camera_recording_segments::get_segment(segment_id, &pool)
                    .await?
                    .unwrap()
                    .status
                    == "ready";
                let writing: bool = sqlx::query_scalar(
                    "SELECT EXISTS(SELECT 1 FROM recording_writers WHERE segment_id=?)",
                )
                .bind(segment_id)
                .fetch_one(&pool)
                .await?;
                if ready && !writing {
                    return Ok::<(), anyhow::Error>(());
                }
                tokio::time::sleep(StdDuration::from_millis(10)).await;
            }
        })
        .await??;

        db::camera_recording_segments::mark_ready(segment_id, path, 16, Utc::now(), &pool).await?;
        assert!(db::camera_recording_segments::mark_ready(
            segment_id,
            "other.mp4",
            16,
            Utc::now(),
            &pool
        )
        .await
        .is_err());
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&pool).await?,
            0
        );
        assert_eq!(tokio::fs::read(&file).await?, b"already captured");

        let unfinished =
            db::camera_recording_segments::create_segment(session, camera.id, 2, 5, &pool).await?;
        register_recording_paths(unfinished, "unpublished.mp4", &pool).await?;
        let writer = WriterLease::begin(unfinished, "pre_roll", &pool).await?;
        assert!(
            !db::camera_recording_sessions::fail_abandoned_session(session, "interrupted", &pool)
                .await?
        );
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&pool).await?,
            0
        );
        writer.finish().await?;
        let preview = WriterLease::begin_derivative("segment.mp4", "preview", &pool).await?;
        repair_recording_session(session, "interrupted", &pool).await?;
        assert_eq!(
            db::camera_recording_sessions::get_session(session, &pool)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            db::camera_recording_segments::list_ready_segments(session, &pool)
                .await?
                .len(),
            2
        );
        preview.finish().await?;
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(file.is_file());
        assert!(owner.path().with_file_name("segment.mp4").is_file());

        let rule = db::camera_recording_rules::get_rule(current.rule_id.unwrap(), &pool)
            .await?
            .unwrap();
        let action = db::camera_recording_sessions::schedule_recording(
            &rule,
            "next",
            "next",
            Utc::now(),
            None,
            &pool,
        )
        .await?;
        assert!(
            matches!(action, db::camera_recording_sessions::SessionAction::Created(id) if id != session)
        );
        pool.close().await;
        Ok(())
    }

    #[tokio::test]
    async fn active_delete_is_rejected_and_late_publication_is_accounted() -> Result<()> {
        let (config, _owner, session, segment) = fixture(false).await?;
        assert!(delete_recording_session_files(&config, session)
            .await
            .is_err());
        assert!(
            db::camera_recording_sessions::soft_delete_session(session, &config.db)
                .await
                .is_err()
        );
        let path = Path::new(&config.camera_recording_storage_root).join("segment.mp4");
        assert!(path.exists());
        sqlx::query("UPDATE camera_recording_segments SET deleted_at=CURRENT_TIMESTAMP,status='deleted' WHERE id=?").bind(segment).execute(&config.db).await?;
        assert!(db::camera_recording_segments::mark_ready(
            segment,
            "segment.mp4",
            4096,
            Utc::now(),
            &config.db
        )
        .await
        .is_err());
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn cleanup_candidate_pinned_after_selection_keeps_metadata_and_file() -> Result<()> {
        let (config, _owner, session, _) = fixture(true).await?;
        sqlx::query("UPDATE camera_recording_sessions SET expires_at=? WHERE id=?")
            .bind(Utc::now() - Duration::days(1))
            .bind(session)
            .execute(&config.db)
            .await?;
        let expired = db::camera_recording_sessions::expired_session_ids(&config.db).await?;
        let quota = db::camera_recording_segments::oldest_quota_candidate(&config.db).await?;
        assert_eq!(expired, vec![session]);
        assert_eq!(quota, Some(session));
        assert!(db::camera_recording_sessions::toggle_pin(session, 1, &config.db).await?);
        // Both cleanup candidate reads are now stale. Neither path may mark files pending.
        for candidate in expired.into_iter().chain(quota) {
            assert!(delete_recording_session_files_if_unpinned(&config, candidate).await?);
            assert_eq!(
                db::camera_recording_segments::pending_file_count(&config.db).await?,
                0
            );
            assert!(Path::new(&config.camera_recording_storage_root)
                .join("segment.mp4")
                .exists());
            let current = db::camera_recording_sessions::get_session(session, &config.db)
                .await?
                .unwrap();
            assert_eq!(current.status, "ready");
            assert!(current.pinned_at.is_some());
        }
        // An explicit user deletion retains its original pinned-file behavior.
        assert!(delete_recording_session_files(&config, session).await?);
        assert!(!Path::new(&config.camera_recording_storage_root)
            .join("segment.mp4")
            .exists());
        Ok(())
    }

    #[tokio::test]
    async fn archive_rebuilds_an_invalid_cover_from_a_wide_recording() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, session, _segment) = fixture(true).await?;
        let source = "segment.mp4";
        let history = crate::core::camera_pre_roll::prepared_wide_preview_for_test()?;
        let now = Utc::now();
        history
            .write_archive_to_file(1, 1, now, now, recording_file_path(&config, source))
            .await?;

        let mut legacy = Vec::new();
        JpegEncoder::new(&mut legacy).encode(
            &[80; 640 * 16 * 3],
            640,
            16,
            image::ColorType::Rgb8.into(),
        )?;
        let path = recording_preview_path(&config, source);
        tokio::fs::write(&path, legacy).await?;
        let segments =
            db::camera_recording_segments::list_ready_segments(session, &config.db).await?;
        assert!(matches!(
            first_cached_recording_preview_lookup(&config, &segments).await,
            CachedRecordingPreview::Missing(relative) if relative == source
        ));

        let preview = recording_preview(&config, source).await?;
        crate::core::cameras::check_telegram_photo(&preview)?;
        let image = image::load_from_memory(&preview)?;
        assert_eq!((image.width(), image.height()), (640, 32));
        assert_eq!(
            cached_recording_preview(&config, source).await?,
            Some(preview)
        );
        Ok(())
    }

    #[tokio::test]
    async fn archive_thumbnail_replaces_corrupt_or_oversized_cached_jpeg() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (config, _owner, _session, _segment) = fixture(true).await?;
        let source = "segment.mp4";
        let mut preview = Vec::new();
        JpegEncoder::new(&mut preview).encode(
            &[80; 480 * 160 * 3],
            480,
            160,
            ColorType::Rgb8.into(),
        )?;
        tokio::fs::write(recording_preview_path(&config, source), &preview).await?;
        let thumbnail_path = recording_file_path(
            &config,
            thumbnail_path_for_video(Path::new(source))
                .to_str()
                .unwrap(),
        );

        for invalid in [vec![0xff, 0xd8, 0xff, 0xd9], preview] {
            assert!(is_telegram_thumbnail_size(&invalid));
            tokio::fs::write(&thumbnail_path, &invalid).await?;
            assert!(read_cached_recording_thumbnail(&thumbnail_path)
                .await?
                .is_none());

            let repaired = recording_thumbnail(&config, source).await?;
            let image = image::load_from_memory_with_format(&repaired, ImageFormat::Jpeg)?;
            assert!(image.width() <= 320 && image.height() <= 320);
            assert_eq!(tokio::fs::read(&thumbnail_path).await?, repaired);
            assert_eq!(recording_thumbnail(&config, source).await?, repaired);
        }
        Ok(())
    }

    #[tokio::test]
    async fn contending_preview_reuses_the_active_writers_publication() -> Result<()> {
        let (config, _owner, _session, _segment) = fixture(true).await?;
        let source = "segment.mp4";
        let preview_path = recording_preview_path(&config, source);
        let writer = WriterLease::begin_derivative(source, "preview", &config.db).await?;
        let preview = recording_preview(&config, source);
        tokio::pin!(preview);
        tokio::select! {
            outcome = &mut preview => panic!("Contender returned before publication: {outcome:?}"),
            _ = tokio::time::sleep(StdDuration::from_millis(100)) => {}
        }

        let temporary = preview_path.with_extension("tmp.jpg");
        let winner = crate::bot::utils::UI_PLACEHOLDER_BYTES;
        tokio::fs::write(&temporary, winner).await?;
        tokio::fs::rename(temporary, preview_path).await?;
        assert_eq!(preview.await?, winner);
        writer.finish().await?;
        Ok(())
    }

    #[tokio::test]
    async fn preview_rechecks_cache_after_acquiring_the_writer_lease() -> Result<()> {
        let (config, _owner, _session, _segment) = fixture(true).await?;
        let source = "segment.mp4";
        let connection = config.db.acquire().await?;
        let preview = recording_preview(&config, source);
        tokio::pin!(preview);
        tokio::select! {
            outcome = &mut preview => panic!("Preview returned before acquiring lease: {outcome:?}"),
            _ = tokio::time::sleep(StdDuration::from_millis(100)) => {}
        }

        let published = crate::bot::utils::UI_PLACEHOLDER_BYTES;
        tokio::fs::write(recording_preview_path(&config, source), published).await?;
        drop(connection);
        assert_eq!(preview.await?, published);
        Ok(())
    }

    #[tokio::test]
    async fn registered_preview_writer_delays_final_delete_and_blocks_later_writers() -> Result<()>
    {
        let (config, _owner, session, segment) = fixture(true).await?;
        let writer =
            db::camera_recording_segments::begin_writer(segment, "preview", &config.db).await?;
        assert!(!delete_recording_session_files(&config, session).await?);
        assert!(
            db::camera_recording_segments::begin_writer(segment, "thumbnail", &config.db)
                .await
                .is_err()
        );
        let preview = Path::new(&config.camera_recording_storage_root).join("segment.preview.jpg");
        tokio::fs::write(&preview, b"late writer result").await?;
        assert!(!retry_pending_recording_deletes(&config).await?);
        assert!(preview.exists());
        db::camera_recording_segments::finish_writer(writer, &config.db).await?;
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(!preview.exists());
        assert!(delete_recording_session_files(&config, session).await?);
        Ok(())
    }

    #[tokio::test]
    async fn archive_read_lease_matches_the_published_file_and_allows_parallel_readers(
    ) -> Result<()> {
        let (config, _owner, session, segment) = fixture(true).await?;
        let pool = &config.db;
        for (camera, session, segment, path) in [
            (2, session, segment, "segment.mp4"),
            (1, session + 1, segment, "segment.mp4"),
            (1, session, segment + 1, "segment.mp4"),
            (1, session, segment, "segment.preview.jpg"),
        ] {
            assert!(
                ArchiveReadLease::begin(pool, camera, session, segment, path)
                    .await?
                    .is_none()
            );
        }
        let first = ArchiveReadLease::begin(pool, 1, session, segment, "segment.mp4")
            .await?
            .unwrap();
        let second = ArchiveReadLease::begin(pool, 1, session, segment, "segment.mp4")
            .await?
            .unwrap();

        let root = Path::new(&config.camera_recording_storage_root);
        let preview = root.join("segment.preview.jpg");
        tokio::fs::write(&preview, b"preview").await?;
        assert!(!delete_recording_session_files_if_unpinned(&config, session).await?);
        assert!(!preview.exists());
        assert!(root.join("segment.mp4").exists());
        assert!(
            ArchiveReadLease::begin(pool, 1, session, segment, "segment.mp4")
                .await?
                .is_none()
        );

        drop(first);
        drop(second);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            while !retry_pending_recording_deletes(&config).await? {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
            Ok::<_, anyhow::Error>(())
        })
        .await??;
        assert!(!root.join("segment.mp4").exists());
        Ok(())
    }

    #[tokio::test]
    async fn cancelled_archive_read_remains_owned_by_native_work() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        for batch in [false, true] {
            let (config, _owner, session, segment) = fixture(true).await?;
            let path = Path::new(&config.camera_recording_storage_root).join("segment.mp4");
            let source = if batch {
                let batch = ArchiveReadBatch::begin(&config.db, 1, session)
                    .await?
                    .unwrap();
                batch.open_part(&config, 0).await.unwrap().0
            } else {
                let lease = ArchiveReadLease::begin(&config.db, 1, session, segment, "segment.mp4")
                    .await?
                    .unwrap();
                crate::core::cameras::VideoSource::Archive {
                    path: path.clone(),
                    _lease: lease,
                }
            };
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let task = tokio::spawn(async move {
                crate::core::cameras::run_local_media_job(move || {
                    let _ = started_tx.send(());
                    release_rx.recv_timeout(StdDuration::from_secs(5))?;
                    std::fs::File::open(source.path())?;
                    Ok(())
                })
                .await
            });
            tokio::time::timeout(StdDuration::from_secs(2), started_rx).await??;
            task.abort();
            let _ = task.await;
            assert!(!delete_recording_session_files_if_unpinned(&config, session).await?);
            assert!(path.exists());
            release_tx.send(())?;
            tokio::time::timeout(StdDuration::from_secs(2), async {
                while !retry_pending_recording_deletes(&config).await? {
                    tokio::time::sleep(StdDuration::from_millis(5)).await;
                }
                Ok::<_, anyhow::Error>(())
            })
            .await??;
            assert!(!path.exists());
        }
        Ok(())
    }

    #[tokio::test]
    async fn archive_read_lease_from_interrupted_process_is_recovered_at_startup() -> Result<()> {
        let (config, _owner, session, segment) = fixture(true).await?;
        assert!(db::camera_recording_segments::begin_reader(
            1,
            session,
            segment,
            "segment.mp4",
            &config.db,
        )
        .await?
        .is_some());
        assert!(
            db::camera_recording_segments::begin_session_reader(1, session, &config.db)
                .await?
                .is_some()
        );
        assert!(!delete_recording_session_files_if_unpinned(&config, session).await?);
        let path = Path::new(&config.camera_recording_storage_root).join("segment.mp4");
        assert!(path.exists());
        recover_stale_recordings(&config).await?;
        assert!(!path.exists());
        Ok(())
    }

    #[tokio::test]
    async fn unlink_failure_survives_restart_and_keeps_bytes_until_retry() -> Result<()> {
        let (config, _owner, session, _) = fixture(true).await?;
        let video = Path::new(&config.camera_recording_storage_root).join("segment.mp4");
        // A directory at an owned file path provides a deterministic unlink
        // failure even when tests run with an account bypassing file modes.
        tokio::fs::remove_file(&video).await?;
        tokio::fs::create_dir(&video).await?;
        assert!(!delete_recording_session_files(&config, session).await?);
        let row: (i64, String) = sqlx::query_as(
            "SELECT attempts,last_error FROM recording_files WHERE path='segment.mp4'",
        )
        .fetch_one(&config.db)
        .await?;
        assert_eq!(row.0, 1);
        assert!(!row.1.is_empty());
        assert!(
            db::camera_recording_sessions::get_session(session, &config.db)
                .await?
                .is_none()
        );
        assert!(!retry_pending_recording_deletes(&config).await?);
        tokio::fs::remove_dir(&video).await?;
        sqlx::query("UPDATE recording_files SET retry_at=NULL")
            .execute(&config.db)
            .await?;
        recover_stale_recordings(&config).await?;
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&config.db).await?,
            0
        );
        assert!(delete_recording_session_files(&config, session).await?);
        Ok(())
    }

    #[tokio::test]
    async fn automatic_archive_restores_a_completed_part_after_reopening_storage() -> Result<()> {
        use crate::db::camera_recording_rules::{self as rules, ConditionOperator};
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let options = SqlitePoolOptions::new().max_connections(2);
        let (config, owner, session, first) = fixture_with_pool(false, Some(options)).await?;
        let camera = db::cameras::get_camera(1, &config.db).await?.unwrap();
        let now = Utc::now();
        segments::mark_ready(first, "segment.mp4", 4096, now, &config.db).await?;
        let source = crate::core::cameras::TemporaryMedia::new()?;
        crate::core::camera_pre_roll::prepared_history_for_test(now, 5)?
            .write_archive_to_file(1, 5, now, now, source.path().to_path_buf())
            .await?;
        let original = tokio::fs::read(source.path()).await?;

        let mut paths = Vec::new();
        for index in 1..=4 {
            let segment =
                segments::create_segment(session, camera.id, index, 5, &config.db).await?;
            let path = format!(
                "2025/08/01/camera_{}_session_{session}_segment_{index}.mp4",
                camera.id
            );
            register_recording_paths(segment, &path, &config.db).await?;
            let final_path = recording_file_path(&config, &path);
            tokio::fs::create_dir_all(final_path.parent().unwrap()).await?;
            paths.push((segment, path, final_path));
        }
        let (captured_segment, captured_path, captured_file) = &paths[0];
        tokio::fs::write(tmp_segment_path(captured_file), &original).await?;
        let writer = WriterLease::begin(*captured_segment, "capture", &config.db).await?;
        config.camera_recording_recovery.faults.publish.set(10);
        let result = queue_capture_publication(
            config.clone(),
            camera,
            CapturedSegment {
                segment_id: *captured_segment,
                session_id: session,
                relative_path: captured_path.clone(),
                captured_size_bytes: u64::try_from(original.len())?,
            },
            writer,
        )?;
        let error = tokio::time::timeout(StdDuration::from_secs(3), result)
            .await??
            .unwrap_err();
        assert!(is_recording_storage_error(&error));
        assert_eq!(tokio::fs::read(captured_file).await?, original);

        let (partial_segment, _, partial_file) = &paths[1];
        let partial_tmp = tmp_segment_path(partial_file);
        tokio::fs::write(&partial_tmp, &original).await?;
        segments::begin_writer(*partial_segment, "capture", &config.db).await?;
        let (_, pending_path, pending_file) = &paths[2];
        tokio::fs::write(pending_file, &original).await?;
        sqlx::query("UPDATE recording_files SET delete_pending=1 WHERE path=?")
            .bind(pending_path)
            .execute(&config.db)
            .await?;
        let (healthy_segment, _, healthy_file) = &paths[3];
        tokio::fs::write(healthy_file, &original).await?;

        assert!(!config.camera_recording_recovery.pending.is_empty());
        config.camera_recording_recovery.clear_on_shutdown();
        config.db.close().await;
        drop(config);
        let mut restarted = crate::test_support::config().await;
        let inner = Arc::get_mut(&mut restarted).unwrap();
        let (recording_tx, recording_rx) = mpsc::channel(1);
        inner.camera_recording_tx = recording_tx;
        inner.camera_recording_storage_root =
            owner.path().parent().unwrap().to_string_lossy().into();
        inner.db = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(owner.path().with_file_name("recordings.sqlite")),
            )
            .await?;
        *inner
            .camera_recording_recovery
            .faults
            .capture_fixture
            .lock()
            .unwrap() = Some(source.path());

        sqlx::query(
            "CREATE TRIGGER pause_archive_recovery BEFORE UPDATE OF status ON camera_recording_segments
             WHEN OLD.segment_index=1 AND NEW.status='ready'
               AND EXISTS(SELECT 1 FROM camera_recording_sessions r WHERE r.id=OLD.session_id AND r.status='recovering')
             BEGIN SELECT RAISE(ABORT,'one startup write failed'); END",
        )
        .execute(&restarted.db)
        .await?;
        sqlx::query(
            "CREATE TRIGGER pause_archive_accounting BEFORE UPDATE OF size_bytes ON recording_files
             WHEN EXISTS(SELECT 1 FROM camera_recording_segments s JOIN camera_recording_sessions r ON r.id=s.session_id
                         WHERE s.id=NEW.segment_id AND s.segment_index=1 AND r.status='recovering')
             BEGIN SELECT RAISE(ABORT,'one startup size write failed'); END",
        ).execute(&restarted.db).await?;
        // A second startup still sees the same pending ownership. The valid
        // sibling is already usable, while unrelated tmp/pending files can be removed.
        for _ in 0..2 {
            initialize_recording_storage(&restarted).await?;
            assert_eq!(
                sessions::get_session(session, &restarted.db)
                    .await?
                    .unwrap()
                    .status,
                "recovering"
            );
            assert_eq!(
                segments::get_segment(*healthy_segment, &restarted.db)
                    .await?
                    .unwrap()
                    .status,
                "ready"
            );
            assert_eq!(tokio::fs::read(healthy_file).await?, original);
            assert_eq!(tokio::fs::read(captured_file).await?, original);
            assert!(!partial_tmp.exists() && !partial_file.exists() && !pending_file.exists());
        }

        sqlx::query(
            "UPDATE camera_recording_sessions SET expires_at=datetime('now','-1 day') WHERE id=?",
        )
        .bind(session)
        .execute(&restarted.db)
        .await?;
        sqlx::query("UPDATE recording_files SET size_bytes=2097152 WHERE path='segment.mp4'")
            .execute(&restarted.db)
            .await?;
        db::settings::set_i64(
            db::settings::CAMERA_RECORDING_MAX_STORAGE_MB,
            1,
            &restarted.db,
        )
        .await?;
        assert!(sessions::expired_session_ids(&restarted.db)
            .await?
            .is_empty());
        assert!(segments::oldest_quota_candidate(&restarted.db)
            .await?
            .is_none());
        assert!(!sessions::soft_delete_session_if_unpinned(session, &restarted.db).await?);
        crate::core::maintenance::cleanup_camera_recordings(&restarted).await;
        assert_eq!(tokio::fs::read(captured_file).await?, original);
        let pending: bool =
            sqlx::query_scalar("SELECT delete_pending FROM recording_files WHERE path=?")
                .bind(captured_path)
                .fetch_one(&restarted.db)
                .await?;
        assert!(!pending);
        db::settings::set_i64(
            db::settings::CAMERA_RECORDING_MAX_STORAGE_MB,
            0,
            &restarted.db,
        )
        .await?;
        sqlx::query(
            "UPDATE camera_recording_sessions SET expires_at=datetime('now','+1 day') WHERE id=?",
        )
        .bind(session)
        .execute(&restarted.db)
        .await?;

        sqlx::query("UPDATE camera_recording_rules SET notify_enabled=0")
            .execute(&restarted.db)
            .await?;
        rules::add_condition(
            rules::NewRecordingCondition {
                rule_id: 1,
                entity_id: "binary_sensor.door",
                operator: ConditionOperator::ChangedTo,
                from_state: None,
                to_state: Some("on"),
                value: None,
            },
            &restarted.db,
        )
        .await?;
        let cancel = CancellationToken::new();
        let worker = spawn_recording_worker(
            recording_rx,
            Bot::new("123:test"),
            restarted.clone(),
            cancel.clone(),
        );
        crate::core::camera_recording_matcher::process_event(
            restarted.clone(),
            &crate::ha::NotifyEvent {
                entity_id: "binary_sensor.door".into(),
                old_state: "off".into(),
                new_state: "on".into(),
                friendly_name: "Door".into(),
                device_class: None,
                received_at: Utc::now(),
            },
        )
        .await?;
        let live = sessions::get_active_camera_session(1, &restarted.db)
            .await?
            .unwrap();
        assert_ne!(live.id, session);
        let live_path = tokio::time::timeout(StdDuration::from_secs(5), async {
            loop {
                if let Some(part) = segments::list_ready_segments(live.id, &restarted.db)
                    .await?
                    .first()
                {
                    return Ok::<_, anyhow::Error>(part.file_path.clone().unwrap());
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await??;
        assert_eq!(
            tokio::fs::read(recording_file_path(&restarted, &live_path)).await?,
            original
        );
        sessions::request_stop(live.id, &restarted.db).await?;
        cancel.cancel();
        tokio::time::timeout(StdDuration::from_secs(5), worker).await??;
        assert_eq!(
            sessions::get_session(live.id, &restarted.db)
                .await?
                .unwrap()
                .status,
            "ready"
        );

        sqlx::query("DROP TRIGGER pause_archive_recovery")
            .execute(&restarted.db)
            .await?;
        sqlx::query("DROP TRIGGER pause_archive_accounting")
            .execute(&restarted.db)
            .await?;
        crate::core::maintenance::cleanup_camera_recordings(&restarted).await;
        assert_eq!(
            sessions::get_session(session, &restarted.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );

        for _ in 0..2 {
            initialize_recording_storage(&restarted).await?;
            let restored = sessions::get_session(session, &restarted.db)
                .await?
                .unwrap();
            assert_eq!(restored.status, "failed");
            assert!(restored.notification_sent_at.is_none());
            assert!(sessions::get_active_camera_session(1, &restarted.db)
                .await?
                .is_none());
            let ready = segments::list_ready_segments(session, &restarted.db).await?;
            assert_eq!(
                ready.iter().map(|part| part.id).collect::<Vec<_>>(),
                vec![first, *captured_segment, *healthy_segment]
            );
            assert_eq!(ready[1].file_path.as_deref(), Some(captured_path.as_str()));
            assert_eq!(ready[1].size_bytes, Some(i64::try_from(original.len())?));
            assert_eq!(tokio::fs::read(captured_file).await?, original);
            assert_eq!(
                tokio::fs::read(owner.path().with_file_name("segment.mp4")).await?,
                vec![0; 4096]
            );
            assert!(!partial_tmp.exists() && !partial_file.exists() && !pending_file.exists());
            let old_size: i64 = sqlx::query_scalar(
                "SELECT SUM(size_bytes) FROM recording_files WHERE session_id=?",
            )
            .bind(session)
            .fetch_one(&restarted.db)
            .await?;
            assert_eq!(old_size, 4096 + 2 * i64::try_from(original.len())?);
        }
        Ok(())
    }

    #[tokio::test]
    async fn archive_retry_batches_move_past_persistent_session_failures() -> Result<()> {
        use crate::db::camera_recording_sessions as sessions;

        let (config, _owner, _, _) = fixture(true).await?;
        sqlx::query("UPDATE cameras SET archive_manual_clips=1 WHERE id=1")
            .execute(&config.db)
            .await?;
        let mut ids = Vec::new();
        for _ in 0..17 {
            ids.push(
                sessions::create_manual_session(1, 42, 5, 1, &config.db)
                    .await?
                    .unwrap(),
            );
        }
        sessions::begin_startup_recovery(&config.db).await?;
        sqlx::query(
            "CREATE TRIGGER pause_archive_finalizer BEFORE UPDATE OF status ON camera_recording_sessions
             WHEN OLD.status='recovering' AND NEW.status='failed'
               AND OLD.id<(SELECT MAX(id) FROM camera_recording_sessions)
             BEGIN SELECT RAISE(ABORT,'one batch cannot be finalized'); END",
        ).execute(&config.db).await?;

        let recovery = &config.camera_recording_recovery;
        recovery.retry_startup_recovery(&config).await?;
        assert_eq!(*recovery.startup_cursor.lock().await, ids[15]);
        recovery.retry_startup_recovery(&config).await?;
        assert_eq!(
            sessions::get_session(ids[16], &config.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        assert_eq!(
            sessions::get_session(ids[0], &config.db)
                .await?
                .unwrap()
                .status,
            "recovering"
        );
        sqlx::query("DROP TRIGGER pause_archive_finalizer")
            .execute(&config.db)
            .await?;
        recovery.retry_startup_recovery(&config).await?;
        assert!(sessions::interrupted_session_ids(0, &config.db)
            .await?
            .is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn unavailable_archive_root_fails_before_changing_catalog_ownership() -> Result<()> {
        use crate::db::{
            camera_recording_segments as segments, camera_recording_sessions as sessions,
        };

        let (mut config, owner, session, segment) = fixture(false).await?;
        let original_root = config.camera_recording_storage_root.clone();
        tokio::fs::write(owner.path(), b"not an archive root").await?;
        Arc::get_mut(&mut config)
            .unwrap()
            .camera_recording_storage_root = owner.path().to_string_lossy().into();
        segments::begin_writer(segment, "capture", &config.db).await?;
        assert!(initialize_recording_storage(&config).await.is_err());
        assert_eq!(
            sessions::get_session(session, &config.db)
                .await?
                .unwrap()
                .status,
            "recording"
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM recording_writers")
                .fetch_one(&config.db)
                .await?,
            1
        );
        assert!(Path::new(&original_root).join("segment.mp4").is_file());
        Ok(())
    }

    #[tokio::test]
    async fn crash_after_publication_before_database_ready_is_recovered() -> Result<()> {
        let (config, _owner, _session, segment) = fixture(false).await?;
        db::camera_recording_segments::begin_writer(segment, "capture", &config.db).await?;
        let video = Path::new(&config.camera_recording_storage_root).join("segment.mp4");
        assert!(video.exists()); // rename completed; mark_ready did not run.
        recover_stale_recordings(&config).await?;
        assert!(!video.exists());
        let writers: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM recording_writers")
            .fetch_one(&config.db)
            .await?;
        assert_eq!(writers, 0);
        Ok(())
    }

    #[tokio::test]
    async fn empty_recording_never_reports_ready_and_paths_cannot_escape_root() -> Result<()> {
        let (config, owner, session, _segment) = fixture(false).await?;
        assert!(
            db::camera_recording_sessions::mark_ready_if_due(session, Utc::now(), &config.db)
                .await?
        );
        assert_eq!(
            db::camera_recording_sessions::get_session(session, &config.db)
                .await?
                .unwrap()
                .status,
            "failed"
        );
        let root = owner.path().parent().unwrap().canonicalize()?;
        assert!(remove_owned_recording_file(&root, "../outside.mp4")
            .await
            .is_err());
        assert!(remove_owned_recording_file(&root, "/outside.mp4")
            .await
            .is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(std::env::temp_dir(), root.join("escape"))?;
            assert!(remove_owned_recording_file(&root, "escape/anything.mp4")
                .await
                .is_err());
        }
        Ok(())
    }
    #[tokio::test]
    async fn cancelled_writer_releases_only_after_native_completion_without_restart() -> Result<()>
    {
        let (config, _owner, session, segment) = fixture(true).await?;
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let native_release = release.clone();
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let task_config = config.clone();
        let task = tokio::spawn(async move {
            let writer = WriterLease::begin(segment, "cancelled_preview", &task_config.db).await?;
            let output =
                Path::new(&task_config.camera_recording_storage_root).join("segment.preview.jpg");
            FILE_WRITER
                .scope(writer, async move {
                    crate::core::cameras::run_local_media_job(move || {
                        let _ = started_tx.send(());
                        while !native_release.load(std::sync::atomic::Ordering::Acquire) {
                            std::thread::sleep(StdDuration::from_millis(1));
                        }
                        std::fs::write(output, b"late native write")?;
                        Ok(())
                    })
                    .await
                })
                .await
        });
        started_rx.await?;
        task.abort();
        let _ = task.await;
        assert!(!delete_recording_session_files(&config, session).await?);
        release.store(true, std::sync::atomic::Ordering::Release);
        tokio::time::timeout(StdDuration::from_secs(2), async {
            loop {
                let count: i64 =
                    sqlx::query_scalar("SELECT COUNT(*) FROM recording_writers WHERE segment_id=?")
                        .bind(segment)
                        .fetch_one(&config.db)
                        .await?;
                if count == 0 {
                    break Ok::<_, anyhow::Error>(());
                }
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await??;
        assert!(retry_pending_recording_deletes(&config).await?);
        assert!(!Path::new(&config.camera_recording_storage_root)
            .join("segment.preview.jpg")
            .exists());
        Ok(())
    }

    #[tokio::test]
    async fn path_registration_rejects_foreign_owner_and_unregistered_publication() -> Result<()> {
        let (config, _owner, session, original) = fixture(false).await?;
        let camera: i64 =
            sqlx::query_scalar("SELECT camera_id FROM camera_recording_sessions WHERE id=?")
                .bind(session)
                .fetch_one(&config.db)
                .await?;
        let second =
            db::camera_recording_segments::create_segment(session, camera, 1, 5, &config.db)
                .await?;
        assert!(register_recording_paths(second, "segment.mp4", &config.db)
            .await
            .is_err());
        assert!(db::camera_recording_segments::mark_ready(
            second,
            "unknown.mp4",
            100,
            Utc::now(),
            &config.db
        )
        .await
        .is_err());
        let owner: i64 =
            sqlx::query_scalar("SELECT segment_id FROM recording_files WHERE path='segment.mp4'")
                .fetch_one(&config.db)
                .await?;
        assert_eq!(owner, original);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_quota_cleanup_does_not_hide_more_archives_after_unlink_failure() -> Result<()>
    {
        let (config, _owner, first, _) = fixture(true).await?;
        let rule = db::camera_recording_rules::get_rule(1, &config.db)
            .await?
            .unwrap();
        let db::camera_recording_sessions::SessionAction::Created(second) =
            db::camera_recording_sessions::start_or_extend_session(
                &rule,
                "second",
                "second",
                Utc::now(),
                &config.db,
            )
            .await?
        else {
            panic!("new session expected")
        };
        db::camera_recording_sessions::mark_recording(second, &config.db).await?;
        let segment =
            db::camera_recording_segments::create_segment(second, rule.camera_id, 0, 5, &config.db)
                .await?;
        register_recording_paths(segment, "second.mp4", &config.db).await?;
        let root = Path::new(&config.camera_recording_storage_root);
        tokio::fs::write(root.join("second.mp4"), vec![0u8; 600_000]).await?;
        db::camera_recording_segments::mark_ready(
            segment,
            "second.mp4",
            600_000,
            Utc::now(),
            &config.db,
        )
        .await?;
        db::camera_recording_sessions::request_stop(second, &config.db).await?;
        db::camera_recording_sessions::mark_ready_if_due(second, Utc::now(), &config.db).await?;
        sqlx::query("UPDATE recording_files SET size_bytes=600000 WHERE path='segment.mp4'")
            .execute(&config.db)
            .await?;
        tokio::fs::remove_file(root.join("segment.mp4")).await?;
        tokio::fs::create_dir(root.join("segment.mp4")).await?;
        db::settings::set_i64(db::settings::CAMERA_RECORDING_MAX_STORAGE_MB, 1, &config.db).await?;
        for _ in 0..3 {
            crate::core::maintenance::cleanup_camera_recordings(&config).await;
            assert!(
                db::camera_recording_sessions::get_session(second, &config.db)
                    .await?
                    .is_some()
            );
            assert!(root.join("second.mp4").exists());
        }
        assert!(
            db::camera_recording_sessions::get_session(first, &config.db)
                .await?
                .is_none()
        );
        tokio::fs::remove_dir(root.join("segment.mp4")).await?;
        sqlx::query("UPDATE recording_files SET retry_at=NULL")
            .execute(&config.db)
            .await?;
        crate::core::maintenance::cleanup_camera_recordings(&config).await;
        assert_eq!(
            db::camera_recording_segments::pending_file_count(&config.db).await?,
            0
        );
        assert!(
            db::camera_recording_sessions::get_session(second, &config.db)
                .await?
                .is_some()
        );
        Ok(())
    }
    #[tokio::test]
    async fn archive_attachment_becomes_ready_while_both_compression_slots_are_busy() -> Result<()>
    {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (mut config, _owner, session_id, main_segment) = fixture(false).await?;
        Arc::get_mut(&mut config).unwrap().camera_pre_roll_registry =
            Arc::new(crate::core::camera_pre_roll::prepared_registry_for_test()?);
        sqlx::query("UPDATE camera_recording_segments SET segment_index=1 WHERE id=?")
            .bind(main_segment)
            .execute(&config.db)
            .await?;
        sqlx::query("UPDATE camera_recording_sessions SET pre_roll_seconds=1 WHERE id=?")
            .bind(session_id)
            .execute(&config.db)
            .await?;
        let session = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        let camera = db::cameras::get_camera(session.camera_id, &config.db)
            .await?
            .unwrap();
        let local_capacity = crate::core::cameras::reserve_local_media_capacity_for_test().await?;
        tokio::time::timeout(
            StdDuration::from_secs(1),
            attach_pre_roll_segment(&config, &camera, &session, Utc::now()),
        )
        .await??;
        let segments =
            db::camera_recording_segments::list_session_segments(session_id, &config.db).await?;
        let head = segments
            .iter()
            .find(|segment| segment.segment_index == 0)
            .unwrap();
        assert_eq!(head.status, "ready");
        assert!(head.error.is_none());
        let file_path = head.file_path.as_deref().unwrap();
        assert!(
            tokio::fs::metadata(Path::new(&config.camera_recording_storage_root).join(file_path))
                .await?
                .len()
                > 0
        );
        let updated = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        assert!(updated.pre_roll_from.is_some());
        assert_eq!(updated.pre_roll_seconds, 1);
        assert_eq!(updated.pre_roll_attempted_seconds, 1);
        assert_eq!(updated.pre_roll_actual_seconds, 0);
        assert!(updated.pre_roll_warning.is_some());
        drop(local_capacity);
        wait_for_derivatives(file_path).await?;
        Ok(())
    }

    #[tokio::test]
    async fn worker_attaches_merged_pre_roll_when_initial_rule_has_it_disabled() -> Result<()> {
        let _pool_test = crate::core::cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let (mut config, _owner, session_id, main_segment) = fixture(false).await?;
        Arc::get_mut(&mut config).unwrap().camera_pre_roll_registry =
            Arc::new(crate::core::camera_pre_roll::prepared_registry_for_test()?);
        sqlx::query("UPDATE camera_recording_segments SET segment_index=1 WHERE id=?")
            .bind(main_segment)
            .execute(&config.db)
            .await?;
        db::camera_recording_segments::mark_ready(
            main_segment,
            "segment.mp4",
            4096,
            Utc::now(),
            &config.db,
        )
        .await?;
        sqlx::query("UPDATE camera_recording_rules SET notify_enabled=0 WHERE id=1")
            .execute(&config.db)
            .await?;
        let initial = db::camera_recording_rules::get_rule(1, &config.db)
            .await?
            .unwrap();
        assert!(!initial.pre_roll_enabled());
        let joined_id = db::camera_recording_rules::create_rule(
            db::camera_recording_rules::NewRecordingRule {
                name: "with head",
                camera_id: initial.camera_id,
                condition_logic: db::camera_recording_rules::ConditionLogic::Any,
                tail_seconds: 5,
                max_segment_seconds: 60,
                cooldown_s: 0,
                retention_days: 30,
                pre_roll_enabled: true,
                pre_roll_seconds: 15,
            },
            &config.db,
        )
        .await?;
        let joined = db::camera_recording_rules::get_rule(joined_id, &config.db)
            .await?
            .unwrap();
        let before = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        assert_eq!(before.pre_roll_seconds, 0);
        assert_eq!(
            db::camera_recording_sessions::start_or_extend_session(
                &joined,
                "joined",
                "joined pre-roll",
                before.first_event_at,
                &config.db,
            )
            .await?,
            db::camera_recording_sessions::SessionAction::Extended(session_id)
        );
        assert_eq!(
            db::camera_recording_sessions::get_session(session_id, &config.db)
                .await?
                .unwrap()
                .pre_roll_seconds,
            15
        );

        // The live tail already ended. The production worker must still attach
        // the merged head before finalization; it never opens the RTSP URL.
        tokio::time::timeout(
            StdDuration::from_secs(3),
            process_recording_job(
                Bot::with_client(
                    "123:test",
                    teloxide::net::default_reqwest_settings()
                        .no_proxy()
                        .build()?,
                ),
                config.clone(),
                RecordingJob {
                    session_id,
                    camera_id: 1,
                },
            ),
        )
        .await??;
        let session = db::camera_recording_sessions::get_session(session_id, &config.db)
            .await?
            .unwrap();
        assert_eq!(session.status, "ready");
        assert!(session.pre_roll_from.is_some());
        let head = db::camera_recording_segments::list_ready_segments(session_id, &config.db)
            .await?
            .into_iter()
            .find(|part| part.segment_index == 0)
            .expect("joined pre-roll head");
        assert!(head.size_bytes.is_some_and(|bytes| bytes > 0));
        assert!(Path::new(&config.camera_recording_storage_root)
            .join(head.file_path.as_deref().unwrap())
            .exists());
        assert_eq!(head.expires_at, session.expires_at);
        wait_for_derivatives(head.file_path.as_deref().unwrap()).await?;
        Ok(())
    }
}
