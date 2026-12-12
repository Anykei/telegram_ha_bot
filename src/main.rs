use anyhow::{Context, Result};
use chrono::Utc;
use dashmap::DashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use teloxide::dispatching::dialogue::InMemStorage;
use teloxide::dispatching::{Dispatcher, ShutdownToken, UpdateHandler};
use teloxide::dptree;
use teloxide::error_handlers::LoggingErrorHandler;
use teloxide::prelude::Requester;
use teloxide::types::{ChatId, MessageId, Update};
use teloxide::update_listeners::Polling;
use teloxide::RequestError;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

extern crate pretty_env_logger;
#[macro_use]
extern crate log;

use crate::config::EnvPaths;
use crate::models::{AppConfig, RuntimeStatus};
use crate::options::AppOptions;

mod bot;
mod charts;
mod config;
mod core;
mod db;
mod ha;
mod i18n;
#[cfg(test)]
mod migration_tests;
mod models;
mod options;
#[cfg(test)]
mod shutdown_tests;
#[cfg(test)]
mod test_support;
mod widget_demo;

const APP_VERSION: &str = env!("CARGO_PKG_VERSION");
const BACKGROUND_TASK_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(12);
const BACKGROUND_TASK_ABORT_TIMEOUT: Duration = Duration::from_secs(3);

