mod scaler;
use scaler::FrameScaler;

use crate::db::cameras::Camera;
use anyhow::{anyhow, Context, Result};
use ffmpeg::{codec, encoder, format, frame, media, picture, util, Dictionary, Rational};
use ffmpeg_next as ffmpeg;
use image::codecs::jpeg::JpegEncoder;
use image::{ColorType, ImageDecoder, ImageReader, Limits};
use std::io::{Cursor, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

static FFMPEG_INIT: Once = Once::new();
static LIVE_CAMERA_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
static RECORDING_CAMERA_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
static RECORDING_JOB_LIMIT: AtomicUsize = AtomicUsize::new(4);
static NATIVE_STOPPING: AtomicBool = AtomicBool::new(false);
static NATIVE_SHUTDOWN: OnceLock<CancellationToken> = OnceLock::new();
static ARCHIVE_PRE_ROLL_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
const MAX_ARCHIVE_PRE_ROLL_JOBS: usize = 2;
static NATIVE_CLEANUPS: OnceLock<Mutex<Vec<tokio::task::JoinHandle<()>>>> = OnceLock::new();
static NATIVE_JOBS: OnceLock<Mutex<Vec<NativeJob>>> = OnceLock::new();
static LOCAL_MEDIA_JOBS: OnceLock<Arc<Semaphore>> = OnceLock::new();
static TIMED_OUT_LIVE_CAMERA_JOBS: AtomicUsize = AtomicUsize::new(0);
static FAILED_NATIVE_JOBS: AtomicUsize = AtomicUsize::new(0);
static TIMED_OUT_LOCAL_MEDIA_JOBS: AtomicUsize = AtomicUsize::new(0);
const MAX_LIVE_CAMERA_JOBS: usize = 2;
const MAX_LOCAL_MEDIA_JOBS: usize = 2;
const REMUX_KEYFRAME_WAIT_S: u64 = 10;
const SNAPSHOT_HTTP_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SNAPSHOT_BODY_BYTES: usize = 16 * 1024 * 1024;
const MAX_SNAPSHOT_DIMENSION: u32 = 8192;
const MAX_SNAPSHOT_PIXELS: u64 = 8192 * 4096;
const MAX_SNAPSHOT_DECODE_BYTES: u64 = 128 * 1024 * 1024;
pub(crate) const TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES: usize = 10_000_000;
const TELEGRAM_PHOTO_DIMENSION_SUM: u64 = 10_000;
const TELEGRAM_PHOTO_MAX_RATIO: u32 = 20;
const PREVIEW_RESIZE_LIMIT: u32 = 2048;

#[derive(Debug, Clone, Copy)]
pub struct CameraJobStats {
    pub active_live_jobs: usize,
    pub active_recording_jobs: usize,
    pub recording_job_limit: usize,
    pub active_native_threads: usize,
    pub failed_native_jobs: usize,
    pub active_local_media_jobs: usize,
    pub active_archive_pre_roll_jobs: usize,
    pub timed_out_live_jobs: usize,
    pub timed_out_local_media_jobs: usize,
}

struct NativeJob {
    cancel: CancellationToken,
    join: thread::JoinHandle<()>,
}

thread_local! {
    static NATIVE_IO_DEADLINE: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static NATIVE_CONTROL: std::cell::RefCell<Option<(CancellationToken, Option<Instant>)>> = const { std::cell::RefCell::new(None) };
}

pub(crate) fn with_native_control<T>(
    cancel: CancellationToken,
    deadline: Option<Instant>,
    job: impl FnOnce() -> T,
) -> T {
    NATIVE_CONTROL.with(|slot| *slot.borrow_mut() = Some((cancel, deadline)));
    let result = job();
    NATIVE_CONTROL.with(|slot| *slot.borrow_mut() = None);
    result
}

pub(crate) fn check_native_cancelled() -> Result<()> {
    let cancelled = NATIVE_CONTROL.with(|slot| {
        slot.borrow().as_ref().is_some_and(|(token, deadline)| {
            token.is_cancelled() || deadline.is_some_and(|deadline| Instant::now() >= deadline)
        })
    });
    let io_expired = NATIVE_IO_DEADLINE.with(|slot| {
        slot.get()
            .is_some_and(|deadline| Instant::now() >= deadline)
    });
    anyhow::ensure!(
        !cancelled && !io_expired,
        "Native media operation cancelled or deadline exceeded"
    );
    Ok(())
}

struct IoDeadline(Option<Instant>);
impl IoDeadline {
    fn new() -> Self {
        Self(
            NATIVE_IO_DEADLINE
                .with(|slot| slot.replace(Some(Instant::now() + Duration::from_secs(5)))),
        )
    }
}
impl Drop for IoDeadline {
    fn drop(&mut self) {
        NATIVE_IO_DEADLINE.with(|slot| slot.set(self.0));
    }
}

// This callback does not own heap data: its lifetime is the native thread scope.
extern "C" fn interrupt_native(_: *mut std::ffi::c_void) -> std::ffi::c_int {
    i32::from(check_native_cancelled().is_err())
}

struct CancelOnDrop(CancellationToken);
impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

pub(crate) fn spawn_native_thread(
    name: String,
    cancel: CancellationToken,
    job: impl FnOnce() + Send + 'static,
) -> Result<thread::ThreadId> {
    let mut jobs = NATIVE_JOBS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    anyhow::ensure!(
        !NATIVE_STOPPING.load(Ordering::Acquire),
        "Native media is shutting down"
    );
    reap_native_threads(&mut jobs);
    let join = thread::Builder::new().name(name).spawn(job)?;
    let id = join.thread().id();
    jobs.push(NativeJob { cancel, join });
    Ok(id)
}

pub(crate) fn native_thread_finished(id: thread::ThreadId) -> bool {
    let mut jobs = NATIVE_JOBS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reap_native_threads(&mut jobs);
    !jobs.iter().any(|job| job.join.thread().id() == id)
}

fn reap_native_threads(jobs: &mut Vec<NativeJob>) {
    let mut index = 0;
    while index < jobs.len() {
        if jobs[index].join.is_finished() {
            let job = jobs.swap_remove(index);
            if job.join.join().is_err() {
                log::error!("Native media thread panicked");
            }
        } else {
            index += 1;
        }
    }
}

pub(crate) fn cancel_native_jobs() {
    NATIVE_STOPPING.store(true, Ordering::Release);
    native_shutdown_token().cancel();
    if let Some(jobs) = NATIVE_JOBS.get() {
        for job in jobs.lock().unwrap_or_else(|e| e.into_inner()).iter() {
            job.cancel.cancel();
        }
    }
}

pub(crate) fn native_shutdown_token() -> &'static CancellationToken {
    NATIVE_SHUTDOWN.get_or_init(CancellationToken::new)
}

pub(crate) fn spawn_media_task(
    future: impl std::future::Future<Output = ()> + Send + 'static,
) -> Result<()> {
    let mut tasks = NATIVE_CLEANUPS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    anyhow::ensure!(
        !NATIVE_STOPPING.load(Ordering::Acquire),
        "Media is shutting down"
    );
    reap_media_tasks(&mut tasks);
    tasks.push(tokio::spawn(future));
    Ok(())
}

pub(crate) fn track_media_task(task: tokio::task::JoinHandle<()>) {
    let mut tasks = NATIVE_CLEANUPS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reap_media_tasks(&mut tasks);
    tasks.push(task);
}

fn reap_media_tasks(tasks: &mut Vec<tokio::task::JoinHandle<()>>) {
    use futures_util::FutureExt;
    let mut index = 0;
    while index < tasks.len() {
        if tasks[index].is_finished() {
            if let Some(Err(error)) = tasks.swap_remove(index).now_or_never() {
                log::warn!("Media completion task failed: {}", error);
            }
        } else {
            index += 1;
        }
    }
}

fn media_tasks_drained() -> bool {
    let mut tasks = NATIVE_CLEANUPS
        .get_or_init(|| Mutex::new(Vec::new()))
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    reap_media_tasks(&mut tasks);
    // Dropping the last lease enqueues its release before decrementing the
    // count. Check both while holding the task list lock.
    tasks.is_empty() && crate::core::camera_recording::active_file_leases() == 0
}

pub(crate) async fn wait_native_jobs() {
    loop {
        let remaining = {
            let mut jobs = NATIVE_JOBS
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reap_native_threads(&mut jobs);
            jobs.len()
        };
        if remaining == 0 && media_tasks_drained() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

pub(crate) fn configure_recording_pool(limit: usize) {
    RECORDING_CAMERA_JOBS.get_or_init(|| {
        RECORDING_JOB_LIMIT.store(limit, Ordering::Relaxed);
        Arc::new(Semaphore::new(limit))
    });
}

pub fn camera_job_stats() -> CameraJobStats {
    let live = LIVE_CAMERA_JOBS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_LIVE_CAMERA_JOBS)))
        .clone();
    let local = LOCAL_MEDIA_JOBS
        .get_or_init(|| Arc::new(Semaphore::new(MAX_LOCAL_MEDIA_JOBS)))
        .clone();

    let recording_limit = RECORDING_JOB_LIMIT.load(Ordering::Relaxed);
    let recording_active = RECORDING_CAMERA_JOBS.get().map_or(0, |pool| {
        recording_limit.saturating_sub(pool.available_permits())
    });
    let active_native_threads = NATIVE_JOBS.get().map_or(0, |jobs| {
        jobs.lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|job| !job.join.is_finished())
            .count()
    });
    CameraJobStats {
        active_recording_jobs: recording_active,
        recording_job_limit: recording_limit,
        active_native_threads,
        failed_native_jobs: FAILED_NATIVE_JOBS.load(Ordering::Relaxed),
        active_live_jobs: MAX_LIVE_CAMERA_JOBS.saturating_sub(live.available_permits()),
        active_local_media_jobs: MAX_LOCAL_MEDIA_JOBS.saturating_sub(local.available_permits()),
        active_archive_pre_roll_jobs: ARCHIVE_PRE_ROLL_JOBS.get().map_or(0, |pool| {
            MAX_ARCHIVE_PRE_ROLL_JOBS.saturating_sub(pool.available_permits())
        }),
        timed_out_live_jobs: TIMED_OUT_LIVE_CAMERA_JOBS.load(Ordering::Relaxed),
        timed_out_local_media_jobs: TIMED_OUT_LOCAL_MEDIA_JOBS.load(Ordering::Relaxed),
    }
}

#[derive(Clone, Copy)]
enum CameraJobPool {
    LiveCamera,
    Recording,
    ArchivePreRoll,
    LocalMedia,
}

impl CameraJobPool {
    fn semaphore(self) -> Arc<Semaphore> {
        match self {
            Self::ArchivePreRoll => ARCHIVE_PRE_ROLL_JOBS
                .get_or_init(|| Arc::new(Semaphore::new(MAX_ARCHIVE_PRE_ROLL_JOBS)))
                .clone(),
            Self::Recording => RECORDING_CAMERA_JOBS
                .get_or_init(|| Arc::new(Semaphore::new(4)))
                .clone(),
            Self::LiveCamera => LIVE_CAMERA_JOBS
                .get_or_init(|| Arc::new(Semaphore::new(MAX_LIVE_CAMERA_JOBS)))
                .clone(),
            Self::LocalMedia => LOCAL_MEDIA_JOBS
                .get_or_init(|| Arc::new(Semaphore::new(MAX_LOCAL_MEDIA_JOBS)))
                .clone(),
        }
    }

