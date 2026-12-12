use super::{camera_snapshots::BufferedPreview, cameras};
use crate::db;
use crate::models::{AppConfig, UiBackgroundCache};
use anyhow::Context;
use chrono::{Duration, Utc};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration as StdDuration, Instant};

pub const DEFAULT_UI_BACKGROUND_REFRESH_S: u32 = 15;
pub const UI_BACKGROUND_INTERVALS_S: &[u32] = &[5, 15, 30];
const UI_BACKGROUND_FAILURE_BACKOFF_S: i64 = 30;
const UI_BACKGROUND_WARNING_COOLDOWN_S: i64 = 300;
const BACKGROUND_CAPTURE_LIMIT: StdDuration = StdDuration::from_secs(22);
const SNAPSHOT_RETRY_DELAY: StdDuration = StdDuration::from_secs(30);

#[derive(Default)]
pub struct UiBackgroundState {
    pub(crate) cache: Option<UiBackgroundCache>,
    generation: u64,
    in_flight: HashSet<i64>,
    http_retry_at: Option<Instant>,
}

impl UiBackgroundState {
    fn invalidate_cache(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.cache = None;
        self.http_retry_at = None;
    }
}

pub async fn resolve(config: Arc<AppConfig>, user_id: u64) -> Option<(i64, Vec<u8>)> {
    let generation = config.ui_background_cache.lock().await.generation;
    let camera_id = selected_camera_id(&config).await?;
    let is_admin = config.root_user == user_id;
    let camera = db::cameras::get_accessible_camera(user_id, is_admin, camera_id, &config.db)
        .await
        .ok()
        .flatten()?;
    let refresh_s = db::settings::get_u32_or(
        db::settings::UI_BACKGROUND_REFRESH_S,
        DEFAULT_UI_BACKGROUND_REFRESH_S,
        &config.db,
    )
    .await
    .clamp(5, 120);

    let max_age = Duration::seconds(i64::from(refresh_s));
    let mut state = config.ui_background_cache.lock().await;
    // The configuration may have changed while we read it and checked access.
    if generation != state.generation {
        return None;
    }

    if state
        .cache
        .as_ref()
        .is_none_or(|cache| cache.camera_id != camera_id)
    {
        if state.cache.is_some() {
            state.invalidate_cache();
        }
        state.cache = Some(UiBackgroundCache {
            camera_id,
            captured_at: None,
            failed_at: None,
            last_warned_at: None,
            last_error: None,
            bytes: None,
            refreshing: false,
        });
    }

    let cache = state.cache.as_ref()?;
    let now = Utc::now();
    let bytes = cache.bytes.clone().map(|bytes| (camera_id, bytes));
    let fresh = bytes.is_some() && cache.captured_at.is_some_and(|at| now - at < max_age);
    let backed_off = cache
        .failed_at
        .is_some_and(|at| now - at < Duration::seconds(UI_BACKGROUND_FAILURE_BACKOFF_S));
    if !fresh && !backed_off && !cache.refreshing && state.in_flight.insert(camera_id) {
        if let Some(cache) = state.cache.as_mut() {
            cache.refreshing = true;
        }
        spawn_refresh(
            config.clone(),
            camera,
            state.generation,
            max_age,
            state.http_retry_at,
        );
    }
    bytes
}

pub async fn clear(config: &AppConfig) {
    config.ui_background_cache.lock().await.invalidate_cache();
}

fn spawn_refresh(
    config: Arc<AppConfig>,
    camera: db::cameras::Camera,
    generation: u64,
    max_age: Duration,
    mut http_retry_at: Option<Instant>,
) {
    tokio::spawn(async move {
        let camera_id = camera.id;
        let allow_rtsp_fallback = db::settings::get_i64(
            db::settings::UI_BACKGROUND_RTSP_FALLBACK_CAMERA_ID,
            &config.db,
        )
        .await
        .ok()
        .flatten()
            == Some(camera_id);
        let current = config.ui_background_cache.lock().await.generation == generation;
        let result = if current {
            capture_background_frame(
                &config,
                &camera,
                generation,
                allow_rtsp_fallback,
                max_age,
                &mut http_retry_at,
            )
            .await
        } else {
            // A queued job from before the setting change has no destination.
            config
                .ui_background_cache
                .lock()
                .await
                .in_flight
                .remove(&camera_id);
            return;
        };

        let mut state = config.ui_background_cache.lock().await;
        finish_refresh(&mut state, camera_id, generation, http_retry_at, result);
    });
}