#[tokio::main]
async fn main() -> Result<()> {
    // CI can verify a built image without credentials, a database, or HA access.
    if matches!(std::env::args().nth(1).as_deref(), Some("--version" | "-V")) {
        println!("telegram_ha_bot {APP_VERSION}");
        return Ok(());
    }
    dotenvy::dotenv().ok();
    pretty_env_logger::init();

    let cancel_token = CancellationToken::new();

    info!("🚀 Starting Home Assistant Telegram Bot v{}.", APP_VERSION);

    let paths = EnvPaths::load();
    let mut options = AppOptions::load(&paths.options).context("Error load options.json.")?;
    anyhow::ensure!(
        !(options.widget_demo_enabled && options.ha_mock_enabled),
        "Use widget_demo_enabled=false for the regular bot with ha_mock_enabled=true"
    );
    if options.widget_demo_enabled {
        return widget_demo::run(&options, &paths.options).await;
    }
    let paths = if options.ha_mock_enabled {
        let paths = paths.with_mock_ha()?;
        // Voice recognition needs a real HA pipeline; typed commands still work.
        options.voice_enabled = false;
        options.voice_command_engine = options::VoiceCommandEngine::LocalParser;
        options.camera_recording_storage_root = paths
            .database
            .with_extension("recordings")
            .to_string_lossy()
            .into_owned();
        info!("HA MOCK: regular bot, virtual devices, no connection to Home Assistant");
        paths
    } else {
        paths
    }
    .validate()
    .context("Error checking env variables.")?;
    info!(
        "Startup config: db={}, migrations={}, ha_mock={}, default_language={:?}, voice_enabled={}, html_widgets_enabled={}, recording_storage={}, recording_parallel_jobs={}",
        paths.db_url(),
        paths.migrations.display(),
        options.ha_mock_enabled,
        options.default_language,
        options.voice_enabled,
        options.html_widgets_enabled,
        options.camera_recording_storage_root,
        options.camera_recording_max_parallel_jobs
    );

    let db_pool = db::init(
        &paths.db_url(),
        paths
            .migrations
            .to_str()
            .context("Путь к миграциям не валиден")?,
    )
    .await
    .context("Error initializing database pool.")?;
    let new_root = !db::user_exists(options.root_user, &db_pool).await;
    db::add_user(options.root_user, &db_pool)
        .await
        .context("Error initializing root admission")?;

    if options.ha_mock_enabled && options.html_widgets_enabled && new_root {
        db::interface::set(
            options.root_user,
            db::interface::InterfaceMode::Html,
            &db_pool,
        )
        .await?;
    }
    let (tx, rx) = mpsc::channel::<ha::NotifyEvent>(100);
    let ha_client: Arc<dyn ha::HomeAssistantClient> = if options.ha_mock_enabled {
        let mock = ha::mock::MockHa::open(db_pool.clone(), tx.clone()).await?;
        mock.seed_inventory().await?;
        Arc::new(mock)
    } else {
        Arc::new(ha::init(paths.ha_url.clone(), paths.ha_token.clone()))
    };

    let (recording_tx, recording_rx) = mpsc::channel::<core::camera_recording::RecordingJob>(32);
    let ha_current_states =
        (!options.ha_mock_enabled).then(|| Arc::new(ha::CurrentStates::default()));

    let app_config = Arc::new(AppConfig {
        html_ui: crate::bot::html_ui::HtmlUi::new(options.html_widgets_enabled),
        ha_client: ha_client.clone(),
        ha_current_states: ha_current_states.clone(),
        ha_url: paths.ha_url.clone(),
        ha_token: paths.ha_token.clone(),
        db: db_pool,
        root_user: options.root_user,

        delete_notification_messages_timeout_s: options.delete_notification_messages_timeout_s,
        ttl_notifications: 60 * 12,
        background_maintenance_interval_s: options.background_maintenance_interval_s,
        event_refresh_min_interval_s: options.event_refresh_min_interval_s,
        session_ttl_hours: options.session_ttl_hours,
        telegram_retry_after_extra_delay_s: options.telegram_retry_after_extra_delay_s,
        default_language: options.default_language,
        camera_default_clip_s: options.camera_default_clip_s,
        camera_clip_intervals_s: options.camera_clip_intervals_s.clone(),
        camera_recording_max_tail_seconds: options.camera_recording_max_tail_seconds,
        camera_recording_max_segment_seconds: options.camera_recording_max_segment_seconds,
        camera_recording_max_parallel_jobs: options.camera_recording_max_parallel_jobs,
        camera_recording_storage_root: options.camera_recording_storage_root.clone(),
        camera_recording_tx: recording_tx,
        camera_recording_recovery: Default::default(),
        voice_enabled: options.voice_enabled,
        voice_stt_provider: options.voice_stt_provider,
        voice_command_engine: options.voice_command_engine,
        voice_ha_pipeline_id: options.voice_ha_pipeline_id.clone(),
        voice_stt_sample_rate: options.voice_stt_sample_rate,
        voice_confirm_dangerous: options.voice_confirm_dangerous,
        voice_pending_ttl_s: options.voice_pending_ttl_s,
        voice_max_audio_size_mb: options.voice_max_audio_size_mb,
        voice_max_audio_duration_s: options.voice_max_audio_duration_s,
        voice_stt_timeout_s: options.voice_stt_timeout_s,
        voice_show_recognized_text: options.voice_show_recognized_text,
        voice_response_format: options.voice_response_format,

        sessions: DashMap::new(),
        admission_lifecycle: tokio::sync::Mutex::new(()),
        dialogue_generations: DashMap::new(),
        active_dialogues: DashMap::new(),
        ui_locks: DashMap::new(),
        view_updates: DashMap::new(),
        climate_controls: Default::default(),
        recording_sends_in_progress: DashMap::new(),

        name_aliases: DashMap::new(),

        state_aliases: DashMap::new(),
        ui_background_cache: Default::default(),
        camera_snapshot_cache: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        camera_pre_roll_registry: Arc::new(core::camera_pre_roll::CameraPreRollRegistry::new()),
        runtime_status: tokio::sync::RwLock::new(RuntimeStatus::default()),
        notification_delivery: Default::default(),
    });

    info!("Load Backup sessions from database...");
    restore_sessions(&app_config).await?;
    info!("Restored {} action sessions.", app_config.sessions.len());

    match db::devices::get_all_display_names(&app_config.db).await {
        Ok(names) => {
            for (eid, name) in names {
                app_config.name_aliases.insert(eid, name);
            }
            info!(
                "Core: Cache primed with {} device names",
                app_config.name_aliases.len()
            );
        }
        Err(e) => error!("Core: Failed to prime name aliases: {}", e),
    }

    let states = db::get_state_aliases(&app_config.db).await;
    for (eid, state_map) in states {
        app_config.state_aliases.insert(eid, state_map);
    }

    let recording_storage_ready =
        match core::camera_recording::initialize_recording_storage(&app_config).await {
            Ok(()) => true,
            Err(error) => {
                error!("operation=recording stage=startup result=disabled reason={error}");
                false
            }
        };

    let event_listener_handle = if let Some(current_states) = ha_current_states {
        ha::spawn_event_listener(
            paths.ha_url.clone(),
            paths.ha_token.clone(),
            cancel_token.clone(),
            tx,
            current_states,
        )
    } else {
        // Mock mutations feed the same notification/live-refresh pipeline directly.
        drop(tx);
        tokio::spawn(async {})
    };

    info!("✅ Run Dispatcher...");

    let storage = InMemStorage::<bot::State>::new();
    let (mut dispatcher, _bot) = {
        let bot = bot::init(options.bot_token);
        let dispatcher = Dispatcher::builder(
            bot.clone(),
            gate_telegram_updates(cancel_token.clone(), bot::schema()),
        )
        .default_handler({
            let cancel = cancel_token.clone();
            move |update: Arc<Update>| {
                let cancelled = cancel.is_cancelled();
                async move {
                    if !cancelled {
                        warn!("Unhandled Telegram update {}", update.id.0);
                    }
                }
            }
        })
        .dependencies(dptree::deps![app_config.clone(), storage])
        .build();
        (dispatcher, bot)
    };

    let notification_delivery_stop = CancellationToken::new();
    let notification_delivery_handle = core::notification_delivery::spawn_worker(
        _bot.clone(),
        app_config.clone(),
        notification_delivery_stop.clone(),
    );
    let notification_handle = core::spawn_notification_processor(
        rx,
        _bot.clone(),
        app_config.clone(),
        cancel_token.clone(),
    );
    let recording_handle = if recording_storage_ready {
        core::camera_recording::spawn_recording_worker(
            recording_rx,
            _bot.clone(),
            app_config.clone(),
            cancel_token.clone(),
        )
    } else {
        drop(recording_rx);
        tokio::spawn(async {})
    };
    let camera_pre_roll_handle = core::camera_pre_roll::spawn_camera_pre_roll_worker(
        app_config.clone(),
        cancel_token.clone(),
    );
    let action_schedule_handle = core::action_schedules::spawn_action_schedule_worker(
        app_config.clone(),
        cancel_token.clone(),
    );
    let camera_health_handle = core::camera_health::spawn_camera_health_worker(
        _bot.clone(),
        app_config.clone(),
        cancel_token.clone(),
    );
    let maintenance_handle =
        core::spawn_background_maintenance(_bot.clone(), app_config.clone(), cancel_token.clone());
    let dispatcher_shutdown = dispatcher.shutdown_token();
    let bot_task = async {
        if app_config.html_ui.enabled {
            // One polling stream handles both transports; Teloxide cannot decode widget_query.
            if let Err(error) = _bot.delete_webhook().await {
                log::warn!("Cannot clear Telegram webhook: {error}");
            }
            let config = app_config.clone();
            dispatcher
                .try_dispatch_with_listener(
                    bot::html_ui::transport::listener(_bot.clone(), move || {
                        config.html_ui.disable_widget_updates();
                    }),
                    LoggingErrorHandler::with_custom_text("Telegram update listener error"),
                )
                .await
        } else {
            let update_listener = Polling::builder(_bot.clone())
                .timeout(Duration::from_secs(30))
                .delete_webhook()
                .await
                .build();
            dispatcher
                .try_dispatch_with_listener(
                    update_listener,
                    LoggingErrorHandler::with_custom_text("An error from the update listener"),
                )
                .await
        }
    };
    tokio::pin!(bot_task);
    let (reason, completed_dispatch) = tokio::select! {
        biased;
        reason = wait_for_shutdown_signal() => (reason, None),
        result = &mut bot_task => ("dispatcher stopped", Some(result)),
    };
    let shutdown_started = Instant::now();
    cancel_token.cancel();
    app_config.climate_controls.stop_accepting();
    core::cameras::cancel_native_jobs();
    info!("operation=shutdown stage=start reason={reason}");

    let abort_at = shutdown_started + BACKGROUND_TASK_SHUTDOWN_TIMEOUT;
    let deadline = abort_at + BACKGROUND_TASK_ABORT_TIMEOUT;
    let show_shutdown_status = completed_dispatch.is_none();
    let shutdown = async {
        mark_shutdown_status(&app_config, reason).await;
        let handles = vec![
            ("ha_event_listener", event_listener_handle),
            ("camera_pre_roll_worker", camera_pre_roll_handle),
            ("action_schedule_worker", action_schedule_handle),
            ("camera_health_worker", camera_health_handle),
            ("background_maintenance", maintenance_handle),
        ];
        let drain_dispatch_and_receipts = async {
            let result =
                finish_dispatching(bot_task.as_mut(), &dispatcher_shutdown, completed_dispatch)
                    .await;
            // An accepted handler can still spawn its receipt after the stop
            // signal. Close that admission only after all such handlers finish.
            db::stop_admission_tasks();
            let receipts_finished = tokio::select! {
                biased;
                _ = db::wait_admission_tasks() => true,
                _ = tokio::time::sleep_until(abort_at) => {
                    warn!("operation=shutdown stage=admission_tasks result=aborting outcome=possibly_unknown");
                    db::abort_admission_tasks();
                    db::wait_admission_tasks().await;
                    false
                }
            };
            (result, receipts_finished)
        };
        let (
            (dispatch_result, receipts_finished),
            background_finished,
            notifications_finished,
            climate_result,
        ) = tokio::join!(
            drain_dispatch_and_receipts,
            wait_for_background_tasks(handles, abort_at),
            wait_for_notification_workers(
                notification_handle,
                recording_handle,
                notification_delivery_handle,
                notification_delivery_stop,
                abort_at,
            ),
            app_config.climate_controls.shutdown(),
        );
        if show_shutdown_status && Instant::now() < abort_at {
            // The final status is best effort. It may edit the same message as
            // an accepted command's receipt, so send it only after draining it.
            let _ = tokio::time::timeout_at(
                abort_at,
                refresh_shutdown_status_headers(&_bot, &app_config),
            )
            .await;
        }
        app_config.camera_recording_recovery.clear_on_shutdown();
        core::cameras::wait_native_jobs().await;
        app_config.db.close().await;
        info!("Database connection closed.");
        dispatch_result.context("Telegram dispatcher failed")?;
        climate_result.context("Climate worker did not finish normally")?;
        anyhow::ensure!(
            background_finished && notifications_finished && receipts_finished,
            "Shutdown interrupted background work; outcome possibly unknown"
        );
        Ok::<(), anyhow::Error>(())
    };
    match tokio::time::timeout_at(deadline, shutdown).await {
        Ok(result) => result?,
        Err(_) => {
            error!("operation=shutdown result=emergency_exit reason=deadline_exceeded outcome=possibly_unknown");
            // Teloxide owns its handler tasks and native I/O may be non-interruptible.
            // Do not continue to a normal DB close with a worker still in flight.
            std::process::exit(1);
        }
    }

    info!("operation=shutdown result=completed");
    Ok(())
}