    fn thread_name(self) -> &'static str {
        match self {
            Self::LiveCamera | Self::Recording => "telegram-ha-camera",
            Self::LocalMedia | Self::ArchivePreRoll => "telegram-ha-media",
        }
    }
}

#[derive(Debug)]
struct CameraCapacityBusy;
impl std::fmt::Display for CameraCapacityBusy {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Ресурсы обработки камеры заняты. Попробуйте позже.")
    }
}
impl std::error::Error for CameraCapacityBusy {}

pub(crate) fn is_capacity_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<CameraCapacityBusy>().is_some()
}

#[derive(Debug)]
struct SnapshotSourceError(anyhow::Error);

impl std::fmt::Display for SnapshotSourceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, formatter)
    }
}

impl std::error::Error for SnapshotSourceError {}

pub(super) fn is_snapshot_source_error(error: &anyhow::Error) -> bool {
    error.downcast_ref::<SnapshotSourceError>().is_some()
}

pub async fn capture_snapshot(camera: &Camera) -> Result<Vec<u8>> {
    capture_snapshot_for(camera, false).await
}

pub(super) async fn capture_snapshot_preview(camera: &Camera) -> Result<Vec<u8>> {
    capture_snapshot_for(camera, true).await
}

async fn capture_snapshot_for(camera: &Camera, preview: bool) -> Result<Vec<u8>> {
    if let Some(snapshot_url) = camera.snapshot_url.as_deref() {
        let _permit = tokio::time::timeout(
            Duration::from_secs(2),
            CameraJobPool::LiveCamera.semaphore().acquire_owned(),
        )
        .await
        .map_err(|_| anyhow!(CameraCapacityBusy))??;
        return fetch_snapshot(snapshot_url, preview).await;
    }

    let camera = camera.clone();
    run_isolated_job(
        CameraJobPool::LiveCamera,
        Duration::from_secs(20),
        move || {
            let bytes = capture_snapshot_blocking(&camera)?;
            if preview {
                prepare_telegram_preview(bytes, None)
            } else {
                Ok(bytes)
            }
        },
    )
    .await
}

pub(super) async fn capture_preview_stream(camera: &Camera, deadline: Instant) -> Result<Vec<u8>> {
    let camera = camera.clone();
    run_isolated_job_with_deadline(
        CameraJobPool::LiveCamera,
        Duration::from_secs(20),
        Some(deadline),
        move || prepare_telegram_preview(capture_snapshot_blocking(&camera)?, None),
    )
    .await
}

pub(super) async fn capture_preview_http(snapshot_url: &str, deadline: Instant) -> Result<Vec<u8>> {
    let _permit = tokio::time::timeout(
        bounded_wait(Some(deadline), Duration::from_secs(2))?,
        CameraJobPool::LiveCamera.semaphore().acquire_owned(),
    )
    .await
    .map_err(|_| anyhow!(CameraCapacityBusy))??;
    anyhow::ensure!(
        !NATIVE_STOPPING.load(Ordering::Acquire),
        "Native media is shutting down"
    );
    let safe_url = safe_stream_label(snapshot_url);
    let wait = bounded_wait(Some(deadline), SNAPSHOT_HTTP_TIMEOUT)?;
    let bytes = tokio::time::timeout(wait, fetch_snapshot_bytes(snapshot_url, &safe_url))
        .await
        .map_err(|_| {
            if wait < SNAPSHOT_HTTP_TIMEOUT {
                anyhow!("Истекло время обновления кадра.")
            } else {
                SnapshotSourceError(anyhow!(
                    "Snapshot URL {} не ответил за {}с",
                    safe_url,
                    SNAPSHOT_HTTP_TIMEOUT.as_secs()
                ))
                .into()
            }
        })??;

    run_local_media_job_until(deadline, move || process_http_snapshot(bytes, true)).await
}

async fn fetch_snapshot(snapshot_url: &str, preview: bool) -> Result<Vec<u8>> {
    let safe_url = safe_stream_label(snapshot_url);
    match tokio::time::timeout(SNAPSHOT_HTTP_TIMEOUT, async {
        let bytes = fetch_snapshot_bytes(snapshot_url, &safe_url).await?;
        run_local_media_job(move || process_http_snapshot(bytes, preview)).await
    })
    .await
    {
        Ok(result) => result,
        Err(_) => Err(anyhow!(
            "Snapshot URL {} не ответил за {}с",
            safe_url,
            SNAPSHOT_HTTP_TIMEOUT.as_secs()
        )),
    }
}

async fn fetch_snapshot_bytes(snapshot_url: &str, safe_url: &str) -> Result<Vec<u8>> {
    let response = reqwest::get(snapshot_url).await.map_err(|error| {
        let message = anyhow!(
            "Не удалось запросить snapshot URL {}: {}",
            safe_url,
            sanitize_camera_error_text(&error.to_string())
        );
        if error.is_connect() || error.is_timeout() {
            SnapshotSourceError(message).into()
        } else {
            message
        }
    })?;

    if !response.status().is_success() {
        return Err(anyhow!("Snapshot URL вернул статус {}", response.status()));
    }

    read_snapshot_body(response, safe_url, MAX_SNAPSHOT_BODY_BYTES).await
}

async fn read_snapshot_body(
    mut response: reqwest::Response,
    safe_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>> {
    let too_large = || {
        SnapshotSourceError(anyhow!(
            "Snapshot URL {} exceeded {} bytes",
            safe_url,
            max_bytes
        ))
    };
    if response
        .content_length()
        .is_some_and(|length| length > max_bytes as u64)
    {
        return Err(too_large().into());
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|error| {
        SnapshotSourceError(anyhow!(
            "Не удалось прочитать snapshot response {}: {}",
            safe_url,
            sanitize_camera_error_text(&error.to_string())
        ))
    })? {
        let next_len = bytes
            .len()
            .checked_add(chunk.len())
            .filter(|&len| len <= max_bytes)
            .ok_or_else(too_large)?;
        if next_len > bytes.capacity() {
            let capacity = bytes
                .capacity()
                .saturating_mul(2)
                .max(next_len)
                .min(max_bytes);
            bytes
                .try_reserve_exact(capacity - bytes.len())
                .context("Could not allocate snapshot buffer")?;
        }
        bytes.extend_from_slice(&chunk);
    }
    if bytes.is_empty() {
        return Err(SnapshotSourceError(anyhow!("Snapshot URL вернул пустой файл")).into());
    }

    Ok(bytes)
}

fn process_http_snapshot(bytes: Vec<u8>, preview: bool) -> Result<Vec<u8>> {
    check_native_cancelled()?;
    let image = decode_bounded_snapshot(&bytes)
        .context("Snapshot URL returned an invalid image")
        .map_err(SnapshotSourceError)?;
    check_native_cancelled()?;
    if preview {
        prepare_telegram_preview(bytes, Some(image))
    } else {
        Ok(bytes)
    }
}

fn decode_bounded_snapshot(bytes: &[u8]) -> Result<image::DynamicImage> {
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SNAPSHOT_DIMENSION);
    limits.max_image_height = Some(MAX_SNAPSHOT_DIMENSION);
    limits.max_alloc = Some(MAX_SNAPSHOT_DECODE_BYTES);
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder()?;
    let (width, height) = decoder.dimensions();
    anyhow::ensure!(
        u64::from(width) * u64::from(height) <= MAX_SNAPSHOT_PIXELS,
        "Snapshot exceeds {} pixels",
        MAX_SNAPSHOT_PIXELS
    );
    // Account for the output itself even for decoders with best-effort allocation limits.
    limits.reserve(decoder.total_bytes())?;
    decoder.set_limits(limits)?;
    Ok(image::DynamicImage::from_decoder(decoder)?)
}

pub(crate) async fn validate_telegram_photo(bytes: Vec<u8>) -> Result<Vec<u8>> {
    check_telegram_photo_size(bytes.len())?;
    run_local_media_job(move || {
        check_telegram_photo(&bytes)?;
        Ok(bytes)
    })
    .await
}

pub(super) fn check_telegram_photo(bytes: &[u8]) -> Result<()> {
    check_telegram_photo_size(bytes.len())?;
    anyhow::ensure!(
        matches!(
            image::guess_format(bytes),
            Ok(image::ImageFormat::Jpeg | image::ImageFormat::Png)
        ),
        "Expected a JPEG or PNG preview"
    );
    let (width, height) = telegram_photo_dimensions(bytes)?;
    check_telegram_photo_geometry(width, height)
}

fn telegram_photo_dimensions(bytes: &[u8]) -> Result<(u32, u32)> {
    ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .context("не удалось определить формат кадра")?
        .into_dimensions()
        .context("не удалось определить размеры кадра")
}

fn check_telegram_photo_size(len: usize) -> Result<()> {
    anyhow::ensure!(
        len <= TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES,
        "размер кадра превышает лимит Telegram для фото (10 МБ)"
    );
    Ok(())
}

fn check_telegram_photo_geometry(width: u32, height: u32) -> Result<()> {
    anyhow::ensure!(
        u64::from(width) + u64::from(height) <= TELEGRAM_PHOTO_DIMENSION_SUM,
        "сумма ширины и высоты кадра {width}×{height} превышает 10 000 пикселей"
    );
    anyhow::ensure!(
        width.min(height) > 0
            && u64::from(width.max(height))
                <= u64::from(TELEGRAM_PHOTO_MAX_RATIO) * u64::from(width.min(height)),
        "пропорции кадра {width}×{height} превышают лимит Telegram для фото (20:1)"
    );
    Ok(())
}

fn prepare_telegram_preview(
    bytes: Vec<u8>,
    decoded: Option<image::DynamicImage>,
) -> Result<Vec<u8>> {
    check_native_cancelled()?;
    let (width, height) = if let Some(image) = &decoded {
        (image.width(), image.height())
    } else {
        telegram_photo_dimensions(&bytes)?
    };
    if check_telegram_photo_size(bytes.len()).is_ok()
        && check_telegram_photo_geometry(width, height).is_ok()
        && matches!(
            image::guess_format(&bytes),
            Ok(image::ImageFormat::Jpeg | image::ImageFormat::Png)
        )
    {
        return Ok(bytes);
    }

    let image = match decoded {
        Some(image) => image,
        None => decode_bounded_snapshot(&bytes)?,
    };
    let image = if width.max(height) > PREVIEW_RESIZE_LIMIT {
        image.resize(
            PREVIEW_RESIZE_LIMIT,
            PREVIEW_RESIZE_LIMIT,
            image::imageops::FilterType::Triangle,
        )
    } else {
        image
    };
    check_native_cancelled()?;
    let mut image = image.into_rgb8();
    let (width, height) = image.dimensions();
    let padded_width = width.max(height.div_ceil(TELEGRAM_PHOTO_MAX_RATIO));
    let padded_height = height.max(width.div_ceil(TELEGRAM_PHOTO_MAX_RATIO));
    if (padded_width, padded_height) != (width, height) {
        let mut padded = image::RgbImage::new(padded_width, padded_height);
        image::imageops::replace(
            &mut padded,
            &image,
            i64::from((padded_width - width) / 2),
            i64::from((padded_height - height) / 2),
        );
        image = padded;
    }
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 82).encode_image(&image)?;
    check_native_cancelled()?;
    check_telegram_photo_size(jpeg.len())?;
    check_telegram_photo_geometry(image.width(), image.height())?;
    Ok(jpeg)
}

