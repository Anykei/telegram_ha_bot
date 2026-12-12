use crate::db;
use crate::models::{AppConfig, CameraSnapshotCache};
use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

const CAMERA_SNAPSHOT_REFRESH_S: i64 = 15;
const CAMERA_SNAPSHOT_FAILURE_BACKOFF_S: i64 = 30;
const CAMERA_SNAPSHOT_WARNING_COOLDOWN_S: i64 = 300;
const CAMERA_SNAPSHOT_INITIAL_WAIT: StdDuration = StdDuration::from_millis(1200);
const CAMERA_SNAPSHOT_WAIT_STEP: StdDuration = StdDuration::from_millis(100);

#[derive(Default)]
pub(crate) struct SnapshotPreview {
    pub bytes: Option<Vec<u8>>,
    pub received_at: Option<DateTime<Utc>>,
    pub refreshing: bool,
    pub failed: bool,
}

impl SnapshotPreview {
    fn from_cache(cache: &CameraSnapshotCache) -> Self {
        Self {
            bytes: cache.bytes.clone(),
            received_at: cache.captured_at,
            refreshing: cache.refreshing,
            failed: cache.failed_at.is_some(),
        }
    }

    pub fn is_stale(&self, now: DateTime<Utc>) -> bool {
        self.received_at
            .is_some_and(|at| now - at >= Duration::seconds(CAMERA_SNAPSHOT_REFRESH_S))
    }
}

pub(crate) async fn resolve(
    config: Arc<AppConfig>,
    camera: db::cameras::Camera,
) -> SnapshotPreview {
    let camera_id = camera.id;
    let now = Utc::now();
    let mut cache_by_camera = config.camera_snapshot_cache.lock().await;

    if let Some(cache) = cache_by_camera.get_mut(&camera_id) {
        if let (Some(_), Some(captured_at)) = (&cache.bytes, cache.captured_at) {
            if now - captured_at < Duration::seconds(CAMERA_SNAPSHOT_REFRESH_S) {
                return SnapshotPreview::from_cache(cache);
            }
        }

        if cache.failed_at.is_some_and(|failed_at| {
            now - failed_at < Duration::seconds(CAMERA_SNAPSHOT_FAILURE_BACKOFF_S)
        }) {
            return SnapshotPreview::from_cache(cache);
        }

        if !cache.refreshing {
            cache.refreshing = true;
            spawn_refresh(config.clone(), camera);
        }
        if cache.bytes.is_none() {
            drop(cache_by_camera);
            return wait_for_initial_capture(config, camera_id).await;
        }
        return SnapshotPreview::from_cache(cache);
    }

    cache_by_camera.insert(
        camera_id,
        CameraSnapshotCache {
            captured_at: None,
            failed_at: None,
            last_warned_at: None,
            last_error: None,
            bytes: None,
            refreshing: true,
        },
    );
    drop(cache_by_camera);

    spawn_refresh(config.clone(), camera);
    wait_for_initial_capture(config, camera_id).await
}

async fn wait_for_initial_capture(config: Arc<AppConfig>, camera_id: i64) -> SnapshotPreview {
    let deadline = tokio::time::Instant::now() + CAMERA_SNAPSHOT_INITIAL_WAIT;

    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            let cache_by_camera = config.camera_snapshot_cache.lock().await;
            return cache_by_camera
                .get(&camera_id)
                .map(SnapshotPreview::from_cache)
                .unwrap_or_default();
        }

        let sleep_for = (deadline - now).min(CAMERA_SNAPSHOT_WAIT_STEP);
        tokio::time::sleep(sleep_for).await;

        let cache_by_camera = config.camera_snapshot_cache.lock().await;
        let Some(cache) = cache_by_camera.get(&camera_id) else {
            return SnapshotPreview::default();
        };
        if cache.bytes.is_some() || !cache.refreshing {
            return SnapshotPreview::from_cache(cache);
        }
    }
}