fn gate_telegram_updates(
    cancel: CancellationToken,
    handler: UpdateHandler<anyhow::Error>,
) -> UpdateHandler<anyhow::Error> {
    dptree::filter(move || !cancel.is_cancelled()).chain(handler)
}

async fn finish_dispatching(
    task: Pin<&mut impl Future<Output = Result<(), RequestError>>>,
    shutdown: &ShutdownToken,
    completed: Option<Result<(), RequestError>>,
) -> Result<(), RequestError> {
    if let Some(result) = completed {
        return result;
    }
    // The pinned future is only driven by main. An idle token here means no
    // handler can have started, even if preparation or getMe was pending.
    if shutdown.shutdown().is_ok() {
        task.await?;
    }
    Ok(())
}

async fn restore_sessions(config: &AppConfig) -> Result<()> {
    for session in db::get_all_active_sessions(&config.db).await? {
        config.sessions.insert(
            session.user_id as u64,
            crate::models::UserSession {
                last_menu_id: session.message_id,
                current_context: session.context,
                ui_message_mode: session.message_mode,
                header_entities: Default::default(),
                recording_rule_wizard: None,
                last_ui_refresh_at: None,
                ui_refresh_blocked_until: None,
                last_seen_at: session.last_seen_at,
                last_persisted_at: Some(session.last_seen_at),
            },
        );
    }
    Ok(())
}