pub async fn capture_clip(camera: &Camera, seconds: u32) -> Result<Vec<u8>> {
    let camera = camera.clone();
    let timeout = Duration::from_secs(seconds as u64 + 45);

    log::info!(
        "Camera clip capture requested: camera={} {}, duration={}s, timeout={}s, stream={}",
        camera.id,
        camera.name,
        seconds,
        timeout.as_secs(),
        safe_stream_label(&camera.stream_url)
    );
    run_isolated_job(CameraJobPool::LiveCamera, timeout, move || {
        capture_clip_blocking(&camera, seconds)
    })
    .await
}

pub async fn capture_clip_to_file(
    camera: &Camera,
    seconds: u32,
    output_path: PathBuf,
) -> Result<u64> {
    let camera = camera.clone();
    let timeout = Duration::from_secs(seconds as u64 + 45);

    log::info!(
        "Camera clip file capture requested: camera={} {}, duration={}s, timeout={}s, stream={}, output={}",
        camera.id,
        camera.name,
        seconds,
        timeout.as_secs(),
        safe_stream_label(&camera.stream_url),
        output_path.display()
    );
    run_isolated_job(CameraJobPool::Recording, timeout, move || {
        write_clip_file_blocking(&camera, seconds, &output_path)
    })
    .await
}

#[derive(Clone, Debug)]
pub(crate) struct TemporaryMedia(Arc<TemporaryMediaDirectory>);

#[derive(Debug)]
struct TemporaryMediaDirectory {
    path: PathBuf,
    #[cfg(unix)]
    _owner_lock: std::fs::File,
}

const TEMP_MEDIA_PREFIX: &str = "telegram-ha-media-v2-";
static TEMP_SEQUENCE: AtomicUsize = AtomicUsize::new(0);

#[cfg(unix)]
const TEMP_MEDIA_OWNER: &str = ".owner";
#[cfg(unix)]
const TEMP_MEDIA_MARKER: &[u8] = b"telegram-ha-bot temporary media v2\n";

impl TemporaryMedia {
    pub(crate) fn new() -> Result<Self> {
        Self::new_in(&std::env::temp_dir().canonicalize()?)
    }

    fn new_in(root: &Path) -> Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        for _ in 0..100 {
            let path = root.join(format!(
                "{}{}-{}-{}",
                TEMP_MEDIA_PREFIX,
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default(),
                TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            match builder.create(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    let owner_lock = match lock_new_media_owner(root, &path) {
                        Ok(owner_lock) => owner_lock,
                        Err(error) => {
                            let _ = std::fs::remove_dir(&path);
                            return Err(error);
                        }
                    };
                    return Ok(Self(Arc::new(TemporaryMediaDirectory {
                        path,
                        #[cfg(unix)]
                        _owner_lock: owner_lock,
                    })));
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(error.into()),
            }
        }
        Err(anyhow!("Cannot reserve unique media directory"))
    }

    pub(crate) fn path(&self) -> PathBuf {
        self.0.path.join("video.mp4")
    }
}

impl Drop for TemporaryMediaDirectory {
    fn drop(&mut self) {
        // The owner file remains locked until the directory has been removed.
        if let Err(error) = std::fs::remove_dir_all(&self.path) {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("Temporary media cleanup failed: {}", error);
            }
        }
    }
}

#[cfg(unix)]
fn lock_new_media_owner(root: &Path, path: &Path) -> Result<std::fs::File> {
    use std::io::Write;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};

    let mut lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path.join(TEMP_MEDIA_OWNER))?;
    let owner = lock.metadata()?.uid();
    let root = std::fs::symlink_metadata(root)?;
    anyhow::ensure!(
        root.is_dir() && (root.uid() == 0 || root.uid() == owner),
        "Temporary media directory must have a trusted owner"
    );
    anyhow::ensure!(
        root.mode() & 0o022 == 0 || root.mode() & 0o1000 != 0,
        "Shared temporary media directory must have the sticky bit"
    );
    let directory = std::fs::symlink_metadata(path)?;
    anyhow::ensure!(
        directory.is_dir() && directory.uid() == owner && directory.mode() & 0o077 == 0,
        "Temporary media job must be private and owned by the service"
    );
    // Incomplete initialization never counts as ownership, even after a crash.
    lock.lock()?;
    lock.write_all(TEMP_MEDIA_MARKER)?;
    Ok(lock)
}

pub(crate) fn cleanup_abandoned_media() {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;

        // A newly created directory identifies the effective filesystem owner
        // independently of the ownership of a pre-existing temporary path.
        let Ok(current) = TemporaryMedia::new() else {
            return;
        };
        let Ok(metadata) = std::fs::symlink_metadata(&current.0.path) else {
            return;
        };
        if let Some(root) = current.0.path.parent() {
            cleanup_abandoned_media_in(root, metadata.uid(), Duration::from_secs(1800));
        }
    }
}

#[cfg(unix)]
fn cleanup_abandoned_media_in(root: &Path, owner: u32, minimum_age: Duration) {
    use std::os::unix::fs::MetadataExt;

    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries
        .flatten()
        .filter(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(TEMP_MEDIA_PREFIX)
        })
        .take(256)
    {
        let path = entry.path();
        let Ok(directory) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let old = directory
            .modified()
            .ok()
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age >= minimum_age);
        if directory.is_dir() && directory.uid() == owner && directory.mode() & 0o077 == 0 && old {
            remove_abandoned_media(&path, &directory, owner);
        }
    }
}

#[cfg(unix)]
fn remove_abandoned_media(path: &Path, directory: &std::fs::Metadata, owner: u32) {
    use std::io::Read;
    use std::os::unix::fs::MetadataExt;

    let marker_path = path.join(TEMP_MEDIA_OWNER);
    let Ok(marker) = std::fs::symlink_metadata(&marker_path) else {
        return;
    };
    if !marker.is_file()
        || marker.uid() != owner
        || marker.mode() & 0o077 != 0
        || marker.nlink() != 1
        || marker.len() != TEMP_MEDIA_MARKER.len() as u64
    {
        return;
    }
    let Ok(mut lock) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&marker_path)
    else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    let mut contents = [0; TEMP_MEDIA_MARKER.len()];
    let same_file = |expected: &std::fs::Metadata, actual: &std::fs::Metadata| {
        expected.dev() == actual.dev() && expected.ino() == actual.ino()
    };
    if lock
        .metadata()
        .is_ok_and(|actual| same_file(&marker, &actual))
        && lock.read_exact(&mut contents).is_ok()
        && contents == TEMP_MEDIA_MARKER
        && std::fs::symlink_metadata(&marker_path).is_ok_and(|actual| same_file(&marker, &actual))
        && std::fs::symlink_metadata(path).is_ok_and(|actual| same_file(directory, &actual))
    {
        let _ = std::fs::remove_dir_all(path);
    }
}

#[derive(Clone)]
pub(crate) enum VideoSource {
    Temporary(TemporaryMedia),
    Archive {
        path: PathBuf,
        _lease: super::camera_recording::ArchiveReadLease,
    },
}

impl VideoSource {
    pub(crate) fn path(&self) -> PathBuf {
        match self {
            Self::Temporary(owner) => owner.path(),
            Self::Archive { path, .. } => path.clone(),
        }
    }
}

pub(crate) async fn compress_clip_for_telegram(
    source: VideoSource,
    owner: TemporaryMedia,
    max_bytes: u64,
) -> Result<()> {
    run_isolated_job(
        CameraJobPool::LocalMedia,
        Duration::from_secs(180),
        move || {
            // The input lease and output owner survive cancellation of the caller.
            compress_clip_blocking(&source.path(), &owner.path(), max_bytes)
        },
    )
    .await
}

pub(crate) async fn extract_owned_video_preview(owner: TemporaryMedia) -> Result<Vec<u8>> {
    run_isolated_job(
        CameraJobPool::LocalMedia,
        Duration::from_secs(30),
        move || prepare_telegram_preview(extract_video_preview_blocking(&owner.path())?, None),
    )
    .await
}

pub(super) async fn extract_background_preview(
    owner: TemporaryMedia,
    deadline: Instant,
) -> Result<Vec<u8>> {
    run_local_media_job_until(deadline, move || {
        prepare_telegram_preview(extract_video_preview_blocking(&owner.path())?, None)
    })
    .await
}

pub async fn extract_video_preview(input_path: PathBuf) -> Result<Vec<u8>> {
    run_isolated_job(
        CameraJobPool::LocalMedia,
        Duration::from_secs(30),
        move || prepare_telegram_preview(extract_video_preview_blocking(&input_path)?, None),
    )
    .await
}

pub(crate) async fn run_archive_pre_roll_job<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    run_isolated_job(CameraJobPool::ArchivePreRoll, Duration::from_secs(30), job).await
}

async fn acquire_archival_capacity(
    semaphore: Arc<Semaphore>,
    shutdown: &CancellationToken,
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    tokio::select! {
        biased;
        _ = shutdown.cancelled() => anyhow::bail!("Native media is shutting down"),
        permit = semaphore.acquire_owned() => permit.context("Archival media queue closed"),
    }
}

pub(crate) async fn run_recording_io_job<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    run_isolated_job(CameraJobPool::Recording, Duration::from_secs(30), job).await
}

pub(crate) async fn run_local_media_job<T: Send + 'static>(
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    run_isolated_job(CameraJobPool::LocalMedia, Duration::from_secs(180), job).await
}

pub(super) async fn run_local_media_job_until<T: Send + 'static>(
    deadline: Instant,
    job: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    run_isolated_job_with_deadline(
        CameraJobPool::LocalMedia,
        Duration::from_secs(180),
        Some(deadline),
        job,
    )
    .await
}

fn bounded_wait(deadline: Option<Instant>, limit: Duration) -> Result<Duration> {
    let remaining = deadline
        .map(|deadline| deadline.saturating_duration_since(Instant::now()))
        .unwrap_or(limit);
    anyhow::ensure!(!remaining.is_zero(), "Истекло время обновления кадра.");
    Ok(remaining.min(limit))
}

async fn run_isolated_job<T, F>(pool: CameraJobPool, timeout: Duration, job: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    run_isolated_job_with_deadline(pool, timeout, None, job).await
}