fn spawn_refresh(config: Arc<AppConfig>, camera: db::cameras::Camera) {
    tokio::spawn(async move {
        let camera_id = camera.id;
        let camera_name = camera.name.clone();
        let result = capture_preview(config.clone(), &camera).await;
        let mut cache_by_camera = config.camera_snapshot_cache.lock().await;

        let Some(cache) = cache_by_camera.get_mut(&camera_id) else {
            return;
        };

        cache.refreshing = false;
        match result {
            Ok(bytes) if !bytes.is_empty() => {
                cache.bytes = Some(bytes);
                cache.captured_at = Some(Utc::now());
                cache.failed_at = None;
                cache.last_error = None;
            }
            Ok(_) => {
                mark_refresh_failed(
                    cache,
                    camera_id,
                    &camera_name,
                    "Snapshot URL вернул пустой файл",
                );
            }
            Err(error) if crate::core::cameras::is_capacity_error(&error) => {
                log::debug!(
                    "Camera preview deferred: media capacity busy, camera={}",
                    camera_id
                );
            }
            Err(error) => {
                mark_refresh_failed(
                    cache,
                    camera_id,
                    &camera_name,
                    &crate::core::cameras::sanitize_camera_error(&error),
                );
            }
        }
    });
}

async fn capture_preview(
    config: Arc<AppConfig>,
    camera: &db::cameras::Camera,
) -> anyhow::Result<Vec<u8>> {
    match pre_roll_snapshot(&config, camera.id, None).await {
        Ok(Some(preview)) => return Ok(preview.bytes),
        Ok(None) => {}
        Err(error) => {
            log::debug!(
                "Camera pre-roll snapshot unavailable: camera={}, error={:#}",
                camera.id,
                error
            );
        }
    }
    crate::core::cameras::capture_snapshot_preview(camera).await
}

pub(super) struct BufferedPreview {
    pub bytes: Vec<u8>,
    pub captured_at: DateTime<Utc>,
}

pub(super) async fn pre_roll_snapshot(
    config: &AppConfig,
    camera_id: i64,
    background_budget: Option<(Instant, Duration)>,
) -> anyhow::Result<Option<BufferedPreview>> {
    if !config.camera_pre_roll_registry.has_ready_buffer(camera_id) {
        return Ok(None);
    }

    let now = Utc::now();
    let owner =
        crate::core::cameras::TemporaryMedia::new().context("Cannot reserve pre-roll snapshot")?;
    let registry = &config.camera_pre_roll_registry;
    let written = if let Some((deadline, _)) = background_budget {
        registry
            .write_background_preview(camera_id, now, owner.clone(), deadline)
            .await
    } else {
        registry
            .write_to_file(camera_id, 3, now, now, owner.path(), Some(owner.clone()))
            .await
    }
    .context("Cannot prepare pre-roll snapshot")?;
    // The preview decoder returns the first decodable frame of the clip.
    // Its first packet gives a conservative wall-clock age for that frame.
    let too_old =
        || background_budget.is_some_and(|(_, max_age)| Utc::now() - written.from >= max_age);
    if too_old() {
        return Ok(None);
    }

    let bytes = if let Some((deadline, _)) = background_budget {
        crate::core::cameras::extract_background_preview(owner, deadline).await
    } else {
        crate::core::cameras::extract_owned_video_preview(owner).await
    }
    .context("Cannot decode pre-roll snapshot")?;
    if bytes.is_empty() || too_old() {
        return Ok(None);
    }
    Ok(Some(BufferedPreview {
        bytes,
        captured_at: written.from,
    }))
}

fn mark_refresh_failed(
    cache: &mut CameraSnapshotCache,
    camera_id: i64,
    camera_name: &str,
    error: &str,
) {
    let now = Utc::now();
    let repeated = cache.last_error.as_deref() == Some(error);
    let warning_cooled_down = cache.last_warned_at.is_none_or(|warned_at| {
        now - warned_at >= Duration::seconds(CAMERA_SNAPSHOT_WARNING_COOLDOWN_S)
    });
    cache.failed_at = Some(now);
    cache.last_error = Some(error.to_string());

    if repeated && !warning_cooled_down {
        log::debug!(
            "Camera detail preview repeated error: camera={} {}, error={}",
            camera_id,
            camera_name,
            error
        );
    } else {
        cache.last_warned_at = Some(now);
        log::warn!(
            "Camera detail preview unavailable: camera={} {}, error={}",
            camera_id,
            camera_name,
            error
        );
    }
}