async fn capture_background_frame(
    config: &AppConfig,
    camera: &db::cameras::Camera,
    generation: u64,
    allow_rtsp_fallback: bool,
    max_age: Duration,
    http_retry_at: &mut Option<Instant>,
) -> anyhow::Result<BufferedPreview> {
    let deadline = Instant::now() + BACKGROUND_CAPTURE_LIMIT;
    match super::camera_snapshots::pre_roll_snapshot(config, camera.id, Some((deadline, max_age)))
        .await
    {
        Ok(Some(preview)) => return Ok(preview),
        Ok(None) => {}
        Err(error) if cameras::is_capacity_error(&error) => return Err(error),
        Err(error) => {
            log::debug!(
                "Camera pre-roll background unavailable: camera={}, error={:#}",
                camera.id,
                error
            );
        }
    }

    if let Some(url) = camera.snapshot_url.as_deref() {
        if !allow_rtsp_fallback || http_retry_at.is_none_or(|at| Instant::now() >= at) {
            match cameras::capture_preview_http(url, deadline).await {
                Ok(bytes) => {
                    *http_retry_at = None;
                    return Ok(BufferedPreview {
                        bytes,
                        captured_at: Utc::now(),
                    });
                }
                Err(error) if allow_rtsp_fallback && cameras::is_snapshot_source_error(&error) => {
                    *http_retry_at = Some(Instant::now() + SNAPSHOT_RETRY_DELAY);
                    log::debug!(
                        "UI camera background {} using RTSP while snapshot endpoint is unavailable: {}",
                        camera.id,
                        cameras::sanitize_camera_error(&error)
                    );
                }
                Err(error) => return Err(error),
            }
        }
    }

    anyhow::ensure!(
        config.ui_background_cache.lock().await.generation == generation,
        "Настройки фона изменились."
    );
    let bytes = cameras::capture_preview_stream(camera, deadline)
        .await
        .context("Cannot get a camera background from the video stream")?;
    Ok(BufferedPreview {
        bytes,
        captured_at: Utc::now(),
    })
}

fn finish_refresh(
    state: &mut UiBackgroundState,
    camera_id: i64,
    generation: u64,
    http_retry_at: Option<Instant>,
    result: anyhow::Result<BufferedPreview>,
) {
    // Native jobs return after closing their input. Keep the slot occupied
    // across settings changes until that work has really finished.
    state.in_flight.remove(&camera_id);
    if state.generation != generation {
        return;
    }
    let Some(cache) = state
        .cache
        .as_mut()
        .filter(|cache| cache.camera_id == camera_id)
    else {
        return;
    };
    cache.refreshing = false;
    state.http_retry_at = http_retry_at;
    match result {
        Ok(preview) => {
            cache.bytes = Some(preview.bytes);
            cache.captured_at = Some(preview.captured_at);
            cache.failed_at = None;
            cache.last_error = None;
            cache.last_warned_at = None;
        }
        Err(error) if cameras::is_capacity_error(&error) => {
            cache.failed_at = Some(Utc::now());
            log::debug!(
                "UI camera background {} deferred: media capacity busy",
                camera_id
            );
        }
        Err(error) => mark_refresh_failed(
            cache,
            camera_id,
            &cameras::sanitize_camera_error(&error),
            "refresh failed",
        ),
    }
}

fn mark_refresh_failed(cache: &mut UiBackgroundCache, camera_id: i64, error: &str, context: &str) {
    let now = Utc::now();
    let warning_cooled_down = cache.last_warned_at.is_none_or(|warned_at| {
        now - warned_at >= Duration::seconds(UI_BACKGROUND_WARNING_COOLDOWN_S)
    });
    cache.failed_at = Some(now);
    cache.last_error = Some(error.to_string());

    // A failing endpoint can alternate between timeouts and empty responses.
    // Limit warnings per camera outage, not per exact error string.
    if !warning_cooled_down {
        log::debug!(
            "UI camera background {} repeated error: {}; {}",
            camera_id,
            error,
            context
        );
    } else {
        cache.last_warned_at = Some(now);
        log::warn!(
            "UI camera background {} error: {}; {}",
            camera_id,
            error,
            context
        );
    }
}