async fn run_isolated_job_with_deadline<T, F>(
    pool: CameraJobPool,
    timeout: Duration,
    deadline: Option<Instant>,
    job: F,
) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    anyhow::ensure!(
        !NATIVE_STOPPING.load(Ordering::Acquire),
        "Native media is shutting down"
    );
    let semaphore = pool.semaphore();
    let permit = if matches!(
        pool,
        CameraJobPool::Recording | CameraJobPool::ArchivePreRoll
    ) {
        acquire_archival_capacity(
            semaphore,
            NATIVE_SHUTDOWN.get_or_init(CancellationToken::new),
        )
        .await?
    } else {
        tokio::time::timeout(
            bounded_wait(deadline, Duration::from_secs(2))?,
            semaphore.acquire_owned(),
        )
        .await
        .map_err(|_| anyhow!(CameraCapacityBusy))??
    };
    anyhow::ensure!(
        !NATIVE_STOPPING.load(Ordering::Acquire),
        "Native media is shutting down"
    );
    let cancel = CancellationToken::new();
    let _cancel_on_drop = CancelOnDrop(cancel.clone());
    let thread_cancel = cancel.clone();
    let file_owner = crate::core::camera_recording::current_writer_lease();
    let (tx, rx) = tokio::sync::oneshot::channel();
    let thread_id =
        spawn_native_thread(pool.thread_name().to_string(), cancel.clone(), move || {
            // The real native job owns capacity until all I/O and file handles finish.
            let _permit = permit;
            let _file_owner = file_owner;
            let job_deadline = Instant::now() + timeout;
            let deadline = deadline.map_or(job_deadline, |deadline| deadline.min(job_deadline));
            let result = with_native_control(thread_cancel, Some(deadline), || {
                check_native_cancelled()?;
                let value = job()?;
                check_native_cancelled()?;
                Ok(value)
            });
            if result.is_err() {
                FAILED_NATIVE_JOBS.fetch_add(1, Ordering::Relaxed);
                if Instant::now() >= deadline {
                    match pool {
                        CameraJobPool::LiveCamera | CameraJobPool::Recording => {
                            TIMED_OUT_LIVE_CAMERA_JOBS.fetch_add(1, Ordering::Relaxed);
                        }
                        CameraJobPool::LocalMedia | CameraJobPool::ArchivePreRoll => {
                            TIMED_OUT_LOCAL_MEDIA_JOBS.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            let _ = tx.send(result);
        })
        .context("Не удалось запустить поток обработки камеры")?;
    // A deadline is enforced inside LibAV; never return a timeout while it can still write.
    let result = rx
        .await
        .context("Поток обработки камеры завершился без результата")?;
    loop {
        let running = {
            let mut jobs = NATIVE_JOBS
                .get_or_init(|| Mutex::new(Vec::new()))
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            reap_native_threads(&mut jobs);
            jobs.iter().any(|job| job.join.thread().id() == thread_id)
        };
        if !running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    result
}

pub(crate) fn init_ffmpeg() {
    FFMPEG_INIT.call_once(|| {
        unsafe { ffmpeg::ffi::av_log_set_callback(Some(log_ffmpeg_diagnostic)) };
        ffmpeg::log::set_level(ffmpeg::log::Level::Warning);
        ffmpeg::init().expect("ffmpeg init failed");
        format::network::init();
    });
}

// Let the generated binding choose the target's C va_list representation.
// Native diagnostics can contain whole URLs or fragments of them. Only retain
// LibAV metadata here; the Rust call sites report the typed operation error.
unsafe extern "C" fn log_ffmpeg_diagnostic<Args>(
    context: *mut std::ffi::c_void,
    level: std::ffi::c_int,
    _format: *const std::ffi::c_char,
    _args: Args,
) {
    use ffmpeg::ffi;

    // LibAV may include terminal-color bits in non-negative levels.
    let level = if level >= 0 { level & 0xff } else { level };
    if level <= ffi::AV_LOG_QUIET || level > unsafe { ffi::av_log_get_level() } {
        return;
    }
    let severity = if level <= ffi::AV_LOG_ERROR {
        log::Level::Error
    } else {
        log::Level::Warn
    };
    if !log::log_enabled!(target: "telegram_ha_bot::ffmpeg", severity) {
        return;
    }
    // av_log documents a nullable pointer to an object whose first member is
    // its AVClass pointer. Avoid reading names, which can include user data.
    let category = unsafe {
        context
            .cast::<*const ffi::AVClass>()
            .as_ref()
            .and_then(|class| class.as_ref())
            .map(|class| class.category)
    };
    let _ = std::panic::catch_unwind(|| {
        log::log!(target: "telegram_ha_bot::ffmpeg", severity,
            "operation=ffmpeg level={level} category={category:?}");
    });
}

fn capture_snapshot_blocking(camera: &Camera) -> Result<Vec<u8>> {
    init_ffmpeg();

    let mut input_ctx = open_camera_input(&camera.stream_url)?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("В потоке камеры нет видео"))?;
    let video_stream_index = input_stream.index();

    let context_decoder = codec::context::Context::from_parameters(input_stream.parameters())
        .context("Не удалось создать decoder context")?;
    let mut decoder = context_decoder
        .decoder()
        .video()
        .context("Не удалось открыть video decoder")?;

    let mut scaler = FrameScaler::new(
        decoder.format(),
        decoder.width(),
        decoder.height(),
        format::Pixel::RGB24,
        decoder.width(),
        decoder.height(),
    )
    .context("Не удалось создать scaler")?;

    while let Some(packet) = read_packet(&mut input_ctx)? {
        if packet.stream() != video_stream_index {
            continue;
        }

        decoder
            .send_packet(&packet)
            .context("Не удалось отправить packet в decoder")?;

        if let Some(jpeg) = receive_first_jpeg_frame(&mut decoder, &mut scaler)? {
            return Ok(jpeg);
        }
    }

    check_native_cancelled()?;
    decoder.send_eof().ok();
    if let Some(jpeg) = receive_first_jpeg_frame(&mut decoder, &mut scaler)? {
        return Ok(jpeg);
    }

    Err(anyhow!("Не удалось получить кадр из видеопотока"))
}

fn extract_video_preview_blocking(input_path: &Path) -> Result<Vec<u8>> {
    init_ffmpeg();

    let input_path_str = input_path.to_string_lossy().to_string();
    let mut input_ctx = open_camera_input(&input_path_str)
        .with_context(|| format!("Не удалось открыть видео {}", input_path.display()))?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("В файле нет видеопотока"))?;
    let video_stream_index = input_stream.index();

    let context_decoder = codec::context::Context::from_parameters(input_stream.parameters())
        .context("Не удалось создать preview decoder context")?;
    let mut decoder = context_decoder
        .decoder()
        .video()
        .context("Не удалось открыть preview video decoder")?;

    let (target_width, target_height) =
        scaled_dimensions(decoder.width(), decoder.height(), 1280, 720);
    let mut scaler = FrameScaler::new(
        decoder.format(),
        decoder.width(),
        decoder.height(),
        format::Pixel::RGB24,
        target_width,
        target_height,
    )
    .context("Не удалось создать preview scaler")?;

    while let Some(packet) = read_packet(&mut input_ctx)? {
        if packet.stream() != video_stream_index {
            continue;
        }

        decoder
            .send_packet(&packet)
            .context("Не удалось отправить packet в preview decoder")?;

        if let Some(jpeg) = receive_first_jpeg_frame(&mut decoder, &mut scaler)? {
            return Ok(jpeg);
        }
    }

    check_native_cancelled()?;
    decoder.send_eof().ok();
    if let Some(jpeg) = receive_first_jpeg_frame(&mut decoder, &mut scaler)? {
        return Ok(jpeg);
    }

    Err(anyhow!("Не удалось получить preview кадр из видео"))
}

fn receive_first_jpeg_frame(
    decoder: &mut ffmpeg::decoder::Video,
    scaler: &mut FrameScaler,
) -> Result<Option<Vec<u8>>> {
    let mut decoded = util::frame::video::Video::empty();

    check_native_cancelled()?;
    if decoder.receive_frame(&mut decoded).is_ok() {
        let mut rgb_frame = util::frame::video::Video::empty();
        scaler
            .run(&decoded, &mut rgb_frame)
            .context("Не удалось преобразовать кадр в RGB")?;

        check_native_cancelled()?;
        return Ok(Some(encode_rgb_frame_as_jpeg(&rgb_frame)?));
    }

    Ok(None)
}

fn encode_rgb_frame_as_jpeg(frame: &util::frame::video::Video) -> Result<Vec<u8>> {
    let width = frame.width() as usize;
    let height = frame.height() as usize;
    let stride = frame.stride(0);
    let data = frame.data(0);
    let row_len = width * 3;
    let mut rgb = Vec::with_capacity(row_len * height);

    for row in 0..height {
        let start = row * stride;
        let end = start + row_len;
        rgb.extend_from_slice(&data[start..end]);
    }

    let mut bytes = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(Cursor::new(&mut bytes), 85);
    encoder
        .encode(&rgb, width as u32, height as u32, ColorType::Rgb8.into())
        .context("Не удалось закодировать кадр в JPEG")?;

    if bytes.is_empty() {
        return Err(anyhow!("LibAV закодировал пустой JPEG"));
    }

    Ok(bytes)
}

fn capture_clip_blocking(camera: &Camera, seconds: u32) -> Result<Vec<u8>> {
    let owner = TemporaryMedia::new()?;
    let output_path = owner.path();
    let result = write_clip_file_blocking(camera, seconds, &output_path).map(|_| ());
    read_temp_file(output_path, result)
}

fn write_clip_file_blocking(camera: &Camera, seconds: u32, output_path: &Path) -> Result<u64> {
    init_ffmpeg();

    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать папку {}", parent.display()))?;
    }

    let tmp_output = tmp_output_path(output_path);
    let _ = std::fs::remove_file(&tmp_output);
    let result = remux_camera_clip(camera, seconds, &tmp_output);
    match publish_media_file(&tmp_output, output_path, result) {
        Ok(size_bytes) => Ok(size_bytes),
        Err(remux_error) => {
            check_native_cancelled()?;
            log::warn!(
                "Camera remux failed, trying transcode fallback: camera={} {}, error={}",
                camera.id,
                camera.name,
                sanitize_camera_error_text(&remux_error.to_string())
            );

            let _ = std::fs::remove_file(&tmp_output);
            let fallback_result = transcode_camera_clip(
                camera,
                seconds,
                &tmp_output,
                CompressionProfile {
                    max_width: 1920,
                    max_height: 1080,
                    bit_rate: 4_000_000,
                    max_bit_rate: 5_000_000,
                    preset: "veryfast",
                },
            );
            publish_media_file(&tmp_output, output_path, fallback_result).with_context(|| {
                format!(
                    "remux failed before transcode fallback: {}",
                    sanitize_camera_error_text(&remux_error.to_string())
                )
            })
        }
    }
}

fn publish_media_file(
    tmp_path: &Path,
    output_path: &Path,
    command_result: Result<()>,
) -> Result<u64> {
    if let Err(error) = command_result {
        let _ = std::fs::remove_file(tmp_path);
        return Err(error);
    }

    let metadata = std::fs::metadata(tmp_path)
        .with_context(|| format!("Не удалось прочитать размер {}", tmp_path.display()))?;
    if !metadata.is_file() {
        let _ = std::fs::remove_file(tmp_path);
        return Err(anyhow!(
            "LibAV создал путь, который не является файлом: {}",
            tmp_path.display()
        ));
    }

    let size_bytes = metadata.len();
    if size_bytes == 0 {
        let _ = std::fs::remove_file(tmp_path);
        return Err(anyhow!("LibAV создал пустой файл"));
    }

    check_native_cancelled()?;
    std::fs::rename(tmp_path, output_path)
        .with_context(|| format!("Не удалось опубликовать видео {}", output_path.display()))?;

    Ok(size_bytes)
}

fn compress_clip_blocking(input_path: &Path, output_path: &Path, max_bytes: u64) -> Result<()> {
    init_ffmpeg();

    let tmp_output = tmp_output_path(output_path);
    if let Some(parent) = output_path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("Не удалось создать папку {}", parent.display()))?;
    }

    let profiles = [
        CompressionProfile {
            max_width: 1920,
            max_height: 1080,
            bit_rate: 4_000_000,
            max_bit_rate: 5_000_000,
            preset: "veryfast",
        },
        CompressionProfile {
            max_width: 1280,
            max_height: 720,
            bit_rate: 2_000_000,
            max_bit_rate: 2_500_000,
            preset: "veryfast",
        },
    ];

    let mut last_error = None;
    for profile in profiles {
        check_native_cancelled()?;
        let _ = std::fs::remove_file(&tmp_output);
        match transcode_h264(input_path, &tmp_output, profile) {
            Ok(()) => {
                let compressed_size = std::fs::metadata(&tmp_output)
                    .with_context(|| {
                        format!("Не удалось прочитать размер {}", tmp_output.display())
                    })?
                    .len();
                if compressed_size <= max_bytes {
                    check_native_cancelled()?;
                    std::fs::rename(&tmp_output, output_path).with_context(|| {
                        format!(
                            "Не удалось опубликовать сжатое видео {}",
                            output_path.display()
                        )
                    })?;
                    return Ok(());
                }

                last_error = Some(anyhow!(
                    "Сжатое видео {} все еще больше лимита {}",
                    compressed_size,
                    max_bytes
                ));
            }
            Err(error) => last_error = Some(error),
        }
    }

    let _ = std::fs::remove_file(&tmp_output);
    Err(last_error.unwrap_or_else(|| anyhow!("Не удалось сжать видео")))
}