async fn wait_for_background_tasks(
    handles: Vec<(&'static str, JoinHandle<()>)>,
    abort_at: Instant,
) -> bool {
    let mut waits = JoinSet::new();
    for (name, handle) in handles {
        waits.spawn(wait_for_background_task(name, handle, abort_at));
    }

    let mut completed = true;
    while let Some(result) = waits.join_next().await {
        match result {
            Ok(finished) => completed &= finished,
            Err(error) => {
                completed = false;
                error!("Background task waiter failed: {}", error);
            }
        }
    }
    completed
}

async fn wait_for_notification_workers(
    processor: JoinHandle<()>,
    recordings: JoinHandle<()>,
    delivery: JoinHandle<()>,
    delivery_stop: CancellationToken,
    abort_at: Instant,
) -> bool {
    // Both producers may enqueue while draining their accepted work.
    let (processor_finished, recordings_finished) = tokio::join!(
        wait_for_background_task("notification_processor", processor, abort_at),
        wait_for_background_task("camera_recording_worker", recordings, abort_at),
    );
    delivery_stop.cancel();
    let delivery_finished =
        wait_for_background_task("notification_delivery", delivery, abort_at).await;
    processor_finished && recordings_finished && delivery_finished
}

async fn wait_for_background_task(
    name: &'static str,
    mut handle: JoinHandle<()>,
    abort_at: Instant,
) -> bool {
    tokio::select! {
        biased;
        result = &mut handle => log_background_task_result(name, result),
        _ = tokio::time::sleep_until(abort_at) => {
            warn!("operation=shutdown stage={name} result=aborting outcome=possibly_unknown");
            handle.abort();
            log_background_task_result(name, handle.await);
            false
        }
    }
}

fn log_background_task_result(
    name: &'static str,
    result: std::result::Result<(), tokio::task::JoinError>,
) -> bool {
    match result {
        Ok(()) => {
            info!("Background task {} stopped.", name);
            return true;
        }
        Err(error) if error.is_cancelled() => warn!("Background task {} was aborted.", name),
        Err(error) => error!("Background task {} failed: {}", name, error),
    }
    false
}

async fn mark_shutdown_status(config: &Arc<AppConfig>, reason: &str) {
    let mut status = config.runtime_status.write().await;
    status.shutdown_requested_at = Some(Utc::now());
    status.shutdown_reason = Some(reason.to_string());
}

async fn refresh_shutdown_status_headers(bot: &teloxide::Bot, config: &Arc<AppConfig>) {
    let sessions = config
        .sessions
        .iter()
        .map(|entry| {
            (
                *entry.key(),
                entry.value().last_menu_id,
                entry.value().current_context.clone(),
            )
        })
        .collect::<Vec<_>>();

    if sessions.is_empty() {
        return;
    }

    let refresh = async {
        for (user_id, message_id, context) in sessions {
            if let Err(error) = crate::bot::handlers::refresh_current_view(
                bot,
                config,
                user_id,
                ChatId(user_id as i64),
                MessageId(message_id),
                &context,
            )
            .await
            {
                debug!(
                    "Failed to refresh shutdown status for user {}: {}",
                    user_id, error
                );
            }
        }
    };

    if tokio::time::timeout(Duration::from_secs(6), refresh)
        .await
        .is_err()
    {
        warn!("Shutdown status refresh timed out");
    }
}

#[cfg(unix)]
async fn wait_for_shutdown_signal() -> &'static str {
    use tokio::signal::unix::{signal, SignalKind};

    let mut sigterm = signal(SignalKind::terminate()).expect("Failed to listen for SIGTERM");

    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            if let Err(error) = result {
                error!("Failed to listen for Ctrl+C: {}", error);
            }
            "SIGINT"
        }
        _ = sigterm.recv() => "SIGTERM",
    }
}

#[cfg(not(unix))]
async fn wait_for_shutdown_signal() -> &'static str {
    if let Err(error) = tokio::signal::ctrl_c().await {
        error!("Failed to listen for Ctrl+C: {}", error);
    }
    "SIGINT"
}