pub async fn selected_camera_id(config: &AppConfig) -> Option<i64> {
    db::settings::get_i64(db::settings::UI_BACKGROUND_CAMERA_ID, &config.db)
        .await
        .ok()
        .flatten()
}

pub async fn refresh_interval_s(config: &AppConfig) -> u32 {
    db::settings::get_u32_or(
        db::settings::UI_BACKGROUND_REFRESH_S,
        DEFAULT_UI_BACKGROUND_REFRESH_S,
        &config.db,
    )
    .await
}

pub fn next_interval(current: u32) -> u32 {
    let index = UI_BACKGROUND_INTERVALS_S
        .iter()
        .position(|value| *value == current)
        .unwrap_or(0);
    UI_BACKGROUND_INTERVALS_S[(index + 1) % UI_BACKGROUND_INTERVALS_S.len()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[test]
    fn alternating_snapshot_errors_preserve_frame_and_warning_cooldown() {
        let mut cache = UiBackgroundCache {
            camera_id: 1,
            captured_at: Some(Utc::now()),
            failed_at: None,
            last_warned_at: None,
            last_error: None,
            bytes: Some(vec![1, 2, 3]),
            refreshing: false,
        };
        mark_refresh_failed(&mut cache, 1, "timeout", "refresh failed");
        let warned_at = cache.last_warned_at.unwrap();
        mark_refresh_failed(&mut cache, 1, "empty response", "refresh failed");
        assert_eq!(cache.last_warned_at, Some(warned_at));
        assert_eq!(cache.bytes, Some(vec![1, 2, 3]));
        assert_eq!(cache.last_error.as_deref(), Some("empty response"));
        assert!(cache.failed_at.is_some());
        cache.last_warned_at = Some(warned_at - Duration::seconds(301));
        mark_refresh_failed(&mut cache, 1, "timeout", "refresh failed");
        assert!(cache.last_warned_at.unwrap() >= warned_at);
    }

    #[test]
    fn ui_background_interval_cycles_known_values() {
        assert_eq!(next_interval(5), 15);
        assert_eq!(next_interval(15), 30);
        assert_eq!(next_interval(30), 5);
    }

    #[test]
    fn ui_background_interval_recovers_from_unknown_value() {
        assert_eq!(next_interval(120), 15);
    }

    #[test]
    fn clearing_and_reselecting_does_not_reuse_an_old_capture() {
        let captured_at = Utc::now();
        let mut state = UiBackgroundState::default();
        let generation = state.generation;
        assert!(state.in_flight.insert(1));
        state.invalidate_cache();
        state.invalidate_cache();
        state.cache = Some(UiBackgroundCache {
            camera_id: 1,
            captured_at: Some(captured_at),
            failed_at: None,
            last_warned_at: None,
            last_error: None,
            bytes: Some(vec![2]),
            refreshing: false,
        });
        assert!(!state.in_flight.insert(1));
        finish_refresh(
            &mut state,
            1,
            generation,
            Some(Instant::now()),
            Ok(BufferedPreview {
                bytes: vec![1],
                captured_at,
            }),
        );
        assert_eq!(state.cache.unwrap().bytes, Some(vec![2]));
        assert!(state.http_retry_at.is_none());
        assert!(state.in_flight.insert(1));
    }

    async fn wait_for_capture(config: &AppConfig) -> anyhow::Result<()> {
        tokio::time::timeout(StdDuration::from_secs(5), async {
            while !config.ui_background_cache.lock().await.in_flight.is_empty() {
                tokio::time::sleep(StdDuration::from_millis(5)).await;
            }
        })
        .await?;
        Ok(())
    }

    #[tokio::test]
    async fn classic_background_uses_stream_only_when_enabled_and_rechecks_http(
    ) -> anyhow::Result<()> {
        let _pool_test = cameras::NATIVE_POOL_TEST_LOCK.lock().await;
        let config = crate::test_support::config().await;
        let stream = cameras::TemporaryMedia::new()?;
        let mut jpeg = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(16, 16).write_to(&mut jpeg, image::ImageFormat::Jpeg)?;
        std::fs::write(stream.path(), jpeg.into_inner())?;
        let mut png = Cursor::new(Vec::new());
        image::DynamicImage::new_rgb8(8, 8).write_to(&mut png, image::ImageFormat::Png)?;
        let png = png.into_inner();
        let requests = Arc::new(AtomicUsize::new(0));
        let server_requests = requests.clone();
        let response_png = png.clone();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}/snapshot", listener.local_addr()?);
        let server = tokio::spawn(async move {
            for attempt in 0..3 {
                let (mut socket, _) = listener.accept().await?;
                let mut request = [0; 4096];
                if socket.read(&mut request).await? == 0 {
                    return Err(std::io::Error::other("Snapshot request was empty"));
                }
                server_requests.fetch_add(1, Ordering::Relaxed);
                let body = match attempt {
                    0 => &[][..],
                    1 => &b"<html>not a snapshot</html>"[..],
                    _ => response_png.as_slice(),
                };
                let header = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                socket.write_all(header.as_bytes()).await?;
                socket.write_all(body).await?;
            }
            Ok::<_, std::io::Error>(())
        });

        db::rooms::sync_rooms_from_ha("test", "Test", &config.db).await?;
        let camera_id = db::cameras::add_manual_camera(
            db::cameras::NewCamera {
                name: "background",
                room_id: 1,
                stream_url: stream.path().to_str().unwrap(),
                snapshot_url: Some(&url),
                clip_seconds: 5,
            },
            &config.db,
        )
        .await?;
        db::settings::set_i64(db::settings::UI_BACKGROUND_CAMERA_ID, camera_id, &config.db).await?;

        assert!(resolve(config.clone(), config.root_user).await.is_none());
        wait_for_capture(&config).await?;
        assert!(resolve(config.clone(), config.root_user).await.is_none());
        assert_eq!(requests.load(Ordering::Relaxed), 1);

        db::settings::set_i64(
            db::settings::UI_BACKGROUND_RTSP_FALLBACK_CAMERA_ID,
            camera_id,
            &config.db,
        )
        .await?;
        clear(&config).await;
        assert!(resolve(config.clone(), config.root_user).await.is_none());
        wait_for_capture(&config).await?;
        let (_, stream_frame) = resolve(config.clone(), config.root_user)
            .await
            .context("Expected a decodable frame from the stream")?;
        let frame = image::load_from_memory(&stream_frame)?;
        assert_eq!((frame.width(), frame.height()), (16, 16));
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        std::fs::remove_file(stream.path())?;
        let captured_at = Utc::now() - Duration::seconds(20);
        config
            .ui_background_cache
            .lock()
            .await
            .cache
            .as_mut()
            .unwrap()
            .captured_at = Some(captured_at);
        assert_eq!(
            resolve(config.clone(), config.root_user).await,
            Some((camera_id, stream_frame.clone()))
        );
        wait_for_capture(&config).await?;
        {
            let mut state = config.ui_background_cache.lock().await;
            let cache = state.cache.as_mut().unwrap();
            assert_eq!(cache.bytes.as_deref(), Some(stream_frame.as_slice()));
            assert_eq!(cache.captured_at, Some(captured_at));
            // Advance both retry clocks without waiting on the test host.
            cache.failed_at = None;
            state.http_retry_at = Some(Instant::now());
        }
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        resolve(config.clone(), config.root_user).await;
        wait_for_capture(&config).await?;
        assert_eq!(
            resolve(config.clone(), config.root_user).await,
            Some((camera_id, png))
        );
        assert_eq!(requests.load(Ordering::Relaxed), 3);
        assert!(config
            .ui_background_cache
            .lock()
            .await
            .http_retry_at
            .is_none());
        server.await??;
        Ok(())
    }
}