#[derive(Clone, Copy)]
struct CompressionProfile {
    max_width: u32,
    max_height: u32,
    bit_rate: usize,
    max_bit_rate: usize,
    preset: &'static str,
}

fn transcode_h264(
    input_path: &Path,
    output_path: &Path,
    profile: CompressionProfile,
) -> Result<()> {
    let input_path_str = input_path.to_string_lossy().to_string();
    let output_path_str = output_path.to_string_lossy().to_string();
    let mut input_ctx = open_camera_input(&input_path_str)
        .with_context(|| format!("Не удалось открыть видео {}", input_path.display()))?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("В файле нет видеопотока"))?;
    let input_stream_index = input_stream.index();
    let input_time_base = input_stream.time_base();

    let context_decoder = codec::context::Context::from_parameters(input_stream.parameters())
        .context("Не удалось создать decoder context")?;
    let mut decoder = context_decoder
        .decoder()
        .video()
        .context("Не удалось открыть video decoder")?;

    let (target_width, target_height) = scaled_dimensions(
        decoder.width(),
        decoder.height(),
        profile.max_width,
        profile.max_height,
    );
    let mut output_ctx =
        format::output(&output_path_str).context("Не удалось открыть compressed MP4 output")?;
    let global_header = output_ctx
        .format()
        .flags()
        .contains(format::Flags::GLOBAL_HEADER);

    let codec = encoder::find(codec::Id::H264).ok_or_else(|| anyhow!("H264 encoder not found"))?;
    let output_stream_index = {
        let mut output_stream = output_ctx
            .add_stream(codec)
            .context("Не удалось создать compressed output stream")?;
        let index = output_stream.index();
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .context("Не удалось создать H264 encoder")?;
        encoder.set_width(target_width);
        encoder.set_height(target_height);
        encoder.set_format(format::Pixel::YUV420P);
        encoder.set_color_range(util::color::Range::MPEG);
        encoder.set_colorspace(decoder.color_space());
        encoder.set_time_base(input_time_base);
        encoder.set_frame_rate(decoder.frame_rate());
        encoder.set_aspect_ratio(Rational::new(1, 1));
        encoder.set_bit_rate(profile.bit_rate);
        encoder.set_max_bit_rate(profile.max_bit_rate);
        if global_header {
            encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        }

        let mut options = Dictionary::new();
        let bit_rate = profile.bit_rate.to_string();
        let max_rate = profile.max_bit_rate.to_string();
        let buffer_size = (profile.max_bit_rate * 2).to_string();
        options.set("b", &bit_rate);
        options.set("maxrate", &max_rate);
        options.set("bufsize", &buffer_size);
        options.set("preset", profile.preset);
        let encoder = encoder
            .open_with(options)
            .context("Не удалось открыть H264 encoder")?;
        output_stream.set_parameters(&encoder);
        (index, encoder)
    };
    let (output_stream_index, mut encoder) = output_stream_index;

    let mut header_options = Dictionary::new();
    header_options.set("movflags", "+faststart");
    output_ctx
        .write_header_with(header_options)
        .context("Не удалось записать compressed MP4 header")?;
    let output_time_base = output_ctx
        .stream(output_stream_index)
        .ok_or_else(|| anyhow!("Compressed output stream missing"))?
        .time_base();

    let mut scaler = FrameScaler::new(
        decoder.format(),
        decoder.width(),
        decoder.height(),
        format::Pixel::YUV420P,
        target_width,
        target_height,
    )
    .context("Не удалось создать scaler для сжатия")?;

    while let Some(packet) = read_packet(&mut input_ctx)? {
        if packet.stream() != input_stream_index {
            continue;
        }

        decoder
            .send_packet(&packet)
            .context("Не удалось отправить packet в decoder")?;
        encode_available_frames(
            &mut decoder,
            &mut scaler,
            &mut encoder,
            &mut output_ctx,
            output_stream_index,
            input_time_base,
            output_time_base,
        )?;
    }

    check_native_cancelled()?;
    decoder.send_eof().ok();
    encode_available_frames(
        &mut decoder,
        &mut scaler,
        &mut encoder,
        &mut output_ctx,
        output_stream_index,
        input_time_base,
        output_time_base,
    )?;
    encoder
        .send_eof()
        .context("Не удалось flush H264 encoder")?;
    write_available_packets(
        &mut encoder,
        &mut output_ctx,
        output_stream_index,
        input_time_base,
        output_time_base,
    )?;

    output_ctx
        .write_trailer()
        .context("Не удалось записать compressed MP4 trailer")?;

    Ok(())
}

fn transcode_camera_clip(
    camera: &Camera,
    seconds: u32,
    output_path: &Path,
    profile: CompressionProfile,
) -> Result<()> {
    log::info!(
        "Camera transcode fallback started: camera={} {}, duration={}s, output={}",
        camera.id,
        camera.name,
        seconds,
        output_path.display()
    );
    let mut input_ctx = open_camera_input(&camera.stream_url)?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("В потоке камеры нет видео"))?;
    let input_stream_index = input_stream.index();
    let input_time_base = input_stream.time_base();

    let context_decoder = codec::context::Context::from_parameters(input_stream.parameters())
        .context("Не удалось создать decoder context")?;
    let mut decoder = context_decoder
        .decoder()
        .video()
        .context("Не удалось открыть video decoder")?;

    let (target_width, target_height) = scaled_dimensions(
        decoder.width(),
        decoder.height(),
        profile.max_width,
        profile.max_height,
    );
    let output_path_str = output_path.to_string_lossy().to_string();
    let mut output_ctx =
        format::output(&output_path_str).context("Не удалось открыть fallback MP4 output")?;
    let global_header = output_ctx
        .format()
        .flags()
        .contains(format::Flags::GLOBAL_HEADER);

    let codec = encoder::find(codec::Id::H264).ok_or_else(|| anyhow!("H264 encoder not found"))?;
    let output_stream_index = {
        let mut output_stream = output_ctx
            .add_stream(codec)
            .context("Не удалось создать fallback output stream")?;
        let index = output_stream.index();
        let mut encoder = codec::context::Context::new_with_codec(codec)
            .encoder()
            .video()
            .context("Не удалось создать fallback H264 encoder")?;
        encoder.set_width(target_width);
        encoder.set_height(target_height);
        encoder.set_format(format::Pixel::YUV420P);
        encoder.set_color_range(util::color::Range::MPEG);
        encoder.set_colorspace(decoder.color_space());
        encoder.set_time_base(input_time_base);
        encoder.set_frame_rate(decoder.frame_rate());
        encoder.set_aspect_ratio(Rational::new(1, 1));
        encoder.set_bit_rate(profile.bit_rate);
        encoder.set_max_bit_rate(profile.max_bit_rate);
        if global_header {
            encoder.set_flags(codec::Flags::GLOBAL_HEADER);
        }

        let mut options = Dictionary::new();
        let bit_rate = profile.bit_rate.to_string();
        let max_rate = profile.max_bit_rate.to_string();
        let buffer_size = (profile.max_bit_rate * 2).to_string();
        options.set("b", &bit_rate);
        options.set("maxrate", &max_rate);
        options.set("bufsize", &buffer_size);
        options.set("preset", profile.preset);
        let encoder = encoder
            .open_with(options)
            .context("Не удалось открыть fallback H264 encoder")?;
        output_stream.set_parameters(&encoder);
        (index, encoder)
    };
    let (output_stream_index, mut encoder) = output_stream_index;

    let mut header_options = Dictionary::new();
    header_options.set("movflags", "+faststart");
    output_ctx
        .write_header_with(header_options)
        .context("Не удалось записать fallback MP4 header")?;
    let output_time_base = output_ctx
        .stream(output_stream_index)
        .ok_or_else(|| anyhow!("Fallback output stream missing"))?
        .time_base();

    let mut scaler = FrameScaler::new(
        decoder.format(),
        decoder.width(),
        decoder.height(),
        format::Pixel::YUV420P,
        target_width,
        target_height,
    )
    .context("Не удалось создать scaler для fallback записи")?;

    let mut capture_started_at = None;
    let mut encoded_frames = 0usize;
    while let Some(packet) = read_packet(&mut input_ctx)? {
        if packet.stream() != input_stream_index {
            continue;
        }

        if capture_started_at.is_some_and(|started_at: Instant| {
            started_at.elapsed() >= Duration::from_secs(seconds as u64)
        }) {
            break;
        }

        decoder
            .send_packet(&packet)
            .context("Не удалось отправить packet в fallback decoder")?;
        let frames = encode_available_frames(
            &mut decoder,
            &mut scaler,
            &mut encoder,
            &mut output_ctx,
            output_stream_index,
            input_time_base,
            output_time_base,
        )?;
        if frames > 0 {
            encoded_frames += frames;
            capture_started_at.get_or_insert_with(Instant::now);
        }
    }

    anyhow::ensure!(
        capture_started_at.is_some_and(
            |started: Instant| started.elapsed() >= Duration::from_secs(seconds.into())
        ),
        "Camera stream ended before requested duration"
    );
    if encoded_frames == 0 {
        return Err(anyhow!(
            "Не удалось декодировать video frames из камеры для fallback записи"
        ));
    }

    check_native_cancelled()?;
    decoder.send_eof().ok();
    encode_available_frames(
        &mut decoder,
        &mut scaler,
        &mut encoder,
        &mut output_ctx,
        output_stream_index,
        input_time_base,
        output_time_base,
    )?;
    encoder
        .send_eof()
        .context("Не удалось flush fallback H264 encoder")?;
    write_available_packets(
        &mut encoder,
        &mut output_ctx,
        output_stream_index,
        input_time_base,
        output_time_base,
    )?;

    output_ctx
        .write_trailer()
        .context("Не удалось записать fallback MP4 trailer")?;
    log::info!(
        "Camera transcode fallback finished: camera={} {}, frames={}, output={}",
        camera.id,
        camera.name,
        encoded_frames,
        output_path.display()
    );

    Ok(())
}

fn encode_available_frames(
    decoder: &mut ffmpeg::decoder::Video,
    scaler: &mut FrameScaler,
    encoder: &mut encoder::Video,
    output_ctx: &mut format::context::Output,
    output_stream_index: usize,
    input_time_base: Rational,
    output_time_base: Rational,
) -> Result<usize> {
    let mut decoded = frame::Video::empty();
    let mut encoded_frames = 0usize;
    while decoder.receive_frame(&mut decoded).is_ok() {
        check_native_cancelled()?;
        let mut scaled = frame::Video::empty();
        scaler
            .run(&decoded, &mut scaled)
            .context("Не удалось масштабировать кадр")?;
        check_native_cancelled()?;
        scaled.set_pts(decoded.timestamp());
        scaled.set_kind(picture::Type::None);
        encoder
            .send_frame(&scaled)
            .context("Не удалось отправить кадр в H264 encoder")?;
        write_available_packets(
            encoder,
            output_ctx,
            output_stream_index,
            input_time_base,
            output_time_base,
        )?;
        encoded_frames += 1;
    }

    Ok(encoded_frames)
}

fn write_available_packets(
    encoder: &mut encoder::Video,
    output_ctx: &mut format::context::Output,
    output_stream_index: usize,
    input_time_base: Rational,
    output_time_base: Rational,
) -> Result<()> {
    let mut encoded = ffmpeg::Packet::empty();
    while encoder.receive_packet(&mut encoded).is_ok() {
        check_native_cancelled()?;
        encoded.set_stream(output_stream_index);
        encoded.rescale_ts(input_time_base, output_time_base);
        encoded.write_interleaved(output_ctx)?;
    }

    Ok(())
}

fn scaled_dimensions(width: u32, height: u32, max_width: u32, max_height: u32) -> (u32, u32) {
    let (max_width, max_height) = if height > width && max_width > max_height {
        (max_height, max_width)
    } else {
        (max_width, max_height)
    };

    if width <= max_width && height <= max_height {
        return (make_even(width), make_even(height));
    }

    let scale = (max_width as f64 / width as f64).min(max_height as f64 / height as f64);
    let scaled_width = make_even_nearest((width as f64 * scale).round() as u32);
    let scaled_height = make_even_nearest((height as f64 * scale).round() as u32);
    (scaled_width.max(2), scaled_height.max(2))
}

fn make_even(value: u32) -> u32 {
    make_even_nearest(value)
}

fn make_even_nearest(value: u32) -> u32 {
    if value.is_multiple_of(2) {
        value
    } else {
        value.saturating_add(1).max(2)
    }
}

fn remux_camera_clip(camera: &Camera, seconds: u32, output_path: &Path) -> Result<()> {
    log::info!(
        "Camera remux started: camera={} {}, duration={}s, output={}",
        camera.id,
        camera.name,
        seconds,
        output_path.display()
    );
    let mut input_ctx = open_camera_input(&camera.stream_url)?;
    let input_stream = input_ctx
        .streams()
        .best(media::Type::Video)
        .ok_or_else(|| anyhow!("В потоке камеры нет видео"))?;
    let input_stream_index = input_stream.index();
    let input_time_base = input_stream.time_base();
    let fallback_packet_duration =
        frame_duration_ticks(input_stream.avg_frame_rate(), input_time_base)
            .or_else(|| frame_duration_ticks(input_stream.rate(), input_time_base))
            .unwrap_or_else(|| {
                frame_duration_ticks(Rational::new(30, 1), input_time_base).unwrap_or(1)
            });

    let output_path = output_path.to_string_lossy().to_string();
    let mut output_ctx = format::output(&output_path).context("Не удалось открыть MP4 output")?;

    let output_stream_index = {
        let mut output_stream = output_ctx
            .add_stream(encoder::find(codec::Id::None))
            .context("Не удалось создать output stream")?;
        output_stream.set_parameters(input_stream.parameters());

        unsafe {
            (*output_stream.parameters().as_mut_ptr()).codec_tag = 0;
        }

        output_stream.index()
    };

    let mut header_options = Dictionary::new();
    header_options.set("movflags", "+faststart");
    output_ctx
        .write_header_with(header_options)
        .context("Не удалось записать MP4 header")?;

    let mut wrote_packets = 0usize;
    let mut next_synthetic_pts = 0i64;
    let mut started_on_keyframe = false;
    let keyframe_wait_started_at = Instant::now();
    let mut record_started_at = None;

    while let Some(mut packet) = read_packet(&mut input_ctx)? {
        if packet.stream() != input_stream_index {
            continue;
        }

        if !started_on_keyframe {
            if keyframe_wait_started_at.elapsed() >= Duration::from_secs(REMUX_KEYFRAME_WAIT_S) {
                break;
            }

            if !packet.is_key() {
                continue;
            }

            started_on_keyframe = true;
            record_started_at = Some(Instant::now());
        } else if record_started_at
            .is_some_and(|started_at| started_at.elapsed() >= Duration::from_secs(seconds as u64))
        {
            break;
        }

        normalize_packet_timestamps(
            &mut packet,
            &mut next_synthetic_pts,
            fallback_packet_duration,
        );

        let output_stream = output_ctx
            .stream(output_stream_index)
            .ok_or_else(|| anyhow!("Output stream missing"))?;
        packet.rescale_ts(input_time_base, output_stream.time_base());
        packet.set_position(-1);
        packet.set_stream(output_stream_index);
        packet
            .write_interleaved(&mut output_ctx)
            .context("Не удалось записать video packet в MP4")?;
        wrote_packets += 1;
    }

    anyhow::ensure!(
        record_started_at.is_some_and(
            |started: Instant| started.elapsed() >= Duration::from_secs(seconds.into())
        ),
        "Camera stream ended before requested duration"
    );
    if wrote_packets == 0 {
        return Err(anyhow!(
            "Не удалось получить video packets из камеры: keyframe не пришел за {}с",
            REMUX_KEYFRAME_WAIT_S
        ));
    }

    output_ctx
        .write_trailer()
        .context("Не удалось записать MP4 trailer")?;
    log::info!(
        "Camera remux finished: camera={} {}, packets={}, output={}",
        camera.id,
        camera.name,
        wrote_packets,
        output_path
    );

    Ok(())
}

pub(crate) fn safe_stream_label(stream_url: &str) -> String {
    if let Some((scheme, rest)) = stream_url.split_once("://") {
        let host = rest
            .rsplit_once('@')
            .map(|(_, value)| value)
            .unwrap_or(rest)
            .split(['/', '?', '#'])
            .next()
            .unwrap_or("");
        if host.is_empty() {
            return format!("{}://<hidden>", scheme);
        }

        return format!("{}://{}", scheme, host);
    }

    stream_url
        .split('/')
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or("<hidden>")
        .to_string()
}

pub(crate) fn sanitize_camera_error(error: &anyhow::Error) -> String {
    sanitize_camera_error_text(&format!("{:#}", error))
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join(" | ")
}

fn sanitize_camera_error_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut offset = 0;

    while let Some(relative_start) = find_next_media_url(&text[offset..]) {
        let start = offset + relative_start;
        result.push_str(&text[offset..start]);

        let url_len = media_url_len(&text[start..]);
        let end = start + url_len;
        result.push_str(&safe_stream_label(&text[start..end]));
        offset = end;
    }

    result.push_str(&text[offset..]);
    result
}

fn find_next_media_url(text: &str) -> Option<usize> {
    ["rtsp://", "rtsps://", "http://", "https://"]
        .iter()
        .filter_map(|scheme| text.find(scheme))
        .min()
}

fn media_url_len(text: &str) -> usize {
    let mut chars = text.char_indices().peekable();
    while let Some((idx, ch)) = chars.next() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']') {
            return idx;
        }

        if ch == ':' && chars.peek().is_some_and(|(_, next)| next.is_whitespace()) {
            return idx;
        }
    }

    text.len()
}

fn normalize_packet_timestamps(
    packet: &mut ffmpeg::Packet,
    next_synthetic_pts: &mut i64,
    fallback_duration: i64,
) {
    let duration = if packet.duration() > 0 {
        packet.duration()
    } else {
        fallback_duration
    };

    match (packet.pts(), packet.dts()) {
        (Some(pts), Some(dts)) => {
            *next_synthetic_pts = pts.max(dts).saturating_add(duration);
        }
        (Some(pts), None) => {
            packet.set_dts(Some(pts));
            *next_synthetic_pts = pts.saturating_add(duration);
        }
        (None, Some(dts)) => {
            packet.set_pts(Some(dts));
            *next_synthetic_pts = dts.saturating_add(duration);
        }
        (None, None) => {
            let pts = *next_synthetic_pts;
            packet.set_pts(Some(pts));
            packet.set_dts(Some(pts));
            *next_synthetic_pts = next_synthetic_pts.saturating_add(duration);
        }
    }

    if packet.duration() <= 0 {
        packet.set_duration(duration);
    }
}

fn frame_duration_ticks(frame_rate: Rational, time_base: Rational) -> Option<i64> {
    if frame_rate.numerator() <= 0
        || frame_rate.denominator() <= 0
        || time_base.numerator() <= 0
        || time_base.denominator() <= 0
    {
        return None;
    }

    let numerator = i64::from(frame_rate.denominator()) * i64::from(time_base.denominator());
    let denominator = i64::from(frame_rate.numerator()) * i64::from(time_base.numerator());

    Some((numerator / denominator).max(1))
}

pub(crate) fn open_camera_input(stream_url: &str) -> Result<format::context::Input> {
    let mut options = Dictionary::new();
    if stream_url.starts_with("rtsp://") || stream_url.starts_with("rtsps://") {
        options.set("rtsp_transport", "tcp");
    }
    options.set("timeout", "5000000");
    options.set("stimeout", "5000000");
    options.set("rw_timeout", "5000000");
    open_media_input(stream_url, options)
}

pub(crate) async fn inspect_archived_mp4(path: PathBuf, check_box_sizes: bool) -> Result<bool> {
    run_local_media_job_until(Instant::now() + Duration::from_secs(8), move || {
        if check_box_sizes && !archived_mp4_boxes_fit(&path)? {
            return Ok(false);
        }
        init_ffmpeg();
        let path = path.to_str().context("Recording path is not UTF-8")?;
        let mut options = Dictionary::new();
        options.set("protocol_whitelist", "file");
        options.set("format_whitelist", "mov,mp4,m4a,3gp,3g2,mj2");
        let mut input = match open_media_input(path, options) {
            Ok(input) => input,
            Err(error) if invalid_archived_mp4(&error) => return Ok(false),
            Err(error) => return Err(error),
        };
        let Some(stream) = input.streams().best(media::Type::Video) else {
            return Ok(false);
        };
        let stream_index = stream.index();
        loop {
            match read_packet(&mut input) {
                Ok(Some(packet)) if packet.stream() == stream_index => {
                    return Ok(packet.size() > 0 && !packet.is_corrupt());
                }
                Ok(Some(_)) => {}
                Ok(None) => return Ok(false),
                Err(error) if invalid_archived_mp4(&error) => return Ok(false),
                Err(error) => return Err(error),
            }
        }
    })
    .await
}

// Legacy manual imports did not save their expected size. Faststart places
// moov before the video data, so probing the first packet alone misses tails
// truncated inside mdat. Inspect top-level box lengths using only seeks.
fn archived_mp4_boxes_fit(path: &Path) -> Result<bool> {
    let mut file = std::fs::File::open(path)?;
    let size = file.metadata()?.len();
    let mut offset = 0;
    let mut has_movie = false;
    let mut has_data = false;
    while offset < size {
        check_native_cancelled()?;
        if size - offset < 8 {
            return Ok(false);
        }
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0; 8];
        file.read_exact(&mut header)?;
        let size32 = u32::from_be_bytes(header[..4].try_into().unwrap());
        let (box_size, header_size) = if size32 == 1 {
            if size - offset < 16 {
                return Ok(false);
            }
            let mut size64 = [0; 8];
            file.read_exact(&mut size64)?;
            (u64::from_be_bytes(size64), 16)
        } else {
            (u64::from(size32), 8)
        };
        if box_size < header_size || box_size > size - offset {
            return Ok(false);
        }
        if box_size > header_size {
            has_movie |= &header[4..] == b"moov";
            has_data |= &header[4..] == b"mdat";
        }
        offset += box_size;
    }
    Ok(has_movie && has_data)
}

fn invalid_archived_mp4(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref::<ffmpeg::Error>(),
        Some(
            ffmpeg::Error::InvalidData
                | ffmpeg::Error::DemuxerNotFound
                | ffmpeg::Error::Eof
                | ffmpeg::Error::Other {
                    errno: ffmpeg::error::EINVAL | ffmpeg::error::ENOENT
                }
        )
    )
}

fn open_media_input(stream_url: &str, options: Dictionary<'_>) -> Result<format::context::Input> {
    let _io_deadline = IoDeadline::new();
    check_native_cancelled()?;
    let path = std::ffi::CString::new(stream_url).context("Invalid media path")?;
    // ffmpeg-next 8.1 PacketIter retries every error, and input_with_interrupt
    // leaks its boxed callback. Own the context explicitly without callback data.
    unsafe {
        let mut context = ffmpeg::ffi::avformat_alloc_context();
        anyhow::ensure!(!context.is_null(), "Cannot allocate media input");
        (*context).interrupt_callback = ffmpeg::ffi::AVIOInterruptCB {
            callback: Some(interrupt_native),
            opaque: std::ptr::null_mut(),
        };
        let mut options_ptr = options.disown();
        let opened = ffmpeg::ffi::avformat_open_input(
            &mut context,
            path.as_ptr(),
            std::ptr::null_mut(),
            &mut options_ptr,
        );
        let _options = Dictionary::own(options_ptr);
        if opened < 0 {
            if !context.is_null() {
                ffmpeg::ffi::avformat_close_input(&mut context);
            }
            return Err(ffmpeg::Error::from(opened))
                .with_context(|| format!("Cannot open {}", safe_stream_label(stream_url)));
        }
        let found = ffmpeg::ffi::avformat_find_stream_info(context, std::ptr::null_mut());
        if found < 0 {
            ffmpeg::ffi::avformat_close_input(&mut context);
            return Err(ffmpeg::Error::from(found))
                .with_context(|| format!("Cannot inspect {}", safe_stream_label(stream_url)));
        }
        Ok(format::context::Input::wrap(context))
    }
}

pub(crate) fn read_packet(input: &mut format::context::Input) -> Result<Option<ffmpeg::Packet>> {
    let _io_deadline = IoDeadline::new();
    read_with_retry(|| {
        let mut packet = ffmpeg::Packet::empty();
        packet.read(input)?;
        Ok(packet)
    })
}

fn read_with_retry<T>(
    mut read: impl FnMut() -> std::result::Result<T, ffmpeg::Error>,
) -> Result<Option<T>> {
    let mut retries = 0;
    loop {
        check_native_cancelled()?;
        match read() {
            Ok(packet) => return Ok(Some(packet)),
            Err(ffmpeg::Error::Eof) => return Ok(None),
            Err(ffmpeg::Error::Other { errno })
                if errno == ffmpeg::error::EAGAIN && retries < 20 =>
            {
                retries += 1;
                thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error).context("Media read failed"),
        }
    }
}

fn read_temp_file(path: PathBuf, command_result: Result<()>) -> Result<Vec<u8>> {
    if let Err(error) = command_result {
        let _ = std::fs::remove_file(&path);
        return Err(error);
    }

    let bytes =
        std::fs::read(&path).with_context(|| format!("Не удалось прочитать файл {:?}", path))?;
    let _ = std::fs::remove_file(&path);

    if bytes.is_empty() {
        return Err(anyhow!("LibAV создал пустой файл"));
    }

    Ok(bytes)
}

pub(crate) fn tmp_output_path(output_path: &Path) -> PathBuf {
    let stem = output_path
        .file_stem()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();
    let extension = output_path
        .extension()
        .map(|value| value.to_string_lossy())
        .unwrap_or_default();

    if extension.is_empty() {
        output_path.with_file_name(format!(".{}.tmp", stem))
    } else {
        output_path.with_file_name(format!(".{}.tmp.{}", stem, extension))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_ffmpeg_diagnostics_keep_metadata_without_credentials() -> Result<()> {
        const CHILD: &str = "TELEGRAM_HA_FFMPEG_LOG_TEST_CHILD";
        const SECRET: &str = "native-fixture-secret";
        if std::env::var_os(CHILD).is_some() {
            pretty_env_logger::try_init()?;
            init_ffmpeg();
            let fixture = c"https://user:native-fixture-secret@example.invalid/segment";
            unsafe {
                use ffmpeg::ffi;
                ffi::av_log(
                    std::ptr::null_mut(),
                    ffi::AV_LOG_WARNING,
                    c"Synthetic input could not be opened: %s\n".as_ptr(),
                    fixture.as_ptr(),
                );
                let mut codec = ffi::avcodec_alloc_context3(std::ptr::null());
                anyhow::ensure!(!codec.is_null(), "Could not allocate test codec context");
                ffi::av_log(
                    codec.cast(),
                    ffi::AV_LOG_ERROR,
                    c"Synthetic decoder error for %s\n".as_ptr(),
                    fixture.as_ptr(),
                );
                ffi::avcodec_free_context(&mut codec);
            }
            return Ok(());
        }

        let output = std::process::Command::new(std::env::current_exe()?)
            .args([
                "--exact",
                "core::cameras::tests::native_ffmpeg_diagnostics_keep_metadata_without_credentials",
                "--nocapture",
            ])
            .env(CHILD, "1")
            .env("RUST_LOG", "warn")
            .output()?;
        assert!(output.status.success());
        let stderr = std::str::from_utf8(&output.stderr)?;
        assert!(!stderr.contains(SECRET));
        assert!(stderr.contains("operation=ffmpeg level=24 category=None"));
        assert!(stderr.contains("operation=ffmpeg level=16 category=Some("));
        Ok(())
    }
    use image::ImageEncoder;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    async fn snapshot_response(response: &'static [u8]) -> Result<reqwest::Response> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/snapshot", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await?;
            let mut socket = BufReader::new(socket);
            let mut header = String::new();
            loop {
                if socket.read_line(&mut header).await? == 0 || header == "\r\n" {
                    break;
                }
                header.clear();
            }
            socket.get_mut().write_all(response).await
        });
        let response = reqwest::Client::builder()
            .no_proxy()
            .timeout(Duration::from_secs(2))
            .build()?
            .get(url)
            .send()
            .await?;
        server.await??;
        Ok(response)
    }

    #[tokio::test]
    async fn snapshot_body_rejects_oversize_content_length_without_reading_body() -> Result<()> {
        let response = snapshot_response(b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\n").await?;
        let error = read_snapshot_body(response, "local", 8).await.unwrap_err();
        assert!(is_snapshot_source_error(&error));
        assert!(error.to_string().contains("exceeded 8 bytes"));
        Ok(())
    }

    #[tokio::test]
    async fn snapshot_body_caps_chunked_responses_at_exact_byte_limit() -> Result<()> {
        let response = snapshot_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n12345\r\n3\r\n678\r\n0\r\n\r\n",
        )
        .await?;
        assert_eq!(response.content_length(), None);
        assert_eq!(read_snapshot_body(response, "local", 8).await?, b"12345678");

        let response = snapshot_response(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5\r\n12345\r\n4\r\n6789\r\n0\r\n\r\n",
        )
        .await?;
        let error = read_snapshot_body(response, "local", 8).await.unwrap_err();
        assert!(is_snapshot_source_error(&error));
        assert!(error.to_string().contains("exceeded 8 bytes"));
        Ok(())
    }

    #[test]
    fn snapshot_decode_checks_dimensions_before_decoding() -> Result<()> {
        fn png(width: u32) -> Result<Vec<u8>> {
            let mut output = Vec::new();
            image::codecs::png::PngEncoder::new(&mut output).write_image(
                &vec![0; width as usize],
                width,
                1,
                image::ExtendedColorType::L8,
            )?;
            Ok(output)
        }

        assert!(process_http_snapshot(png(MAX_SNAPSHOT_DIMENSION)?, false).is_ok());
        let large = png(MAX_SNAPSHOT_DIMENSION + 1)?;
        assert!(image::load_from_memory(&large).is_ok());
        assert!(is_snapshot_source_error(
            &process_http_snapshot(large, false).unwrap_err()
        ));
        Ok(())
    }

    #[test]
    fn telegram_preview_reencodes_an_over_limit_png() -> Result<()> {
        use image::{codecs::png, ImageEncoder};

        let (width, height) = (2048, 2048);
        let mut pixels = vec![0; width * height * 3];
        let mut random = 0xc98e_4ca7_u32;
        for sample in &mut pixels {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            *sample = random as u8;
        }
        let mut png = Vec::new();
        png::PngEncoder::new_with_quality(
            &mut png,
            png::CompressionType::Fast,
            png::FilterType::NoFilter,
        )
        .write_image(
            &pixels,
            width as u32,
            height as u32,
            image::ExtendedColorType::Rgb8,
        )?;
        assert!(
            png.len() > TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES && png.len() <= MAX_SNAPSHOT_BODY_BYTES
        );
        let jpeg = process_http_snapshot(png, true)?;
        assert_eq!(image::guess_format(&jpeg)?, image::ImageFormat::Jpeg);
        assert!(jpeg.len() <= TELEGRAM_PHOTO_UPLOAD_LIMIT_BYTES);
        assert_eq!(
            telegram_photo_dimensions(&jpeg)?,
            (width as u32, height as u32)
        );
        assert!(check_telegram_photo_geometry(6_001, 4_000).is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn temporary_media_sweep_requires_unlocked_owned_directory() -> Result<()> {
        use std::io::Read;
        use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
        use std::process::{Command, Stdio};

        const TEST_ROOT: &str = "TELEGRAM_HA_TEST_TEMP_MEDIA_ROOT";
        if let Some(root) = std::env::var_os(TEST_ROOT) {
            let root = PathBuf::from(root);
            let owner = TemporaryMedia::new_in(&root)?;
            std::fs::write(owner.path(), b"video")?;
            std::fs::write(
                root.join("child-ready-started"),
                owner.0.path.file_name().unwrap().as_encoded_bytes(),
            )?;
            std::fs::rename(root.join("child-ready-started"), root.join("child-ready"))?;
            // Exiting the subprocess without dropping the owner simulates a
            // crash. The OS releases the file lock while the job remains.
            let _ = std::io::stdin().read(&mut [0]);
            std::process::exit(0);
        }

        let test_root = TemporaryMedia::new()?;
        let root = &test_root.0.path;
        let uid = std::fs::symlink_metadata(root)?.uid();
        let unmarked = root.join(format!("{}unmarked", TEMP_MEDIA_PREFIX));
        std::fs::DirBuilder::new().mode(0o700).create(&unmarked)?;
        std::fs::write(unmarked.join(TEMP_MEDIA_OWNER), b"")?;
        let symlink = root.join(format!("{}symlink", TEMP_MEDIA_PREFIX));
        std::os::unix::fs::symlink(&unmarked, &symlink)?;

        let mut child = Command::new("/bin/sh")
            .args(["-c", "umask 022; exec \"$@\"", "temporary media test"])
            .arg(std::env::current_exe()?)
            .args([
                "--exact",
                "core::cameras::tests::temporary_media_sweep_requires_unlocked_owned_directory",
            ])
            .env(TEST_ROOT, root)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()?;
        let ready = root.join("child-ready");
        let deadline = Instant::now() + Duration::from_secs(5);
        while !ready.exists() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        let job = root.join(std::fs::read_to_string(&ready)?);
        assert_eq!(std::fs::metadata(&job)?.permissions().mode() & 0o777, 0o700);
        assert_eq!(
            std::fs::metadata(job.join(TEMP_MEDIA_OWNER))?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        cleanup_abandoned_media_in(root, uid, Duration::ZERO);
        assert!(job.join("video.mp4").exists());
        drop(child.stdin.take());
        assert!(child.wait()?.success());

        cleanup_abandoned_media_in(root, uid, Duration::from_secs(1800));
        assert!(job.exists());
        cleanup_abandoned_media_in(root, uid, Duration::ZERO);
        assert!(!job.exists());
        assert!(unmarked.is_dir());
        assert!(std::fs::symlink_metadata(&symlink)?.is_symlink());
        Ok(())
    }

    #[test]
    fn frame_duration_uses_stream_time_base() {
        assert_eq!(
            frame_duration_ticks(Rational::new(30, 1), Rational::new(1, 90_000)),
            Some(3_000)
        );
    }

    #[test]
    fn frame_duration_rejects_invalid_rate() {
        assert_eq!(
            frame_duration_ticks(Rational::new(0, 1), Rational::new(1, 90_000)),
            None
        );
    }

    #[test]
    fn scaled_dimensions_preserve_aspect_and_even_values() {
        assert_eq!(scaled_dimensions(1920, 1080, 1920, 1080), (1920, 1080));
        assert_eq!(scaled_dimensions(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(scaled_dimensions(1080, 1920, 1280, 720), (720, 1280));
    }

    #[test]
    fn scaled_dimensions_keep_small_even_frame() {
        assert_eq!(scaled_dimensions(640, 360, 1280, 720), (640, 360));
    }

    #[test]
    fn tmp_output_path_keeps_media_extension_for_ffmpeg_muxer_detection() {
        let path = Path::new("data/recordings/camera_3_session_1_segment_1.telegram.mp4");

        assert_eq!(
            tmp_output_path(path),
            PathBuf::from("data/recordings/.camera_3_session_1_segment_1.telegram.tmp.mp4")
        );
    }

    #[test]
    fn safe_stream_label_hides_credentials() {
        assert_eq!(
            safe_stream_label("rtsp://user:secret@192.168.1.20:554/live?token=abc"),
            "rtsp://192.168.1.20:554"
        );
        assert_eq!(
            safe_stream_label("http://camera.local/snapshot?token=abc"),
            "http://camera.local"
        );
        assert_eq!(
            safe_stream_label("http://camera.local?token=abc"),
            "http://camera.local"
        );
    }

    #[test]
    fn camera_error_text_redacts_media_urls() {
        let text = sanitize_camera_error_text(
            "failed rtsp://user:secret@192.168.1.20:554/live?token=abc: denied; snapshot https://camera.local/snapshot?token=abc",
        );

        assert!(text.contains("rtsp://192.168.1.20:554"));
        assert!(text.contains("https://camera.local"));
        assert!(!text.contains("secret"));
        assert!(!text.contains("token=abc"));
        assert!(!text.contains("/snapshot"));
    }
}

#[cfg(test)]
pub(crate) static NATIVE_POOL_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[cfg(test)]
pub(crate) async fn reserve_local_media_capacity_for_test(
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    Ok(CameraJobPool::LocalMedia
        .semaphore()
        .acquire_many_owned(MAX_LOCAL_MEDIA_JOBS as u32)
        .await?)
}

#[cfg(test)]
pub(crate) async fn reserve_archive_pre_roll_capacity_for_test(
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    Ok(CameraJobPool::ArchivePreRoll
        .semaphore()
        .acquire_many_owned(MAX_ARCHIVE_PRE_ROLL_JOBS as u32)
        .await?)
}

#[cfg(test)]
pub(crate) async fn reserve_recording_capacity_for_test(
) -> Result<tokio::sync::OwnedSemaphorePermit> {
    Ok(CameraJobPool::Recording
        .semaphore()
        .acquire_many_owned(RECORDING_JOB_LIMIT.load(Ordering::Relaxed) as u32)
        .await?)
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    async fn archival_queue_shutdown_releases_waiter_without_consuming_capacity() -> Result<()> {
        let semaphore = Arc::new(Semaphore::new(0));
        let shutdown = CancellationToken::new();
        let pending = acquire_archival_capacity(semaphore.clone(), &shutdown);
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("archival queue should wait: {result:?}"),
            _ = tokio::time::sleep(Duration::from_millis(20)) => {}
        }
        shutdown.cancel();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut pending)
                .await?
                .is_err()
        );
        semaphore.add_permits(1);
        assert_eq!(semaphore.available_permits(), 1);
        Ok(())
    }

    #[test]
    fn packet_read_distinguishes_eof_io_and_bounded_temporary_errors() {
        assert_eq!(
            read_with_retry::<u8>(|| Err(ffmpeg::Error::Eof)).unwrap(),
            None
        );
        let mut attempts = 0;
        assert!(read_with_retry::<u8>(|| {
            attempts += 1;
            Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EIO,
            })
        })
        .is_err());
        assert_eq!(attempts, 1);
        let mut attempts = 0;
        assert_eq!(
            read_with_retry(|| {
                attempts += 1;
                if attempts < 3 {
                    Err(ffmpeg::Error::Other {
                        errno: ffmpeg::error::EAGAIN,
                    })
                } else {
                    Ok(7)
                }
            })
            .unwrap(),
            Some(7)
        );
        let mut attempts = 0;
        assert!(read_with_retry::<u8>(|| {
            attempts += 1;
            Err(ffmpeg::Error::Other {
                errno: ffmpeg::error::EAGAIN,
            })
        })
        .is_err());
        assert_eq!(attempts, 21);
    }

    #[tokio::test]
    async fn four_recordings_have_capacity_and_cancelled_native_keeps_permit() -> Result<()> {
        let _pool_test = NATIVE_POOL_TEST_LOCK.lock().await;
        configure_recording_pool(4);
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut tasks = Vec::new();
        let mut releases = Vec::new();
        let (started_tx, mut started_rx) = tokio::sync::mpsc::channel(4);
        for _ in 0..4 {
            let release = Arc::new(AtomicBool::new(false));
            releases.push(release.clone());
            let active = active.clone();
            let peak = peak.clone();
            let tx = started_tx.clone();
            tasks.push(tokio::spawn(run_isolated_job(
                CameraJobPool::Recording,
                Duration::from_secs(5),
                move || {
                    let count = active.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(count, Ordering::SeqCst);
                    tx.blocking_send(()).unwrap();
                    while !release.load(Ordering::Acquire) {
                        thread::sleep(Duration::from_millis(1));
                    }
                    active.fetch_sub(1, Ordering::SeqCst);
                    Ok(())
                },
            )));
        }
        for _ in 0..4 {
            tokio::time::timeout(Duration::from_secs(2), started_rx.recv()).await?;
        }
        // Live/health and local jobs do not steal archival capacity.
        run_isolated_job(CameraJobPool::LiveCamera, Duration::from_secs(1), || Ok(())).await?;
        tasks.remove(0).abort();
        let fifth_started = Arc::new(AtomicBool::new(false));
        let started = fifth_started.clone();
        let fifth = tokio::spawn(run_isolated_job(
            CameraJobPool::Recording,
            Duration::from_secs(1),
            move || {
                started.store(true, Ordering::Release);
                Ok(())
            },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !fifth_started.load(Ordering::Acquire),
            "async abort must not free the native permit"
        );
        releases[0].store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), fifth).await???;
        for release in releases {
            release.store(true, Ordering::Release);
        }
        for task in tasks {
            task.await??;
        }
        assert_eq!(peak.load(Ordering::Relaxed), 4);
        assert_eq!(active.load(Ordering::Relaxed), 0);
        assert_eq!(RECORDING_CAMERA_JOBS.get().unwrap().available_permits(), 4);
        Ok(())
    }

    #[tokio::test]
    async fn repeated_native_deadlines_return_capacity_and_temp_owner_survives_cancel() -> Result<()>
    {
        for _ in 0..10 {
            let result =
                run_isolated_job(CameraJobPool::LocalMedia, Duration::from_millis(5), || {
                    loop {
                        check_native_cancelled()?;
                        thread::sleep(Duration::from_millis(1));
                    }
                    #[allow(unreachable_code)]
                    Ok(())
                })
                .await;
            assert!(result.is_err());
        }
        run_isolated_job(CameraJobPool::LocalMedia, Duration::from_secs(1), || Ok(())).await?;
        let first = TemporaryMedia::new()?;
        let second = TemporaryMedia::new()?;
        assert_ne!(first.path(), second.path());
        std::fs::write(first.path(), b"one")?;
        std::fs::write(second.path(), b"two")?;
        let native_owner = first.clone();
        let first_path = first.path();
        drop(first);
        assert!(first_path.exists());
        drop(native_owner);
        assert!(!first_path.exists());
        assert_eq!(std::fs::read(second.path())?, b"two");
        Ok(())
    }

    #[tokio::test]
    async fn libav_interrupt_stops_stalled_rtsp_open_before_returning() -> Result<()> {
        init_ffmpeg();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("rtsp://{}/stalled", listener.local_addr()?);
        let server = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
            drop(socket);
        });
        let started = Instant::now();
        let result = run_isolated_job(
            CameraJobPool::LiveCamera,
            Duration::from_millis(100),
            move || {
                let _input = open_camera_input(&url)?;
                Ok(())
            },
        )
        .await;
        server.abort();
        assert!(result.is_err());
        assert!(started.elapsed() < Duration::from_secs(2));
        Ok(())
    }
}
